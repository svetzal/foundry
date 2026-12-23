use foundry_sdk::files::FileProbe as _;
use std::path::Path;

use foundry_sdk::gateway::ShellGateway;
use foundry_sdk::payload::SupplyChainFinding;
use foundry_sdk::registry::Stack;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct AppliedFix {
    pub files: Vec<String>,
    pub detail: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ApplyFailure {
    pub files: Vec<String>,
    pub detail: String,
}

/// Which remediation path produced (or attempted) a fix.
///
/// Owner policy (2026-09-18): prefer the ecosystem's full compatible update of
/// the whole lockfile; fall back to a targeted single-package pin only when the
/// full update does not clear the finding or fails verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FixStrategy {
    /// Every dependency moved to its latest version compatible with the
    /// manifest (`cargo update`, `uv lock --upgrade`, `npm update`/`bun update`,
    /// `swift package update`).
    FullUpdate,
    /// One package moved to the advisory's fix version ([`apply_fix`]).
    TargetedPin,
}

impl FixStrategy {
    /// Stable label recorded in the remediation outcome detail.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::FullUpdate => "full_update",
            Self::TargetedPin => "targeted_pin",
        }
    }
}

/// Whether the stack has any auto-fix mechanism.
///
/// Swift has the full update only (see [`apply_fix`] for why it has no
/// targeted pin). Kotlin has neither: a Gradle version catalog has no
/// ecosystem command that moves dependencies within their declared ranges, so
/// its findings stay with the maintain workflow's agent. Elixir and C++ have
/// no fixer yet.
pub(super) fn supports(stack: &Stack) -> bool {
    matches!(stack, Stack::Rust | Stack::TypeScript | Stack::Python | Stack::Swift)
}

/// Run the stack's full compatible dependency update — every package moves to
/// the newest version the manifest already allows. No manifest requirement is
/// rewritten; only the lockfile is expected to change.
///
/// `files` on both success and failure name every dependency file the command
/// may touch, so the caller can commit or restore exactly those.
pub(super) async fn apply_full_update(
    shell: &dyn ShellGateway,
    path: &Path,
    stack: &Stack,
) -> Result<AppliedFix, ApplyFailure> {
    match stack {
        Stack::Rust => run_full_update(shell, path, vec!["Cargo.lock"], "cargo", &["update"]).await,
        Stack::Swift => {
            if !path.join("Package.resolved").present() {
                return Err(ApplyFailure {
                    files: vec![],
                    detail: "no Package.resolved; Swift auto-fix updates the committed lockfile"
                        .to_string(),
                });
            }
            // Package.swift ranges are never rewritten; only the pins move.
            run_full_update(shell, path, vec!["Package.resolved"], "swift", &["package", "update"])
                .await
        }
        Stack::Python => {
            if !path.join("uv.lock").present() {
                return Err(ApplyFailure {
                    files: vec![],
                    detail: "no uv.lock; Python auto-fix currently requires a uv project"
                        .to_string(),
                });
            }
            run_full_update(shell, path, vec!["uv.lock"], "uv", &["lock", "--upgrade"]).await
        }
        Stack::TypeScript => {
            let Some((manager, lockfile)) = TypeScriptManager::detect(path) else {
                return Err(ApplyFailure {
                    files: vec![],
                    detail:
                        "no supported TypeScript lockfile (bun.lock, bun.lockb, package-lock.json)"
                            .to_string(),
                });
            };
            // package.json is listed so any range the package manager rewrites
            // is committed or restored together with the lockfile — the tree
            // is never left dirty.
            let files = vec!["package.json", lockfile];
            match manager {
                TypeScriptManager::Bun => {
                    run_full_update(
                        shell,
                        path,
                        files,
                        "bun",
                        &["update", "--lockfile-only", "--ignore-scripts"],
                    )
                    .await
                }
                TypeScriptManager::Npm => {
                    run_full_update(
                        shell,
                        path,
                        files,
                        "npm",
                        &[
                            "update",
                            "--package-lock-only",
                            "--ignore-scripts",
                            "--no-audit",
                        ],
                    )
                    .await
                }
            }
        }
        unsupported => Err(ApplyFailure {
            files: vec![],
            detail: format!("no auto-fix mechanism for {unsupported} yet"),
        }),
    }
}

async fn run_full_update(
    shell: &dyn ShellGateway,
    path: &Path,
    files: Vec<&str>,
    command: &str,
    args: &[&str],
) -> Result<AppliedFix, ApplyFailure> {
    let files = files.into_iter().map(str::to_string).collect();
    let invocation = format!("{command} {}", args.join(" "));
    match run_command(shell, path, command, args).await {
        Ok(true) => Ok(AppliedFix {
            files,
            detail: format!("{invocation} to latest compatible versions"),
        }),
        Ok(false) => Err(ApplyFailure {
            files,
            detail: format!("{invocation} failed"),
        }),
        Err(e) => Err(ApplyFailure {
            files,
            detail: format!("{invocation} could not run: {e}"),
        }),
    }
}

/// Apply the targeted fallback: move only the advisory's package to its fix
/// version (see [`FixStrategy::TargetedPin`]).
pub(super) async fn apply_fix(
    shell: &dyn ShellGateway,
    path: &Path,
    stack: &Stack,
    finding: &SupplyChainFinding,
) -> Result<AppliedFix, ApplyFailure> {
    let version = finding.fix_version.as_deref().ok_or_else(|| ApplyFailure {
        files: vec![],
        detail: "finding has no precise fix version".to_string(),
    })?;
    let package = finding.fix_package.as_deref().unwrap_or(&finding.package);

    match stack {
        Stack::Rust => apply_rust(shell, path, package, version).await,
        Stack::TypeScript => apply_typescript(shell, path, package, version).await,
        Stack::Python => apply_python(shell, path, package, version).await,
        // osv-scanner names Swift packages by repository URL, while SwiftPM
        // pins by package identity, and SwiftPM has no in-range precise pin.
        // Guessing the mapping could pin the wrong package, so the full update
        // is the only Swift fix path.
        Stack::Swift => Err(ApplyFailure {
            files: vec![],
            detail: "no targeted pin for swift; only the full `swift package update` applies"
                .to_string(),
        }),
        unsupported => Err(ApplyFailure {
            files: vec![],
            detail: format!("no auto-fix mechanism for {unsupported} yet"),
        }),
    }
}

async fn apply_rust(
    shell: &dyn ShellGateway,
    path: &Path,
    package: &str,
    version: &str,
) -> Result<AppliedFix, ApplyFailure> {
    let files = vec!["Cargo.lock".to_string()];
    let args = ["update", "-p", package, "--precise", version];
    match run_command(shell, path, "cargo", &args).await {
        Ok(true) => Ok(AppliedFix {
            files,
            detail: format!("cargo precise update to {version}"),
        }),
        Ok(false) => Err(ApplyFailure {
            files,
            detail: format!(
                "cargo update -p {package} --precise {version} failed (version likely out of the manifest's range)"
            ),
        }),
        Err(e) => Err(ApplyFailure {
            files,
            detail: format!("cargo update -p {package} --precise {version} could not run: {e}"),
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeScriptManager {
    Bun,
    Npm,
}

impl TypeScriptManager {
    fn detect(path: &Path) -> Option<(Self, &'static str)> {
        if path.join("bun.lock").present() {
            Some((Self::Bun, "bun.lock"))
        } else if path.join("bun.lockb").present() {
            Some((Self::Bun, "bun.lockb"))
        } else if path.join("package-lock.json").present() {
            Some((Self::Npm, "package-lock.json"))
        } else {
            None
        }
    }
}

async fn apply_typescript(
    shell: &dyn ShellGateway,
    path: &Path,
    package: &str,
    version: &str,
) -> Result<AppliedFix, ApplyFailure> {
    let Some((manager, lockfile)) = TypeScriptManager::detect(path) else {
        return Err(ApplyFailure {
            files: vec![],
            detail: "no supported TypeScript lockfile (bun.lock, bun.lockb, package-lock.json)"
                .to_string(),
        });
    };

    let manifest_path = path.join("package.json");
    let original =
        foundry_sdk::files::read_to_string(&manifest_path).map_err(|e| ApplyFailure {
            files: vec![],
            detail: format!("could not read package.json: {e}"),
        })?;
    let rewritten = rewrite_json_requirement(&original, package, version);
    let manifest_changed = rewritten.as_ref().is_some_and(|content| content != &original);
    write_manifest_if_changed(
        &manifest_path,
        rewritten.as_deref(),
        manifest_changed,
        "package.json",
    )?;

    let mut files = vec![lockfile.to_string()];
    if manifest_changed {
        files.insert(0, "package.json".to_string());
    }

    match run_typescript_update(shell, path, manager, manifest_changed, package, version).await {
        Ok(true) => {
            let mode = if manifest_changed {
                "manifest rewrite + lock refresh"
            } else {
                "lock update"
            };
            Ok(AppliedFix {
                files,
                detail: format!("{mode} for {package} to {version}"),
            })
        }
        Ok(false) => Err(ApplyFailure {
            files,
            detail: format!("TypeScript dependency update failed for {package} to {version}"),
        }),
        Err(e) => Err(ApplyFailure {
            files,
            detail: format!(
                "TypeScript dependency update for {package} to {version} could not run: {e}"
            ),
        }),
    }
}

async fn run_typescript_update(
    shell: &dyn ShellGateway,
    path: &Path,
    manager: TypeScriptManager,
    manifest_changed: bool,
    package: &str,
    version: &str,
) -> Result<bool, String> {
    match (manager, manifest_changed) {
        (TypeScriptManager::Bun, true) => {
            run_command(shell, path, "bun", &["install", "--lockfile-only", "--ignore-scripts"])
                .await
        }
        (TypeScriptManager::Bun, false) => {
            let spec = format!("{package}@{version}");
            run_command(
                shell,
                path,
                "bun",
                &[
                    "update",
                    spec.as_str(),
                    "--lockfile-only",
                    "--ignore-scripts",
                ],
            )
            .await
        }
        (TypeScriptManager::Npm, true) => {
            run_command(
                shell,
                path,
                "npm",
                &[
                    "install",
                    "--package-lock-only",
                    "--ignore-scripts",
                    "--no-audit",
                ],
            )
            .await
        }
        (TypeScriptManager::Npm, false) => {
            let spec = format!("{package}@{version}");
            run_command(
                shell,
                path,
                "npm",
                &[
                    "install",
                    spec.as_str(),
                    "--package-lock-only",
                    "--ignore-scripts",
                    "--no-audit",
                    "--no-save",
                ],
            )
            .await
        }
    }
}

async fn apply_python(
    shell: &dyn ShellGateway,
    path: &Path,
    package: &str,
    version: &str,
) -> Result<AppliedFix, ApplyFailure> {
    if !path.join("uv.lock").present() {
        return Err(ApplyFailure {
            files: vec![],
            detail: "no uv.lock; Python auto-fix currently requires a uv project".to_string(),
        });
    }

    let manifest_path = path.join("pyproject.toml");
    let original =
        foundry_sdk::files::read_to_string(&manifest_path).map_err(|e| ApplyFailure {
            files: vec![],
            detail: format!("could not read pyproject.toml: {e}"),
        })?;
    let rewritten = rewrite_python_requirements(&original, package, version);
    let manifest_changed = rewritten.as_ref().is_some_and(|content| content != &original);
    write_manifest_if_changed(
        &manifest_path,
        rewritten.as_deref(),
        manifest_changed,
        "pyproject.toml",
    )?;

    let mut files = vec!["uv.lock".to_string()];
    if manifest_changed {
        files.insert(0, "pyproject.toml".to_string());
    }
    let spec = format!("{package}=={version}");
    match run_command(shell, path, "uv", &["lock", "--upgrade-package", spec.as_str()]).await {
        Ok(true) => {
            let mode = if manifest_changed {
                "requirement rewrite + uv lock refresh"
            } else {
                "uv lock update"
            };
            Ok(AppliedFix {
                files,
                detail: format!("{mode} for {package} to {version}"),
            })
        }
        Ok(false) => Err(ApplyFailure {
            files,
            detail: format!("uv lock update failed for {package} to {version}"),
        }),
        Err(e) => Err(ApplyFailure {
            files,
            detail: format!("uv lock update for {package} to {version} could not run: {e}"),
        }),
    }
}

fn write_manifest_if_changed(
    path: &Path,
    content: Option<&str>,
    changed: bool,
    file: &str,
) -> Result<(), ApplyFailure> {
    if let Some(content) = content
        && changed
    {
        foundry_sdk::files::write(path, content).map_err(|e| ApplyFailure {
            files: vec![file.to_string()],
            detail: format!("could not rewrite {file} requirement: {e}"),
        })?;
    }
    Ok(())
}

/// Run a shell command and distinguish "ran and exited nonzero" from "could
/// not run at all" (spawn/gateway failure).
///
/// `Ok(bool)` reports the command's own success flag; `Err(String)` carries
/// the gateway error so callers can record a fault that is distinct from an
/// ordinary command failure — collapsing the two into a single bool used to
/// misreport a spawn failure (e.g. a missing binary) as "the fix command
/// failed," which points a reader at the wrong root cause.
async fn run_command(
    shell: &dyn ShellGateway,
    path: &Path,
    command: &str,
    args: &[&str],
) -> Result<bool, String> {
    shell
        .run(path, command, args, None, None)
        .await
        .map(|result| result.success)
        .map_err(|e| e.to_string())
}

/// Convenience wrapper over [`run_command`] for call sites (currently only
/// the `#[ignore]`d live-resolver tests) that don't need to distinguish a
/// gateway failure from a plain command failure.
#[cfg(test)]
async fn run_successfully(
    shell: &dyn ShellGateway,
    path: &Path,
    command: &str,
    args: &[&str],
) -> bool {
    run_command(shell, path, command, args).await.unwrap_or(false)
}

fn rewrite_json_requirement(content: &str, package: &str, version: &str) -> Option<String> {
    // Best-effort: `package` is a plain Rust `String`; JSON-encoding it is
    // infallible in practice (no NaN/Infinity floats, no non-string keys).
    // Folding a hypothetical future failure into "no rewrite found" here
    // keeps this a pure text-rewrite helper without a dedicated error type,
    // but it is still logged so a real regression would not be silent.
    let key = match serde_json::to_string(package) {
        Ok(key) => key,
        Err(e) => {
            tracing::debug!(error = %e, package, "failed to JSON-encode package name for override rewrite");
            return None;
        }
    };
    let mut output = content.to_string();
    let mut search_from = 0usize;
    let mut changed = false;

    while let Some(relative) = output[search_from..].find(&key) {
        let key_start = search_from + relative;
        let mut cursor = key_start + key.len();
        cursor += output[cursor..].find(':')? + 1;
        cursor += output[cursor..].len() - output[cursor..].trim_start().len();
        if output.as_bytes().get(cursor) != Some(&b'"') {
            search_from = cursor;
            continue;
        }
        let value_end = json_string_end(&output, cursor)?;
        // Best-effort: `output[cursor..value_end]` was located by scanning
        // for a JSON string literal (quote-delimited, escape-aware) just
        // above, so decoding it back is expected to succeed; a failure here
        // means the scan mis-detected a boundary, which is worth knowing
        // about even though it only degrades to "no rewrite found."
        let old: String = match serde_json::from_str(&output[cursor..value_end]) {
            Ok(old) => old,
            Err(e) => {
                tracing::debug!(error = %e, "failed to decode JSON string literal during override rewrite scan");
                return None;
            }
        };
        let new = rewrite_version_token(&old, version)?;
        // Best-effort: `new` is a plain Rust `String`; JSON-encoding it is
        // infallible in practice (no NaN/Infinity floats, no non-string keys).
        let encoded = match serde_json::to_string(&new) {
            Ok(encoded) => encoded,
            Err(e) => {
                tracing::debug!(error = %e, "failed to JSON-encode rewritten version for override rewrite");
                return None;
            }
        };
        output.replace_range(cursor..value_end, &encoded);
        search_from = cursor + encoded.len();
        changed = true;
    }

    changed.then_some(output)
}

fn json_string_end(content: &str, start: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    let mut escaped = false;
    for (offset, byte) in bytes.get(start + 1..)?.iter().enumerate() {
        if escaped {
            escaped = false;
        } else if *byte == b'\\' {
            escaped = true;
        } else if *byte == b'"' {
            return Some(start + offset + 2);
        }
    }
    None
}

fn rewrite_python_requirements(content: &str, package: &str, version: &str) -> Option<String> {
    let mut output = String::with_capacity(content.len());
    let mut chars = content.char_indices().peekable();
    let mut last = 0usize;
    let mut changed = false;

    while let Some((start, quote)) = chars.next() {
        if !matches!(quote, '\'' | '"') {
            continue;
        }
        let mut end = None;
        let mut escaped = false;
        for (index, ch) in chars.by_ref() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                end = Some(index);
                break;
            }
        }
        let Some(end) = end else { break };
        let value = &content[start + quote.len_utf8()..end];
        if let Some(new) = rewrite_python_requirement(value, package, version) {
            output.push_str(&content[last..start + quote.len_utf8()]);
            output.push_str(&new);
            output.push(quote);
            last = end + quote.len_utf8();
            changed = true;
        }
    }
    output.push_str(&content[last..]);
    changed.then_some(output)
}

fn rewrite_python_requirement(requirement: &str, package: &str, version: &str) -> Option<String> {
    let name_end = requirement
        .find(|c: char| {
            matches!(c, '[' | '<' | '>' | '=' | '!' | '~' | ';' | '@') || c.is_whitespace()
        })
        .unwrap_or(requirement.len());
    if normalize_python_name(&requirement[..name_end]) != normalize_python_name(package) {
        return None;
    }
    if requirement[name_end..].contains('@') {
        return None;
    }

    let marker = requirement.find(';').unwrap_or(requirement.len());
    let core = &requirement[..marker];
    let suffix = &requirement[marker..];
    let rewritten =
        rewrite_version_token(core, version).unwrap_or_else(|| format!("{core}>={version}"));
    Some(format!("{rewritten}{suffix}"))
}

fn normalize_python_name(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if matches!(ch, '_' | '.') {
                '-'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect()
}

fn rewrite_version_token(requirement: &str, version: &str) -> Option<String> {
    let start = requirement.find(|ch: char| ch.is_ascii_digit())?;
    let tail = &requirement[start..];
    let len = tail
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+')))
        .unwrap_or(tail.len());
    let mut output = requirement.to_string();
    output.replace_range(start..start + len, version);
    Some(output)
}

#[cfg(test)]
mod tests {
    use foundry_sdk::gateway::fakes::FakeShellGateway;

    use super::*;
    use crate::gateway::ProcessShellGateway;

    fn finding(package: &str, fix_package: Option<&str>, version: &str) -> SupplyChainFinding {
        SupplyChainFinding {
            cve: "CVE-1".to_string(),
            package: package.to_string(),
            fix_version: Some(version.to_string()),
            fix_package: fix_package.map(str::to_string),
            ..SupplyChainFinding::default()
        }
    }

    /// A `ShellGateway` that always fails to spawn — simulating a gateway-
    /// level fault (e.g. the command binary is missing) rather than a
    /// command that ran and returned nonzero. Used to prove that
    /// `apply_fix` records this distinct fault in `ApplyFailure.detail`
    /// instead of collapsing it into a generic "command failed" message.
    struct FakeErrorShellGateway;

    impl foundry_sdk::gateway::ShellGateway for FakeErrorShellGateway {
        fn run<'a>(
            &'a self,
            _working_dir: &'a Path,
            _command: &'a str,
            _args: &'a [&'a str],
            _env: Option<&'a [(String, String)]>,
            _timeout: Option<std::time::Duration>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = anyhow::Result<foundry_sdk::gateway::CommandResult>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move { Err(anyhow::anyhow!("spawn failed: binary not found")) })
        }
    }

    #[test]
    fn json_rewrite_updates_override_without_reformatting_manifest() {
        let input =
            "{\n  \"name\": \"demo\",\n  \"overrides\": {\n    \"esbuild\": \"^0.28.0\"\n  }\n}\n";
        let output = rewrite_json_requirement(input, "esbuild", "0.28.1").unwrap();
        assert_eq!(
            output,
            "{\n  \"name\": \"demo\",\n  \"overrides\": {\n    \"esbuild\": \"^0.28.1\"\n  }\n}\n"
        );
    }

    #[test]
    fn python_rewrite_updates_lower_bound_and_preserves_marker() {
        let input = "dependencies = [\n    \"chromadb>=1.5.9; python_version >= '3.11'\",\n]\n";
        let output = rewrite_python_requirements(input, "chromadb", "1.6.1").unwrap();
        assert!(output.contains("chromadb>=1.6.1; python_version >= '3.11'"));
        assert!(output.contains("'3.11'"), "unrelated quoted marker is preserved");
    }

    #[tokio::test]
    async fn apply_rust_names_gateway_failure_in_detail() {
        let dir = foundry_sdk::test_support::MemoryDir::new();

        let result = apply_fix(
            &FakeErrorShellGateway,
            dir.path(),
            &Stack::Rust,
            &finding("serde", None, "1.0.1"),
        )
        .await;

        let failure = result.unwrap_err();
        assert!(
            failure.detail.contains("could not run") && failure.detail.contains("spawn failed"),
            "detail should name the gateway failure, not read as a plain command failure: {}",
            failure.detail
        );
    }

    #[tokio::test]
    async fn apply_typescript_names_gateway_failure_in_detail() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("package.json"), "{\"name\":\"demo\"}\n")
            .unwrap();
        foundry_sdk::files::write(dir.path().join("package-lock.json"), "{}\n").unwrap();

        let result = apply_fix(
            &FakeErrorShellGateway,
            dir.path(),
            &Stack::TypeScript,
            &finding("lodash", None, "4.17.21"),
        )
        .await;

        let failure = result.unwrap_err();
        assert!(
            failure.detail.contains("could not run") && failure.detail.contains("spawn failed"),
            "detail should name the gateway failure, not read as a plain command failure: {}",
            failure.detail
        );
    }

    #[tokio::test]
    async fn apply_python_names_gateway_failure_in_detail() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("pyproject.toml"),
            "[project]\ndependencies = [\"chromadb>=1.5.9\"]\n",
        )
        .unwrap();
        foundry_sdk::files::write(dir.path().join("uv.lock"), "").unwrap();

        let result = apply_fix(
            &FakeErrorShellGateway,
            dir.path(),
            &Stack::Python,
            &finding("chromadb", None, "1.6.1"),
        )
        .await;

        let failure = result.unwrap_err();
        assert!(
            failure.detail.contains("could not run") && failure.detail.contains("spawn failed"),
            "detail should name the gateway failure, not read as a plain command failure: {}",
            failure.detail
        );
    }

    #[tokio::test]
    async fn apply_uses_npm_fix_package_target_for_transitive_finding() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("package.json"), "{\"name\":\"demo\"}\n")
            .unwrap();
        foundry_sdk::files::write(dir.path().join("package-lock.json"), "{}\n").unwrap();
        let shell = FakeShellGateway::success();
        let finding = finding("transitive", Some("direct-parent"), "3.2.1");

        let result = apply_fix(shell.as_ref(), dir.path(), &Stack::TypeScript, &finding).await;

        assert!(result.is_ok());
        let calls = shell.invocations();
        assert_eq!(calls[0].command, "npm");
        assert!(calls[0].args.contains(&"direct-parent@3.2.1".to_string()));
    }

    #[tokio::test]
    async fn apply_rewrites_bun_override_then_refreshes_lockfile() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("package.json"),
            "{\n  \"overrides\": { \"esbuild\": \"^0.28.0\" }\n}\n",
        )
        .unwrap();
        foundry_sdk::files::write(dir.path().join("bun.lock"), "").unwrap();
        let shell = FakeShellGateway::success();

        let result = apply_fix(
            shell.as_ref(),
            dir.path(),
            &Stack::TypeScript,
            &finding("esbuild", None, "0.28.1"),
        )
        .await
        .unwrap();

        assert_eq!(result.files, vec!["package.json", "bun.lock"]);
        assert!(
            foundry_sdk::files::read_to_string(dir.path().join("package.json"))
                .unwrap()
                .contains("^0.28.1")
        );
        assert_eq!(shell.invocations()[0].args[0], "install");
    }

    #[tokio::test]
    async fn apply_rewrites_python_requirement_then_runs_uv_lock() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("pyproject.toml"),
            "[project]\ndependencies = [\"chromadb>=1.5.9\"]\n",
        )
        .unwrap();
        foundry_sdk::files::write(dir.path().join("uv.lock"), "").unwrap();
        let shell = FakeShellGateway::success();

        let result = apply_fix(
            shell.as_ref(),
            dir.path(),
            &Stack::Python,
            &finding("chromadb", None, "1.6.1"),
        )
        .await
        .unwrap();

        assert_eq!(result.files, vec!["pyproject.toml", "uv.lock"]);
        assert!(
            foundry_sdk::files::read_to_string(dir.path().join("pyproject.toml"))
                .unwrap()
                .contains("chromadb>=1.6.1")
        );
        assert_eq!(shell.invocations()[0].command, "uv");
        assert_eq!(
            shell.invocations()[0].args,
            vec!["lock", "--upgrade-package", "chromadb==1.6.1"]
        );
    }

    #[tokio::test]
    async fn full_update_runs_cargo_update_for_rust() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let shell = FakeShellGateway::success();

        let applied = apply_full_update(shell.as_ref(), dir.path(), &Stack::Rust).await.unwrap();

        assert_eq!(applied.files, vec!["Cargo.lock"]);
        let calls = shell.invocations();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "cargo");
        assert_eq!(calls[0].args, vec!["update"], "no -p/--precise on the full update");
    }

    #[tokio::test]
    async fn full_update_runs_uv_lock_upgrade_for_python() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let manifest = "[project]\ndependencies = [\"chromadb>=1.5.9\"]\n";
        foundry_sdk::files::write(dir.path().join("pyproject.toml"), manifest).unwrap();
        foundry_sdk::files::write(dir.path().join("uv.lock"), "").unwrap();
        let shell = FakeShellGateway::success();

        let applied = apply_full_update(shell.as_ref(), dir.path(), &Stack::Python).await.unwrap();

        assert_eq!(applied.files, vec!["uv.lock"]);
        assert_eq!(shell.invocations()[0].command, "uv");
        assert_eq!(shell.invocations()[0].args, vec!["lock", "--upgrade"]);
        assert_eq!(
            foundry_sdk::files::read_to_string(dir.path().join("pyproject.toml")).unwrap(),
            manifest,
            "the full update never rewrites a requirement"
        );
    }

    #[tokio::test]
    async fn full_update_requires_uv_lock_for_python() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let shell = FakeShellGateway::success();

        let failure =
            apply_full_update(shell.as_ref(), dir.path(), &Stack::Python).await.unwrap_err();

        assert!(failure.detail.contains("uv.lock"));
        assert!(shell.invocations().is_empty());
    }

    #[tokio::test]
    async fn full_update_runs_npm_update_for_all_packages() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("package.json"), "{\"name\":\"demo\"}\n")
            .unwrap();
        foundry_sdk::files::write(dir.path().join("package-lock.json"), "{}\n").unwrap();
        let shell = FakeShellGateway::success();

        let applied =
            apply_full_update(shell.as_ref(), dir.path(), &Stack::TypeScript).await.unwrap();

        assert_eq!(applied.files, vec!["package.json", "package-lock.json"]);
        let call = &shell.invocations()[0];
        assert_eq!(call.command, "npm");
        assert_eq!(call.args[0], "update");
        assert!(
            call.args.iter().all(|arg| arg.starts_with("--") || arg == "update"),
            "no package is named, so every package is updated: {:?}",
            call.args
        );
    }

    #[tokio::test]
    async fn full_update_runs_bun_update_for_bun_projects() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("package.json"), "{\"name\":\"demo\"}\n")
            .unwrap();
        foundry_sdk::files::write(dir.path().join("bun.lock"), "").unwrap();
        let shell = FakeShellGateway::success();

        let applied =
            apply_full_update(shell.as_ref(), dir.path(), &Stack::TypeScript).await.unwrap();

        assert_eq!(applied.files, vec!["package.json", "bun.lock"]);
        assert_eq!(shell.invocations()[0].command, "bun");
        assert_eq!(
            shell.invocations()[0].args,
            vec!["update", "--lockfile-only", "--ignore-scripts"]
        );
    }

    #[tokio::test]
    async fn full_update_command_failure_names_files_to_restore() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let shell = FakeShellGateway::failure("resolver conflict");

        let failure =
            apply_full_update(shell.as_ref(), dir.path(), &Stack::Rust).await.unwrap_err();

        assert_eq!(failure.files, vec!["Cargo.lock"]);
        assert!(failure.detail.contains("cargo update failed"), "{}", failure.detail);
    }

    #[tokio::test]
    async fn full_update_names_gateway_failure_in_detail() {
        let dir = foundry_sdk::test_support::MemoryDir::new();

        let failure = apply_full_update(&FakeErrorShellGateway, dir.path(), &Stack::Rust)
            .await
            .unwrap_err();

        assert!(
            failure.detail.contains("could not run") && failure.detail.contains("spawn failed"),
            "{}",
            failure.detail
        );
    }

    #[tokio::test]
    async fn full_update_reports_unsupported_stack() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let shell = FakeShellGateway::success();

        let failure =
            apply_full_update(shell.as_ref(), dir.path(), &Stack::Elixir).await.unwrap_err();

        assert!(failure.detail.contains("no auto-fix mechanism"));
        assert!(shell.invocations().is_empty());
    }

    #[tokio::test]
    async fn full_update_runs_swift_package_update_for_swift() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("Package.resolved"), "{}").unwrap();
        let shell = FakeShellGateway::success();

        let applied = apply_full_update(shell.as_ref(), dir.path(), &Stack::Swift).await.unwrap();

        assert_eq!(applied.files, vec!["Package.resolved"], "Package.swift is never touched");
        let call = &shell.invocations()[0];
        assert_eq!(call.command, "swift");
        assert_eq!(call.args, vec!["package", "update"], "no package named → every pin moves");
    }

    #[tokio::test]
    async fn full_update_requires_package_resolved_for_swift() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let shell = FakeShellGateway::success();

        let failure =
            apply_full_update(shell.as_ref(), dir.path(), &Stack::Swift).await.unwrap_err();

        assert!(failure.detail.contains("Package.resolved"), "{}", failure.detail);
        assert!(shell.invocations().is_empty());
    }

    #[tokio::test]
    async fn targeted_pin_is_explicitly_refused_for_swift() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let shell = FakeShellGateway::success();

        let failure = apply_fix(
            shell.as_ref(),
            dir.path(),
            &Stack::Swift,
            &finding("github.com/apple/swift-nio-http2", None, "1.19.2"),
        )
        .await
        .unwrap_err();

        assert!(failure.detail.contains("no targeted pin for swift"), "{}", failure.detail);
        assert!(shell.invocations().is_empty());
    }

    #[tokio::test]
    async fn kotlin_has_no_fixer() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let shell = FakeShellGateway::success();

        assert!(!supports(&Stack::Kotlin));
        let failure =
            apply_full_update(shell.as_ref(), dir.path(), &Stack::Kotlin).await.unwrap_err();
        assert!(
            failure.detail.contains("no auto-fix mechanism for kotlin"),
            "{}",
            failure.detail
        );
        assert!(shell.invocations().is_empty());
    }

    #[test]
    fn swift_is_supported_for_remediation() {
        assert!(supports(&Stack::Swift));
    }

    #[test]
    fn strategy_labels_are_stable() {
        assert_eq!(FixStrategy::FullUpdate.as_str(), "full_update");
        assert_eq!(FixStrategy::TargetedPin.as_str(), "targeted_pin");
    }

    #[tokio::test]
    #[ignore = "networked live validation of the real bun resolver"]
    async fn live_bun_override_rewrite_refreshes_a_real_lockfile() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("package.json"),
            r#"{
  "name": "foundry-supply-chain-live-fixture",
  "private": true,
  "devDependencies": { "vite": "^6.4.3" },
  "overrides": { "esbuild": "^0.28.0" }
}
"#,
        )
        .unwrap();
        assert!(
            run_successfully(
                &ProcessShellGateway,
                dir.path(),
                "bun",
                &["install", "--lockfile-only", "--ignore-scripts"],
            )
            .await
        );
        assert!(dir.path().join("bun.lock").present());

        let applied = apply_fix(
            &ProcessShellGateway,
            dir.path(),
            &Stack::TypeScript,
            &finding("esbuild", None, "0.28.1"),
        )
        .await
        .unwrap();

        assert_eq!(applied.files, vec!["package.json", "bun.lock"]);
        let manifest = foundry_sdk::files::read_to_string(dir.path().join("package.json")).unwrap();
        assert!(manifest.contains("\"esbuild\": \"^0.28.1\""));
        assert!(dir.path().join("bun.lock").metadata().unwrap().len() > 0);
    }

    #[tokio::test]
    #[ignore = "networked live validation of the real npm resolver"]
    async fn live_npm_requirement_rewrite_refreshes_a_real_lockfile() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("package.json"),
            r#"{
  "name": "foundry-supply-chain-live-fixture",
  "private": true,
  "dependencies": { "lodash": "4.17.20" }
}
"#,
        )
        .unwrap();
        assert!(
            run_successfully(
                &ProcessShellGateway,
                dir.path(),
                "npm",
                &[
                    "install",
                    "--package-lock-only",
                    "--ignore-scripts",
                    "--no-audit"
                ],
            )
            .await
        );
        assert!(dir.path().join("package-lock.json").present());

        let applied = apply_fix(
            &ProcessShellGateway,
            dir.path(),
            &Stack::TypeScript,
            &finding("lodash", None, "4.17.21"),
        )
        .await
        .unwrap();

        assert_eq!(applied.files, vec!["package.json", "package-lock.json"]);
        let manifest = foundry_sdk::files::read_to_string(dir.path().join("package.json")).unwrap();
        assert!(manifest.contains("\"lodash\": \"4.17.21\""));
        let lock =
            foundry_sdk::files::read_to_string(dir.path().join("package-lock.json")).unwrap();
        assert!(lock.contains("node_modules/lodash"));
        assert!(lock.contains("\"version\": \"4.17.21\""));
    }

    #[tokio::test]
    #[ignore = "networked live validation of the real uv resolver"]
    async fn live_python_requirement_rewrite_refreshes_a_real_uv_lockfile() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("pyproject.toml"),
            r#"[project]
name = "foundry-supply-chain-live-fixture"
version = "0.1.0"
requires-python = ">=3.11"
dependencies = ["idna==3.6"]
"#,
        )
        .unwrap();
        assert!(run_successfully(&ProcessShellGateway, dir.path(), "uv", &["lock"]).await);
        assert!(dir.path().join("uv.lock").present());

        let applied = apply_fix(
            &ProcessShellGateway,
            dir.path(),
            &Stack::Python,
            &finding("idna", None, "3.7"),
        )
        .await
        .unwrap();

        assert_eq!(applied.files, vec!["pyproject.toml", "uv.lock"]);
        let manifest =
            foundry_sdk::files::read_to_string(dir.path().join("pyproject.toml")).unwrap();
        assert!(manifest.contains("idna==3.7"));
        let lock = foundry_sdk::files::read_to_string(dir.path().join("uv.lock")).unwrap();
        assert!(lock.contains("name = \"idna\""));
        assert!(lock.contains("version = \"3.7\""));
    }
}

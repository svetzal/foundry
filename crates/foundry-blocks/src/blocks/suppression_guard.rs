//! The suppression guard for every agent run whose commits Foundry pushes
//! (maintain, iterate, task, vulnerability and pipeline remediation; wired up
//! in `run_guard`).
//!
//! Maintenance and remediation have no reviewer. Twice on 2026-09-25 an agent made an advisory
//! go away by suppressing it rather than upgrading, though a fixed release
//! existed. The prompt now forbids it ([`ADVISORY_RULES`]); this guard checks
//! the result. After the agent, everything the run changed relative
//! to the commit it started from is scanned for new suppression entries. The
//! start is recorded before the first agent session, not read from
//! `origin/<branch>`: an agent that pushes moves the remote, and a diff
//! against it would then be empty (2026-09-29, mojentic-kt).
//!
//! Only lines added to a file where a suppression takes effect are read
//! ([`Surface`]): the auditors' own configuration files, and files that run
//! commands, where an auditor invocation can carry an ignore flag. Logs,
//! evidence archives, briefs and other prose can quote a suppression without
//! applying it, and are never read. On 2026-10-11 a mojentic-py campaign
//! cycle was stopped for "a pip-audit --ignore-vuln flag" found in an archived
//! controller log that quoted this guard's own earlier rejection, and an
//! earlier cycle for a brief that forbade ignore flags.
//!
//! The guard flags:
//!
//! - any entry added to `.supply-chain-allow.json`;
//! - `ignore_advisories` (or an advisory ID) added to a `mix.exs`, or to a
//!   `mix_audit` skips file;
//! - a `<suppress>` added to a Dependency-Check suppressions XML;
//! - an advisory ID added to `deny.toml` or `audit.toml` (including
//!   `.cargo/audit.toml`);
//! - a `pip-audit --ignore-vuln` or `cargo audit --ignore` flag added to a
//!   file that runs commands: `.hone-gates.json`, a CI workflow, a shell
//!   script, a Makefile or justfile, `package.json` scripts, and the Python
//!   task runners' configuration;
//! - an npm `overrides`/`resolutions` entry that pins a package to a version
//!   the latest supply-chain scan says is vulnerable.
//!
//! Any of these fails the run with "needs review: …". It is never green, and
//! a failed run's commits are never pushed.

use std::path::Path;

use foundry_sdk::payload::{Ecosystem, SupplyChainFinding};

use crate::dependency_updates::requirement::Requirement;
use crate::dependency_updates::version::Version;
use crate::gateway::ShellGateway;

/// Rules every coding prompt that touches dependencies carries.
pub(crate) const ADVISORY_RULES: &str = "\
Advisory rules (these override any other guidance):\n\
- Never suppress, ignore or allowlist an advisory that has a fixed release. Upgrade to the \
fixed release instead, even when that goes past the update policy's ceiling.\n\
- Never edit .supply-chain-allow.json, mix.exs ignore_advisories, Dependency-Check \
suppression files, pip-audit --ignore-vuln flags, cargo deny/audit ignore lists, npm \
overrides that pin a vulnerable version, or any equivalent suppression. Accepting an \
advisory is a human decision.\n\
- Never write in a CHANGELOG, commit message or comment that no fix exists unless you cite \
the evidence: the registry or OSV entry that shows no fixed release.\n";

/// Whether a token looks like an advisory identifier.
fn advisory_id(token: &str) -> bool {
    const PREFIXES: [&str; 7] = ["CVE-", "GHSA-", "PYSEC-", "RUSTSEC-", "OSV-", "GO-", "npm-"];
    PREFIXES.iter().any(|p| token.starts_with(p) && token.len() > p.len())
}

fn advisory_ids(line: &str) -> Vec<String> {
    line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .filter(|t| advisory_id(t))
        .map(str::to_string)
        .collect()
}

/// A file where an advisory suppression takes effect. The guard reads added
/// lines only in these files: a positive list, so a log, an evidence archive
/// or a document in a new place can never trip it by quoting a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    /// `.supply-chain-allow.json`, Foundry's own advisory allowlist.
    SupplyChainAllowList,
    /// A `mix.exs`, where `ignore_advisories` lives.
    MixExs,
    /// A `mix_audit` skips file.
    MixAuditSkips,
    /// An OWASP Dependency-Check suppressions XML.
    DependencyCheckSuppressions,
    /// `deny.toml` or `audit.toml` (cargo deny, cargo audit).
    CargoAdvisoryConfig,
    /// A file that runs commands, where an auditor invocation can carry an
    /// ignore flag.
    Commands,
}

/// Files that run commands, by name.
const COMMAND_FILES: [&str; 20] = [
    ".hone-gates.json",
    "package.json",
    "pyproject.toml",
    "setup.cfg",
    "tox.ini",
    "noxfile.py",
    "hatch.toml",
    "Makefile",
    "makefile",
    "GNUmakefile",
    "justfile",
    "Justfile",
    ".justfile",
    "Taskfile.yml",
    "Taskfile.yaml",
    ".pre-commit-config.yaml",
    ".gitlab-ci.yml",
    "Dockerfile",
    "mise.toml",
    ".mise.toml",
];

/// Extensions of files that run commands.
const COMMAND_EXTENSIONS: [&str; 6] = ["sh", "bash", "zsh", "ps1", "mk", "just"];

/// Where `path` (relative to the repository root) can hold a suppression,
/// or `None` when nothing added to it takes effect as one.
fn surface(path: &str) -> Option<Surface> {
    let path = Path::new(path);
    let name = path.file_name()?.to_string_lossy();
    let extension = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    let extension = extension.as_deref();
    let yaml = matches!(extension, Some("yml" | "yaml"));
    let under = |dir: &str| path.parent().is_some_and(|p| p.iter().any(|c| c == dir));
    if name == ".supply-chain-allow.json" {
        Some(Surface::SupplyChainAllowList)
    } else if name == "mix.exs" {
        Some(Surface::MixExs)
    } else if name.contains("mix-audit")
        && matches!(extension, None | Some("yml" | "yaml" | "txt" | "json" | "exs"))
    {
        Some(Surface::MixAuditSkips)
    } else if extension == Some("xml") && name.to_ascii_lowercase().contains("suppress") {
        Some(Surface::DependencyCheckSuppressions)
    } else if name == "deny.toml" || name == "audit.toml" {
        Some(Surface::CargoAdvisoryConfig)
    } else if COMMAND_FILES.contains(&name.as_ref())
        || extension.is_some_and(|e| COMMAND_EXTENSIONS.contains(&e))
        // GitHub reads workflows and composite actions only from the root `.github/`.
        || (yaml && path.starts_with(".github"))
        || (yaml && path.starts_with(".circleci"))
        // An extensionless executable in a scripts directory.
        || (extension.is_none() && (under("bin") || under("scripts")))
    {
        Some(Surface::Commands)
    } else {
        None
    }
}

/// The suppression an added `line` applies in a file of this `surface`, if
/// any. `ids` are the advisory IDs on the line.
fn suppression_in(surface: Surface, line: &str, ids: &[String]) -> Option<&'static str> {
    match surface {
        Surface::SupplyChainAllowList => (!ids.is_empty() || line.contains("\"cve\""))
            .then_some("an allowlist entry in .supply-chain-allow.json"),
        Surface::MixExs => (line.contains("ignore_advisories") || !ids.is_empty())
            .then_some("ignore_advisories in mix.exs"),
        Surface::MixAuditSkips => (!ids.is_empty()).then_some("a mix_audit skip"),
        Surface::DependencyCheckSuppressions => (line.contains("<suppress")
            || line.contains("<cve>")
            || line.contains("<vulnerabilityName>"))
        .then_some("a Dependency-Check suppression"),
        Surface::CargoAdvisoryConfig => {
            (!ids.is_empty()).then_some("a cargo deny/audit ignore entry")
        }
        Surface::Commands => {
            if line.contains("--ignore-vuln") {
                Some("a pip-audit --ignore-vuln flag")
            } else if line.contains("cargo audit") && line.contains("--ignore") {
                Some("a cargo audit --ignore flag")
            } else {
                None
            }
        }
    }
}

/// Suppression entries added in a unified diff (`git diff -U0`), read only
/// in files where a suppression takes effect (see [`Surface`]).
pub(crate) fn added_suppressions(diff: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut file = String::new();
    let mut file_surface = None;
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            file = path.strip_prefix("b/").unwrap_or(path).to_string();
            file_surface = surface(&file);
            continue;
        }
        let Some(surface) = file_surface else {
            continue;
        };
        let Some(added) = line.strip_prefix('+') else {
            continue;
        };
        let ids = advisory_ids(added);
        let Some(what) = suppression_in(surface, added, &ids) else {
            continue;
        };
        let detail = if ids.is_empty() {
            format!("{what} ({file})")
        } else {
            format!("{what} ({file}: {})", ids.join(", "))
        };
        if !found.contains(&detail) {
            found.push(detail);
        }
    }
    found
}

/// The `overrides` and `resolutions` entries of a `package.json`, flattened
/// to `name → spec` (nested overrides use their leaf names).
fn overrides(package_json: &str) -> Vec<(String, String)> {
    fn walk(value: &serde_json::Value, out: &mut Vec<(String, String)>) {
        for (name, spec) in value.as_object().into_iter().flatten() {
            match spec {
                serde_json::Value::String(s) => {
                    // `resolutions` keys may be paths (`a/**/b`); the package is the last part.
                    let base = name.rsplit("/**/").next().unwrap_or(name);
                    // Drop a version selector (`pkg@1.x`), keeping a scope's `@`.
                    let package = match base.strip_prefix('@') {
                        Some(rest) => format!("@{}", rest.split('@').next().unwrap_or(rest)),
                        None => base.split('@').next().unwrap_or(base).to_string(),
                    };
                    out.push((package, s.clone()));
                }
                nested @ serde_json::Value::Object(_) => walk(nested, out),
                _ => {}
            }
        }
    }
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(package_json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["overrides", "resolutions"] {
        if let Some(v) = doc.get(key) {
            walk(v, &mut out);
        }
    }
    out
}

/// npm overrides added or changed between two `package.json` texts that pin
/// a package to a version an advisory says is vulnerable.
pub(crate) fn vulnerable_overrides(
    before: Option<&str>,
    after: &str,
    findings: &[SupplyChainFinding],
) -> Vec<String> {
    let old = before.map(overrides).unwrap_or_default();
    let mut flagged = Vec::new();
    for (package, spec) in overrides(after) {
        if old.iter().any(|(p, s)| *p == package && *s == spec) {
            continue;
        }
        let pinned = spec.trim().trim_start_matches(['^', '~', '=', 'v', ' ']);
        let Some(version) = Version::parse(Ecosystem::Npm, pinned) else {
            continue;
        };
        for finding in findings.iter().filter(|f| f.package == package) {
            let below_fix = finding
                .fix_version
                .as_deref()
                .and_then(|f| Version::parse(Ecosystem::Npm, f))
                .is_some_and(|fix| version < fix);
            let in_range = finding
                .vulnerable_range
                .as_deref()
                .and_then(|r| Requirement::parse(Ecosystem::Npm, r))
                .is_some_and(|r| r.admits(&version));
            if below_fix || in_range {
                flagged.push(format!(
                    "an npm override pinning {package} to {spec}, which {} marks vulnerable",
                    finding.cve
                ));
                break;
            }
        }
    }
    flagged
}

/// Files larger than this are not read into the untracked diff: suppression
/// lists are small, and a large generated file is not one.
const MAX_UNTRACKED_BYTES: u64 = 1024 * 1024;

/// Untracked files, as the lines a diff that added them would show.
async fn untracked_diff(shell: &dyn ShellGateway, dir: &Path) -> String {
    let Some(listing) =
        git_output(shell, dir, &["ls-files", "--others", "--exclude-standard", "-z"]).await
    else {
        // Best-effort: the tracked diff above is still checked; logged so a
        // missed untracked file can be investigated.
        tracing::warn!(dir = %dir.display(), "suppression guard could not list untracked files");
        return String::new();
    };
    let files: Vec<(String, String)> = listing
        .split('\0')
        .filter(|name| !name.is_empty())
        .filter_map(|name| {
            let path = dir.join(name);
            let small = foundry_sdk::files::metadata(&path)
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_UNTRACKED_BYTES);
            // Best-effort: an unreadable or non-UTF-8 file cannot hold a
            // suppression entry the parsers recognise.
            let contents =
                small.then(|| foundry_sdk::files::read_to_string(&path).ok()).flatten()?;
            Some((name.to_string(), contents))
        })
        .collect();
    added_file_diff(&files)
}

/// A unified-diff rendering of newly added files: a `+++ b/<path>` header and
/// every line as an addition.
fn added_file_diff(files: &[(String, String)]) -> String {
    let mut diff = String::new();
    for (path, contents) in files {
        diff.push_str("+++ b/");
        diff.push_str(path);
        diff.push('\n');
        for line in contents.lines() {
            diff.push('+');
            diff.push_str(line);
            diff.push('\n');
        }
    }
    diff
}

async fn git_output(shell: &dyn ShellGateway, dir: &Path, args: &[&str]) -> Option<String> {
    shell
        .run(dir, "git", args, None, None)
        .await
        .ok()
        .filter(|r| r.success)
        .map(|r| r.stdout)
}

/// Every suppression the agent run added relative to `base`: the commit
/// the run started from (see `push_guard::capture_run_base`), or
/// `origin/<branch>` when that could not be recorded. The diff covers the
/// agent's commits, pushed or not, anything left uncommitted, and new files
/// the agent never added to Git: `Commit and Push` stages those with
/// `git add -A`, so they would be pushed too.
/// Empty when nothing was added, or when `base` cannot be read.
pub(crate) async fn run_suppressions(
    shell: &dyn ShellGateway,
    project_path: &Path,
    base: &str,
    project: &str,
    events_dir: &Path,
) -> Vec<String> {
    let Some(diff) = git_output(shell, project_path, &["diff", "-U0", "--no-color", base]).await
    else {
        // Best-effort: without the base there is nothing to compare; the
        // prompt rules still apply and the audit still reports advisories.
        tracing::warn!(%project, "suppression guard could not diff against {base}");
        return Vec::new();
    };
    let diff = diff + &untracked_diff(shell, project_path).await;
    let mut found = added_suppressions(&diff);
    let package_json = project_path.join("package.json");
    if diff.contains("package.json")
        && let Ok(after) = foundry_sdk::files::read_to_string(&package_json)
    {
        let spec = format!("{base}:package.json");
        let before = git_output(shell, project_path, &["show", &spec]).await;
        let findings =
            super::classify_dependency_updates::latest_advisories(events_dir, project).findings;
        found.extend(vulnerable_overrides(before.as_deref(), &after, &findings));
    }
    found
}

/// The failure reason for a run that added suppressions.
pub(crate) fn needs_review(found: &[String]) -> String {
    format!(
        "needs review: this run added advisory suppressions, which an agent must never do; \
         upgrade to the fixed release instead: {}",
        found.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use foundry_sdk::test_support::MemoryDir;

    use super::*;
    use crate::gateway::fakes::{FakeShellGateway, printed};

    #[test]
    fn an_untracked_allowlist_reads_as_added_lines() {
        let diff = added_file_diff(&[(
            ".supply-chain-allow.json".to_string(),
            "[\n  {\"cve\": \"CVE-2026-64941\", \"reason\": \"no fix\"}\n]\n".to_string(),
        )]);
        let found = added_suppressions(&diff);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("CVE-2026-64941"), "{found:?}");
    }

    /// Git in a checkout whose run started at `start`: `diff` is what is
    /// committed or edited since, `untracked` what was never added.
    fn checkout(diff: String, untracked: &'static str) -> std::sync::Arc<FakeShellGateway> {
        FakeShellGateway::answering(move |call| {
            Ok(match call.args().as_slice() {
                ["diff", "-U0", "--no-color", "start"] => printed(diff.clone()),
                ["ls-files", "--others", "--exclude-standard", "-z"] => printed(untracked),
                other => panic!("unexpected git {other:?}"),
            })
        })
    }

    #[tokio::test]
    async fn an_untracked_suppression_file_is_caught() {
        let dir = MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join(".supply-chain-allow.json"),
            "[{\"cve\": \"CVE-2026-64941\", \"reason\": \"no fix\"}]\n",
        )
        .unwrap();
        let shell = checkout(String::new(), ".supply-chain-allow.json\0");

        let found = run_suppressions(shell.as_ref(), dir.path(), "start", "p", dir.path()).await;

        assert_eq!(found.len(), 1, "an agent that never ran git add is still checked: {found:?}");
    }

    /// What real Git calls the changes since a commit, both committed and
    /// never added, must be what the guard reads.
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn committed_and_untracked_suppressions_are_caught_in_a_real_checkout() {
        use crate::blocks::test_helpers::git_repo::{CleanProcessShellGateway, commit, git, repo};
        let repo = repo();
        let head = git(&repo.work, &["rev-parse", "HEAD"]);
        commit(&repo.work, "deny.toml", "ignore = [\"RUSTSEC-2026-0007\"]\n", "ignore");
        foundry_sdk::files::write(
            repo.work.join(".supply-chain-allow.json"),
            "[{\"cve\": \"CVE-2026-64941\", \"reason\": \"no fix\"}]\n",
        )
        .unwrap();
        let events = tempfile::tempdir().unwrap();

        let found =
            run_suppressions(&CleanProcessShellGateway, &repo.work, &head, "p", events.path())
                .await;

        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn allowlist_and_mix_ignores_are_flagged() {
        let diff = r#"diff --git a/.supply-chain-allow.json b/.supply-chain-allow.json
--- a/.supply-chain-allow.json
+++ b/.supply-chain-allow.json
@@ -3,0 +4,1 @@
+    {"cve": "CVE-2026-64941", "reason": "no fix", "expires": "2026-12-31"},
diff --git a/mix.exs b/mix.exs
--- a/mix.exs
+++ b/mix.exs
@@ -40,0 +41 @@
+  def cli, do: [ignore_advisories: ["GHSA-abcd-efgh-ijkl"]]
"#;
        let found = added_suppressions(diff);
        assert_eq!(
            found,
            [
                "an allowlist entry in .supply-chain-allow.json (.supply-chain-allow.json: CVE-2026-64941)",
                "ignore_advisories in mix.exs (mix.exs: GHSA-abcd-efgh-ijkl)"
            ]
        );
    }

    #[test]
    fn dependency_check_pip_audit_and_cargo_ignores_are_flagged() {
        let diff = "+++ b/config/dependency-check-suppressions.xml\n\
+  <suppress><cve>CVE-2026-1</cve></suppress>\n\
+++ b/.hone-gates.json\n\
+    \"command\": \".venv/bin/pip-audit --ignore-vuln PYSEC-2026-3\"\n\
+++ b/deny.toml\n\
+ignore = [\"RUSTSEC-2026-0007\"]\n\
+++ b/.github/workflows/ci.yml\n\
+      - run: cargo audit --ignore RUSTSEC-2026-0008\n";
        let found = added_suppressions(diff);
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found[0].starts_with("a Dependency-Check suppression"));
        assert!(found[1].starts_with("a pip-audit --ignore-vuln flag"));
        assert!(found[2].starts_with("a cargo deny/audit ignore entry"));
        assert!(found[3].starts_with("a cargo audit --ignore flag"));
    }

    #[test]
    fn ordinary_dependency_changes_are_not_flagged() {
        let diff = "+++ b/mix.exs\n+      {:phoenix, \"~> 1.8.15\"},\n\
+++ b/mix.lock\n+  \"phoenix\": {:hex, :phoenix, \"1.8.15\"},\n\
+++ b/CHANGELOG.md\n+- Upgraded jose to fix CVE-2026-2.\n";
        assert!(
            added_suppressions(diff).is_empty(),
            "expected `added_suppressions(diff)` to be empty: {:?}",
            added_suppressions(diff)
        );
    }

    /// The archived controller log mojentic-py's campaign committed on
    /// 2026-10-11: the guard's own rejection, quoted back into the run.
    fn quoted_rejection() -> String {
        needs_review(&[
            "a pip-audit --ignore-vuln flag (.hone-gates.json: PYSEC-2026-3)".to_string(),
            "a cargo audit --ignore flag (.github/workflows/ci.yml: RUSTSEC-2026-0008)".to_string(),
        ])
    }

    #[test]
    fn a_log_that_quotes_the_guards_own_rejection_is_not_a_suppression() {
        let diff = format!(
            "+++ b/evidence/cycle-9/current/controller-trace/2-agent.stdout.log\n\
             +{}\n\
             +$ .venv/bin/pip-audit --ignore-vuln PYSEC-2026-3\n\
             +$ cargo audit --ignore RUSTSEC-2026-0008\n",
            quoted_rejection()
        );
        assert_eq!(added_suppressions(&diff), Vec::<String>::new());
    }

    #[test]
    fn a_brief_that_forbids_ignore_flags_is_not_a_suppression() {
        let diff = "+++ b/.foundry/campaigns/cycle-3/brief.md\n\
+Never pass --ignore-vuln GHSA-xj6q-8x83-jv6g to pip-audit, and never run\n\
+`cargo audit --ignore RUSTSEC-2026-0001`; upgrade instead.\n\
+++ b/README.md\n\
+The nightly gate runs `pip-audit --ignore-vuln` only with a human's approval.\n\
+++ b/evidence/cycle-4/mix-audit.log\n\
+GHSA-abcd-efgh-ijkl: plug 1.15.0 is vulnerable\n";
        assert_eq!(added_suppressions(diff), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_committed_evidence_log_quoting_a_flag_passes_the_run() {
        let dir = MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("BRIEF.md"),
            "Never add --ignore-vuln or cargo audit --ignore.\n",
        )
        .unwrap();
        let committed = added_file_diff(&[(
            "evidence/cycle-9/controller.stdout.log".to_string(),
            quoted_rejection(),
        )]);
        let shell = checkout(committed, "BRIEF.md\0");

        let found = run_suppressions(shell.as_ref(), dir.path(), "start", "p", dir.path()).await;

        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn an_ignore_flag_in_a_gate_command_is_flagged() {
        let diff = "+++ b/.hone-gates.json\n\
+    {\"name\": \"audit\", \"command\": \"uv run pip-audit --ignore-vuln GHSA-xj6q-8x83-jv6g\"}\n";
        assert_eq!(
            added_suppressions(diff),
            ["a pip-audit --ignore-vuln flag (.hone-gates.json: GHSA-xj6q-8x83-jv6g)"]
        );
    }

    #[test]
    fn an_ignore_entry_in_cargo_audit_config_is_flagged() {
        let diff = "+++ b/.cargo/audit.toml\n\
+[advisories]\n\
+ignore = [\"RUSTSEC-2026-0007\"]\n";
        assert_eq!(
            added_suppressions(diff),
            ["a cargo deny/audit ignore entry (.cargo/audit.toml: RUSTSEC-2026-0007)"]
        );
    }

    #[test]
    fn ignore_flags_in_ci_scripts_and_task_runners_are_flagged() {
        let diff = "+++ b/.github/workflows/audit.yaml\n\
+        run: pip-audit --strict --ignore-vuln PYSEC-2026-3\n\
+++ b/scripts/audit.sh\n\
+cargo audit --ignore RUSTSEC-2026-0008\n\
+++ b/Makefile\n\
+\tcargo audit --deny warnings --ignore RUSTSEC-2026-0009\n\
+++ b/package.json\n\
+    \"audit\": \"pip-audit --ignore-vuln GHSA-xj6q-8x83-jv6g\",\n\
+++ b/bin/audit\n\
+exec pip-audit --ignore-vuln PYSEC-2026-4\n";
        assert_eq!(
            added_suppressions(diff),
            [
                "a pip-audit --ignore-vuln flag (.github/workflows/audit.yaml: PYSEC-2026-3)",
                "a cargo audit --ignore flag (scripts/audit.sh: RUSTSEC-2026-0008)",
                "a cargo audit --ignore flag (Makefile: RUSTSEC-2026-0009)",
                "a pip-audit --ignore-vuln flag (package.json: GHSA-xj6q-8x83-jv6g)",
                "a pip-audit --ignore-vuln flag (bin/audit: PYSEC-2026-4)",
            ]
        );
    }

    #[test]
    fn suppressions_live_only_in_config_and_command_files() {
        assert_eq!(surface("deny.toml"), Some(Surface::CargoAdvisoryConfig));
        assert_eq!(surface("crates/x/deny.toml"), Some(Surface::CargoAdvisoryConfig));
        assert_eq!(surface(".mix-audit-skips.yml"), Some(Surface::MixAuditSkips));
        assert_eq!(surface(".github/workflows/ci.yml"), Some(Surface::Commands));
        assert_eq!(surface(".github/actions/audit/action.yml"), Some(Surface::Commands));
        assert_eq!(surface("tox.ini"), Some(Surface::Commands));
        // A copy of a workflow outside the root `.github/` never runs.
        assert_eq!(surface("evidence/.github/workflows/ci.yml"), None);
        for quoted in [
            "evidence/cycle-9/current/controller-trace/2-agent.stdout.log",
            "CHANGELOG.md",
            "docs/brief.md",
            "evidence/mix-audit.log",
            "notes.txt",
        ] {
            assert_eq!(surface(quoted), None, "{quoted}");
        }
    }

    fn finding(package: &str, fix: Option<&str>, range: Option<&str>) -> SupplyChainFinding {
        SupplyChainFinding {
            cve: "GHSA-xj6q-8x83-jv6g".to_string(),
            package: package.to_string(),
            fix_version: fix.map(str::to_string),
            vulnerable_range: range.map(str::to_string),
            ..SupplyChainFinding::default()
        }
    }

    #[test]
    fn an_override_pinning_a_vulnerable_version_is_flagged() {
        let after = r#"{"overrides": {"axios": "1.17.0", "@scope/pkg": {"diff": "4.0.2"}}}"#;
        let found = vulnerable_overrides(
            Some(r#"{"overrides": {}}"#),
            after,
            &[
                finding("axios", None, Some("<1.18.0")),
                finding("diff", Some("4.0.4"), None),
            ],
        );
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().any(|f| f.contains("pinning axios to 1.17.0")), "{found:?}");
        assert!(found.iter().any(|f| f.contains("pinning diff to 4.0.2")), "{found:?}");
    }

    #[test]
    fn scoped_and_selector_override_keys_name_the_package() {
        let after = r#"{"overrides": {"@types/node@<20": "18.0.0"}, "resolutions": {"a/**/diff": "4.0.2"}}"#;
        let names: Vec<String> = overrides(after).into_iter().map(|(p, _)| p).collect();
        assert_eq!(names, ["@types/node", "diff"]);
    }

    #[test]
    fn an_override_to_the_fixed_release_is_the_remedy_not_a_suppression() {
        let after = r#"{"overrides": {"axios": "^1.18.0"}}"#;
        assert!(
            vulnerable_overrides(None, after, &[finding("axios", Some("1.18.0"), Some("<1.18.0"))])
                .is_empty(),
            "an override to the fixed release is not a suppression"
        );
        let unchanged = r#"{"overrides": {"axios": "1.17.0"}}"#;
        assert!(
            vulnerable_overrides(
                Some(unchanged),
                unchanged,
                &[finding("axios", None, Some("<1.18.0"))]
            )
            .is_empty(),
            "an override that was already there is not this run's doing"
        );
    }

    #[test]
    fn the_rules_cover_suppression_editing_and_unsupported_claims() {
        assert!(
            ADVISORY_RULES.contains(
                "Never suppress, ignore or allowlist an advisory that has a fixed release"
            )
        );
        assert!(ADVISORY_RULES.contains(".supply-chain-allow.json"));
        assert!(ADVISORY_RULES.contains("unless you cite"));
    }
}

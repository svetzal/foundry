//! Inspect committed evidence without changing a checkout or executing repository code.
use foundry_sdk::gateway::redact_secrets;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const SCAN_LIMIT: usize = 1024 * 1024;
const LIMIT: usize = 5880;

pub(super) async fn lookup(root: &Path, query: &str) -> Result<String, String> {
    let (args, skip) = arguments(query)?;
    timeout(Duration::from_secs(8), read_git(root, &args, skip))
        .await
        .map_err(|_| "Git history lookup timed out".to_owned())?
}

async fn read_git(root: &Path, args: &[String], skip: usize) -> Result<String, String> {
    let mut child = Command::new("git")
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--git-dir=.git",
            "--literal-pathspecs",
            "--no-replace-objects",
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "protocol.allow=never",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Cannot start Git: {e}"))?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .ok_or("No Git output pipe")?
        .take(SCAN_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| e.to_string())?;
    // Drop (and kill) a producer with more output rather than buffering an entire blob.
    if bytes.len() <= SCAN_LIMIT && !child.wait().await.map_err(|e| e.to_string())?.success() {
        return Err("Cannot read that revision or tracked path in the local repository".into());
    }
    evidence(&bytes, skip)
}

fn evidence(bytes: &[u8], skip: usize) -> Result<String, String> {
    let text = String::from_utf8_lossy(bytes);
    if bytes.contains(&0) || (text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----")) {
        return Err("Binary and private key material is unavailable".into());
    }
    let start = if skip == 0 {
        0
    } else {
        let (index, _) = text
            .match_indices('\n')
            .nth(skip - 1)
            .ok_or("Line exceeds the file or the 1 MiB scan limit")?;
        index + 1
    };
    let excerpt = &text[start..];
    let mut output = redact_secrets(&excerpt[..excerpt.floor_char_boundary(LIMIT)]);
    if bytes.len() > SCAN_LIMIT || excerpt.len() > LIMIT || output.len() > LIMIT {
        output.truncate(output.floor_char_boundary(LIMIT));
        output.push_str("\n[truncated]");
    }
    Ok(output)
}

fn valid_name(name: &str) -> bool {
    !name.starts_with('-')
        && !name.contains("..")
        && name.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

fn readable(path: &str) -> bool {
    valid_name(path)
        && path.to_ascii_lowercase().split('/').all(|part| {
            !matches!(
                part,
                ".git"
                    | "archive"
                    | ".ssh"
                    | ".aws"
                    | ".npmrc"
                    | ".netrc"
                    | ".pypirc"
                    | ".docker"
                    | ".kube"
                    | "id_rsa"
                    | "id_ed25519"
            ) && ![
                ".env",
                "credential",
                "secret",
                "password",
                "private_key",
                "private-key",
                "kubeconfig",
                "keystore",
                "auth.json",
                ".tfvars",
            ]
            .iter()
            .any(|s| part.contains(s))
                && ![".pem", ".p12", ".pfx", ".key", ".p8", ".jks", ".tfstate"]
                    .iter()
                    .any(|s| part.ends_with(s))
        })
}

fn arguments(query: &str) -> Result<(Vec<String>, usize), String> {
    let words = query.split_whitespace().collect::<Vec<_>>();
    let summary = |count: &str, revision: &str| {
        vec![
            "log".into(),
            count.into(),
            "--no-show-signature".into(),
            "--no-notes".into(),
            "--format=%h %cs %s".into(),
            format!("{revision}^{{commit}}"),
            "--".into(),
        ]
    };
    let (mut args, path) = match words.as_slice() {
        ["files", path @ ..] => {
            (["ls-tree", "-r", "--name-only", "HEAD", "--"].map(String::from).to_vec(), path)
        }
        ["log", path @ ..] => (summary("-20", "HEAD"), path),
        ["show", revision] if valid_name(revision) => return Ok((summary("-1", revision), 0)),
        ["show", revision, file, offset @ ..] if valid_name(revision) && readable(file) => {
            let skip = match offset {
                [] => 0,
                [line] => line
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .ok_or("First line must be a positive integer")?,
                _ => return Err("Only one starting line is allowed".into()),
            };
            return Ok((
                vec![
                    "cat-file".into(),
                    "blob".into(),
                    format!("{revision}^{{commit}}:{file}"),
                ],
                skip,
            ));
        }
        _ => {
            return Err(
                "Use log [path], files [directory] or show <ref> [path [first-line]]".into()
            );
        }
    };
    match path {
        [] => (),
        [file] if readable(file) => args.push((*file).into()),
        _ => return Err("Provide one non-sensitive relative path".into()),
    }
    Ok((args, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_project_history_and_preserved_evidence() {
        for query in [
            "log",
            "log src/main.rs",
            "files",
            "files .github/workflows",
            "show main",
            "show HEAD README.md",
            "show foundry-task/coach-123 .github/workflows/release.yml",
        ] {
            assert!(arguments(query).is_ok(), "{query}");
        }
    }

    #[test]
    fn rejects_writes_external_paths_and_revision_expressions() {
        for query in [
            "checkout main",
            "show --help",
            "show HEAD~1",
            "show :/pattern",
            "show HEAD:file",
            "show HEAD ../.env",
            "show main /etc/passwd",
            "show main .env.prod",
            "log :/foo",
            "files ../../dir",
            "log --exec",
            "show HEAD .git/config",
            "show HEAD config/master.key",
            "show HEAD config/credentials.yml.enc",
            "files a b",
            "show HEAD archive/README.md",
            "show $(command)",
            "show main README.md 0",
            "show main README.md 1 2",
        ] {
            assert!(arguments(query).is_err(), "{query}");
        }
    }

    #[test]
    fn reads_a_later_section_of_a_long_document() {
        let Ok((_, skip)) = arguments("show HEAD infrastructure/README.md 456") else {
            panic!("valid offset rejected")
        };
        let doc = format!("{}ARM runners", "earlier information\n".repeat(455));
        assert_eq!(evidence(doc.as_bytes(), skip).as_deref(), Ok("ARM runners"));
        assert!(evidence(doc.as_bytes(), 500).is_err());
    }

    #[test]
    fn withholds_binary_and_sensitive_output_and_marks_partial_results() {
        assert!(evidence(b"a\0b", 0).is_err());
        assert!(evidence(b"-----BEGIN OPENSSH PRIVATE KEY-----", 0).is_err());
        assert_eq!(evidence(b"token=hidden", 0).as_deref(), Ok("token=[redacted]"));
        assert!(evidence(&vec![b'a'; LIMIT + 1], 0).is_ok_and(|s| s.ends_with("[truncated]")));
    }
}

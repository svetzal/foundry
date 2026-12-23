use std::path::Path;

/// Result of validating a project's charter (intent documentation).
#[derive(Debug, Clone)]
pub struct CharterResult {
    /// Whether the project passed charter validation.
    pub passed: bool,
    /// Charter sources that were found (e.g., "CHARTER.md", "README.md").
    pub sources: Vec<String>,
    /// Human-readable guidance when validation fails.
    pub guidance: String,
}

/// Minimum content length (in characters) for a charter source to count.
const MIN_CONTENT_LENGTH: usize = 100;

/// Validate that a project has sufficient intent documentation.
///
/// Checks for any of:
/// - `CHARTER.md` (>= 100 chars)
/// - `CLAUDE.md` containing a `## Project Charter` section (>= 100 chars in that section)
/// - `README.md` (>= 100 chars)
/// - Package description files (`Cargo.toml` with `[package]` description,
///   `package.json` with `"description"`)
///
/// Returns [`CharterResult`] with `passed = true` if at least one source meets the threshold.
pub fn check_charter(project_dir: &Path) -> CharterResult {
    let mut sources = Vec::new();

    // Simple content-length checks: read file, verify trimmed length meets threshold.
    for (filename, label) in &[("CHARTER.md", "CHARTER.md"), ("README.md", "README.md")] {
        match foundry_sdk::files::read_to_string(project_dir.join(filename)) {
            Ok(content) if content.trim().len() >= MIN_CONTENT_LENGTH => {
                sources.push((*label).to_string());
            }
            Ok(_) => {}
            Err(e) => {
                // Best-effort: most projects don't carry every optional charter source
                // file, so a missing/unreadable file here is routine, not an error the
                // caller needs to act on; log for investigability and keep checking others.
                tracing::debug!(error = %e, file = %filename, "charter source file not readable");
            }
        }
    }

    // CLAUDE.md: requires section extraction rather than a raw length check.
    match foundry_sdk::files::read_to_string(project_dir.join("CLAUDE.md")) {
        Ok(content) => {
            if let Some(section) = extract_section(&content, "## Project Charter")
                && section.trim().len() >= MIN_CONTENT_LENGTH
            {
                sources.push("CLAUDE.md (Project Charter section)".to_string());
            }
        }
        Err(e) => {
            // Best-effort: CLAUDE.md is optional; an unreadable file just means this
            // source contributes nothing, so log and move on to the other sources.
            tracing::debug!(
                error = %e,
                "CLAUDE.md not readable while checking for Project Charter section"
            );
        }
    }

    // Cargo.toml: presence of a description field inside [package].
    match foundry_sdk::files::read_to_string(project_dir.join("Cargo.toml")) {
        Ok(content) if content.contains("[package]") && content.contains("description") => {
            sources.push("Cargo.toml (package description)".to_string());
        }
        Ok(_) => {}
        Err(e) => {
            // Best-effort: Cargo.toml is optional (non-Rust projects won't have one);
            // log and continue checking the remaining charter sources.
            tracing::debug!(error = %e, "Cargo.toml not readable while checking charter");
        }
    }

    // package.json: non-empty "description" key.
    match foundry_sdk::files::read_to_string(project_dir.join("package.json")) {
        Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
            Ok(json) => {
                if json
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|d| !d.is_empty())
                {
                    sources.push("package.json (description)".to_string());
                }
            }
            Err(e) => {
                // Best-effort: malformed package.json shouldn't fail the whole charter
                // check; other sources may still satisfy it, so log and move on.
                tracing::warn!(error = %e, "package.json present but not valid JSON while checking charter");
            }
        },
        Err(e) => {
            // Best-effort: package.json is optional (non-Node projects won't have one);
            // log and continue checking the remaining charter sources.
            tracing::debug!(error = %e, "package.json not readable while checking charter");
        }
    }

    let passed = !sources.is_empty();
    let guidance = if passed {
        format!("Charter validated from: {}", sources.join(", "))
    } else {
        "No charter sources found. Create a CHARTER.md (>= 100 chars), \
         add a '## Project Charter' section to CLAUDE.md, \
         or ensure README.md has substantial content."
            .to_string()
    };

    CharterResult {
        passed,
        sources,
        guidance,
    }
}

/// Extract a markdown section starting with the given heading.
/// Returns the content from the heading to the next heading of equal or higher level, or EOF.
fn extract_section(content: &str, heading: &str) -> Option<String> {
    let heading_level = heading.chars().take_while(|c| *c == '#').count();
    let start = content.find(heading)?;
    let after_heading = start + heading.len();
    let rest = &content[after_heading..];

    // Find the next heading of equal or higher level
    let end = rest
        .lines()
        .skip(1) // skip the heading line itself
        .position(|line| {
            let trimmed = line.trim_start();
            let level = trimmed.chars().take_while(|c| *c == '#').count();
            level > 0 && level <= heading_level
        });

    match end {
        Some(pos) => {
            // Count bytes up to that line
            let byte_end: usize = rest.lines().skip(1).take(pos).map(|l| l.len() + 1).sum();
            Some(rest[..byte_end].to_string())
        }
        None => Some(rest.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_with_charter_md() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let content = "a".repeat(100);
        foundry_sdk::files::write(dir.path().join("CHARTER.md"), &content).unwrap();

        let result = check_charter(dir.path());
        assert!(result.passed);
        assert!(result.sources.iter().any(|s| s == "CHARTER.md"));
    }

    #[test]
    fn fails_with_short_charter_md() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("CHARTER.md"), "too short").unwrap();

        let result = check_charter(dir.path());
        assert!(!result.passed);
    }

    #[test]
    fn passes_with_readme_md() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let content = "b".repeat(150);
        foundry_sdk::files::write(dir.path().join("README.md"), &content).unwrap();

        let result = check_charter(dir.path());
        assert!(result.passed);
        assert!(result.sources.iter().any(|s| s == "README.md"));
    }

    #[test]
    fn passes_with_claude_md_charter_section() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let content = format!(
            "# My Project\n\nSome text.\n\n## Project Charter\n\n{}\n\n## Other Section\n",
            "c".repeat(120)
        );
        foundry_sdk::files::write(dir.path().join("CLAUDE.md"), &content).unwrap();

        let result = check_charter(dir.path());
        assert!(result.passed);
        assert!(result.sources.iter().any(|s| s.contains("CLAUDE.md")));
    }

    #[test]
    fn fails_with_no_files() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let result = check_charter(dir.path());
        assert!(!result.passed);
        assert!(result.guidance.contains("No charter sources found"));
    }

    #[test]
    fn passes_with_cargo_toml_description() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"test\"\ndescription = \"A test project\"\n",
        )
        .unwrap();

        let result = check_charter(dir.path());
        assert!(result.passed);
        assert!(result.sources.iter().any(|s| s.contains("Cargo.toml")));
    }

    #[test]
    fn passes_with_package_json_description() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join("package.json"),
            r#"{"name": "test", "description": "A test project"}"#,
        )
        .unwrap();

        let result = check_charter(dir.path());
        assert!(result.passed);
        assert!(result.sources.iter().any(|s| s.contains("package.json")));
    }

    #[test]
    fn extract_section_returns_content_between_headings() {
        let content = "# Top\n\nIntro\n\n## Project Charter\n\nCharter content here.\n\n## Other\n\nOther content.";
        let section = extract_section(content, "## Project Charter").unwrap();
        assert!(section.contains("Charter content here."));
        assert!(!section.contains("Other content."));
    }

    #[test]
    fn extract_section_returns_none_when_missing() {
        let content = "# Top\n\nNo charter here.";
        assert!(extract_section(content, "## Project Charter").is_none());
    }
}

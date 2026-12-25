//! The engineering intents that a project adopted and its code does not hold.
//!
//! A project records its decisions about engineering intents in `.intent/`, and
//! `assay check --json` says how the code stands against them. An iteration
//! works from that evidence before it asks an agent for an opinion. [`not_held`]
//! runs the check; everything else here is a pure function of what it printed.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use foundry_sdk::files::FileProbe as _;
use serde::Deserialize;

use crate::gateway::ShellGateway;
use crate::shell::CommandResult;

/// The record that says a project decides about engineering intents.
const CODEBASE_RECORD: &str = ".intent/codebase.ttl";

/// How long all checks of a project may take together. `assay` stops one run of
/// a check after two minutes, and some checks run the project's own linters.
const CHECK_TIMEOUT: Duration = Duration::from_secs(600);

/// The most intents that one assessment chooses from. `assay` puts first what
/// matters most.
const MAX_LISTED: usize = 20;
/// The most places shown for each intent in the list to choose from.
const PLACES_IN_LIST: usize = 5;
/// The most places that go to the planner for the chosen intent.
const PLACES_IN_EVIDENCE: usize = 20;
const MAX_NOTE_CHARS: usize = 700;
const MAX_PLACE_CHARS: usize = 200;
const MAX_REASON_CHARS: usize = 300;

/// An adopted intent that the check found not held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NotHeldIntent {
    pub key: String,
    pub title: String,
    note: Option<String>,
    /// Where the check found it, each in one line.
    places: Vec<String>,
}

/// The parts of the report of `assay check --json` that an iteration reads.
#[derive(Deserialize)]
struct Report {
    intents: Vec<ReportedIntent>,
}

#[derive(Deserialize)]
struct ReportedIntent {
    key: String,
    title: String,
    group: String,
    observation: Option<Observation>,
}

#[derive(Deserialize)]
struct Observation {
    note: Option<String>,
    #[serde(default)]
    findings: Vec<Finding>,
}

#[derive(Deserialize)]
struct Finding {
    /// The sort of thing found, in words that each check makes up itself.
    kind: Option<String>,
    /// The name of what was found, such as the rule that is not set.
    value: Option<String>,
    path: Option<String>,
    line: Option<u64>,
    detail: Option<String>,
}

/// The adopted intents that the code of the project at `project_path` does not
/// hold, at most [`MAX_LISTED`]. Empty without an `.intent/codebase.ttl`, and
/// then nothing runs.
///
/// # Errors
///
/// The reason, in one line, why the check gave no answer.
pub(super) async fn not_held(
    shell: &dyn ShellGateway,
    project_path: &Path,
) -> Result<Vec<NotHeldIntent>, String> {
    if !project_path.join(CODEBASE_RECORD).present() {
        return Ok(vec![]);
    }
    let result = shell
        .run(project_path, "assay", &["check", "--json"], None, Some(CHECK_TIMEOUT))
        .await
        .map_err(|error| one_line(&format!("{error:#}"), MAX_REASON_CHARS))?;
    read_report(&result)
}

/// Read what `assay check --json` printed. Its exit code is not an error: 1 says
/// that an intent is broken and 2 that a check gave no verdict, both with a full
/// report on stdout.
fn read_report(result: &CommandResult) -> Result<Vec<NotHeldIntent>, String> {
    let report: Report = serde_json::from_str(&result.stdout).map_err(|error| {
        let last_words = result.stderr.lines().rfind(|line| !line.trim().is_empty());
        let why = match last_words {
            Some(line) if result.stdout.trim().is_empty() => line.to_string(),
            _ => error.to_string(),
        };
        one_line(
            &format!(
                "assay check exited with {} and printed no readable JSON: {why}",
                result.exit_code
            ),
            MAX_REASON_CHARS,
        )
    })?;
    Ok(report
        .intents
        .into_iter()
        .filter(|intent| intent.group == "adopted_not_held")
        .take(MAX_LISTED)
        .map(NotHeldIntent::from)
        .collect())
}

impl From<ReportedIntent> for NotHeldIntent {
    fn from(intent: ReportedIntent) -> Self {
        let (note, findings) = intent
            .observation
            .map_or((None, vec![]), |observation| (observation.note, observation.findings));
        Self {
            key: intent.key,
            title: intent.title,
            note: note.map(|note| one_line(&note, MAX_NOTE_CHARS)).filter(|note| !note.is_empty()),
            places: findings.iter().filter_map(place).collect(),
        }
    }
}

/// The kinds that `assay` gives a finding when the check names none: a place and
/// nothing more, and a record without a kind.
const KINDS_THAT_SAY_NOTHING: [&str; 2] = ["location", "finding"];

/// One finding in a line, such as `src/lib.rs:12: print macro: eprintln (in a
/// test)`. `None` when it says nothing.
fn place(finding: &Finding) -> Option<String> {
    let said = |field: &Option<String>| field.clone().filter(|text| !text.trim().is_empty());
    let location = said(&finding.path).map(|path| match finding.line {
        Some(line) => format!("{path}:{line}"),
        None => path,
    });
    let kind = said(&finding.kind).filter(|kind| !KINDS_THAT_SAY_NOTHING.contains(&kind.as_str()));
    let what: Vec<String> = [kind, said(&finding.value)].into_iter().flatten().collect();
    let what = match (what.join(": "), said(&finding.detail)) {
        (what, Some(detail)) if what.is_empty() => Some(detail),
        (what, Some(detail)) => Some(format!("{what} ({detail})")),
        (what, None) => Some(what).filter(|what| !what.is_empty()),
    };
    let text: Vec<String> = [location, what].into_iter().flatten().collect();
    (!text.is_empty()).then(|| one_line(&text.join(": "), MAX_PLACE_CHARS))
}

/// `text` on one line, cut to `max_chars`.
fn one_line(text: &str, max_chars: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max_chars {
        return line;
    }
    let mut cut: String = line.chars().take(max_chars).collect();
    cut.push_str("...");
    cut
}

impl NotHeldIntent {
    /// What the check found, for the assessment that the planner reads.
    pub(super) fn evidence(&self) -> String {
        format!("Found by `assay check`:{}", self.findings_text("", PLACES_IN_EVIDENCE))
    }

    /// The note and at most `max_places` places, each on a line of its own.
    fn findings_text(&self, indent: &str, max_places: usize) -> String {
        let mut text = String::new();
        if let Some(note) = &self.note {
            let _ = write!(text, "\n{indent}Note: {note}");
        }
        if self.places.is_empty() {
            let _ = write!(text, "\n{indent}The check named no places.");
            return text;
        }
        let _ = write!(text, "\n{indent}Places:");
        for place in self.places.iter().take(max_places) {
            let _ = write!(text, "\n{indent}- {place}");
        }
        if self.places.len() > max_places {
            let _ = write!(text, "\n{indent}- and {} more", self.places.len() - max_places);
        }
        text
    }
}

/// The prompt that asks an agent to pick one of `intents` to correct next.
pub(super) fn assessment_prompt(project: &str, intents: &[NotHeldIntent]) -> String {
    let list = intents.iter().fold(String::new(), |mut list, intent| {
        let _ = writeln!(
            list,
            "- `{}`: {}{}",
            intent.key,
            intent.title,
            intent.findings_text("  ", PLACES_IN_LIST)
        );
        list
    });
    super::json_output_prompt(
        &format!(
            "You are assessing the project '{project}' for code quality improvements.\n\n\
             The project adopted the engineering intents below, and `assay check` found that \
             its code does not hold them:\n\n\
             {list}\n\
             Pick exactly one of these intents to correct next: the one whose correction \
             improves the code most. Do not pick anything that is not in this list. \
             What each intent asks, and how it is judged, is in the part with its title in \
             `.intent/guidance.md`. Read that part and look at the places before you decide."
        ),
        "{\n  \
           \"intent\": \"<the key of the intent, exactly as in the list>\",\n  \
           \"severity\": <1-10 integer>,\n  \
           \"category\": \"<one of: clarity, testing, error-handling, naming, duplication, architecture, conventions>\",\n  \
           \"assessment\": \"<2-3 sentence description of the violation and where it occurs>\"\n\
         }",
    )
}

/// The intent of the list that the agent named, if it named one.
pub(super) fn named<'a>(
    intents: &'a [NotHeldIntent],
    answered_key: Option<&str>,
) -> Option<&'a NotHeldIntent> {
    let key = answered_key?.trim().trim_matches('`');
    intents.iter().find(|intent| intent.key == key)
}

#[cfg(test)]
mod tests {
    use foundry_sdk::gateway::fakes::{FakeShellGateway, exited, printed};
    use foundry_sdk::test_support::MemoryDir;

    use super::*;

    fn intent(key: &str, title: &str, note: Option<&str>, places: usize) -> NotHeldIntent {
        NotHeldIntent {
            key: key.to_string(),
            title: title.to_string(),
            note: note.map(str::to_string),
            places: (1..=places).map(|n| format!("src/lib.rs:{n}: finding {n}")).collect(),
        }
    }

    fn report(intents: &serde_json::Value) -> CommandResult {
        printed(serde_json::json!({ "report": "check", "intents": intents }).to_string())
    }

    fn project_with_records() -> MemoryDir {
        let dir = MemoryDir::new();
        foundry_sdk::files::create_dir_all(dir.path().join(".intent")).unwrap();
        foundry_sdk::files::write(dir.path().join(CODEBASE_RECORD), "").unwrap();
        dir
    }

    #[test]
    fn only_adopted_intents_that_are_not_held_are_taken() {
        let groups = [
            "adopted_not_held",
            "adopted_could_not_tell",
            "adopted_not_checked",
            "undecided_not_held",
            "adopted_held",
            "set_aside",
        ];
        let intents: Vec<_> = groups
            .iter()
            .map(|group| {
                serde_json::json!({
                    "key": group, "title": "T", "group": group, "observation": null
                })
            })
            .collect();

        let taken = read_report(&report(&serde_json::json!(intents))).unwrap();

        assert_eq!(taken, [intent("adopted_not_held", "T", None, 0)]);
    }

    #[test]
    fn a_place_shows_what_the_finding_has() {
        let result = report(&serde_json::json!([{
            "key": "k", "title": "T", "group": "adopted_not_held",
            "observation": { "note": "two\n lines", "findings": [
                { "path": "a.rs", "line": 3, "detail": "long function" },
                { "path": "b.rs", "line": null, "detail": null },
                { "path": null, "line": null, "detail": "no lint policy" },
                { "path": null, "line": null, "detail": null },
            ]},
        }]));

        let taken = read_report(&result).unwrap();

        assert_eq!(taken[0].note.as_deref(), Some("two lines"));
        assert_eq!(taken[0].places, ["a.rs:3: long function", "b.rs", "no lint policy"]);
    }

    #[test]
    fn a_place_says_what_was_found_there() {
        let finding = |kind: &str, value: Option<&str>, line: Option<u64>, detail: Option<&str>| {
            serde_json::json!({
                "detail": detail, "kind": kind, "line": line, "path": "Cargo.toml", "value": value
            })
        };
        let result = report(&serde_json::json!([{
            "key": "k", "title": "T", "group": "adopted_not_held",
            "observation": { "note": null, "findings": [
                finding("rule not set", Some("first_rule"), None, None),
                finding("rule not set", Some("second_rule"), None, None),
                finding("location", None, Some(12), None),
                finding("finding", None, None, Some("too old")),
                finding("print macro", Some("eprintln"), Some(6), Some("in test scope: false")),
                { "kind": "missing file", "value": "" },
                { "kind": "location", "value": null },
            ]},
        }]));

        let taken = read_report(&result).unwrap();

        assert_eq!(
            taken[0].places,
            [
                "Cargo.toml: rule not set: first_rule",
                "Cargo.toml: rule not set: second_rule",
                "Cargo.toml:12",
                "Cargo.toml: too old",
                "Cargo.toml:6: print macro: eprintln (in test scope: false)",
                "missing file",
            ]
        );
    }

    #[test]
    fn a_readable_report_counts_whatever_the_exit_code() {
        for exit_code in [0, 1, 2] {
            let result = CommandResult {
                exit_code,
                success: exit_code == 0,
                stderr: "progress".to_string(),
                ..report(&serde_json::json!([{
                    "key": "k", "title": "T", "group": "adopted_not_held", "observation": null
                }]))
            };
            assert_eq!(read_report(&result).unwrap().len(), 1, "exit code {exit_code}");
        }
    }

    #[test]
    fn no_json_gives_the_last_words_of_the_tool_as_the_reason() {
        let result = exited(2, "checking\nerror: no catalogue is named\n");

        assert_eq!(
            read_report(&result).unwrap_err(),
            "assay check exited with 2 and printed no readable JSON: error: no catalogue is named"
        );
    }

    #[test]
    fn json_without_intents_is_not_a_readable_report() {
        let reason = read_report(&printed("{}")).unwrap_err();

        assert!(reason.contains("missing field `intents`"), "{reason}");
    }

    #[tokio::test]
    async fn the_check_runs_in_the_project_with_a_time_limit() {
        let dir = project_with_records();
        let shell = FakeShellGateway::always(report(&serde_json::json!([])));

        let found = not_held(&*shell, dir.path()).await;

        assert_eq!(found, Ok(vec![]));
        let calls = shell.invocations();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "assay");
        assert_eq!(calls[0].args(), ["check", "--json"]);
        assert_eq!(calls[0].working_dir, dir.path().display().to_string());
        assert_eq!(calls[0].timeout, Some(CHECK_TIMEOUT));
    }

    #[tokio::test]
    async fn nothing_runs_without_a_codebase_record() {
        let dir = MemoryDir::new();
        let shell = FakeShellGateway::failure("must not run");

        assert_eq!(not_held(&*shell, dir.path()).await, Ok(vec![]));
        assert!(shell.invocations().is_empty());
    }

    #[test]
    fn the_prompt_lists_each_intent_and_binds_the_choice_to_the_list() {
        let prompt = assessment_prompt(
            "my-project",
            &[
                intent("a/errors", "Use typed errors", Some("7 functions"), 7),
                intent("b/lints", "Centralize lints", None, 0),
            ],
        );

        let list = "\
- `a/errors`: Use typed errors
  Note: 7 functions
  Places:
  - src/lib.rs:1: finding 1
  - src/lib.rs:2: finding 2
  - src/lib.rs:3: finding 3
  - src/lib.rs:4: finding 4
  - src/lib.rs:5: finding 5
  - and 2 more
- `b/lints`: Centralize lints
  The check named no places.
";
        assert!(prompt.contains(list), "{prompt}");
        assert!(prompt.contains("Pick exactly one"), "{prompt}");
        assert!(prompt.contains("Do not pick anything that is not in this list"), "{prompt}");
        assert!(prompt.contains(".intent/guidance.md"), "{prompt}");
        assert!(prompt.contains("\"intent\":"), "{prompt}");
        assert!(prompt.ends_with(super::super::SINGLE_TURN_JSON_DISCIPLINE), "{prompt}");
    }

    #[test]
    fn a_large_report_is_cut_down() {
        let long = "word ".repeat(1000);
        let findings = vec![serde_json::json!({"path": "a.rs", "line": 1, "detail": long}); 500];
        let intents: Vec<_> = (0..200)
            .map(|n| {
                serde_json::json!({
                    "key": format!("k{n}"), "title": "T", "group": "adopted_not_held",
                    "observation": { "note": long, "findings": findings },
                })
            })
            .collect();

        let taken = read_report(&report(&serde_json::json!(intents))).unwrap();

        assert_eq!(taken.len(), MAX_LISTED);
        assert_eq!(taken[0].key, "k0", "the order of the report is kept");
        assert!(assessment_prompt("p", &taken).len() < 40_000);
        assert!(taken[0].evidence().len() < 6_000);
        assert!(taken[0].evidence().ends_with("- and 480 more"));
    }

    #[test]
    fn only_a_key_of_the_list_names_an_intent() {
        let intents = [intent("a", "A", None, 0), intent("b", "B", None, 0)];

        assert_eq!(named(&intents, Some(" `b` ")), Some(&intents[1]));
        assert_eq!(named(&intents, Some("c")), None);
        assert_eq!(named(&intents, None), None);
    }
}

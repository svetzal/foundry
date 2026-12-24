//! Plain words for a person: titles and questions carry no item ids, hashes or refs.
use crate::proto::{ExecutiveOption, ExecutiveQuestion};

pub(super) const TITLE_LIMIT: usize = 120;

/// The first `limit` characters of `text`.
pub(super) fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Whether `word` identifies something only Foundry or Git can look up.
fn is_reference(word: &str) -> bool {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    let hex = word.len() >= 7
        && word.chars().all(|c| c.is_ascii_hexdigit())
        && word.chars().any(|c| c.is_ascii_digit())
        && word.chars().any(|c| c.is_ascii_alphabetic());
    hex || ["wi_", "evt_", "gth_", "obs-", "bundle:"].iter().any(|p| word.starts_with(p))
        || ["foundry-task/", "refs/"].iter().any(|part| word.contains(part))
        || uuid::Uuid::parse_str(word).is_ok()
}

/// `text` on one line, without identifiers.
pub(super) fn plain(text: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        if !is_reference(word) {
            words.push(word.to_owned());
            continue;
        }
        // Keep the sentence's own punctuation when its last word goes.
        if let Some(end) = word.chars().last().filter(|c| matches!(c, '.' | ',' | ';' | ':' | '?'))
            && let Some(previous) = words.last_mut()
            && previous.ends_with(char::is_alphanumeric)
        {
            previous.push(end);
        }
    }
    words.join(" ")
}

/// `text` in plain words, cut at a word boundary when it exceeds `limit`.
pub(super) fn brief(text: &str, limit: usize) -> String {
    let text = plain(text);
    if text.chars().count() <= limit {
        return text;
    }
    let kept = clip(&text, limit.saturating_sub(3));
    let kept = kept.rsplit_once(' ').map_or(kept.as_str(), |(head, _)| head);
    format!("{}...", kept.trim_end_matches([',', ';', ':', '.']))
}

/// The first nonblank line of an objective.
pub(super) fn headline(objective: &str) -> &str {
    objective
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// The title of an operator instruction or an observation, from its text.
pub(super) fn title(instruction: &str) -> String {
    let observed = instruction
        .strip_prefix("Investigate the ")
        .and_then(|rest| rest.split_once(" observation. "));
    let text = match observed {
        Some((kind, summary)) => format!("{}: {summary}", kind.replace('_', " ")),
        None => headline(instruction).to_owned(),
    };
    let title = brief(&text, TITLE_LIMIT);
    let mut chars = title.chars();
    chars.next().map_or_else(
        || "Investigation".to_owned(),
        |first| first.to_uppercase().chain(chars).collect(),
    )
}

/// A question the owner answers in their own words.
pub(super) fn open_question(detail: &str) -> ExecutiveQuestion {
    let text = plain(detail);
    ExecutiveQuestion {
        text: if text.is_empty() {
            "What should Foundry do next?".to_owned()
        } else {
            text
        },
        ..Default::default()
    }
}

pub(super) fn option(id: &str, label: &str, effect: &str, recommended: bool) -> ExecutiveOption {
    ExecutiveOption {
        id: id.into(),
        label: label.into(),
        effect: effect.into(),
        recommended,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_leave_a_readable_sentence() {
        assert_eq!(
            plain("Task wi_0a1b2c3d failed at 3f9c2ab, see refs/heads/foundry-task/x-1.\nRetry?"),
            "Task failed at, see. Retry?"
        );
        assert_eq!(
            plain("Keep the default feature on port 8080"),
            "Keep the default feature on port 8080"
        );
    }

    #[test]
    fn a_long_text_is_cut_between_words() {
        assert_eq!(brief("one two three four", 12), "one two...");
        assert_eq!(brief("one two", 12), "one two");
    }

    #[test]
    fn an_observation_is_titled_by_what_it_saw() {
        assert_eq!(
            title("Investigate the maintenance_fleet_failure observation. 31 projects failed."),
            "Maintenance fleet failure: 31 projects failed."
        );
        assert_eq!(title("  \ncheck the login\nthen report"), "Check the login");
    }
}

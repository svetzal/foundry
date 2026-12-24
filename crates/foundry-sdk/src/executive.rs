//! What the daemon and a client agree on about answering Foundry's questions.
use sha2::{Digest, Sha256};

/// Starts the update that records an owner's answer on an investigation.
pub const ANSWER_PREFIX: &str = "Operator response: ";

/// The receipt key of one answer to one question.
///
/// `asked_at` is the time of the update that asked the question. The same
/// answer to the same question always has the same key, so sending it again
/// records nothing new. The answer to a later question has another key.
#[must_use]
pub fn answer_key(investigation_id: &str, asked_at: &str, option_id: &str, text: &str) -> String {
    let mut hash = Sha256::new().chain_update(b"foundry.queue.answer/v1");
    for part in [investigation_id, asked_at, option_id, text] {
        // The length keeps two different answers from reading as one.
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize()[..16]);
    uuid::Uuid::from_bytes(bytes).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_answer_to_the_same_question_has_the_same_key() {
        let key = answer_key("ex1", "t1", "close", "");
        assert_eq!(key, answer_key("ex1", "t1", "close", ""));
        assert!(uuid::Uuid::parse_str(&key).is_ok(), "{key}");
        for other in [
            answer_key("ex2", "t1", "close", ""),
            answer_key("ex1", "t2", "close", ""),
            answer_key("ex1", "t1", "", "close"),
            answer_key("ex1", "t1", "close", "now"),
        ] {
            assert_ne!(key, other);
        }
    }
}

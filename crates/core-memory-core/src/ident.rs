/// memoriesQL's identifier pattern: `^[a-z][a-z0-9]*(?:[._-][a-z0-9]+)*$`.
///
/// Used for profile IDs, type keys, rule IDs and identifier kinds so that
/// names configured here register cleanly in memoriesQL.
pub fn is_identifier(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    let mut after_separator = false;
    for &b in &bytes[1..] {
        match b {
            b'a'..=b'z' | b'0'..=b'9' => after_separator = false,
            b'.' | b'_' | b'-' if !after_separator => after_separator = true,
            _ => return false,
        }
    }
    !after_separator
}

/// A name an operator gives one request: 1 to 128 letters, digits, `.`,
/// `_`, `:` and `-`, of which the first is a letter or a digit. It is
/// stored beside IDs and printed in reports, so it holds nothing else.
pub fn is_request_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::{is_identifier, is_request_id};

    #[test]
    fn a_request_id_is_a_short_plain_name() {
        for ok in [
            "r1",
            "Nomination-17.2",
            "2026-12-14:pair_3",
            "0f8fad5b-d9cb-469f-a165-70867728950e",
        ] {
            assert!(is_request_id(ok), "{ok}");
        }
        let long = "a".repeat(129);
        for bad in ["", "-r1", ".r1", "r 1", "r/1", "r\n1", "né", long.as_str()] {
            assert!(!is_request_id(bad), "{bad}");
        }
        assert!(is_request_id(&"a".repeat(128)));
    }

    #[test]
    fn matches_the_memoriesql_pattern() {
        for ok in ["a", "decision", "core.chat_transcript", "type-2", "a.b_c-d"] {
            assert!(is_identifier(ok), "{ok}");
        }
        for bad in ["", "Decision", "1a", "a..b", "a.", "a b", "_a", "a/b"] {
            assert!(!is_identifier(bad), "{bad}");
        }
    }
}

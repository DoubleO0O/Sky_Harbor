//! Human-readable, unambiguous labels for Linux path bytes. These strings
//! are never decoded into operation arguments. Editable paths use raw UTF-8
//! when safe and a local file URI otherwise.
use std::{ffi::OsStr, fmt::Write as _, os::unix::ffi::OsStrExt};

fn hidden_format(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

pub fn editable(name: &OsStr) -> Option<&str> {
    name.to_str().filter(|s| !s.chars().any(hidden_format))
}

pub fn display_name(name: &OsStr) -> String {
    let bytes = name.as_bytes();
    if bytes
        .iter()
        .all(|&b| (b' '..=b'~').contains(&b) && b != b'\\')
    {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => text.push_str("\\\\"),
                '\n' => text.push_str("\\n"),
                '\t' => text.push_str("\\t"),
                '\r' => text.push_str("\\r"),
                c if hidden_format(c) => {
                    let _ = write!(text, "\\u{{{:X}}}", c as u32);
                }
                c => text.push(c),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(text, "\\x{b:02X}");
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_bytes_never_collapse_to_a_replacement_character_or_literal_escape() {
        let cases: &[(&[u8], &str)] = &[
            (b"a\xff", "a\\xFF"),
            ("a�".as_bytes(), "a�"),
            (b"a\\xFF", "a\\\\xFF"),
            (b"a\n", "a\\n"),
            (b"a\\n", "a\\\\n"),
            (b"\xfea\xed\xa0", "\\xFEa\\xED\\xA0"),
            ("重要 中文 👩‍💻".as_bytes(), "重要 中文 👩‍💻"),
        ];
        for (bytes, expected) in cases {
            assert_eq!(display_name(OsStr::from_bytes(bytes)), *expected);
        }
        let mut seen = std::collections::HashSet::new();
        for byte in 1..=255 {
            assert!(seen.insert(display_name(OsStr::from_bytes(&[byte]))));
        }
    }

    #[test]
    fn controls_cannot_reverse_or_split_an_action_label() {
        for c in [
            '\n', '\r', '\t', '\u{1b}', '\u{061c}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{202e}',
            '\u{2068}', '\u{feff}',
        ] {
            let raw = format!("a{c}png.exe");
            assert_eq!(editable(raw.as_ref()), None);
            assert!(!display_name(raw.as_ref()).contains(c));
        }
        assert_eq!(editable(OsStr::from_bytes(b"a\xff")), None);
        assert_eq!(editable(OsStr::new(r"a\b")), Some(r"a\b"));
    }
}

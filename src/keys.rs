//! Keyboard input: the detach key, and UTF-8 that arrives split across reads.

use std::fmt;

/// The detach key. It's matched as the legacy control byte and as the kitty
/// keyboard protocol's CSI u forms, which the local terminal sends instead
/// when the program in the block has turned that protocol on.
#[derive(Clone, PartialEq, Eq)]
pub struct DetachKey {
    caret: String,
    byte: u8,
    csi: [Vec<u8>; 2],
}

impl DetachKey {
    /// Parse caret notation, such as `^\` or `^Q`. Used as a clap value parser.
    pub fn parse(s: &str) -> Result<DetachKey, String> {
        let b = s.as_bytes();
        let ok = b.len() == 2 && b[0] == b'^' && (b'@'..=b'_').contains(&b[1].to_ascii_uppercase());
        if !ok {
            return Err(format!(
                "{s:?} is not a control key; use caret notation such as ^\\ or ^Q"
            ));
        }
        let key = b[1].to_ascii_uppercase();
        let code = key.to_ascii_lowercase();
        Ok(DetachKey {
            caret: format!("^{}", key as char),
            byte: key ^ 0x40,
            csi: [
                format!("\x1b[{code};5u").into_bytes(),
                format!("\x1b[{code};5:1u").into_bytes(),
            ],
        })
    }

    /// The control byte the key sends in the legacy encoding.
    pub fn byte(&self) -> u8 {
        self.byte
    }

    /// The keys before the detach key, and whether it was pressed.
    pub fn split<'a>(&self, keys: &'a [u8]) -> (&'a [u8], bool) {
        let mut cut = keys.iter().position(|&b| b == self.byte);
        for seq in &self.csi {
            if let Some(i) = keys.windows(seq.len()).position(|w| w == seq.as_slice()) {
                cut = Some(cut.map_or(i, |c| c.min(i)));
            }
        }
        match cut {
            Some(i) => (&keys[..i], true),
            None => (keys, false),
        }
    }
}

impl fmt::Debug for DetachKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.caret)
    }
}

impl fmt::Display for DetachKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.caret)
    }
}

/// Holds back a UTF-8 sequence split across two reads, since the terminal's
/// `write` method takes a JSON string. Bytes that can never be UTF-8 become
/// U+FFFD.
#[derive(Default, Debug)]
pub struct Utf8Buf(Vec<u8>);

impl Utf8Buf {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.0.extend_from_slice(bytes);
        let mut out = String::with_capacity(self.0.len());
        let mut rest: &[u8] = &self.0;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    rest = &[];
                    break;
                }
                Err(e) => {
                    let (good, bad) = rest.split_at(e.valid_up_to());
                    // SAFETY: from_utf8 just checked that `good` is valid.
                    out.push_str(unsafe { std::str::from_utf8_unchecked(good) });
                    match e.error_len() {
                        Some(n) => {
                            out.push(char::REPLACEMENT_CHARACTER);
                            rest = &bad[n..];
                        }
                        None => {
                            rest = bad;
                            break;
                        }
                    }
                }
            }
        }
        let left = rest.to_vec();
        self.0 = left;
        out
    }

    /// Bytes held back, waiting for the rest of their character.
    pub fn pending(&self) -> usize {
        self.0.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_detach_key_is_ctrl_backslash() {
        let k = DetachKey::parse("^\\").unwrap();
        assert_eq!(k.byte(), 0x1c);
        assert_eq!(k.to_string(), "^\\");
    }

    #[test]
    fn detach_key_is_case_insensitive() {
        assert_eq!(
            DetachKey::parse("^q").unwrap(),
            DetachKey::parse("^Q").unwrap()
        );
        assert_eq!(DetachKey::parse("^q").unwrap().byte(), 0x11);
        assert_eq!(DetachKey::parse("^@").unwrap().byte(), 0x00);
        assert_eq!(DetachKey::parse("^_").unwrap().byte(), 0x1f);
    }

    #[test]
    fn detach_key_rejects_non_control_keys() {
        for bad in ["", "q", "^", "^qq", "C-q", "^1", "^?", "^~"] {
            assert!(DetachKey::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn split_finds_the_legacy_byte() {
        let k = DetachKey::parse("^\\").unwrap();
        assert_eq!(k.split(b"ab\x1ccd"), (&b"ab"[..], true));
        assert_eq!(k.split(b"\x1c"), (&b""[..], true));
        assert_eq!(k.split(b"plain"), (&b"plain"[..], false));
        assert_eq!(k.split(b""), (&b""[..], false));
    }

    #[test]
    fn split_finds_kitty_keyboard_forms() {
        let k = DetachKey::parse("^\\").unwrap();
        assert_eq!(k.split(b"ab\x1b[92;5ucd"), (&b"ab"[..], true));
        assert_eq!(k.split(b"ab\x1b[92;5:1ucd"), (&b"ab"[..], true));
        // A key release (event type 3) or another modifier isn't the detach key.
        assert_eq!(k.split(b"\x1b[92;5:3u"), (&b"\x1b[92;5:3u"[..], false));
        assert_eq!(k.split(b"\x1b[92;3u"), (&b"\x1b[92;3u"[..], false));
        let q = DetachKey::parse("^Q").unwrap();
        assert_eq!(q.split(b"x\x1b[113;5u"), (&b"x"[..], true));
    }

    #[test]
    fn split_cuts_at_the_earliest_form() {
        let k = DetachKey::parse("^\\").unwrap();
        assert_eq!(k.split(b"a\x1b[92;5ub\x1c"), (&b"a"[..], true));
        assert_eq!(k.split(b"a\x1cb\x1b[92;5u"), (&b"a"[..], true));
    }

    #[test]
    fn ascii_passes_straight_through() {
        let mut u = Utf8Buf::default();
        assert_eq!(u.push(b"ls -la\r"), "ls -la\r");
        assert_eq!(u.push(b"\x1b[A\x03"), "\x1b[A\x03");
        assert_eq!(u.pending(), 0);
    }

    #[test]
    fn a_character_split_across_reads_is_held_back() {
        let mut u = Utf8Buf::default();
        let snow = "\u{2603}".as_bytes();
        assert_eq!(u.push(&snow[..1]), "");
        assert_eq!(u.pending(), 1);
        assert_eq!(u.push(&snow[1..2]), "");
        assert_eq!(u.push(&snow[2..]), "\u{2603}");
        assert_eq!(u.pending(), 0);
    }

    #[test]
    fn complete_text_before_a_split_character_is_not_delayed() {
        let mut u = Utf8Buf::default();
        let crab = "\u{1F980}".as_bytes();
        let mut input = b"hi ".to_vec();
        input.extend_from_slice(&crab[..2]);
        assert_eq!(u.push(&input), "hi ");
        assert_eq!(u.push(&crab[2..]), "\u{1F980}");
    }

    #[test]
    fn invalid_bytes_become_replacement_characters() {
        let mut u = Utf8Buf::default();
        assert_eq!(u.push(b"a\xffb"), "a\u{FFFD}b");
        assert_eq!(u.push(b"\xc3\x28"), "\u{FFFD}(");
        assert_eq!(u.pending(), 0);
    }
}

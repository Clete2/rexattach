//! Keyboard input: tmux-style prefix keys, and UTF-8 that arrives split
//! across reads.

use std::fmt;

/// The prefix key, `^B` unless you choose another, as in tmux. It's matched
/// as the legacy control byte and as the kitty keyboard protocol's CSI u
/// forms, which the local terminal sends instead when the program in the
/// block has turned that protocol on.
#[derive(Clone, PartialEq, Eq)]
pub struct Prefix {
    caret: String,
    byte: u8,
    csi: [Vec<u8>; 2],
}

impl Prefix {
    /// Parse caret notation, such as `^B` or `^A`. Used as a clap value parser.
    pub fn parse(s: &str) -> Result<Prefix, String> {
        let b = s.as_bytes();
        let ok = b.len() == 2 && b[0] == b'^' && (b'@'..=b'_').contains(&b[1].to_ascii_uppercase());
        if !ok {
            return Err(format!(
                "{s:?} is not a control key; use caret notation such as ^B or ^A"
            ));
        }
        let key = b[1].to_ascii_uppercase();
        let code = key.to_ascii_lowercase();
        Ok(Prefix {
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

    /// How long the prefix is, if `keys` starts with it.
    fn at_start(&self, keys: &[u8]) -> Option<usize> {
        if keys.first() == Some(&self.byte) {
            return Some(1);
        }
        self.csi
            .iter()
            .find(|seq| keys.starts_with(seq))
            .map(|seq| seq.len())
    }
}

impl fmt::Debug for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.caret)
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.caret)
    }
}

/// A direction to move focus between panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    /// The name `session.focus_direction` takes.
    pub fn name(self) -> &'static str {
        match self {
            Direction::Left => "left",
            Direction::Right => "right",
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }
}

/// What a prefix binding does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Detach,
    /// Show the help page.
    Help,
    /// A key was pressed while the help page was showing.
    CloseHelp,
    NextPane,
    Pane(Direction),
    NextWindow,
    PreviousWindow,
    /// The window at this index, counting from 0.
    Window(usize),
}

/// Keystrokes, sorted into keys to type into the block and the actions of
/// prefix bindings, in the order they were pressed.
#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    Keys(Vec<u8>),
    Action(Action),
}

/// The prefix key bindings, which follow tmux's defaults. See [`help`].
#[derive(Debug)]
pub struct Bindings {
    prefix: Prefix,
    armed: bool,
    help: bool,
}

impl Bindings {
    pub fn new(prefix: Prefix) -> Bindings {
        Bindings {
            prefix,
            armed: false,
            help: false,
        }
    }

    /// Sort keystrokes into keys and actions. A prefix and the key after it
    /// can arrive in different reads.
    pub fn feed(&mut self, keys: &[u8]) -> Vec<Input> {
        let mut out = Vec::new();
        let mut typed = Vec::with_capacity(keys.len());
        let mut i = 0;
        while i < keys.len() {
            let rest = &keys[i..];
            if let Some(n) = reply_len(rest) {
                i += n;
                continue;
            }
            if self.armed || self.help {
                let key = &rest[..key_len(rest)];
                i += key.len();
                if is_incidental(key) {
                    continue;
                }
                if self.help {
                    // Any key closes the help page, and goes no further.
                    self.help = false;
                    self.armed = false;
                    flush(&mut out, &mut typed);
                    out.push(Input::Action(Action::CloseHelp));
                    continue;
                }
                self.armed = false;
                if self.prefix.at_start(key) == Some(key.len()) {
                    typed.extend_from_slice(key);
                } else if let Some(action) = binding(key) {
                    flush(&mut out, &mut typed);
                    out.push(Input::Action(action));
                    self.help = action == Action::Help;
                }
                // Any other key is dropped, as tmux drops an unbound key.
            } else if let Some(n) = self.prefix.at_start(rest) {
                self.armed = true;
                i += n;
            } else {
                typed.push(rest[0]);
                i += 1;
            }
        }
        flush(&mut out, &mut typed);
        out
    }
}

fn flush(out: &mut Vec<Input>, typed: &mut Vec<u8>) {
    if !typed.is_empty() {
        out.push(Input::Keys(std::mem::take(typed)));
    }
}

/// The action bound to the key pressed after the prefix.
fn binding(key: &[u8]) -> Option<Action> {
    for (c, action) in [
        (b'd', Action::Detach),
        (b'?', Action::Help),
        (b'o', Action::NextPane),
        (b'n', Action::NextWindow),
        (b'p', Action::PreviousWindow),
    ] {
        if is_key(key, c) {
            return Some(action);
        }
    }
    if let Some(n) = (b'0'..=b'9').find(|&c| is_key(key, c)) {
        // Windows are numbered from 1, as Rex numbers them; 0 is the tenth.
        return Some(Action::Window(if n == b'0' {
            9
        } else {
            usize::from(n - b'1')
        }));
    }
    let dir = match csi(key)? {
        Csi {
            fin: b'A',
            mods: 1,
            event: 1,
            ..
        } => Direction::Up,
        Csi {
            fin: b'B',
            mods: 1,
            event: 1,
            ..
        } => Direction::Down,
        Csi {
            fin: b'C',
            mods: 1,
            event: 1,
            ..
        } => Direction::Right,
        Csi {
            fin: b'D',
            mods: 1,
            event: 1,
            ..
        } => Direction::Left,
        _ => return None,
    };
    Some(Action::Pane(dir))
}

/// The help page's text, for the given prefix.
pub fn help(prefix: &Prefix) -> Vec<(String, &'static str)> {
    let p = prefix.to_string();
    [
        ("d", "detach"),
        ("?", "this help"),
        ("o", "next pane"),
        ("arrows", "the pane in that direction"),
        ("n", "next window"),
        ("p", "previous window"),
        ("1 .. 9, 0", "window 1 to 9, or 10"),
    ]
    .into_iter()
    .map(|(k, what)| (format!("{p} {k}"), what))
    .chain([(format!("{p} {p}"), "type the prefix key itself")])
    .collect()
}

/// The length of the local terminal's reply to a query, if `keys` starts
/// with one.
///
/// The program in the block writes queries (its colors, the cursor position,
/// what the terminal supports) and they reach the local terminal too, which
/// answers them on stdin. But the Rex server is the block's terminal and has
/// already answered, so a second answer, arriving late after a round trip,
/// is read by the program as typing: `gh`'s prompts fail on it. Replies are
/// dropped, so the program sees what it would see with no client attached.
///
/// A reply is recognized only whole, as the terminal writes it in one go, so
/// Alt-] or Alt-P, which also begin `ESC ]` and `ESC P`, are still typed.
fn reply_len(keys: &[u8]) -> Option<usize> {
    match keys {
        // OSC (colors, clipboard), DCS (XTVERSION, DECRQSS, XTGETTCAP) and
        // APC (kitty graphics) replies, ended by ST, or BEL for OSC.
        [0x1b, intro @ (b']' | b'P' | b'_'), body @ ..] => {
            let end = body.iter().position(|&b| b == 0x1b || b == 0x07)?;
            let len = match &body[end..] {
                [0x07, ..] if *intro == b']' => end + 3,
                [0x1b, b'\\', ..] => end + 4,
                _ => return None,
            };
            (end > 0).then_some(len)
        }
        [0x1b, b'[', ..] => {
            let n = key_len(keys);
            let (&fin, params) = keys[2..n].split_last()?;
            if !(0x40..=0x7e).contains(&fin) {
                return None;
            }
            let private = matches!(params.first(), Some(b'?' | b'>' | b'='));
            let reply = match fin {
                // DA1, DA2, DA3.
                b'c' => private,
                // DECRPM, for DECRQM.
                b'y' => params.last() == Some(&b'$'),
                // Device status, and color-scheme reports.
                b'n' => true,
                // The kitty keyboard protocol's flags.
                b'u' => private,
                // XTWINOPS reports: sizes and titles.
                b't' => true,
                b'R' => private || is_cursor_report(params),
                _ => false,
            };
            reply.then_some(n)
        }
        _ => None,
    }
}

/// Whether `CSI params R` is a cursor position report. F3 with modifiers is
/// `CSI 1 ; mods R` in the legacy encoding, which is also the report for row
/// 1, columns 2 to 16, so those are taken as keys.
fn is_cursor_report(params: &[u8]) -> bool {
    let Some((row, col)) = std::str::from_utf8(params)
        .ok()
        .and_then(|p| p.split_once(';'))
        .and_then(|(r, c)| Some((r.parse::<u32>().ok()?, c.parse::<u32>().ok()?)))
    else {
        return false;
    };
    !(row == 1 && (2..=16).contains(&col))
}

/// The length of the first key in `keys`: a whole CSI or SS3 sequence, a
/// whole UTF-8 character, or one byte.
fn key_len(keys: &[u8]) -> usize {
    match keys {
        [0x1b, b'[', rest @ ..] => rest
            .iter()
            .position(|b| (0x40..=0x7e).contains(b))
            .map_or(keys.len(), |n| n + 3),
        [0x1b, b'O', _, ..] => 3,
        [b, ..] if *b >= 0xc0 => {
            let want = match b {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let mut n = 1;
            while n < want && n < keys.len() && keys[n] & 0xc0 == 0x80 {
                n += 1;
            }
            n
        }
        _ => 1,
    }
}

/// A key as a CSI (or SS3) sequence: `CSI code[:shifted] ; mods[:event] final`.
#[derive(Debug, PartialEq, Eq)]
struct Csi {
    fin: u8,
    code: u32,
    shifted: Option<u32>,
    mods: u32,
    event: u32,
}

fn csi(key: &[u8]) -> Option<Csi> {
    if let [0x1b, b'O', fin] = key {
        return Some(Csi {
            fin: *fin,
            code: 1,
            shifted: None,
            mods: 1,
            event: 1,
        });
    }
    let (&fin, body) = key.strip_prefix(b"\x1b[")?.split_last()?;
    let body = std::str::from_utf8(body).ok()?;
    let num = |s: Option<&str>| -> Option<u32> {
        match s {
            None | Some("") => Some(1),
            Some(s) => s.parse().ok(),
        }
    };
    let mut fields = body.split(';');
    let mut key_field = fields.next().unwrap_or("").split(':');
    let code = num(key_field.next())?;
    let shifted = key_field
        .next()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse().ok());
    let mut mods = fields.next().unwrap_or("").split(':');
    let m = num(mods.next())?;
    let event = num(mods.next())?;
    Some(Csi {
        fin,
        code,
        shifted,
        mods: m,
        event,
    })
}

/// A key event that isn't a key press: a release, a repeat, or a modifier
/// key on its own, all of which the kitty protocol can report between the
/// prefix and the key after it.
fn is_incidental(key: &[u8]) -> bool {
    match csi(key) {
        Some(c) => c.event != 1 || (c.fin == b'u' && (57441..=57452).contains(&c.code)),
        None => false,
    }
}

/// Whether `key` is a press of the key that types `c`, in either encoding.
fn is_key(key: &[u8], c: u8) -> bool {
    if key == [c] {
        return true;
    }
    let c = u32::from(c);
    matches!(csi(key), Some(k) if k.fin == b'u' && k.event == 1
        && ((k.code == c && k.mods == 1) || (k.shifted == Some(c) && k.mods == 2)))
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

    use Input::{Action as A, Keys as K};

    fn ctrl_b() -> Bindings {
        Bindings::new(Prefix::parse("^B").unwrap())
    }

    fn k(b: &[u8]) -> Input {
        K(b.to_vec())
    }

    #[test]
    fn default_prefix_is_ctrl_b() {
        let k = Prefix::parse("^B").unwrap();
        assert_eq!(k.byte(), 0x02);
        assert_eq!(k.to_string(), "^B");
    }

    #[test]
    fn prefix_is_case_insensitive() {
        assert_eq!(Prefix::parse("^a").unwrap(), Prefix::parse("^A").unwrap());
        assert_eq!(Prefix::parse("^a").unwrap().byte(), 0x01);
        assert_eq!(Prefix::parse("^@").unwrap().byte(), 0x00);
        assert_eq!(Prefix::parse("^_").unwrap().byte(), 0x1f);
    }

    #[test]
    fn prefix_rejects_non_control_keys() {
        for bad in ["", "q", "^", "^qq", "C-b", "^1", "^?", "^~"] {
            assert!(Prefix::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn keys_without_the_prefix_pass_through() {
        let mut b = ctrl_b();
        assert_eq!(b.feed(b"ls -la\r\x03\x1b[A"), [k(b"ls -la\r\x03\x1b[A")]);
        assert_eq!(b.feed(b"d"), [k(b"d")]);
        assert_eq!(b.feed(b""), []);
    }

    #[test]
    fn prefix_d_detaches() {
        let mut b = ctrl_b();
        assert_eq!(
            b.feed(b"ab\x02dcd"),
            [k(b"ab"), A(Action::Detach), k(b"cd")]
        );
    }

    #[test]
    fn prefix_and_key_can_arrive_separately() {
        let mut b = ctrl_b();
        assert_eq!(b.feed(b"ab\x02"), [k(b"ab")]);
        assert_eq!(b.feed(b"d"), [A(Action::Detach)]);
    }

    #[test]
    fn prefix_twice_types_the_prefix() {
        let mut b = ctrl_b();
        assert_eq!(b.feed(b"\x02\x02x"), [k(b"\x02x")]);
        // And it doesn't stay armed afterwards.
        assert_eq!(b.feed(b"d"), [k(b"d")]);
    }

    #[test]
    fn prefix_then_an_unbound_key_drops_the_key() {
        let mut b = ctrl_b();
        assert_eq!(b.feed(b"\x02xy"), [k(b"y")]);
        // A whole escape sequence or character is one key.
        assert_eq!(b.feed(b"\x02\x1b[1;5Ay"), [k(b"y")]);
        assert_eq!(b.feed("\x02\u{2603}y".as_bytes()), [k(b"y")]);
        assert_eq!(b.feed(b"\x02D"), []);
    }

    #[test]
    fn tmux_bindings() {
        let mut b = ctrl_b();
        let cases: [(&[u8], Action); 13] = [
            (b"o", Action::NextPane),
            (b"n", Action::NextWindow),
            (b"p", Action::PreviousWindow),
            (b"1", Action::Window(0)),
            (b"9", Action::Window(8)),
            (b"0", Action::Window(9)),
            (b"\x1b[A", Action::Pane(Direction::Up)),
            (b"\x1b[B", Action::Pane(Direction::Down)),
            (b"\x1b[C", Action::Pane(Direction::Right)),
            (b"\x1b[D", Action::Pane(Direction::Left)),
            // Application cursor keys, and the kitty protocol's form.
            (b"\x1bOD", Action::Pane(Direction::Left)),
            (b"\x1b[1;1:1C", Action::Pane(Direction::Right)),
            (b"\x1b[111u", Action::NextPane),
        ];
        for (key, want) in cases {
            let mut keys = b"\x02".to_vec();
            keys.extend_from_slice(key);
            assert_eq!(b.feed(&keys), [A(want)], "{key:?}");
        }
    }

    #[test]
    fn help_is_closed_by_the_next_key() {
        let mut b = ctrl_b();
        assert_eq!(b.feed(b"\x02?"), [A(Action::Help)]);
        // The key that closes it isn't typed, and isn't a binding.
        assert_eq!(b.feed(b"d"), [A(Action::CloseHelp)]);
        assert_eq!(b.feed(b"x"), [k(b"x")]);
        // Nor is a prefix pressed to close it.
        assert_eq!(
            b.feed(b"\x02?\x02d"),
            [A(Action::Help), A(Action::CloseHelp), k(b"d")]
        );
        // A kitty-encoded question mark: shift and slash, reporting the shifted key.
        assert_eq!(b.feed(b"\x02\x1b[47:63;2u"), [A(Action::Help)]);
        // A key release doesn't close it.
        assert_eq!(b.feed(b"\x1b[47;2:3u"), []);
        assert_eq!(b.feed(b"q"), [A(Action::CloseHelp)]);
    }

    #[test]
    fn help_lists_every_binding_with_the_prefix() {
        let h = help(&Prefix::parse("^A").unwrap());
        assert!(h.iter().all(|(k, _)| k.starts_with("^A ")), "{h:?}");
        for want in ["^A d", "^A ?", "^A o", "^A n", "^A p", "^A ^A"] {
            assert!(h.iter().any(|(k, _)| k == want), "missing {want}");
        }
    }

    #[test]
    fn kitty_keyboard_forms() {
        let mut b = ctrl_b();
        assert_eq!(b.feed(b"a\x1b[98;5ud"), [k(b"a"), A(Action::Detach)]);
        assert_eq!(b.feed(b"\x1b[98;5:1u\x1b[100u"), [A(Action::Detach)]);
        assert_eq!(b.feed(b"\x1b[98;5u\x1b[100;1:1u"), [A(Action::Detach)]);
        // Prefix twice types it in the encoding it arrived in.
        assert_eq!(b.feed(b"\x1b[98;5u\x1b[98;5u"), [k(b"\x1b[98;5u")]);
        // A shifted d is another key.
        assert_eq!(b.feed(b"\x1b[98;5u\x1b[100;2u"), []);
    }

    #[test]
    fn releases_and_modifier_keys_after_the_prefix_are_ignored() {
        // Ctrl down, b down, b up, Ctrl up, then d, with every key reported.
        let mut b = ctrl_b();
        let keys = b"\x1b[57442;5u\x1b[98;5u\x1b[98;5:3u\x1b[57442;1:3u\x1b[100u";
        assert_eq!(b.feed(keys), [k(b"\x1b[57442;5u"), A(Action::Detach)]);
        // A release of the prefix on its own isn't the prefix.
        assert_eq!(b.feed(b"\x1b[98;5:3u"), [k(b"\x1b[98;5:3u")]);
    }

    #[test]
    fn replies_to_queries_are_dropped() {
        let mut b = ctrl_b();
        for reply in [
            &b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"[..],
            b"\x1b]10;rgb:dddd/dddd/dddd\x07",
            b"\x1b]52;c;aGk=\x07",
            b"\x1bP>|ghostty 1.2.0\x1b\\",
            b"\x1bP1$r0m\x1b\\",
            b"\x1b_Gi=1;OK\x1b\\",
            b"\x1b[?62;22c",
            b"\x1b[>1;10;0c",
            b"\x1b[5;1R",
            b"\x1b[1;1R",
            b"\x1b[1;40R",
            b"\x1b[?5;1;1R",
            b"\x1b[?2026;2$y",
            b"\x1b[0n",
            b"\x1b[?997;1n",
            b"\x1b[?0u",
            b"\x1b[8;24;80t",
        ] {
            assert_eq!(b.feed(reply), [], "{reply:?}");
        }
        // Between keys, and between the prefix and its key.
        assert_eq!(b.feed(b"a\x1b]11;rgb:0/0/0\x1b\\\x1b[5;1Rb"), [k(b"ab")]);
        assert_eq!(b.feed(b"\x02\x1b[?62;22cd"), [A(Action::Detach)]);
    }

    #[test]
    fn keys_that_look_like_replies_are_typed() {
        let mut b = ctrl_b();
        for key in [
            // Alt-], Alt-P and Alt-_ on their own.
            &b"\x1b]"[..],
            b"\x1bP",
            b"\x1b_",
            // Ctrl-F3 and Shift-F3, which a report of row 1 would look like.
            b"\x1b[1;5R",
            b"\x1b[1;2R",
            // Keys, focus, mouse and paste.
            b"\x1b[99;5u",
            b"\x1b[I",
            b"\x1b[<0;10;5M",
            b"\x1b[200~",
        ] {
            assert_eq!(b.feed(key), [k(key)], "{key:?}");
        }
    }

    #[test]
    fn another_prefix() {
        let mut b = Bindings::new(Prefix::parse("^A").unwrap());
        assert_eq!(b.feed(b"\x02d"), [k(b"\x02d")]);
        assert_eq!(b.feed(b"\x01d"), [A(Action::Detach)]);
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

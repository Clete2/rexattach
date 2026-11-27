//! Finding the session and block to attach to, and noticing when they go away.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::control::Control;

/// Resolve a session by label, ID, or the end of an ID; `""` is the server's
/// default session. Returns its ID and a name to show.
pub async fn resolve_session(ctl: &Control, query: &str) -> Result<(String, String)> {
    let r = ctl
        .call(
            "target.resolve",
            json!({"kinds": ["session"], "queries": [query]}),
        )
        .await?;
    session_from_resolve(query, &r["results"][0])
}

/// Resolve a block within a session: by its number (see [`blocks`]), else by
/// label or ID. When that fails, the error lists the blocks there are, from
/// `view`.
pub async fn resolve_block(
    ctl: &Control,
    session_id: &str,
    query: &str,
    view: &Value,
) -> Result<String> {
    let found = if is_number(query) {
        let all = blocks(view);
        match query
            .parse::<usize>()
            .ok()
            .and_then(|n| all.get(n.wrapping_sub(1)))
        {
            Some(b) => return Ok(b.block_id.clone()),
            None => Err(anyhow::anyhow!("no pane {query}")),
        }
    } else {
        let r = ctl
            .call(
                "target.resolve",
                json!({"kinds": ["block"], "queries": [query], "context": {"session_id": session_id}}),
            )
            .await?;
        block_from_resolve(session_id, query, &r["results"][0])
    };
    match found {
        Ok(b) => Ok(b),
        Err(e) => {
            let list = block_table(&with_programs(ctl, session_id, blocks(view)).await, "  ");
            if list.is_empty() {
                return Err(e);
            }
            let label = view["label"]
                .as_str()
                .filter(|l| !l.is_empty())
                .unwrap_or("the session");
            Err(anyhow::anyhow!("{e}. The panes in {label}:\n{list}"))
        }
    }
}

pub fn session_from_resolve(query: &str, res: &Value) -> Result<(String, String)> {
    let shown = if query.is_empty() {
        "default session".to_owned()
    } else {
        format!("session {query:?}")
    };
    match res["status"].as_str() {
        Some("resolved") => {
            let t = &res["target"];
            let id = t["session_id"]
                .as_str()
                .context("target.resolve returned no session_id")?
                .to_owned();
            let label = t["label"]
                .as_str()
                .filter(|l| !l.is_empty())
                .unwrap_or(&id)
                .to_owned();
            Ok((id, label))
        }
        Some("ambiguous") => {
            let names: Vec<&str> = res["candidates"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["label"].as_str())
                .collect();
            bail!("{shown} matches several: {}", names.join(", "))
        }
        _ => bail!("no {shown}{}", reason(res)),
    }
}

pub fn block_from_resolve(session_id: &str, query: &str, res: &Value) -> Result<String> {
    match res["status"].as_str() {
        Some("resolved") => {}
        Some("ambiguous") => bail!("block {query:?} matches several; name one by its ID"),
        _ => bail!("no block {query:?} in this session{}", reason(res)),
    }
    let t = &res["target"];
    if t["session_id"].as_str() != Some(session_id) {
        bail!("block {query:?} is in another session");
    }
    Ok(t["block_id"]
        .as_str()
        .context("target.resolve returned no block_id")?
        .to_owned())
}

fn reason(res: &Value) -> String {
    match res["reason"].as_str() {
        Some(r) if !r.is_empty() => format!(": {r}"),
        _ => String::new(),
    }
}

/// The focused block of the session's active window, from `session.attach`'s view.
pub fn focused_block(view: &Value) -> Result<String> {
    let windows = view["windows"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let active = view["active_window_id"].as_str();
    let window = windows
        .iter()
        .find(|w| active.is_some() && w["window_id"].as_str() == active)
        .or_else(|| windows.first())
        .context("the session has no windows; name a block to attach to")?;
    Ok(window["focused_block_id"]
        .as_str()
        .context("the active window has no focused block")?
        .to_owned())
}

/// Whether a name is a block number: one to three digits.
pub fn is_number(s: &str) -> bool {
    (1..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

/// A block in a session's view, for listing and completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockInfo {
    pub block_id: String,
    /// Its number in the session, counting from 1 across the windows in
    /// order and each window's panes in layout order. It's what to type.
    pub number: usize,
    pub label: String,
    /// Its window's position, counting from 1, and how many windows there are.
    pub window: usize,
    pub windows: usize,
    /// The window's name: its label, or when Rex made that up, the program
    /// in its focused pane (as tmux's automatic-rename does). Filled in by
    /// [`with_programs`].
    pub window_name: String,
    /// It's the focused pane of its window.
    pub window_focus: bool,
    /// It's the focused pane of the active window, the one attached by default.
    pub focused: bool,
    /// The program in the foreground, such as `claude` or `fish`, when the
    /// block is a terminal. Filled in by [`with_programs`].
    pub command: Option<String>,
    /// The terminal's title, as the program set it.
    pub title: Option<String>,
}

impl BlockInfo {
    /// What it's running, such as `claude: Fixing the build, focused`.
    pub fn summary(&self) -> String {
        let mut what = self.command.clone().unwrap_or_default();
        if let Some(t) = &self.title
            && Some(t) != self.command.as_ref()
        {
            if !what.is_empty() {
                what.push_str(": ");
            }
            what.push_str(&shorten(t, TITLE_WIDTH));
        }
        if what.is_empty() {
            what.clone_from(&self.label);
        }
        if self.focused {
            if !what.is_empty() {
                what.push_str(", ");
            }
            what.push_str("focused");
        }
        what
    }

    /// The window it's in, such as `window 2 "fish"`.
    pub fn window_heading(&self) -> String {
        if self.window_name.is_empty() {
            format!("window {}", self.window)
        } else {
            format!("window {} \"{}\"", self.window, self.window_name)
        }
    }

    /// The summary, and its window when the session has more than one.
    pub fn describe(&self) -> String {
        let what = self.summary();
        match (self.windows > 1, what.is_empty()) {
            (false, _) => what,
            (true, true) => self.window_heading(),
            (true, false) => format!("{what}; {}", self.window_heading()),
        }
    }
}

const TITLE_WIDTH: usize = 50;

/// At most `width` characters of `s`, ending in an ellipsis if cut.
fn shorten(s: &str, width: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= width {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(width - 1).collect();
    out.push('\u{2026}');
    out
}

/// A window's label, unless it's the one Rex makes up, `Window ` and the end
/// of the window's ID.
fn window_label(w: &Value) -> String {
    let label = w["label"].as_str().unwrap_or_default();
    let id = w["window_id"].as_str().unwrap_or_default();
    match label.strip_prefix("Window ") {
        Some(tail) if !tail.is_empty() && id.ends_with(tail) => String::new(),
        _ => label.to_owned(),
    }
}

/// Ask each terminal what it's running and what its title is, and name each
/// unnamed window after its focused pane's program. Blocks that don't
/// answer, such as ones that aren't terminals, are left without.
pub async fn with_programs(
    ctl: &Control,
    session_id: &str,
    mut blocks: Vec<BlockInfo>,
) -> Vec<BlockInfo> {
    let asks = blocks.iter().map(|b| async move {
        let process = ctl.block_method(session_id, &b.block_id, "process", json!({}));
        let title = ctl.block_method(session_id, &b.block_id, "title", json!({}));
        let (process, title) = tokio::join!(process, title);
        (
            process.ok().as_ref().and_then(program_name),
            title
                .ok()
                .and_then(|t| t["title"].as_str().map(str::trim).map(str::to_owned))
                .filter(|t| !t.is_empty()),
        )
    });
    let found = futures_util::future::join_all(asks).await;
    for (b, (command, title)) in blocks.iter_mut().zip(found) {
        b.command = command;
        b.title = title;
    }
    name_windows(&mut blocks);
    blocks
}

/// Name each window that has no label of its own after the program in its
/// focused pane.
pub fn name_windows(blocks: &mut [BlockInfo]) {
    let names: Vec<(usize, String)> = blocks
        .iter()
        .filter(|b| b.window_focus && b.window_name.is_empty())
        .filter_map(|b| Some((b.window, b.command.clone()?)))
        .collect();
    for b in blocks.iter_mut().filter(|b| b.window_name.is_empty()) {
        if let Some((_, name)) = names.iter().find(|(w, _)| *w == b.window) {
            b.window_name.clone_from(name);
        }
    }
}

/// The foreground program's name from the terminal's `process`: the name it
/// was run by (`claude`, not the `2.1.0` its binary is called), without the
/// `-` a login shell has.
pub fn program_name(process: &Value) -> Option<String> {
    let fg = &process["foreground"];
    let argv0 = fg["argv0"]
        .as_str()
        .map(|a| a.rsplit('/').next().unwrap_or(a).trim_start_matches('-'));
    argv0
        .filter(|a| !a.is_empty())
        .or_else(|| fg["name"].as_str())
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
}

/// The short ID Rex shows for a session or block: the last six characters
/// of its ID.
pub fn short_id(id: &str) -> &str {
    &id[id.len().saturating_sub(6)..]
}

/// Every block placed in a window of the view, numbered in window and
/// layout order.
pub fn blocks(view: &Value) -> Vec<BlockInfo> {
    let active = view["active_window_id"].as_str();
    let windows = view["windows"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut out = Vec::new();
    for (wi, w) in windows.iter().enumerate() {
        let in_window = w["layers"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|l| l["blocks"].as_array().into_iter().flatten());
        let is_active = active.is_some() && w["window_id"].as_str() == active;
        for b in in_window {
            let Some(id) = b["block_id"].as_str() else {
                continue;
            };
            let window_focus = w["focused_block_id"].as_str() == Some(id);
            out.push(BlockInfo {
                block_id: id.to_owned(),
                number: out.len() + 1,
                label: b["label"].as_str().unwrap_or_default().to_owned(),
                window: wi + 1,
                windows: windows.len(),
                window_name: window_label(w),
                window_focus,
                focused: is_active && window_focus,
                command: None,
                title: None,
            });
        }
    }
    out
}

/// Blocks as aligned lines, `indent` before each: number, then what it's
/// running. With more than one window, grouped under each window.
pub fn block_table(blocks: &[BlockInfo], indent: &str) -> String {
    let width = blocks
        .iter()
        .map(|b| b.number.to_string().len())
        .max()
        .unwrap_or(0);
    let grouped = blocks.iter().any(|b| b.windows > 1);
    let mut lines = Vec::new();
    let mut window = 0;
    for b in blocks {
        let pad = if grouped {
            if b.window != window {
                window = b.window;
                lines.push(format!("{indent}{}", b.window_heading()));
            }
            "  "
        } else {
            ""
        };
        let row = format!("{indent}{pad}{:width$}  {}", b.number, b.summary());
        lines.push(row.trim_end().to_owned());
    }
    lines.join("\n")
}

/// Every session on the server and its panes, for `--help`.
pub async fn server_listing(ctl: &Control) -> Result<String> {
    let list = ctl.call("session.list", json!({})).await?;
    let default = resolve_session(ctl, "").await.ok().map(|(id, _)| id);
    let mut out = Vec::new();
    for s in list["sessions"].as_array().into_iter().flatten() {
        let Some(id) = s["session_id"].as_str() else {
            continue;
        };
        let attached = ctl
            .call("session.attach", json!({"session_id": id}))
            .await?;
        let view = &attached["view"];
        let label = s["label"]
            .as_str()
            .filter(|l| !l.is_empty())
            .map_or_else(|| short_id(id).to_owned(), str::to_owned);
        let mark = if default.as_deref() == Some(id) {
            "  (default)"
        } else {
            ""
        };
        out.push(format!("  {label}{mark}"));
        let table = block_table(&with_programs(ctl, id, blocks(view)).await, "    ");
        out.push(if table.is_empty() {
            "    (no panes)".to_owned()
        } else {
            table
        });
    }
    Ok(out.join("\n"))
}

/// The ID of the window at `index` in the view, counting from 0.
pub fn window_at(view: &Value, index: usize) -> Option<String> {
    view["windows"][index]["window_id"]
        .as_str()
        .map(str::to_owned)
}

/// Whether a server event says the session's view changed, so the focused
/// block may have too.
pub fn view_changed(ev: &Value, session_id: &str) -> bool {
    ev["type"] == "session_event"
        && ev["payload"]["session_id"] == session_id
        && matches!(
            ev["payload"]["event"]["type"].as_str(),
            Some("session_view_changed" | "active_window_changed")
        )
}

/// Whether a server event means the block or its session is gone, and if so why.
pub fn ends_attachment(ev: &Value, session_id: &str, block_id: &str) -> Option<&'static str> {
    let (kind, payload, ev_session) = if ev["type"] == "session_event" {
        let p = &ev["payload"];
        (
            p["event"]["type"].as_str(),
            &p["event"]["payload"],
            p["session_id"].as_str(),
        )
    } else {
        (
            ev["type"].as_str(),
            &ev["payload"],
            ev["payload"]["session_id"].as_str(),
        )
    };
    if ev_session.is_some_and(|s| s != session_id) {
        return None;
    }
    match kind? {
        "block_closed" if payload["block_id"].as_str() == Some(block_id) => {
            Some("the block was closed")
        }
        "session_destroyed" | "session_gone" => Some("the session was destroyed"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "session:1";
    const B: &str = "block:1";

    #[test]
    fn resolved_session_uses_its_label() {
        let res = json!({"status": "resolved", "target": {"kind": "session", "session_id": S, "label": "work"}});
        assert_eq!(
            session_from_resolve("work", &res).unwrap(),
            (S.into(), "work".into())
        );
    }

    #[test]
    fn unlabelled_session_is_shown_by_id() {
        let res = json!({"status": "resolved", "target": {"kind": "session", "session_id": S, "label": ""}});
        assert_eq!(
            session_from_resolve("", &res).unwrap(),
            (S.into(), S.into())
        );
    }

    #[test]
    fn ambiguous_session_lists_the_candidates() {
        let res = json!({"status": "ambiguous", "candidates": [
            {"kind": "session", "label": "web"}, {"kind": "session", "label": "work"}]});
        let err = session_from_resolve("w", &res).unwrap_err().to_string();
        assert_eq!(err, "session \"w\" matches several: web, work");
    }

    #[test]
    fn missing_session_gives_the_servers_reason() {
        let res = json!({"status": "not_found", "reason": "no session is labelled nope"});
        let err = session_from_resolve("nope", &res).unwrap_err().to_string();
        assert_eq!(err, "no session \"nope\": no session is labelled nope");
        let err = session_from_resolve("", &json!({"status": "not_found"}))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "no default session");
    }

    #[test]
    fn unknown_status_counts_as_not_found() {
        assert!(session_from_resolve("x", &json!({"status": "something_new"})).is_err());
        assert!(session_from_resolve("x", &Value::Null).is_err());
    }

    #[test]
    fn block_must_be_in_the_session() {
        let here = json!({"status": "resolved", "target": {"kind": "block", "session_id": S, "block_id": B, "label": "x"}});
        assert_eq!(block_from_resolve(S, "x", &here).unwrap(), B);
        let there = json!({"status": "resolved", "target": {"kind": "block", "session_id": "session:2", "block_id": B, "label": "x"}});
        assert_eq!(
            block_from_resolve(S, "x", &there).unwrap_err().to_string(),
            "block \"x\" is in another session"
        );
        let none = json!({"status": "not_found"});
        assert_eq!(
            block_from_resolve(S, "x", &none).unwrap_err().to_string(),
            "no block \"x\" in this session"
        );
    }

    #[test]
    fn focused_block_comes_from_the_active_window() {
        let view = json!({"active_window_id": "w2", "windows": [
            {"window_id": "w1", "focused_block_id": "block:a"},
            {"window_id": "w2", "focused_block_id": "block:b"}]});
        assert_eq!(focused_block(&view).unwrap(), "block:b");
    }

    fn two_windows() -> Value {
        json!({"active_window_id": "w1", "windows": [
            {"window_id": "w1", "label": "one", "focused_block_id": "block:b", "layers": [
                {"blocks": [{"block_id": "block:a", "label": "left"}, {"block_id": "block:b", "label": "right"}]}]},
            {"window_id": "w2", "label": "two", "focused_block_id": "block:c", "layers": [
                {"blocks": [{"block_id": "block:c", "label": "logs"}]},
                {"blocks": [{"block_id": "block:d", "label": "float"}]}]}]})
    }

    fn session_view() -> Value {
        json!({"label": "work", "active_window_id": "window:5e1f2a9c", "windows": [
            {"window_id": "window:5e1f2a9c", "label": "Window 5e1f2a9c", "focused_block_id": "block:0000c0ffee", "layers": [{"blocks": [
                {"block_id": "block:000beef01", "label": "shell"},
                {"block_id": "block:0000c0ffee", "label": "shell"}]}]},
            {"window_id": "w2", "label": "build", "focused_block_id": "block:00000logs1", "layers": [{"blocks": [
                {"block_id": "block:00000logs1", "label": "logs"},
                {"block_id": "block:0000a1b2c3", "label": ""}]}]}]})
    }

    fn with(mut b: Vec<BlockInfo>, programs: &[(&str, &str)]) -> Vec<BlockInfo> {
        for (b, (cmd, title)) in b.iter_mut().zip(programs) {
            b.command = (!cmd.is_empty()).then(|| cmd.to_string());
            b.title = (!title.is_empty()).then(|| title.to_string());
        }
        name_windows(&mut b);
        b
    }

    #[test]
    fn blocks_are_numbered_across_windows() {
        let b = blocks(&session_view());
        let numbers: Vec<_> = b.iter().map(|b| (b.number, b.window)).collect();
        assert_eq!(numbers, [(1, 1), (2, 1), (3, 2), (4, 2)]);
        // Only the active window's focused pane is the default.
        let focused: Vec<_> = b.iter().map(|b| (b.window_focus, b.focused)).collect();
        assert_eq!(
            focused,
            [(false, false), (true, true), (true, false), (false, false)]
        );
        assert!(blocks(&json!({})).is_empty());
    }

    #[test]
    fn summaries_say_what_is_running() {
        let b = with(
            blocks(&session_view()),
            &[
                ("claude", "Fixing the build"),
                ("claude", "Attaching"),
                ("tail", "tail"),
                ("", ""),
            ],
        );
        assert_eq!(b[0].summary(), "claude: Fixing the build");
        assert_eq!(b[1].summary(), "claude: Attaching, focused");
        // A title that only repeats the command isn't repeated.
        assert_eq!(b[2].summary(), "tail");
        // Without a program, the label stands in; without either, nothing.
        assert_eq!(b[3].summary(), "");
        // Rex's made-up window name gives way to the focused pane's program;
        // a window's own name stays.
        assert_eq!(b[0].window_heading(), "window 1 \"claude\"");
        assert_eq!(b[3].window_heading(), "window 2 \"build\"");
        assert_eq!(
            b[1].describe(),
            "claude: Attaching, focused; window 1 \"claude\""
        );
        assert_eq!(b[3].describe(), "window 2 \"build\"");
        let long = with(blocks(&session_view()), &[("vim", &"x".repeat(80))]);
        assert_eq!(
            long[0].summary(),
            format!("vim: {}\u{2026}", "x".repeat(49))
        );
    }

    #[test]
    fn one_window_lists_its_panes_alone() {
        let view = json!({"active_window_id": "w", "windows": [{"window_id": "w", "label": "", "focused_block_id": "block:b", "layers": [{"blocks": [
            {"block_id": "block:a", "label": "shell"}, {"block_id": "block:b", "label": "shell"}]}]}]});
        let b = with(
            blocks(&view),
            &[
                ("claude", "Fixing the flaky login test"),
                ("claude", "Reviewing the parser"),
            ],
        );
        assert_eq!(
            block_table(&b, "  "),
            "  1  claude: Fixing the flaky login test\n  2  claude: Reviewing the parser, focused"
        );
        // Without other windows, no window is named.
        assert_eq!(b[0].describe(), "claude: Fixing the flaky login test");
    }

    #[test]
    fn several_windows_are_listed_under_headings() {
        let b = with(
            blocks(&session_view()),
            &[("claude", "Fixing"), ("fish", "~/src"), ("tail", "")],
        );
        assert_eq!(
            block_table(&b, "  "),
            "  window 1 \"fish\"\n    1  claude: Fixing\n    2  fish: ~/src, focused\n  window 2 \"build\"\n    3  tail\n    4"
        );
    }

    #[test]
    fn numbers_are_short() {
        for n in ["1", "2", "10", "999"] {
            assert!(is_number(n), "{n}");
        }
        for n in ["", "1000", "a1", "-1", "c0ffee", "999999"] {
            assert!(!is_number(n), "{n}");
        }
    }

    #[test]
    fn program_names_come_from_how_they_were_run() {
        let p = |fg: Value| program_name(&json!({"foreground": fg}));
        assert_eq!(
            p(json!({"name": "2.1.331", "argv0": "claude", "path": "/x/2.1.331"})).as_deref(),
            Some("claude")
        );
        assert_eq!(
            p(json!({"name": "fish", "argv0": "-fish"})).as_deref(),
            Some("fish")
        );
        assert_eq!(
            p(json!({"name": "vim", "argv0": "/usr/bin/vim"})).as_deref(),
            Some("vim")
        );
        assert_eq!(p(json!({"name": "top"})).as_deref(), Some("top"));
        assert_eq!(p(json!(null)), None);
    }

    #[test]
    fn window_at_counts_from_zero() {
        let v = two_windows();
        assert_eq!(window_at(&v, 0).as_deref(), Some("w1"));
        assert_eq!(window_at(&v, 1).as_deref(), Some("w2"));
        assert_eq!(window_at(&v, 2), None);
    }

    #[test]
    fn view_changes_are_noticed_for_this_session_only() {
        let ev = |sid: &str, kind: &str| json!({"type": "session_event", "payload": {"session_id": sid, "event": {"type": kind, "payload": {}}}});
        assert!(view_changed(&ev("s", "session_view_changed"), "s"));
        assert!(view_changed(&ev("s", "active_window_changed"), "s"));
        assert!(!view_changed(&ev("other", "session_view_changed"), "s"));
        assert!(!view_changed(&ev("s", "block_created"), "s"));
    }

    #[test]
    fn focused_block_falls_back_to_the_first_window() {
        let view = json!({"windows": [{"window_id": "w1", "focused_block_id": "block:a"}]});
        assert_eq!(focused_block(&view).unwrap(), "block:a");
    }

    #[test]
    fn focused_block_needs_a_window_and_a_focus() {
        assert!(focused_block(&json!({"windows": []})).is_err());
        assert!(focused_block(&json!({})).is_err());
        assert!(focused_block(&json!({"windows": [{"window_id": "w1"}]})).is_err());
    }

    fn session_event(session: &str, kind: &str, payload: Value) -> Value {
        json!({"type": "session_event", "payload": {"session_id": session, "event": {"type": kind, "payload": payload}}})
    }

    #[test]
    fn closing_this_block_ends_the_attachment() {
        let ev = session_event(S, "block_closed", json!({"block_id": B}));
        assert_eq!(ends_attachment(&ev, S, B), Some("the block was closed"));
    }

    #[test]
    fn closing_another_block_does_not() {
        let ev = session_event(S, "block_closed", json!({"block_id": "block:other"}));
        assert_eq!(ends_attachment(&ev, S, B), None);
        let ev = session_event("session:other", "block_closed", json!({"block_id": B}));
        assert_eq!(ends_attachment(&ev, S, B), None);
    }

    #[test]
    fn destroying_the_session_ends_the_attachment() {
        let ev = session_event(S, "session_destroyed", json!({}));
        assert_eq!(
            ends_attachment(&ev, S, B),
            Some("the session was destroyed")
        );
        let ev = json!({"type": "session_gone", "payload": {"session_id": S}});
        assert_eq!(
            ends_attachment(&ev, S, B),
            Some("the session was destroyed")
        );
        let ev = json!({"type": "session_gone", "payload": {"session_id": "session:other"}});
        assert_eq!(ends_attachment(&ev, S, B), None);
    }

    #[test]
    fn other_events_are_ignored() {
        assert_eq!(
            ends_attachment(
                &session_event(S, "block_created", json!({"block_id": B})),
                S,
                B
            ),
            None
        );
        assert_eq!(
            ends_attachment(&json!({"type": "client_changed"}), S, B),
            None
        );
        assert_eq!(ends_attachment(&Value::Null, S, B), None);
    }
}

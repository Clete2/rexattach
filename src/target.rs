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

/// Resolve a block by label or ID within a session.
pub async fn resolve_block(ctl: &Control, session_id: &str, query: &str) -> Result<String> {
    let r = ctl
        .call(
            "target.resolve",
            json!({"kinds": ["block"], "queries": [query], "context": {"session_id": session_id}}),
        )
        .await?;
    block_from_resolve(session_id, query, &r["results"][0])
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
        Some("ambiguous") => bail!("block {query:?} matches several blocks"),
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
        .context("the session has no windows; name a block with --block")?;
    Ok(window["focused_block_id"]
        .as_str()
        .context("the active window has no focused block")?
        .to_owned())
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

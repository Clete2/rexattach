//! Tab completion of session and block names, asked of the running server.
//!
//! clap_complete's environment completion calls the binary again with
//! `COMPLETE=<shell>` and the command line after `--`. The completers here
//! read that command line for the socket and session already typed, ask the
//! server's `target.complete`, and give up quietly after a moment if the
//! server isn't there, so a Tab never hangs.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use clap::builder::StyledStr;
use clap_complete::engine::CompletionCandidate;
use serde_json::{Value, json};

use crate::cli::{self, SOCKET_ENV};
use crate::control::Control;
use crate::target;

const TIMEOUT: Duration = Duration::from_millis(1500);

/// A completion: the text to insert and a short description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub value: String,
    pub help: String,
}

pub fn sessions(current: &OsStr) -> Vec<CompletionCandidate> {
    let ctx = Context::from_words(&completion_words());
    let prefix = current.to_string_lossy().into_owned();
    block_on(async move {
        let sock = ctx.socket()?;
        session_candidates(&sock, &prefix).await
    })
}

pub fn blocks(current: &OsStr) -> Vec<CompletionCandidate> {
    let ctx = Context::from_words(&completion_words());
    let prefix = current.to_string_lossy().into_owned();
    block_on(async move {
        let sock = ctx.socket()?;
        block_candidates(&sock, ctx.session.as_deref(), &prefix).await
    })
}

pub async fn session_candidates(sock: &Path, prefix: &str) -> Result<Vec<Candidate>> {
    let (ctl, _events) = Control::connect(sock).await?;
    let r = ctl
        .call(
            "target.complete",
            json!({"kinds": ["session"], "prefix": prefix}),
        )
        .await?;
    Ok(candidates(&r))
}

/// Blocks in the named session, or in the default session if none is named.
pub async fn block_candidates(
    sock: &Path,
    session: Option<&str>,
    prefix: &str,
) -> Result<Vec<Candidate>> {
    let (ctl, _events) = Control::connect(sock).await?;
    let (session_id, _) = target::resolve_session(&ctl, session.unwrap_or("")).await?;
    let r = ctl
        .call(
            "target.complete",
            json!({"kinds": ["block"], "prefix": prefix, "scope": {"session": session_id}}),
        )
        .await?;
    Ok(candidates(&r))
}

/// Turn a `target.complete` reply into candidates. Each thing is offered by
/// its label; its short ID is offered only when it has no label, so every
/// session doesn't show up twice. Window positions aren't offered.
pub fn candidates(reply: &Value) -> Vec<Candidate> {
    let comps = reply["completions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let key = |c: &Value| {
        let t = &c["target"];
        t["block_id"]
            .as_str()
            .or(t["session_id"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let labelled: HashSet<String> = comps
        .iter()
        .filter(|c| c["form"] == "label")
        .map(key)
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for c in comps {
        let form = c["form"].as_str().unwrap_or_default();
        let Some(value) = c["value"].as_str().filter(|v| !v.is_empty()) else {
            continue;
        };
        match form {
            "label" => {}
            "id" if !labelled.contains(&key(c)) => {}
            _ => continue,
        }
        if !seen.insert(value.to_owned()) {
            continue;
        }
        let t = &c["target"];
        let mut help = Vec::new();
        if form != "label"
            && let Some(l) = t["label"].as_str().filter(|l| !l.is_empty())
        {
            help.push(l);
        }
        if let Some(w) = t["where"].as_str().filter(|w| !w.is_empty()) {
            help.push(w);
        }
        out.push(Candidate {
            value: value.to_owned(),
            help: help.join(", "),
        });
    }
    out
}

/// What's already on the command line being completed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Context {
    pub socket: Option<PathBuf>,
    pub session: Option<String>,
}

impl Context {
    /// Read the words of the command line: the program name, then its
    /// arguments, the last being the word under the cursor.
    pub fn from_words(words: &[String]) -> Context {
        let mut ctx = Context::default();
        let args = words.get(1..).unwrap_or_default();
        // The word under the cursor is still being typed; it's never context.
        let done = &args[..args.len().saturating_sub(1)];
        let mut i = 0;
        let mut positional_only = false;
        while i < done.len() {
            let w = done[i].as_str();
            i += 1;
            if positional_only || !w.starts_with('-') || w == "-" {
                if ctx.session.is_none() {
                    ctx.session = Some(w.to_owned());
                }
                continue;
            }
            match w {
                "--" => positional_only = true,
                "-S" | "--socket" => {
                    ctx.socket = done.get(i).map(PathBuf::from);
                    i += 1;
                }
                "-b" | "--block" | "-e" | "--detach-key" => i += 1,
                _ => {
                    if let Some(v) = w.strip_prefix("--socket=") {
                        ctx.socket = Some(v.into());
                    } else if let Some(v) = w.strip_prefix("-S").filter(|v| !v.is_empty()) {
                        ctx.socket = Some(v.into());
                    }
                }
            }
        }
        ctx
    }

    fn socket(&self) -> Result<PathBuf> {
        let from_env = std::env::var_os(SOCKET_ENV)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        cli::socket_path(self.socket.clone().or(from_env))
    }
}

/// The command line clap_complete passed after `--`.
fn completion_words() -> Vec<String> {
    std::env::args_os()
        .skip_while(|a| a != "--")
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn block_on<F>(f: F) -> Vec<CompletionCandidate>
where
    F: Future<Output = Result<Vec<Candidate>>>,
{
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Vec::new();
    };
    let found = rt.block_on(async { tokio::time::timeout(TIMEOUT, f).await });
    found
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
        .into_iter()
        .map(|c| {
            let help = (!c.help.is_empty()).then(|| StyledStr::from(c.help));
            CompletionCandidate::new(c.value).help(help)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split(' ').map(str::to_owned).collect()
    }

    fn comp(value: &str, form: &str, target: Value) -> Value {
        json!({"value": value, "form": form, "target": target})
    }

    #[test]
    fn sessions_are_offered_by_label() {
        let t = json!({"kind": "session", "session_id": "session:...c0ffee", "label": "work"});
        let reply =
            json!({"completions": [comp("work", "label", t.clone()), comp("c0ffee", "id", t)]});
        assert_eq!(
            candidates(&reply),
            vec![Candidate {
                value: "work".into(),
                help: String::new()
            }]
        );
    }

    #[test]
    fn unlabelled_things_are_offered_by_short_id() {
        let t = json!({"kind": "session", "session_id": "session:...a1b2c3", "label": ""});
        let reply = json!({"completions": [comp("a1b2c3", "id", t)]});
        assert_eq!(
            candidates(&reply),
            vec![Candidate {
                value: "a1b2c3".into(),
                help: String::new()
            }]
        );
    }

    #[test]
    fn blocks_show_where_they_are() {
        let shell = json!({"kind": "block", "session_id": "s", "block_id": "block:1", "label": "shell", "where": "window 1"});
        let anon = json!({"kind": "block", "session_id": "s", "block_id": "block:2", "label": "", "where": "detached"});
        let reply = json!({"completions": [
            comp("shell", "label", shell.clone()), comp("000001", "id", shell),
            comp("000002", "id", anon), comp("1", "ordinal", json!({"kind": "window", "label": ""}))]});
        assert_eq!(
            candidates(&reply),
            vec![
                Candidate {
                    value: "shell".into(),
                    help: "window 1".into()
                },
                Candidate {
                    value: "000002".into(),
                    help: "detached".into()
                },
            ]
        );
    }

    #[test]
    fn duplicate_values_are_offered_once() {
        let a = json!({"kind": "block", "block_id": "block:1", "label": "sh"});
        let b = json!({"kind": "block", "block_id": "block:2", "label": "sh"});
        let reply = json!({"completions": [comp("sh", "label", a), comp("sh", "label", b)]});
        assert_eq!(candidates(&reply).len(), 1);
    }

    #[test]
    fn empty_or_odd_replies_give_nothing() {
        assert!(candidates(&json!({})).is_empty());
        assert!(candidates(&json!({"completions": null})).is_empty());
        assert!(
            candidates(&json!({"completions": [{"value": "", "form": "label", "target": {}}]}))
                .is_empty()
        );
    }

    #[test]
    fn context_finds_the_session() {
        assert_eq!(
            Context::from_words(&words("rexattach work -b "))
                .session
                .as_deref(),
            Some("work")
        );
        assert_eq!(
            Context::from_words(&words("rexattach -b x work --block "))
                .session
                .as_deref(),
            Some("work")
        );
        assert_eq!(
            Context::from_words(&words("rexattach -e ^Q work -b sh"))
                .session
                .as_deref(),
            Some("work")
        );
        assert_eq!(
            Context::from_words(&words("rexattach --no-resize -- -odd -b "))
                .session
                .as_deref(),
            Some("-odd")
        );
    }

    #[test]
    fn the_word_being_typed_is_not_context() {
        assert_eq!(
            Context::from_words(&words("rexattach wor")),
            Context::default()
        );
        assert_eq!(Context::from_words(&words("rexattach")), Context::default());
        assert_eq!(Context::from_words(&[]), Context::default());
    }

    #[test]
    fn context_finds_the_socket() {
        for line in [
            "rexattach -S /a.sock -b ",
            "rexattach --socket /a.sock -b ",
            "rexattach --socket=/a.sock -b ",
            "rexattach -S/a.sock -b ",
        ] {
            assert_eq!(
                Context::from_words(&words(line)).socket,
                Some(PathBuf::from("/a.sock")),
                "{line}"
            );
        }
    }
}

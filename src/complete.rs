//! Tab completion of session and block names, asked of the running server.
//!
//! clap_complete's environment completion calls the binary again with
//! `COMPLETE=<shell>` and the command line after `--`. The completers here
//! read that command line for the server and session already typed, ask the
//! server, and give up quietly after a moment if the server isn't there, so
//! a Tab never hangs. A remote server is reached over ssh without prompts
//! (see [`crate::link`]), and gets longer.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use clap::builder::StyledStr;
use clap_complete::engine::CompletionCandidate;
use serde_json::{Value, json};

use crate::cli::{self, SERVER_ENV, Server};
use crate::control::Control;
use crate::link::{self, Link, Use};
use crate::target;

/// How long to wait for this machine's server.
const TIMEOUT: Duration = Duration::from_millis(1500);
/// How long to wait for a server over ssh, which may have to connect first.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(8);

/// A completion: the text to insert and a short description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub value: String,
    pub help: String,
}

/// The command to complete with. After a session, `hosts` can't come any
/// more, so it's hidden, which keeps clap from offering it as a pane.
pub fn command() -> clap::Command {
    use clap::CommandFactory;
    let cmd = cli::Args::command();
    let ctx = Context::from_words(&completion_words());
    match ctx.session.as_deref() {
        Some(s) if s != "hosts" => cmd.mut_subcommand("hosts", |c| c.hide(true)),
        _ => cmd,
    }
}

/// Sessions, and the default session's panes by number, since a lone number
/// attaches to one of those.
pub fn sessions(current: &OsStr) -> Vec<CompletionCandidate> {
    let ctx = Context::from_words(&completion_words());
    let prefix = current.to_string_lossy().into_owned();
    with_server(&ctx, async move |link| {
        let mut all = session_candidates(&link.sock, &prefix).await?;
        if prefix.is_empty() || target::is_number(&prefix) {
            all.extend(
                block_candidates(&link.sock, None, &prefix)
                    .await
                    .unwrap_or_default(),
            );
        }
        Ok(all)
    })
}

pub fn blocks(current: &OsStr) -> Vec<CompletionCandidate> {
    let ctx = Context::from_words(&completion_words());
    let prefix = current.to_string_lossy().into_owned();
    let session = ctx.session.clone();
    with_server(&ctx, async move |link| {
        block_candidates(&link.sock, session.as_deref(), &prefix).await
    })
}

/// Saved hosts for `-S`, with where each is.
pub fn hosts(current: &OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy().to_lowercase();
    finish(TIMEOUT, async move {
        Ok(host_candidates(&link::saved_hosts().await?, &prefix))
    })
}

/// Saved hosts' names alone, for `hosts remove`.
pub fn host_labels(current: &OsStr) -> Vec<CompletionCandidate> {
    hosts(current)
}

pub fn host_candidates(hosts: &[Value], prefix: &str) -> Vec<Candidate> {
    hosts
        .iter()
        .filter_map(|h| {
            let label = h["label"].as_str()?;
            label.to_lowercase().starts_with(prefix).then(|| Candidate {
                value: label.to_owned(),
                help: h["endpoints"][0].as_str().unwrap_or_default().to_owned(),
            })
        })
        .collect()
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

/// Panes in the named session, or in the default session if none is named,
/// by number, with what each is running.
pub async fn block_candidates(
    sock: &Path,
    session: Option<&str>,
    prefix: &str,
) -> Result<Vec<Candidate>> {
    let (ctl, _events) = Control::connect(sock).await?;
    let (session_id, _) = target::resolve_session(&ctl, session.unwrap_or("")).await?;
    let attached = ctl
        .call("session.attach", json!({"session_id": session_id}))
        .await?;
    // Every block is asked, since a window is named after its focused pane.
    let all = target::with_programs(&ctl, &session_id, target::blocks(&attached["view"])).await;
    Ok(all
        .into_iter()
        .filter(|b| b.number.to_string().starts_with(prefix))
        .map(|b| Candidate {
            value: b.number.to_string(),
            help: b.describe(),
        })
        .collect())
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

/// Every session on the server and its panes, for `--help`, given the
/// command line (for `--server`). `None` when the server doesn't answer in
/// time.
pub fn listing(words: &[String]) -> Option<String> {
    let ctx = Context::from_words(words);
    let server = ctx.server().ok()?;
    let timeout = if server.is_remote() {
        REMOTE_TIMEOUT
    } else {
        TIMEOUT
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        tokio::time::timeout(timeout, async {
            let link = link::open(&server, Use::Quiet).await?;
            let (ctl, _events) = Control::connect(&link.sock).await?;
            target::server_listing(&ctl).await
        })
        .await
    })
    .ok()?
    .ok()
    .filter(|l| !l.is_empty())
}

/// What's already on the command line being completed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Context {
    pub server: Option<String>,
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
                "-S" | "--server" => {
                    ctx.server = done.get(i).cloned();
                    i += 1;
                }
                "-p" | "--prefix" => i += 1,
                _ => {
                    if let Some(v) = w.strip_prefix("--server=") {
                        ctx.server = Some(v.into());
                    } else if let Some(v) = w.strip_prefix("-S").filter(|v| !v.is_empty()) {
                        ctx.server = Some(v.into());
                    }
                }
            }
        }
        ctx
    }

    /// The server the command line names, or the environment does.
    pub fn server(&self) -> Result<Server> {
        let from_env = std::env::var(SERVER_ENV).ok().filter(|s| !s.is_empty());
        cli::server(self.server.clone().or(from_env).as_deref())
    }
}

/// The command line clap_complete passed after `--`, up to the word under the
/// cursor. Fish passes only that much; bash and zsh pass the whole line and
/// say which word is under the cursor in `_CLAP_COMPLETE_INDEX`.
fn completion_words() -> Vec<String> {
    let words: Vec<String> = std::env::args_os()
        .skip_while(|a| a != "--")
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let index = std::env::var("_CLAP_COMPLETE_INDEX")
        .ok()
        .and_then(|i| i.parse().ok());
    up_to_cursor(words, index)
}

/// The words before the cursor and the word under it.
pub fn up_to_cursor(mut words: Vec<String>, index: Option<usize>) -> Vec<String> {
    if let Some(i) = index {
        // A cursor past the end is on a new, empty word.
        words.resize(i + 1, String::new());
    }
    words
}

/// Reach the server the command line names, quietly, then complete from it.
fn with_server<F>(ctx: &Context, f: F) -> Vec<CompletionCandidate>
where
    F: AsyncFnOnce(&Link) -> Result<Vec<Candidate>>,
{
    let Ok(server) = ctx.server() else {
        return Vec::new();
    };
    let timeout = if server.is_remote() {
        REMOTE_TIMEOUT
    } else {
        TIMEOUT
    };
    finish(timeout, async move {
        let link = link::open(&server, Use::Quiet).await?;
        f(&link).await
    })
}

/// Run a completer for at most `timeout`, giving nothing if it fails.
fn finish<F>(timeout: Duration, f: F) -> Vec<CompletionCandidate>
where
    F: Future<Output = Result<Vec<Candidate>>>,
{
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Vec::new();
    };
    let found = rt.block_on(async { tokio::time::timeout(timeout, f).await });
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
            Context::from_words(&words("rexa work ")).session.as_deref(),
            Some("work")
        );
        assert_eq!(
            Context::from_words(&words("rexa --no-resize work "))
                .session
                .as_deref(),
            Some("work")
        );
        assert_eq!(
            Context::from_words(&words("rexa -p ^A work sh"))
                .session
                .as_deref(),
            Some("work")
        );
        assert_eq!(
            Context::from_words(&words("rexa --no-resize -- -odd "))
                .session
                .as_deref(),
            Some("-odd")
        );
    }

    #[test]
    fn hosts_complete_by_label() {
        let hosts = [
            json!({"label": "Devbox", "endpoints": ["ssh://me@devbox", "ssh://x"]}),
            json!({"label": "nas", "endpoints": ["ssh://nas"]}),
        ];
        assert_eq!(
            host_candidates(&hosts, "dev"),
            [Candidate {
                value: "Devbox".into(),
                help: "ssh://me@devbox".into()
            }]
        );
        assert_eq!(host_candidates(&hosts, "").len(), 2);
    }

    #[test]
    fn words_after_the_cursor_are_ignored() {
        // zsh and bash pass the whole line: `rexa | work` with the cursor
        // on the first word.
        let w = up_to_cursor(words("rexa  work"), Some(1));
        assert_eq!(w, ["rexa", ""]);
        assert_eq!(Context::from_words(&w), Context::default());
        // `rexa work |`, the cursor on a word not typed yet.
        let w = up_to_cursor(words("rexa work"), Some(2));
        assert_eq!(w, ["rexa", "work", ""]);
        assert_eq!(Context::from_words(&w).session.as_deref(), Some("work"));
        // Fish passes only what's before the cursor, and no index.
        assert_eq!(up_to_cursor(words("rexa work "), None), words("rexa work "));
    }

    #[test]
    fn the_word_being_typed_is_not_context() {
        assert_eq!(Context::from_words(&words("rexa wor")), Context::default());
        assert_eq!(Context::from_words(&words("rexa")), Context::default());
        assert_eq!(Context::from_words(&[]), Context::default());
    }

    #[test]
    fn context_finds_the_server() {
        for line in [
            "rexa -S /a.sock work ",
            "rexa --server /a.sock work ",
            "rexa --server=/a.sock work ",
            "rexa -S/a.sock work ",
        ] {
            assert_eq!(
                Context::from_words(&words(line)).server.as_deref(),
                Some("/a.sock"),
                "{line}"
            );
        }
    }
}

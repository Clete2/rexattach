//! The attach loop: stream the block's output to this terminal, type this
//! terminal's keys into the block, and keep the block's size in step.

use std::io::Read;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, Stdout};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::cli::{self, Args};
use crate::control::Control;
use crate::data::{self, Frame};
use crate::keys::{DetachKey, Utf8Buf};
use crate::target;
use crate::tty;

/// Modes the remote program may have left switched on in the local terminal.
/// Sent on detach so the shell gets a sane terminal back.
pub const RESET_ON_DETACH: &[u8] = concat!(
    "\x1b[?2026l", // synchronized output
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l", // mouse reporting
    "\x1b[?1004l", // focus reporting
    "\x1b[?2004l", // bracketed paste
    "\x1b[<99u",   // kitty keyboard: pop every level
    "\x1b[?1049l", // leave the alternate screen
    "\x1b[!p",     // soft reset: margins, cursor keys, charsets, SGR
    "\x1b[?25h\x1b[0m",
)
.as_bytes();

/// Full reset, sent before every repaint so it draws onto a clean terminal.
pub const RESET_BEFORE_REPAINT: &[u8] = b"\x1bc";

const FORMAT_MAX_BYTES: u64 = 983_040;

enum Exit {
    Detached,
    Ended(String),
    Failed(anyhow::Error),
}

/// Attach and run until detached. Returns the line to print afterwards.
pub async fn run(args: Args) -> Result<String> {
    tty::ensure_terminal()?;
    let sock = cli::socket_path(args.socket)?;

    let (ctl, mut events) = Control::connect(&sock).await?;
    let (session_id, label) =
        target::resolve_session(&ctl, args.session.as_deref().unwrap_or("")).await?;
    let attached = ctl
        .call("session.attach", json!({"session_id": session_id}))
        .await?;
    let block_id = match &args.block {
        Some(b) => target::resolve_block(&ctl, &session_id, b).await?,
        None => target::focused_block(&attached["view"])?,
    };
    let (sid, bid) = (session_id.as_str(), block_id.as_str());

    let resize = !args.no_resize;
    let mut size = tty::size()?;
    if resize {
        ctl.call(
            "session.own_block",
            json!({"session_id": sid, "block_ids": [bid], "mode": "take"}),
        )
        .await?;
        ctl.block_method(sid, bid, "resize", size_args(size))
            .await?;
    }

    let ticket = ctl
        .call(
            "data.connect",
            json!({"session_id": sid, "block_id": bid, "data_ref_id": "terminal", "subprotocol": data::subprotocol()}),
        )
        .await?;
    let ticket = ticket["ticket"]
        .as_str()
        .context("data.connect returned no ticket")?;
    let mut frames = data::open(&sock, ticket).await?;

    let raw = tty::RawMode::enter()?;
    let mut out = tokio::io::stdout();
    let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<Exit>();
    spawn_input(
        ctl.clone(),
        session_id.clone(),
        block_id.clone(),
        args.detach_key,
        exit_tx,
    );
    let mut winch = signal(SignalKind::window_change())?;

    let exit = loop {
        tokio::select! {
            f = frames.recv() => match f {
                Some(Frame::Output(b)) => {
                    out.write_all(&b).await?;
                    out.flush().await?;
                }
                Some(Frame::Snapshot) => {
                    if let Err(e) = repaint(&ctl, sid, bid, &mut out).await {
                        break Exit::Failed(e);
                    }
                    // Output that arrived while `format` ran is already in the
                    // repaint; drawing it again would duplicate it.
                    let mut ended = None;
                    while let Ok(f) = frames.try_recv() {
                        if let Frame::Closed(r) = f {
                            ended = Some(r);
                            break;
                        }
                    }
                    if let Some(r) = ended {
                        break Exit::Ended(r);
                    }
                }
                Some(Frame::Closed(r)) => break Exit::Ended(r),
                None => break Exit::Ended(String::new()),
            },
            _ = winch.recv() => {
                if let Ok(s) = tty::size() {
                    if resize && s != size {
                        ctl.send_nowait(
                            "block.method",
                            json!({"session_id": sid, "block_id": bid, "method": "resize", "args": size_args(s)}),
                        );
                    }
                    size = s;
                }
            }
            ev = events.recv() => match ev {
                Some(ev) => if let Some(why) = target::ends_attachment(&ev, sid, bid) {
                    break Exit::Ended(why.into());
                },
                None => break Exit::Failed(anyhow!("lost the connection to the Rex server")),
            },
            x = exit_rx.recv() => break x.unwrap_or(Exit::Detached),
        }
    };

    out.write_all(RESET_ON_DETACH).await?;
    out.write_all(b"\r\n").await?;
    out.flush().await?;
    drop(raw);

    match exit {
        Exit::Detached => Ok(format!("[detached from {label}]")),
        Exit::Ended(r) if r.is_empty() => Ok(format!("[the terminal in {label} ended]")),
        Exit::Ended(r) => Ok(format!("[the terminal in {label} ended: {r}]")),
        Exit::Failed(e) => Err(e),
    }
}

/// Redraw the whole screen from the server's copy of the terminal.
async fn repaint(ctl: &Control, sid: &str, bid: &str, out: &mut Stdout) -> Result<()> {
    let content = format_vt(ctl, sid, bid).await?;
    out.write_all(RESET_BEFORE_REPAINT).await?;
    out.write_all(content.as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

/// The terminal's screen, scrollback and state as escape sequences, reading
/// every part of a result too large for one reply.
pub async fn format_vt(ctl: &Control, sid: &str, bid: &str) -> Result<String> {
    let r = ctl.block_method(sid, bid, "format", format_args()).await?;
    let mut content = r["content"].as_str().unwrap_or_default().to_owned();
    if let Some(id) = r["id"].as_u64() {
        loop {
            let part = ctl
                .block_method(
                    sid,
                    bid,
                    "blob_read",
                    json!({"id": id, "offset": content.len(), "max_bytes": FORMAT_MAX_BYTES}),
                )
                .await?;
            let data = part["data"].as_str().unwrap_or_default();
            content.push_str(data);
            if part["eof"].as_bool().unwrap_or(true) || data.is_empty() {
                break;
            }
        }
    }
    Ok(content)
}

pub fn format_args() -> Value {
    json!({
        "format": "vt",
        "max_bytes": FORMAT_MAX_BYTES,
        "extra_charsets": true,
        "extra_cursor": true,
        "extra_hyperlink": true,
        "extra_keyboard": true,
        "extra_kitty_keyboard": true,
        "extra_modes": true,
        "extra_protection": true,
        "extra_pwd": true,
        "extra_scrolling_region": true,
        "extra_style": true,
        "extra_tabstops": true,
    })
}

/// Read keystrokes and type them into the block, one `write` at a time so they
/// stay in order; keys that arrive during a write go out together in the next.
fn spawn_input(
    ctl: Arc<Control>,
    sid: String,
    bid: String,
    detach: DetachKey,
    exit: mpsc::UnboundedSender<Exit>,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 8192];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    tokio::spawn(async move {
        let mut utf8 = Utf8Buf::default();
        while let Some(mut chunk) = rx.recv().await {
            while let Ok(more) = rx.try_recv() {
                chunk.extend_from_slice(&more);
            }
            let (keys, detached) = detach.split(&chunk);
            let text = utf8.push(keys);
            if !text.is_empty()
                && let Err(e) = ctl
                    .block_method(&sid, &bid, "write", json!({"data": text}))
                    .await
            {
                let _ = exit.send(Exit::Failed(e));
                return;
            }
            if detached {
                let _ = exit.send(Exit::Detached);
                return;
            }
        }
        let _ = exit.send(Exit::Detached);
    });
}

/// Arguments for the terminal's `resize`. The cell size is sent only when the
/// local terminal reports its size in pixels.
pub fn size_args(s: tty::Size) -> Value {
    let mut a = json!({"columns": s.cols.max(1), "rows": s.rows.max(1)});
    if s.xpixel > 0 && s.ypixel > 0 && s.cols > 0 && s.rows > 0 {
        a["cell_width_px"] = json!((s.xpixel / s.cols).max(1));
        a["cell_height_px"] = json!((s.ypixel / s.rows).max(1));
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty::Size;

    #[test]
    fn size_with_pixels_sends_the_cell_size() {
        let a = size_args(Size {
            cols: 100,
            rows: 30,
            xpixel: 800,
            ypixel: 480,
        });
        assert_eq!(
            a,
            json!({"columns": 100, "rows": 30, "cell_width_px": 8, "cell_height_px": 16})
        );
    }

    #[test]
    fn size_without_pixels_leaves_the_cell_size_alone() {
        let a = size_args(Size {
            cols: 80,
            rows: 24,
            xpixel: 0,
            ypixel: 0,
        });
        assert_eq!(a, json!({"columns": 80, "rows": 24}));
    }

    #[test]
    fn a_zero_size_is_never_sent() {
        let a = size_args(Size {
            cols: 0,
            rows: 0,
            xpixel: 10,
            ypixel: 10,
        });
        assert_eq!(a, json!({"columns": 1, "rows": 1}));
        let a = size_args(Size {
            cols: 200,
            rows: 50,
            xpixel: 100,
            ypixel: 40,
        });
        assert_eq!(a["cell_width_px"], 1);
        assert_eq!(a["cell_height_px"], 1);
    }

    #[test]
    fn repaint_asks_for_every_piece_of_terminal_state() {
        let a = format_args();
        assert_eq!(a["format"], "vt");
        for k in [
            "cursor",
            "modes",
            "keyboard",
            "kitty_keyboard",
            "scrolling_region",
            "style",
            "charsets",
        ] {
            assert_eq!(a[format!("extra_{k}")], true, "extra_{k}");
        }
        assert!(
            a.get("extra_palette").is_none(),
            "the palette should stay the local terminal's"
        );
    }

    #[test]
    fn detach_reset_turns_off_input_modes_and_leaves_the_alternate_screen() {
        let s = std::str::from_utf8(RESET_ON_DETACH).unwrap();
        for seq in [
            "\x1b[?1000l",
            "\x1b[?1006l",
            "\x1b[?2004l",
            "\x1b[?1049l",
            "\x1b[<99u",
            "\x1b[?25h",
        ] {
            assert!(s.contains(seq), "missing {seq:?}");
        }
    }
}

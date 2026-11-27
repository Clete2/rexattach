//! The attach loop: stream the block's output to this terminal, type this
//! terminal's keys into the block, and keep the block's size in step.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, Stdout};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

use crate::cli::{self, Args};
use crate::control::Control;
use crate::data::{self, Frame};
use crate::keys::{self, Action, Bindings, Input, Prefix, Utf8Buf};
use crate::link;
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

/// What the input task tells the attach loop.
enum Ui {
    Exit(Exit),
    Action(Action),
}

/// The block on screen, and its output.
struct Shown {
    bid: String,
    frames: mpsc::UnboundedReceiver<Frame>,
}

/// The attach loop's state.
struct Attach {
    ctl: Arc<Control>,
    sock: PathBuf,
    sid: String,
    label: String,
    resize: bool,
    size: tty::Size,
    shown: Shown,
    /// The block the session last had focused. The client switches when that
    /// changes, so a block named on the command line stays on screen until then.
    focus: Option<String>,
    target: watch::Sender<String>,
    help: bool,
    prefix: Prefix,
    out: Stdout,
}

/// Attach and run until detached. Returns the line to print afterwards.
pub async fn run(args: Args) -> Result<String> {
    tty::ensure_terminal()?;
    let server = cli::server(args.server.as_deref())?;
    // Over ssh, this is where ssh asks for a password, before the terminal
    // goes raw. The tunnel lasts as long as `link`.
    let link = link::open(&server, link::Use::Attach).await?;
    let sock = link.sock.clone();

    let (ctl, mut events) = Control::connect(&sock).await?;
    // A lone number is a pane in the default session: `rexa 2`.
    let (session, block) = match (args.session, args.block) {
        (Some(s), None) if target::is_number(&s) => (None, Some(s)),
        named => named,
    };
    let (session_id, label) =
        target::resolve_session(&ctl, session.as_deref().unwrap_or("")).await?;
    let label = if server.is_remote() {
        format!("{label} on {}", link.name)
    } else {
        label
    };
    let attached = ctl
        .call("session.attach", json!({"session_id": session_id}))
        .await?;
    let block_id = match &block {
        Some(b) => target::resolve_block(&ctl, &session_id, b, &attached["view"]).await?,
        None => target::focused_block(&attached["view"])?,
    };

    let resize = !args.no_resize;
    let size = tty::size()?;
    let frames = open_block(&ctl, &sock, &session_id, &block_id, resize.then_some(size)).await?;

    let raw = tty::RawMode::enter()?;
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<Ui>();
    let (target, target_rx) = watch::channel(block_id.clone());
    spawn_input(
        ctl.clone(),
        session_id.clone(),
        target_rx,
        args.prefix.clone(),
        ui_tx,
    );
    let mut winch = signal(SignalKind::window_change())?;

    let mut a = Attach {
        ctl,
        sock,
        sid: session_id,
        label,
        resize,
        size,
        shown: Shown {
            bid: block_id,
            frames,
        },
        focus: target::focused_block(&attached["view"]).ok(),
        target,
        help: false,
        prefix: args.prefix,
        out: tokio::io::stdout(),
    };

    let exit = loop {
        tokio::select! {
            f = a.shown.frames.recv() => match f {
                Some(Frame::Output(b)) => {
                    if !a.help {
                        a.out.write_all(&b).await?;
                        a.out.flush().await?;
                    }
                }
                Some(Frame::Snapshot) => {
                    if a.help {
                        continue;
                    }
                    if let Err(e) = a.repaint().await {
                        break Exit::Failed(e);
                    }
                    // Output that arrived while `format` ran is already in the
                    // repaint; drawing it again would duplicate it.
                    let mut ended = None;
                    while let Ok(f) = a.shown.frames.try_recv() {
                        if let Frame::Closed(r) = f {
                            ended = Some(r);
                            break;
                        }
                    }
                    if let Some(r) = ended
                        && let Some(exit) = a.block_ended(r).await
                    {
                        break exit;
                    }
                }
                Some(Frame::Closed(r)) => if let Some(exit) = a.block_ended(r).await {
                    break exit;
                },
                None => if let Some(exit) = a.block_ended(String::new()).await {
                    break exit;
                },
            },
            _ = winch.recv() => {
                if let Ok(s) = tty::size() {
                    if a.resize && s != a.size {
                        a.ctl.send_nowait(
                            "block.method",
                            json!({"session_id": a.sid, "block_id": a.shown.bid, "method": "resize", "args": size_args(s)}),
                        );
                    }
                    a.size = s;
                    if a.help {
                        a.draw_help().await?;
                    }
                }
            }
            ev = events.recv() => match ev {
                Some(ev) => {
                    if target::view_changed(&ev, &a.sid) {
                        if let Err(e) = a.follow_focus().await {
                            break Exit::Failed(e);
                        }
                    } else if let Some(why) = target::ends_attachment(&ev, &a.sid, &a.shown.bid) {
                        let why = why.to_owned();
                        if let Some(exit) = a.block_ended(why).await {
                            break exit;
                        }
                    }
                }
                None => break Exit::Failed(anyhow!("lost the connection to the Rex server")),
            },
            ui = ui_rx.recv() => match ui {
                Some(Ui::Action(action)) => {
                    if let Err(e) = a.act(action).await {
                        break Exit::Failed(e);
                    }
                }
                Some(Ui::Exit(x)) => break x,
                None => break Exit::Detached,
            },
        }
    };

    let mut out = a.out;
    out.write_all(RESET_ON_DETACH).await?;
    out.write_all(b"\r\n").await?;
    out.flush().await?;
    drop(raw);

    let label = a.label;
    match exit {
        Exit::Detached => Ok(format!("[detached from {label}]")),
        Exit::Ended(r) if r.is_empty() => Ok(format!("[the terminal in {label} ended]")),
        Exit::Ended(r) => Ok(format!("[the terminal in {label} ended: {r}]")),
        Exit::Failed(e) => Err(e),
    }
}

/// Take a block (unless `size` is `None`), size it to this terminal, and open
/// its output stream.
async fn open_block(
    ctl: &Control,
    sock: &Path,
    sid: &str,
    bid: &str,
    size: Option<tty::Size>,
) -> Result<mpsc::UnboundedReceiver<Frame>> {
    if let Some(size) = size {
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
    data::open(sock, ticket).await
}

impl Attach {
    async fn view(&self) -> Result<Value> {
        self.ctl
            .call("session.view", json!({"session_id": self.sid}))
            .await
    }

    /// Show whichever block the session now has focused, if that changed.
    async fn follow_focus(&mut self) -> Result<()> {
        let view = self.view().await?;
        let focus = target::focused_block(&view).ok();
        if focus.is_some() && focus != self.focus {
            self.focus.clone_from(&focus);
            if let Some(bid) = focus
                && bid != self.shown.bid
            {
                self.show(bid).await?;
            }
        }
        Ok(())
    }

    /// Put another block on screen. Its stream's snapshot repaints the screen.
    async fn show(&mut self, bid: String) -> Result<()> {
        let frames = open_block(
            &self.ctl,
            &self.sock,
            &self.sid,
            &bid,
            self.resize.then_some(self.size),
        )
        .await?;
        let old = std::mem::replace(&mut self.shown, Shown { bid, frames });
        if self.resize {
            self.ctl.send_nowait(
                "session.disown_block",
                json!({"session_id": self.sid, "block_ids": [old.bid]}),
            );
        }
        self.target.send_replace(self.shown.bid.clone());
        Ok(())
    }

    /// The shown block is gone. Like tmux, move to the block the session
    /// focuses instead, and end only when there's none left.
    async fn block_ended(&mut self, reason: String) -> Option<Exit> {
        let next = match self.view().await {
            Ok(view) => target::focused_block(&view).ok(),
            Err(_) => None,
        };
        match next {
            Some(bid) if bid != self.shown.bid => {
                self.focus = Some(bid.clone());
                match self.show(bid).await {
                    Ok(()) => None,
                    Err(_) => Some(Exit::Ended(reason)),
                }
            }
            _ => Some(Exit::Ended(reason)),
        }
    }

    async fn act(&mut self, action: Action) -> Result<()> {
        let sid = self.sid.clone();
        let call = match action {
            Action::Detach => return Ok(()),
            Action::Help => {
                self.help = true;
                return self.draw_help().await;
            }
            Action::CloseHelp => {
                self.help = false;
                return self.repaint().await;
            }
            Action::NextPane => (
                "session.focus_next_pane",
                json!({"session_id": sid, "wrap": true}),
            ),
            Action::Pane(d) => (
                "session.focus_direction",
                json!({"session_id": sid, "direction": d.name(), "wrap": true}),
            ),
            Action::NextWindow => (
                "session.focus_next_window",
                json!({"session_id": sid, "wrap": true}),
            ),
            Action::PreviousWindow => (
                "session.focus_previous_window",
                json!({"session_id": sid, "wrap": true}),
            ),
            Action::Window(i) => match target::window_at(&self.view().await?, i) {
                Some(w) => (
                    "session.focus_window",
                    json!({"session_id": sid, "window_id": w}),
                ),
                None => return self.bell().await,
            },
        };
        if self.ctl.call(call.0, call.1).await.is_err() {
            return self.bell().await;
        }
        self.follow_focus().await
    }

    async fn bell(&mut self) -> Result<()> {
        self.out.write_all(b"\x07").await?;
        self.out.flush().await?;
        Ok(())
    }

    /// Redraw the whole screen from the server's copy of the terminal.
    async fn repaint(&mut self) -> Result<()> {
        repaint(&self.ctl, &self.sid, &self.shown.bid, &mut self.out).await
    }

    async fn draw_help(&mut self) -> Result<()> {
        let shown = match self.view().await {
            Ok(v) => target::with_programs(&self.ctl, &self.sid, target::blocks(&v))
                .await
                .into_iter()
                .find(|b| b.block_id == self.shown.bid),
            Err(_) => None,
        };
        let page = help_page(&self.prefix, &self.label, shown.as_ref(), self.size);
        self.out.write_all(RESET_BEFORE_REPAINT).await?;
        self.out.write_all(page.as_bytes()).await?;
        self.out.flush().await?;
        Ok(())
    }
}

/// The help page, drawn over the whole screen.
pub fn help_page(
    prefix: &Prefix,
    label: &str,
    shown: Option<&target::BlockInfo>,
    size: tty::Size,
) -> String {
    let mut lines = vec![format!("\x1b[1mrexa\x1b[0m  session {label}")];
    if let Some(b) = shown {
        let mut line = format!("pane {}", b.number);
        let what = b.summary();
        if !what.is_empty() {
            line.push_str(&format!(": {what}"));
        }
        if b.windows > 1 {
            line.push_str(&format!(", in {}", b.window_heading()));
        }
        lines.push(line);
    }
    lines.push(String::new());
    let keys = keys::help(prefix);
    let width = keys.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, what) in keys {
        lines.push(format!("  \x1b[1m{k:width$}\x1b[0m  {what}"));
    }
    lines.push(String::new());
    lines.push("\x1b[2mPress any key to close.\x1b[0m".into());
    let top = (usize::from(size.rows).saturating_sub(lines.len()) / 2).max(1);
    let mut page = String::from("\x1b[?25l");
    for (i, line) in lines.iter().enumerate() {
        page.push_str(&format!("\x1b[{};3H{line}", top + i));
    }
    page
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

/// Read keystrokes and type them into the shown block, one `write` at a time
/// so they stay in order; keys that arrive during a write go out together in
/// the next. Prefix bindings go to the attach loop.
fn spawn_input(
    ctl: Arc<Control>,
    sid: String,
    target: watch::Receiver<String>,
    prefix: Prefix,
    ui: mpsc::UnboundedSender<Ui>,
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
        let mut bindings = Bindings::new(prefix);
        while let Some(mut chunk) = rx.recv().await {
            while let Ok(more) = rx.try_recv() {
                chunk.extend_from_slice(&more);
            }
            for input in bindings.feed(&chunk) {
                match input {
                    Input::Keys(keys) => {
                        let text = utf8.push(&keys);
                        if text.is_empty() {
                            continue;
                        }
                        let bid = target.borrow().clone();
                        if let Err(e) = ctl
                            .block_method(&sid, &bid, "write", json!({"data": text}))
                            .await
                        {
                            let _ = ui.send(Ui::Exit(Exit::Failed(e)));
                            return;
                        }
                    }
                    Input::Action(Action::Detach) => {
                        let _ = ui.send(Ui::Exit(Exit::Detached));
                        return;
                    }
                    Input::Action(a) => {
                        if ui.send(Ui::Action(a)).is_err() {
                            return;
                        }
                    }
                }
            }
        }
        let _ = ui.send(Ui::Exit(Exit::Detached));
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

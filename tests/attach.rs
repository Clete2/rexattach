//! Whole attach sessions: the binary runs in a real pseudo-terminal against a
//! fake server, and the test types at it the way a person would.

mod support;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use support::{BLOCK, BLOCK2, Mock, SESSION};

struct Pty {
    child: Child,
    master: File,
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Pty {
    /// Start rexa on a new pty of the given size, pointed at the fake server.
    fn spawn(mock: &Mock, args: &[&str], rows: u16, cols: u16) -> Pty {
        Pty::spawn_with(mock, args, rows, cols, &[])
    }

    /// The same, with more environment variables set.
    fn spawn_with(mock: &Mock, args: &[&str], rows: u16, cols: u16, env: &[(&str, String)]) -> Pty {
        let mut ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: cols * 8,
            ws_ypixel: rows * 16,
        };
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills in two new descriptors, which we take ownership of.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rexa"));
        cmd.args(args)
            .env("REXA_SERVER", mock.sock())
            .env_remove("COMPLETE")
            .env_remove("REX_SERVER");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave))
            .spawn()
            .unwrap();

        let screen = Arc::new(Mutex::new(Vec::new()));
        let mut reader = master.try_clone().unwrap();
        let sink = screen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Pty {
            child,
            master,
            screen,
        }
    }

    fn screen(&self) -> String {
        String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned()
    }

    fn type_keys(&mut self, keys: &[u8]) {
        self.master.write_all(keys).unwrap();
    }

    fn wait_for(&self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.screen().contains(text) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {text:?}; screen so far: {:?}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: cols * 8,
            ws_ypixel: rows * 16,
        };
        // SAFETY: TIOCSWINSZ reads the winsize; then tell the child, which has
        // no controlling terminal to do it for us.
        unsafe {
            assert_eq!(
                libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws),
                0
            );
            libc::kill(self.child.id() as i32, libc::SIGWINCH);
        }
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                // Let the reader drain what was written just before exit.
                std::thread::sleep(Duration::from_millis(100));
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "rexa didn't exit; screen: {:?}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run a blocking test body while the fake server keeps running.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_type_resize_and_detach() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn(&m, &["test"], 30, 100);
        // The screen is repainted from both parts of format's result.
        pty.wait_for("REPAINTED-SCREEN");

        pty.type_keys("echo hi \u{2603}\r".as_bytes());
        pty.wait_for("echo hi \u{2603}\r");

        pty.resize(40, 120);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !m.block_calls("resize").iter().any(|a| a["columns"] == 120) {
            assert!(
                Instant::now() < deadline,
                "no resize to 120x40: {:?}",
                m.block_calls("resize")
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        pty.type_keys(b"\x02d");
        (pty.wait(), pty.screen())
    })
    .await;

    assert!(status.success(), "{status:?}; screen: {screen:?}");
    assert!(screen.contains("[detached from test]"), "{screen:?}");
    assert!(
        screen.contains("\x1b[?1049l"),
        "detach should reset the terminal: {screen:?}"
    );

    assert_eq!(
        mock.calls("session.attach"),
        [json!({"session_id": SESSION})]
    );
    assert_eq!(
        mock.calls("session.own_block"),
        [json!({"session_id": SESSION, "block_ids": [BLOCK], "mode": "take"})]
    );
    assert_eq!(
        mock.block_calls("resize"),
        [
            json!({"columns": 100, "rows": 30, "cell_width_px": 8, "cell_height_px": 16}),
            json!({"columns": 120, "rows": 40, "cell_width_px": 8, "cell_height_px": 16}),
        ]
    );
    assert_eq!(mock.typed(), "echo hi \u{2603}\r");
    assert_eq!(
        mock.calls("data.connect")[0]["subprotocol"],
        "rex.data.terminal.v1"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_and_escapes_are_typed_through() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        let mut pty = Pty::spawn(&m, &[], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        pty.type_keys(b"\x03\x1b[A\x1b[B\t\x7f");
        let deadline = Instant::now() + Duration::from_secs(10);
        while m.typed() != "\x03\x1b[A\x1b[B\t\x7f" {
            assert!(Instant::now() < deadline, "typed so far: {:?}", m.typed());
            std::thread::sleep(Duration::from_millis(20));
        }
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_local_terminals_replies_are_not_typed() {
    // The Rex server answers the block's queries; the local terminal's
    // answers, arriving later, would be read as typing.
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        let mut pty = Pty::spawn(&m, &[], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        pty.type_keys(b"a\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\\x1b[5;1R\x1b[?62;22cb");
        let deadline = Instant::now() + Duration::from_secs(10);
        while m.typed() != "ab" {
            assert!(Instant::now() < deadline, "typed so far: {:?}", m.typed());
            std::thread::sleep(Duration::from_millis(20));
        }
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prefix_prefix_types_the_prefix() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        let mut pty = Pty::spawn(&m, &["test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        // Ctrl-B Ctrl-B types one Ctrl-B; Ctrl-B x is dropped.
        pty.type_keys(b"a\x02\x02b\x02xc");
        pty.wait_for("a\x02bc");
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
    assert_eq!(mock.typed(), "a\x02bc");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_prefix() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let screen = blocking(move || {
        let mut pty = Pty::spawn(&m, &["-p", "^A", "test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        // Ctrl-B is just a key now, and is typed into the block.
        pty.type_keys(b"a\x02db");
        pty.wait_for("a\x02db");
        pty.type_keys(b"\x01d");
        assert!(pty.wait().success());
        pty.screen()
    })
    .await;
    assert!(screen.contains("[detached from test]"));
    assert_eq!(mock.typed(), "a\x02db");
}

/// Wait until `f` holds, or panic after a few seconds.
fn until(m: &Mock, what: &str, f: impl Fn(&Mock) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f(m) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; requests: {:#?}",
            m.requests()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn connected_to(m: &Mock, block: &str) -> bool {
    m.calls("data.connect")
        .iter()
        .any(|c| c["block_id"] == block)
}

#[tokio::test(flavor = "multi_thread")]
async fn prefix_o_moves_to_the_next_pane() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        let mut pty = Pty::spawn(&m, &["test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        pty.type_keys(b"a");
        until(&m, "a in the first pane", |m| m.typed_into(BLOCK) == "a");

        pty.type_keys(b"\x02o");
        until(&m, "the second pane's stream", |m| connected_to(m, BLOCK2));
        assert_eq!(
            m.calls("session.focus_next_pane"),
            [json!({"session_id": SESSION, "wrap": true})]
        );
        pty.type_keys(b"b");
        until(&m, "b in the second pane", |m| m.typed_into(BLOCK2) == "b");

        // The second pane is taken and sized; the first is given back.
        let owned: Vec<_> = m
            .calls("session.own_block")
            .iter()
            .map(|c| c["block_ids"][0].clone())
            .collect();
        assert_eq!(owned, [json!(BLOCK), json!(BLOCK2)]);
        assert_eq!(
            m.calls("session.disown_block"),
            [json!({"session_id": SESSION, "block_ids": [BLOCK]})]
        );
        let resized: Vec<_> = m
            .calls("block.method")
            .iter()
            .filter(|c| c["method"] == "resize")
            .map(|c| c["block_id"].clone())
            .collect();
        assert_eq!(resized, [json!(BLOCK), json!(BLOCK2)]);

        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
    assert_eq!(mock.typed_into(BLOCK), "a");
    assert_eq!(mock.typed_into(BLOCK2), "b");
}

#[tokio::test(flavor = "multi_thread")]
async fn it_follows_focus_changed_by_another_client() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        let mut pty = Pty::spawn(&m, &["test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        m.set_focus(BLOCK2);
        until(&m, "the second pane's stream", |m| connected_to(m, BLOCK2));
        pty.type_keys(b"z");
        until(&m, "z in the second pane", |m| m.typed_into(BLOCK2) == "z");
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
    assert_eq!(mock.typed_into(BLOCK), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_named_block_stays_until_focus_moves() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        // The session focuses the first pane, but the command line asks for the second.
        let mut pty = Pty::spawn(&m, &["test", "logs"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        // A view change that leaves focus where it was doesn't move us.
        m.set_focus(BLOCK);
        pty.type_keys(b"y");
        until(&m, "y typed", |m| !m.typed().is_empty());
        assert_eq!(m.typed_into(BLOCK2), "y");
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
    assert!(!connected_to(&mock, BLOCK));
}

#[tokio::test(flavor = "multi_thread")]
async fn prefix_question_mark_shows_help_until_a_key_is_pressed() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let screen = blocking(move || {
        let mut pty = Pty::spawn(&m, &["test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        let formats = m.block_calls("format").len();
        pty.type_keys(b"\x02?");
        pty.wait_for("Press any key to close.");
        // Output while the help is up isn't drawn over it.
        m.output(b"HIDDEN");
        std::thread::sleep(Duration::from_millis(200));
        pty.type_keys(b"x");
        until(&m, "a repaint", |m| m.block_calls("format").len() > formats);
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
        pty.screen()
    })
    .await;
    for want in [
        "session test",
        "pane 2: fish: ~/src, focused, in window 2 \"work\"",
        "^B d",
        "detach",
        "^B o",
        "next pane",
        "^B ?",
    ] {
        assert!(
            screen.contains(want),
            "help is missing {want:?}: {screen:?}"
        );
    }
    assert!(!screen.contains("HIDDEN"), "{screen:?}");
    // The key that closed the help wasn't typed.
    assert_eq!(mock.typed(), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_resize_leaves_the_block_alone() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        let mut pty = Pty::spawn(&m, &["--no-resize"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        pty.resize(50, 150);
        std::thread::sleep(Duration::from_millis(300));
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
    assert!(mock.calls("session.own_block").is_empty());
    assert!(mock.block_calls("resize").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn attaching_by_block() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    blocking(move || {
        let mut pty = Pty::spawn(&m, &["test", "shell"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
    })
    .await;
    let resolves = mock.calls("target.resolve");
    assert_eq!(resolves[1]["kinds"], json!(["block"]));
    assert_eq!(resolves[1]["queries"], json!(["shell"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_block_exiting_ends_the_attachment() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn(&m, &["test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        m.output(b"bye\r\n");
        pty.wait_for("bye");
        m.close_data();
        (pty.wait(), pty.screen())
    })
    .await;
    assert!(status.success());
    assert!(
        screen.contains("[the terminal in test ended: 4000 block closed]"),
        "{screen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_block_closing_ends_the_attachment() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn(&m, &["test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        m.emit(
            json!({"type": "session_event", "payload": {"session_id": SESSION,
            "event": {"type": "block_closed", "payload": {"block_id": BLOCK}}}}),
        );
        (pty.wait(), pty.screen())
    })
    .await;
    assert!(status.success());
    assert!(
        screen.contains("[the terminal in test ended: the block was closed]"),
        "{screen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_session_is_an_error() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn(&m, &["nope"], 24, 80);
        (pty.wait(), pty.screen())
    })
    .await;
    assert_eq!(status.code(), Some(1));
    assert!(
        screen.contains("rexa: no session \"nope\": no session matches"),
        "{screen:?}"
    );
    assert!(mock.calls("session.attach").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_server_is_an_error() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn(&m, &["-S", "/nonexistent/rex.sock"], 24, 80);
        (pty.wait(), pty.screen())
    })
    .await;
    assert_eq!(status.code(), Some(1));
    assert!(
        screen.contains("connecting to the Rex server at /nonexistent/rex.sock"),
        "{screen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_block_lists_the_blocks_there_are() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn(&m, &["test", "nope"], 24, 80);
        (pty.wait(), pty.screen())
    })
    .await;
    assert_eq!(status.code(), Some(1));
    for want in [
        "no block \"nope\" in this session",
        "The panes in test:\r\n  window 1\r\n    1\r\n  window 2 \"work\"\r\n    2  fish: ~/src, focused\r\n    3  claude: Fixing the tests\r\n",
    ] {
        assert!(screen.contains(want), "missing {want:?}: {screen:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn attaching_by_number() {
    for args in [vec!["test", "3"], vec!["3"]] {
        let mock = Mock::rex().await;
        let m = mock.clone();
        blocking(move || {
            let mut pty = Pty::spawn(&m, &args, 24, 80);
            pty.wait_for("REPAINTED-SCREEN");
            pty.type_keys(b"\x02d");
            assert!(pty.wait().success());
        })
        .await;
        assert_eq!(mock.calls("data.connect")[0]["block_id"], BLOCK2);
        // The number was looked up in the session's view, not resolved as a name.
        let queried: Vec<_> = mock
            .calls("target.resolve")
            .iter()
            .map(|r| r["queries"][0].clone())
            .collect();
        assert!(!queried.contains(&json!("3")), "{queried:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pane_number_out_of_range_lists_the_panes() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn(&m, &["9"], 24, 80);
        (pty.wait(), pty.screen())
    })
    .await;
    assert_eq!(status.code(), Some(1));
    assert!(
        screen.contains("rexa: no pane 9. The panes in test:"),
        "{screen:?}"
    );
}

/// The fake ssh's log, one line per run.
fn ssh_log(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The local end of the forward an `-O forward -L local:remote` line made.
fn forwarded(log: &[String]) -> std::path::PathBuf {
    let line = log
        .iter()
        .find(|l| l.contains("-O forward"))
        .expect("no forward");
    let spec = line
        .split(" -L ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    spec.split(':').next().unwrap().into()
}

#[tokio::test(flavor = "multi_thread")]
async fn attaching_over_ssh_forwards_the_remote_socket() {
    let mock = Mock::rex().await;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ssh.log");
    let bin = support::fake_ssh(dir.path(), &log, mock.sock());
    let m = mock.clone();
    let env = vec![("PATH", support::path_with(&bin))];
    let screen = blocking(move || {
        let mut pty = Pty::spawn_with(&m, &["-S", "ssh://me@devbox.example", "test"], 24, 80, &env);
        pty.wait_for("REPAINTED-SCREEN");
        pty.type_keys(b"over ssh");
        pty.wait_for("over ssh");
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
        pty.screen()
    })
    .await;
    assert!(
        screen.contains("[detached from test on ssh://me@devbox.example]"),
        "{screen:?}"
    );
    assert_eq!(mock.typed(), "over ssh");

    let log = ssh_log(&log);
    // A master of its own, which may prompt; then status and the forward
    // over it, which don't.
    assert!(
        log[0].contains("-N") && log[0].contains("ControlMaster=yes"),
        "{log:?}"
    );
    assert!(!log[0].contains("BatchMode"), "{log:?}");
    assert!(
        log[1].ends_with("-- ssh://me@devbox.example sh -c 'rex server status --json'"),
        "{log:?}"
    );
    assert!(
        log[2].contains(&format!(":{}", mock.sock().display())),
        "{log:?}"
    );
    for l in &log {
        assert!(
            l.contains("-- ssh://me@devbox.example"),
            "the destination comes after --: {l}"
        );
    }
    // The forwarded socket is gone afterwards.
    assert!(!forwarded(&log).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn attaching_to_a_saved_host_by_name() {
    let mock = Mock::rex().await;
    // This machine's server keeps the hosts; here it's the fake one too.
    mock.put_host(json!({"id": "host:1", "label": "Devbox", "endpoints": ["devbox:7297", "ssh://me@devbox.example"]}));
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ssh.log");
    let bin = support::fake_ssh(dir.path(), &log, mock.sock());
    let m = mock.clone();
    let env = vec![
        ("PATH", support::path_with(&bin)),
        ("REX_SERVER", format!("unix://{}", mock.sock().display())),
    ];
    let screen = blocking(move || {
        let mut pty = Pty::spawn_with(&m, &["-S", "devbox", "test"], 24, 80, &env);
        pty.wait_for("REPAINTED-SCREEN");
        pty.type_keys(b"\x02d");
        assert!(pty.wait().success());
        pty.screen()
    })
    .await;
    // The endpoint rexa can't use is skipped for the ssh one.
    assert!(
        screen.contains("[detached from test on devbox]"),
        "{screen:?}"
    );
    assert!(
        ssh_log(&log)
            .iter()
            .any(|l| l.contains("ssh://me@devbox.example"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_host_names_the_saved_ones() {
    let mock = Mock::rex().await;
    mock.put_host(json!({"id": "host:1", "label": "nas", "endpoints": ["ssh://nas.example"]}));
    let m = mock.clone();
    let env = vec![("REX_SERVER", format!("unix://{}", mock.sock().display()))];
    let (status, screen) = blocking(move || {
        let mut pty = Pty::spawn_with(&m, &["-S", "nope"], 24, 80, &env);
        (pty.wait(), pty.screen())
    })
    .await;
    assert_eq!(status.code(), Some(1));
    assert!(
        screen.contains("no saved host \"nope\"; the saved hosts are nas"),
        "{screen:?}"
    );
}

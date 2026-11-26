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
use support::{BLOCK, Mock, SESSION};

struct Pty {
    child: Child,
    master: File,
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Pty {
    /// Start rexattach on a new pty of the given size, pointed at the fake server.
    fn spawn(mock: &Mock, args: &[&str], rows: u16, cols: u16) -> Pty {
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
                &mut ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };

        let child = Command::new(env!("CARGO_BIN_EXE_rexattach"))
            .args(args)
            .env("REXATTACH_SOCKET", mock.sock())
            .env_remove("COMPLETE")
            .env_remove("REX_SERVER")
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
                "rexattach didn't exit; screen: {:?}",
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

        pty.type_keys(b"\x1c");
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
        pty.type_keys(b"\x1c");
        assert!(pty.wait().success());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_detach_key() {
    let mock = Mock::rex().await;
    let m = mock.clone();
    let screen = blocking(move || {
        let mut pty = Pty::spawn(&m, &["-e", "^Q", "test"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        // Ctrl-\ is just a key now, and is typed into the block.
        pty.type_keys(b"a\x1cb");
        pty.wait_for("a\x1cb");
        pty.type_keys(b"\x11");
        assert!(pty.wait().success());
        pty.screen()
    })
    .await;
    assert!(screen.contains("[detached from test]"));
    assert_eq!(mock.typed(), "a\x1cb");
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
        pty.type_keys(b"\x1c");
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
        let mut pty = Pty::spawn(&m, &["test", "--block", "shell"], 24, 80);
        pty.wait_for("REPAINTED-SCREEN");
        pty.type_keys(b"\x1c");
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
        screen.contains("rexattach: no session \"nope\": no session matches"),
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

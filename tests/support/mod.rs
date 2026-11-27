//! A fake Rex server on a temporary unix socket, speaking the control and
//! data protocols the way rex 0.1.0-snapshot.2671 does. Tests never touch a
//! real server.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

pub const SESSION: &str = "session:00000000-0000-7000-8000-0000000a1b2c";
pub const OTHER_SESSION: &str = "session:00000000-0000-7000-8000-000000999999";
pub const BLOCK: &str = "block:00000000-0000-7000-8000-0000000d3e4f";
/// A second pane, beside `BLOCK` in the same window.
pub const BLOCK2: &str = "block:00000000-0000-7000-8000-0000000f00d2";
pub const TICKET: [u8; 16] = *b"0123456789abcdef";
/// What the fake terminal's `format` returns, split over `format` and one `blob_read`.
pub const SCREEN: (&str, &str) = ("\x1b[HREPAINTED-", "SCREEN");

pub enum Reply {
    Ok(Value),
    Err(&'static str, &'static str),
    /// Close the connection instead of replying.
    Close,
    /// Never reply.
    Ignore,
}

pub type Handler = Arc<dyn Fn(&Mock, &str, &Value) -> Reply + Send + Sync>;

#[derive(Clone)]
pub struct Options {
    /// Send the control welcome; otherwise refuse the connection.
    pub welcome: bool,
    /// Answer the data HELLO with these bytes instead of a welcome.
    pub data_reject: Option<Vec<u8>>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            welcome: true,
            data_reject: None,
        }
    }
}

#[derive(Clone)]
pub struct Mock(Arc<Inner>);

struct Inner {
    sock: PathBuf,
    _dir: tempfile::TempDir,
    handler: Handler,
    options: Options,
    hellos: Mutex<Vec<Value>>,
    requests: Mutex<Vec<(String, Value)>>,
    data_hellos: Mutex<Vec<Vec<u8>>>,
    events: broadcast::Sender<Value>,
    output: broadcast::Sender<Option<Vec<u8>>>,
    /// The block the fake session has focused.
    focus: Mutex<String>,
    /// The fake server's saved hosts.
    hosts: Mutex<Vec<Value>>,
}

impl Mock {
    /// A fake server that behaves like Rex with one session, `test`, holding
    /// one terminal block, `shell`.
    pub async fn rex() -> Mock {
        Mock::start(Arc::new(fake_rex), Options::default()).await
    }

    pub async fn start(handler: Handler, options: Options) -> Mock {
        let dir = tempfile::Builder::new()
            .prefix("rexa")
            .tempdir_in(short_tmp())
            .unwrap();
        let sock = dir.path().join("rex.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let mock = Mock(Arc::new(Inner {
            sock,
            _dir: dir,
            handler,
            options,
            hellos: Mutex::default(),
            requests: Mutex::default(),
            data_hellos: Mutex::default(),
            events: broadcast::channel(64).0,
            output: broadcast::channel(256).0,
            focus: Mutex::new(BLOCK.to_owned()),
            hosts: Mutex::default(),
        }));
        let m = mock.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let m = m.clone();
                tokio::spawn(async move {
                    let _ = m.serve(stream).await;
                });
            }
        });
        mock
    }

    pub fn sock(&self) -> &Path {
        &self.0.sock
    }

    /// The control `hello` messages clients sent.
    pub fn hellos(&self) -> Vec<Value> {
        self.0.hellos.lock().unwrap().clone()
    }

    /// Every control request, as (method, payload).
    pub fn requests(&self) -> Vec<(String, Value)> {
        self.0.requests.lock().unwrap().clone()
    }

    /// The payloads of requests for one method.
    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p)
            .collect()
    }

    /// The args of `block.method` calls for one terminal method.
    pub fn block_calls(&self, method: &str) -> Vec<Value> {
        self.calls("block.method")
            .into_iter()
            .filter(|p| p["method"] == method)
            .map(|p| p["args"].clone())
            .collect()
    }

    /// Everything typed into the terminal, joined.
    pub fn typed(&self) -> String {
        self.block_calls("write")
            .iter()
            .filter_map(|a| a["data"].as_str().map(str::to_owned))
            .collect()
    }

    /// Everything typed into one block, joined.
    pub fn typed_into(&self, block: &str) -> String {
        self.calls("block.method")
            .iter()
            .filter(|p| p["method"] == "write" && p["block_id"] == block)
            .filter_map(|p| p["args"]["data"].as_str().map(str::to_owned))
            .collect()
    }

    /// Save a host, as `hosts.put` would.
    pub fn put_host(&self, host: Value) {
        self.0.hosts.lock().unwrap().push(host);
    }

    pub fn hosts(&self) -> Vec<Value> {
        self.0.hosts.lock().unwrap().clone()
    }

    pub fn focus(&self) -> String {
        self.0.focus.lock().unwrap().clone()
    }

    /// Focus another block, as another client would, and say so.
    pub fn set_focus(&self, block: &str) {
        *self.0.focus.lock().unwrap() = block.to_owned();
        self.emit(
            json!({"type": "session_event", "payload": {"session_id": SESSION,
            "event": {"type": "session_view_changed", "payload": {"revision": 2}}}}),
        );
    }

    /// The fake session's view: a first window, and a second holding the two
    /// panes, which is active.
    pub fn view(&self) -> Value {
        json!({"session_id": SESSION, "label": "test", "active_window_id": "window:1",
        "windows": [
            {"window_id": "window:0", "label": "", "focused_block_id": "block:00000000-0000-7000-8000-000000a0a0a0",
             "layers": [{"blocks": [{"block_id": "block:00000000-0000-7000-8000-000000a0a0a0", "label": ""}]}]},
            {"window_id": "window:1", "label": "work", "focused_block_id": self.focus(),
             "layers": [{"blocks": [{"block_id": BLOCK, "label": "shell"}, {"block_id": BLOCK2, "label": "logs"}]}]},
        ]})
    }

    pub fn data_hellos(&self) -> Vec<Vec<u8>> {
        self.0.data_hellos.lock().unwrap().clone()
    }

    /// Send an event to every control connection.
    pub fn emit(&self, event: Value) {
        let _ = self.0.events.send(event);
    }

    /// Send terminal output to every data connection.
    pub fn output(&self, bytes: &[u8]) {
        let _ = self.0.output.send(Some(bytes.to_vec()));
    }

    /// End every data connection the way a block that exits does.
    pub fn close_data(&self) {
        let _ = self.0.output.send(None);
    }

    /// Wait until `f` holds, or panic after a few seconds.
    pub async fn until(&self, what: &str, f: impl Fn(&Mock) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; requests: {:#?}",
                self.requests()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // The handshake callback must return tungstenite's own (large) error type.
    #[allow(clippy::result_large_err)]
    async fn serve(&self, stream: UnixStream) -> anyhow::Result<()> {
        let path = Arc::new(Mutex::new(String::new()));
        let seen = path.clone();
        let ws = tokio_tungstenite::accept_hdr_async(
            stream,
            move |req: &Request, mut resp: Response| {
                *seen.lock().unwrap() = req.uri().path().to_owned();
                if let Some(p) = req.headers().get("Sec-WebSocket-Protocol") {
                    resp.headers_mut()
                        .insert("Sec-WebSocket-Protocol", p.clone());
                }
                Ok(resp)
            },
        )
        .await?;
        let path = path.lock().unwrap().clone();
        match path.as_str() {
            "/api/control" => self.control(ws).await,
            "/api/data" => self.data(ws).await,
            _ => Ok(()),
        }
    }

    async fn control(&self, mut ws: WebSocketStream<UnixStream>) -> anyhow::Result<()> {
        let Some(Ok(Message::Text(hello))) = ws.next().await else {
            return Ok(());
        };
        self.0
            .hellos
            .lock()
            .unwrap()
            .push(serde_json::from_str(&hello)?);
        if !self.0.options.welcome {
            let refusal =
                json!({"type": "error", "error": {"code": "refused", "message": "not today"}});
            ws.send(Message::Text(refusal.to_string().into())).await?;
            return Ok(());
        }
        let mut events = self.0.events.subscribe();
        let welcome = json!({"type": "welcome", "protocol": "rex.control.v1", "client": {"id": "client:test"}, "api_revision": 24});
        ws.send(Message::Text(welcome.to_string().into())).await?;
        loop {
            tokio::select! {
                m = ws.next() => {
                    let Some(Ok(m)) = m else { break };
                    let Message::Text(text) = m else { continue };
                    let req: Value = serde_json::from_str(&text)?;
                    let method = req["method"].as_str().unwrap_or_default().to_owned();
                    let payload = req["payload"].clone();
                    self.0.requests.lock().unwrap().push((method.clone(), payload.clone()));
                    let reply = match (self.0.handler)(self, &method, &payload) {
                        Reply::Ok(p) => json!({"type": "response", "id": req["id"], "seq": 0, "payload": p}),
                        Reply::Err(code, message) => {
                            json!({"type": "response", "id": req["id"], "error": {"code": code, "message": message}})
                        }
                        Reply::Close => {
                            let _ = ws.close(None).await;
                            break;
                        }
                        Reply::Ignore => continue,
                    };
                    ws.send(Message::Text(reply.to_string().into())).await?;
                }
                e = events.recv() => {
                    if let Ok(e) = e {
                        let ev = json!({"type": "event", "seq": 1, "payload": e});
                        ws.send(Message::Text(ev.to_string().into())).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn data(&self, mut ws: WebSocketStream<UnixStream>) -> anyhow::Result<()> {
        let Some(Ok(Message::Binary(hello))) = ws.next().await else {
            return Ok(());
        };
        self.0.data_hellos.lock().unwrap().push(hello.to_vec());
        if let Some(reject) = &self.0.options.data_reject {
            ws.send(Message::Binary(reject.clone().into())).await?;
            let _ = ws.close(None).await;
            return Ok(());
        }
        let mut output = self.0.output.subscribe();
        let mut welcome = vec![0x81];
        welcome.resize(32, 0);
        ws.send(Message::Binary(welcome.into())).await?;
        ws.send(Message::Binary(
            b"GHOSTSNP\x01\x00\x01\x00fake snapshot".to_vec().into(),
        ))
        .await?;
        loop {
            tokio::select! {
                o = output.recv() => match o {
                    Ok(Some(b)) => ws.send(Message::Binary(b.into())).await?,
                    Ok(None) => {
                        let close = CloseFrame { code: CloseCode::Library(4000), reason: "block closed".into() };
                        let _ = ws.close(Some(close)).await;
                        break;
                    }
                    Err(_) => break,
                },
                m = ws.next() => match m {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                },
            }
        }
        Ok(())
    }
}

/// Unix socket paths are limited to about 100 bytes, and macOS's per-user
/// temporary directory is long; prefer /tmp when it exists.
fn short_tmp() -> PathBuf {
    let tmp = PathBuf::from("/tmp");
    if tmp.is_dir() {
        tmp
    } else {
        std::env::temp_dir()
    }
}

pub fn ticket() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(TICKET)
}

fn session_target(id: &str, label: &str) -> Value {
    json!({"kind": "session", "session_id": id, "label": label})
}

fn block_target() -> Value {
    json!({"kind": "block", "session_id": SESSION, "window_id": "window:1", "block_id": BLOCK, "label": "shell", "where": "window 1"})
}

/// A server with one labelled session, `test`, an unlabelled one, and a
/// terminal block `shell` in `test` that echoes whatever is typed into it.
pub fn fake_rex(m: &Mock, method: &str, p: &Value) -> Reply {
    match method {
        "target.resolve" => {
            let q = p["queries"][0].as_str().unwrap_or_default();
            let res = if p["kinds"][0] == "block" {
                match q {
                    "shell" | "d3e4f" | BLOCK => {
                        json!({"query": q, "status": "resolved", "target": block_target()})
                    }
                    "logs" => {
                        let mut t = block_target();
                        t["block_id"] = json!(BLOCK2);
                        t["label"] = json!("logs");
                        json!({"query": q, "status": "resolved", "target": t})
                    }
                    "elsewhere" => {
                        let mut t = block_target();
                        t["session_id"] = json!(OTHER_SESSION);
                        json!({"query": q, "status": "resolved", "target": t})
                    }
                    _ => json!({"query": q, "status": "not_found", "reason": "no block matches"}),
                }
            } else {
                match q {
                    "" | "test" | "a1b2c" | SESSION => {
                        json!({"query": q, "status": "resolved", "target": session_target(SESSION, "test")})
                    }
                    "t" => json!({"query": q, "status": "ambiguous", "candidates": [
                        session_target(SESSION, "test"), session_target(OTHER_SESSION, "tmp")]}),
                    _ => json!({"query": q, "status": "not_found", "reason": "no session matches"}),
                }
            };
            Reply::Ok(json!({"results": [res]}))
        }
        "target.complete" => {
            let prefix = p["prefix"].as_str().unwrap_or_default().to_lowercase();
            let all = if p["kinds"][0] == "block" {
                if p["scope"]["session"] != SESSION {
                    return Reply::Err("bad_request", "unknown scope");
                }
                vec![
                    json!({"value": "shell", "form": "label", "target": block_target()}),
                    json!({"value": "d3e4f", "form": "id", "target": block_target()}),
                ]
            } else {
                vec![
                    json!({"value": "test", "form": "label", "target": session_target(SESSION, "test")}),
                    json!({"value": "a1b2c", "form": "id", "target": session_target(SESSION, "test")}),
                    json!({"value": "999999", "form": "id", "target": session_target(OTHER_SESSION, "")}),
                ]
            };
            let completions: Vec<Value> = all
                .into_iter()
                .filter(|c| {
                    c["value"]
                        .as_str()
                        .unwrap()
                        .to_lowercase()
                        .starts_with(&prefix)
                })
                .collect();
            Reply::Ok(json!({"completions": completions}))
        }
        "session.attach" => Reply::Ok(json!({"client_id": "client:test", "view": m.view()})),
        "session.view" => Reply::Ok(m.view()),
        "hosts.list" => Reply::Ok(json!({"hosts": m.hosts(), "hash": "h"})),
        "hosts.put" => {
            let mut host = p["host"].clone();
            let mut hosts = m.0.hosts.lock().unwrap();
            if host.get("id").is_none() {
                host["id"] = json!(format!("host:{}", hosts.len() + 1));
            }
            let label = host["label"].as_str().unwrap_or_default().to_lowercase();
            if hosts.iter().any(|h| {
                h["id"] != host["id"]
                    && h["label"].as_str().unwrap_or_default().to_lowercase() == label
            }) {
                return Reply::Err("conflict", "a host already has that label");
            }
            hosts.retain(|h| h["id"] != host["id"]);
            hosts.push(host.clone());
            Reply::Ok(json!({"host": host, "hash": "h"}))
        }
        "hosts.remove" => {
            m.0.hosts.lock().unwrap().retain(|h| h["id"] != p["id"]);
            Reply::Ok(json!({"hash": "h"}))
        }
        "session.list" => Reply::Ok(json!({"sessions": [
            {"session_id": SESSION, "label": "test"},
            {"session_id": OTHER_SESSION, "label": ""},
        ]})),
        "session.focus_next_pane" => {
            m.set_focus(if m.focus() == BLOCK { BLOCK2 } else { BLOCK });
            Reply::Ok(json!({"revision": 2}))
        }
        "session.own_block" | "session.disown_block" => Reply::Ok(json!({"blocks": []})),
        "data.connect" => Reply::Ok(json!({"ticket": ticket(), "expires_in_ms": 60000})),
        "block.method" => {
            if p["block_id"] != BLOCK && p["block_id"] != BLOCK2 {
                return Reply::Err("not_found", "no such block");
            }
            match p["method"].as_str().unwrap_or_default() {
                "resize" => Reply::Ok(json!({})),
                "process" if p["block_id"] == BLOCK => {
                    Reply::Ok(json!({"foreground": {"name": "fish", "argv0": "-fish"}}))
                }
                "process" => Reply::Ok(json!({"foreground": {"name": "2.1.0", "argv0": "claude"}})),
                "title" if p["block_id"] == BLOCK => Reply::Ok(json!({"title": "~/src"})),
                "title" => Reply::Ok(json!({"title": "Fixing the tests"})),
                "format" => Reply::Ok(json!({"content": SCREEN.0, "id": 7})),
                "blob_read" if p["args"]["id"] == 7 => {
                    Reply::Ok(json!({"id": 7, "data": SCREEN.1, "total": 18, "eof": true}))
                }
                "write" => {
                    m.output(p["args"]["data"].as_str().unwrap_or_default().as_bytes());
                    Reply::Ok(json!({}))
                }
                _ => Reply::Err("not_found", "no such method"),
            }
        }
        _ => Reply::Err("not_found", "unknown method"),
    }
}

/// A fake `ssh` for tests, in a directory to put first on PATH. It logs its
/// arguments to `log`, answers `rex server status` with `rex_sock`, stands in
/// for a master connection with a plain file at its ControlPath, and
/// "forwards" a socket by symlinking it.
pub fn fake_ssh(dir: &Path, log: &Path, rex_sock: &Path) -> PathBuf {
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> '{log}'
cp=""; op=""; fwd=""; master=no; bg=no; prev=""; last=""
for a in "$@"; do
  case "$prev" in
    -o) case "$a" in ControlPath=*) cp="${{a#ControlPath=}}";; ControlMaster=yes) master=yes;; esac;;
    -O) op="$a";;
    -L) fwd="$a";;
  esac
  [ "$a" = -f ] && bg=yes
  prev="$a"; last="$a"
done
case "$op" in
  check) [ -e "$cp" ] && exit 0; exit 255;;
  forward) ln -sf "${{fwd#*:}}" "${{fwd%%:*}}"; exit 0;;
  cancel|exit) exit 0;;
esac
if [ "$master" = yes ]; then
  : > "$cp"
  [ "$bg" = yes ] && exit 0
  while :; do sleep 1; done
fi
case "$last" in
  *"rex server status --json"*) printf '{{"endpoint":"unix://%s"}}\n' '{sock}'; exit 0;;
esac
exit 255
"#,
        log = log.display(),
        sock = rex_sock.display(),
    );
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ssh = bin.join("ssh");
    std::fs::write(&ssh, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// PATH with `dir` first.
pub fn path_with(dir: &Path) -> String {
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// Remove the fake ssh's stand-ins for shared masters, which are plain files
/// where real ones are sockets.
pub fn clean_fake_masters() {
    // SAFETY: getuid can't fail.
    let uid = unsafe { libc::getuid() };
    let dir = PathBuf::from(format!("/tmp/rexa-{uid}"));
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

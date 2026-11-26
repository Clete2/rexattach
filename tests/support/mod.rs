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
}

impl Mock {
    /// A fake server that behaves like Rex with one session, `test`, holding
    /// one terminal block, `shell`.
    pub async fn rex() -> Mock {
        Mock::start(Arc::new(fake_rex), Options::default()).await
    }

    pub async fn start(handler: Handler, options: Options) -> Mock {
        let dir = tempfile::Builder::new()
            .prefix("rexattach")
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
        "session.attach" => Reply::Ok(json!({"client_id": "client:test", "view": {
        "session_id": SESSION, "label": "test", "active_window_id": "window:1",
        "windows": [
            {"window_id": "window:0", "focused_block_id": "block:not-this-one"},
            {"window_id": "window:1", "focused_block_id": BLOCK},
        ]}})),
        "session.own_block" => {
            Reply::Ok(json!({"blocks": [{"block_id": BLOCK, "owner": "client:test"}]}))
        }
        "data.connect" => Reply::Ok(json!({"ticket": ticket(), "expires_in_ms": 60000})),
        "block.method" => {
            if p["block_id"] != BLOCK {
                return Reply::Err("not_found", "no such block");
            }
            match p["method"].as_str().unwrap_or_default() {
                "resize" => Reply::Ok(json!({})),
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

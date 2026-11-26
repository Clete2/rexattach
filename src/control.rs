//! The Rex control connection: JSON requests and events over a WebSocket at
//! `/api/control`, subprotocol `rex.control.v1`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::ws;

pub const API_REVISION: u64 = 24;

/// Calls waiting for a reply. `open` turns false, under the same lock, when
/// the reader stops: a call made after that fails at once instead of waiting
/// for a reply nothing will deliver.
#[derive(Default)]
struct Waiting {
    open: bool,
    calls: HashMap<String, oneshot::Sender<Value>>,
}

type Pending = Arc<Mutex<Waiting>>;

pub struct Control {
    out: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next_id: AtomicU64,
}

impl Control {
    /// Connect, say hello, and wait for the server's welcome. Server events
    /// (the `payload` of each `{"type":"event"}` message) arrive on the returned
    /// receiver, which closes when the connection does.
    pub async fn connect(sock: &Path) -> Result<(Arc<Control>, mpsc::UnboundedReceiver<Value>)> {
        let mut conn = ws::connect(sock, "/api/control", "rex.control.v1").await?;

        let hello = json!({
            "type": "hello",
            "client": {
                "kind": "cli",
                "platform": "macos",
                "name": "rexattach",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "api_revision": API_REVISION,
        });
        conn.send(Message::Text(hello.to_string().into())).await?;

        loop {
            let msg = conn
                .next()
                .await
                .ok_or_else(|| anyhow!("server closed before welcome"))??;
            let Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(&text)?;
            match v["type"].as_str() {
                Some("welcome") => break,
                _ => bail!("server refused the connection: {text}"),
            }
        }

        let (mut sink, mut stream) = conn.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Value>();
        let pending: Pending = Arc::new(Mutex::new(Waiting {
            open: true,
            calls: HashMap::new(),
        }));

        // Writer: outgoing requests plus a keepalive ping.
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(20));
            tick.tick().await;
            loop {
                let msg = tokio::select! {
                    m = out_rx.recv() => match m { Some(m) => m, None => break },
                    _ = tick.tick() => Message::Ping(Vec::new().into()),
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        // Reader: route responses to their callers and events to `ev_tx`.
        let pend = pending.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if v["type"] == "event" {
                    let _ = ev_tx.send(v["payload"].clone());
                } else if let Some(id) = v["id"].as_str()
                    && let Some(tx) = pend.lock().unwrap().calls.remove(id)
                {
                    let _ = tx.send(v);
                }
            }
            // Dropping the senders fails every call still waiting.
            let mut w = pend.lock().unwrap();
            w.open = false;
            w.calls.clear();
        });

        let ctl = Arc::new(Control {
            out: out_tx,
            pending,
            next_id: AtomicU64::new(1),
        });
        Ok((ctl, ev_rx))
    }

    /// Call a server method and return its payload.
    pub async fn call(&self, method: &str, payload: Value) -> Result<Value> {
        let id = format!("rexattach-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut w = self.pending.lock().unwrap();
            if !w.open {
                bail!("{method}: connection to the Rex server is closed");
            }
            w.calls.insert(id.clone(), tx);
        }
        let req = json!({"type": "request", "id": id, "method": method, "payload": payload});
        self.out
            .send(Message::Text(req.to_string().into()))
            .map_err(|_| anyhow!("connection to the Rex server is closed"))?;
        let resp = rx
            .await
            .map_err(|_| anyhow!("connection to the Rex server closed during {method}"))?;
        if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
            let code = err["code"].as_str().unwrap_or("error");
            let message = err["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| err.to_string());
            bail!("{method}: {code}: {message}");
        }
        if resp["type"] != "response" {
            bail!("{method}: unexpected reply: {resp}");
        }
        Ok(resp["payload"].clone())
    }

    /// Call a method of a block, such as a terminal's `write` or `format`.
    pub async fn block_method(
        &self,
        session: &str,
        block: &str,
        method: &str,
        args: Value,
    ) -> Result<Value> {
        self.call(
            "block.method",
            json!({"session_id": session, "block_id": block, "method": method, "args": args}),
        )
        .await
        .with_context(|| format!("terminal {method}"))
    }

    /// Queue a request without waiting for the reply.
    pub fn send_nowait(&self, method: &str, payload: Value) {
        let id = format!("rexattach-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let req = json!({"type": "request", "id": id, "method": method, "payload": payload});
        let _ = self.out.send(Message::Text(req.to_string().into()));
    }
}

//! The terminal data stream: `/api/data`, subprotocol `rex.data.terminal.v1`.
//!
//! Nothing here is documented by Rex; it was read off the wire (rex
//! 0.1.0-snapshot.2671, API revision 24):
//!
//! * The client opens with a binary HELLO: opcode `0x01` followed by the
//!   16-byte ticket from `data.connect`, base64url-decoded.
//! * The server answers with a binary WELCOME (opcode `0x81`, 32 bytes) or a
//!   REJECT.
//! * Next comes one `GHOSTSNP...` frame, a libghostty snapshot of the
//!   terminal, which this client doesn't decode (it repaints from `format`
//!   instead).
//! * Every frame after that is the program's raw output, VT bytes as written to
//!   the pty.

use std::path::Path;

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::ws;

const SUBPROTOCOL: &str = "rex.data.terminal.v1";
const OP_HELLO: u8 = 0x01;
const OP_WELCOME: u8 = 0x81;
const SNAPSHOT_MAGIC: &[u8] = b"GHOSTSNP";

#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// The server sent a fresh snapshot: the screen should be repainted.
    Snapshot,
    /// Raw terminal output.
    Output(Vec<u8>),
    /// The stream ended, with the server's reason if it gave one.
    Closed(String),
}

pub const fn subprotocol() -> &'static str {
    SUBPROTOCOL
}

/// Open the data stream with a ticket from `data.connect` and forward its
/// frames to the returned receiver.
pub async fn open(sock: &Path, ticket: &str) -> Result<mpsc::UnboundedReceiver<Frame>> {
    let hello = hello(ticket)?;
    let mut conn = ws::connect(sock, "/api/data", SUBPROTOCOL).await?;
    conn.send(Message::Binary(hello.into())).await?;

    loop {
        match conn
            .next()
            .await
            .ok_or_else(|| anyhow!("data stream closed during handshake"))??
        {
            Message::Binary(b) if b.first() == Some(&OP_WELCOME) => break,
            Message::Binary(b) => bail!("data stream rejected: {}", hex(&b)),
            Message::Text(t) => bail!("data stream rejected: {t}"),
            Message::Close(c) => bail!("data stream closed during handshake: {c:?}"),
            _ => continue,
        }
    }

    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let reason = loop {
            let next = tokio::select! {
                n = conn.next() => n,
                // Dropping the receiver, as switching blocks does, closes the stream.
                _ = tx.closed() => return,
            };
            match next {
                Some(Ok(Message::Binary(b))) => {
                    if tx.send(classify(b.into())).is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Close(c))) => {
                    break c
                        .map(|c| format!("{} {}", u16::from(c.code), c.reason))
                        .unwrap_or_default();
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => break e.to_string(),
                None => break String::new(),
            }
        };
        let _ = tx.send(Frame::Closed(reason));
    });
    Ok(rx)
}

/// The HELLO that opens a data connection: the opcode, then the ticket's bytes.
pub fn hello(ticket: &str) -> Result<Vec<u8>> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(ticket.trim_end_matches('='))
        .map_err(|e| anyhow!("bad data ticket {ticket:?}: {e}"))?;
    let mut hello = Vec::with_capacity(1 + bytes.len());
    hello.push(OP_HELLO);
    hello.extend_from_slice(&bytes);
    Ok(hello)
}

/// What a frame after the handshake is.
pub fn classify(b: Vec<u8>) -> Frame {
    if b.starts_with(SNAPSHOT_MAGIC) {
        Frame::Snapshot
    } else {
        Frame::Output(b)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .take(32)
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_is_the_opcode_then_the_ticket_bytes() {
        // The example ticket from `rex api describe data.connect`.
        let h = hello("AAECAwQFBgcICQoLDA0ODw").unwrap();
        assert_eq!(h[0], 0x01);
        assert_eq!(&h[1..], (0u8..16).collect::<Vec<_>>());
    }

    #[test]
    fn hello_accepts_padded_tickets() {
        assert_eq!(hello("AAECAw==").unwrap(), vec![1, 0, 1, 2, 3]);
        assert_eq!(hello("AAECAw").unwrap(), vec![1, 0, 1, 2, 3]);
    }

    #[test]
    fn hello_rejects_a_bad_ticket() {
        assert!(hello("not base64!").is_err());
    }

    #[test]
    fn snapshots_are_told_apart_from_output() {
        assert_eq!(classify(b"GHOSTSNP\x01\x00\x01".to_vec()), Frame::Snapshot);
        assert_eq!(
            classify(b"\x1b[Hhello".to_vec()),
            Frame::Output(b"\x1b[Hhello".to_vec())
        );
        assert_eq!(
            classify(b"GHOST".to_vec()),
            Frame::Output(b"GHOST".to_vec())
        );
        assert_eq!(classify(Vec::new()), Frame::Output(Vec::new()));
    }
}

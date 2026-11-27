//! The control and data protocols against a fake server.

mod support;

use std::sync::Arc;
use std::time::Duration;

use rexattach::complete::{self, Candidate};
use rexattach::control::Control;
use rexattach::data::{self, Frame};
use rexattach::{attach, target};
use serde_json::json;
use support::{BLOCK, Mock, Options, Reply, SESSION};

async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Frame>) -> Frame {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out")
        .expect("stream ended")
}

#[tokio::test]
async fn hello_identifies_the_client() {
    let mock = Mock::rex().await;
    let (_ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    let hello = &mock.hellos()[0];
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["client"]["name"], "rexa");
    assert_eq!(hello["client"]["kind"], "cli");
    assert_eq!(hello["api_revision"], 24);
}

#[tokio::test]
async fn call_returns_the_payload() {
    let mock = Mock::start(
        Arc::new(|_, method, payload| match method {
            "echo" => Reply::Ok(json!({"got": payload})),
            _ => Reply::Err("not_found", "unknown method"),
        }),
        Options::default(),
    )
    .await;
    let (ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    assert_eq!(
        ctl.call("echo", json!({"a": 1})).await.unwrap(),
        json!({"got": {"a": 1}})
    );
    assert_eq!(mock.requests(), vec![("echo".to_owned(), json!({"a": 1}))]);
}

#[tokio::test]
async fn concurrent_calls_get_their_own_replies() {
    let mock = Mock::start(Arc::new(|_, _, p| Reply::Ok(p.clone())), Options::default()).await;
    let (ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    let calls = (0..50).map(|i| {
        let ctl = ctl.clone();
        tokio::spawn(async move { (i, ctl.call("echo", json!({"i": i})).await.unwrap()) })
    });
    for c in calls {
        let (i, got) = c.await.unwrap();
        assert_eq!(got, json!({"i": i}));
    }
}

#[tokio::test]
async fn server_errors_become_errors() {
    let mock = Mock::rex().await;
    let (ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    let err = ctl
        .call("no.such.method", json!({}))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "no.such.method: not_found: unknown method");
}

#[tokio::test]
async fn a_refused_connection_is_an_error() {
    let mock = Mock::start(
        Arc::new(|_, _, _| Reply::Ignore),
        Options {
            welcome: false,
            ..Options::default()
        },
    )
    .await;
    let err = Control::connect(mock.sock())
        .await
        .err()
        .expect("connect should fail")
        .to_string();
    assert!(err.contains("refused"), "{err}");
}

#[tokio::test]
async fn a_missing_server_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = Control::connect(&dir.path().join("none.sock"))
        .await
        .err()
        .expect("connect should fail");
    assert!(
        format!("{err:#}").contains("connecting to the Rex server"),
        "{err:#}"
    );
}

#[tokio::test]
async fn a_call_fails_when_the_connection_drops() {
    let mock = Mock::start(Arc::new(|_, _, _| Reply::Close), Options::default()).await;
    let (ctl, mut ev) = Control::connect(mock.sock()).await.unwrap();
    let err = ctl
        .call("anything", json!({}))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("closed"), "{err}");
    // The event stream ends too, which is how the attach loop notices.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), ev.recv())
            .await
            .unwrap()
            .is_none()
    );
    // Later calls fail at once instead of hanging.
    assert!(ctl.call("anything", json!({})).await.is_err());
}

#[tokio::test]
async fn events_are_delivered() {
    let mock = Mock::rex().await;
    let (_ctl, mut ev) = Control::connect(mock.sock()).await.unwrap();
    let event = json!({"type": "session_event", "payload": {"session_id": SESSION, "event": {"type": "block_closed", "payload": {"block_id": BLOCK}}}});
    mock.emit(event.clone());
    let got = tokio::time::timeout(Duration::from_secs(5), ev.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, event);
    assert_eq!(
        target::ends_attachment(&got, SESSION, BLOCK),
        Some("the block was closed")
    );
}

#[tokio::test]
async fn send_nowait_still_reaches_the_server() {
    let mock = Mock::rex().await;
    let (ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    ctl.send_nowait("block.method", json!({"session_id": SESSION, "block_id": BLOCK, "method": "resize", "args": {"columns": 5, "rows": 6}}));
    mock.until("the resize", |m| !m.block_calls("resize").is_empty())
        .await;
    assert_eq!(
        mock.block_calls("resize"),
        vec![json!({"columns": 5, "rows": 6})]
    );
}

#[tokio::test]
async fn data_stream_handshake_and_frames() {
    let mock = Mock::rex().await;
    let mut frames = data::open(mock.sock(), &support::ticket()).await.unwrap();
    let mut hello = vec![0x01];
    hello.extend_from_slice(&support::TICKET);
    assert_eq!(mock.data_hellos(), vec![hello]);

    assert_eq!(next(&mut frames).await, Frame::Snapshot);
    mock.output(b"\x1b[31mred\x1b[0m");
    assert_eq!(
        next(&mut frames).await,
        Frame::Output(b"\x1b[31mred\x1b[0m".to_vec())
    );
    mock.output(&[0xff, 0x00, 0x1b]);
    assert_eq!(
        next(&mut frames).await,
        Frame::Output(vec![0xff, 0x00, 0x1b])
    );
    mock.close_data();
    assert_eq!(
        next(&mut frames).await,
        Frame::Closed("4000 block closed".into())
    );
}

#[tokio::test]
async fn a_rejected_data_stream_is_an_error() {
    let opts = Options {
        data_reject: Some(vec![0x82, 0x01]),
        ..Options::default()
    };
    let mock = Mock::start(Arc::new(support::fake_rex), opts).await;
    let err = data::open(mock.sock(), &support::ticket())
        .await
        .expect_err("open should fail")
        .to_string();
    assert_eq!(err, "data stream rejected: 82 01");
}

#[tokio::test]
async fn sessions_resolve_by_label_id_and_default() {
    let mock = Mock::rex().await;
    let (ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    for q in ["", "test", "a1b2c", SESSION] {
        assert_eq!(
            target::resolve_session(&ctl, q).await.unwrap(),
            (SESSION.into(), "test".into()),
            "{q:?}"
        );
    }
    let err = target::resolve_session(&ctl, "t")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "session \"t\" matches several: test, tmp");
    let err = target::resolve_session(&ctl, "nope")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "no session \"nope\": no session matches");
}

#[tokio::test]
async fn blocks_resolve_within_the_session() {
    let mock = Mock::rex().await;
    let (ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    assert_eq!(
        target::resolve_block(&ctl, SESSION, "shell", &json!({}))
            .await
            .unwrap(),
        BLOCK
    );
    assert_eq!(
        mock.calls("target.resolve")[0]["context"]["session_id"],
        SESSION
    );
    let err = target::resolve_block(&ctl, SESSION, "elsewhere", &json!({}))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "block \"elsewhere\" is in another session");
    assert!(
        target::resolve_block(&ctl, SESSION, "nope", &mock.view())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn format_reads_every_part_of_a_large_result() {
    let mock = Mock::rex().await;
    let (ctl, _ev) = Control::connect(mock.sock()).await.unwrap();
    let screen = attach::format_vt(&ctl, SESSION, BLOCK).await.unwrap();
    assert_eq!(
        screen,
        format!("{}{}", support::SCREEN.0, support::SCREEN.1)
    );
    let read = &mock.block_calls("blob_read")[0];
    assert_eq!(read["id"], 7);
    assert_eq!(read["offset"], support::SCREEN.0.len());
}

#[tokio::test]
async fn session_completion() {
    let mock = Mock::rex().await;
    let all = complete::session_candidates(mock.sock(), "").await.unwrap();
    assert_eq!(
        all,
        vec![
            Candidate {
                value: "test".into(),
                help: String::new()
            },
            Candidate {
                value: "999999".into(),
                help: String::new()
            },
        ]
    );
    let some = complete::session_candidates(mock.sock(), "TE")
        .await
        .unwrap();
    assert_eq!(
        some.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
        ["test"]
    );
    assert!(
        complete::session_candidates(mock.sock(), "zzz")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn block_completion_is_scoped_to_the_session() {
    let mock = Mock::rex().await;
    let got = complete::block_candidates(mock.sock(), Some("test"), "2")
        .await
        .unwrap();
    assert_eq!(
        got,
        vec![Candidate {
            value: "2".into(),
            help: "fish: ~/src, focused; window 2 \"work\"".into()
        }]
    );
    assert_eq!(mock.calls("session.attach")[0]["session_id"], SESSION);
    // With no session typed yet, the default session's blocks.
    let got = complete::block_candidates(mock.sock(), None, "")
        .await
        .unwrap();
    assert_eq!(got.len(), 3);
    assert!(
        complete::block_candidates(mock.sock(), Some("nope"), "")
            .await
            .is_err()
    );
}

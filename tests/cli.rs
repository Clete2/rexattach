//! The binary's command line and shell completion.

mod support;

use std::process::{Command, Output, Stdio};

use support::Mock;

const BIN: &str = env!("CARGO_BIN_EXE_rexattach");

fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .stdin(Stdio::null())
        .env_remove("COMPLETE")
        .env_remove("REXATTACH_SOCKET")
        .env_remove("REX_SERVER");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// Run the binary off the async runtime, so the fake server keeps answering.
async fn run_async(args: Vec<String>, env: Vec<(String, String)>) -> Output {
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        run(&args, &env)
    })
    .await
    .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Completion lines that aren't options. With nothing typed yet, clap offers
/// the options as well as the values.
fn values(o: &Output) -> Vec<String> {
    stdout(o)
        .lines()
        .filter(|l| !l.starts_with('-'))
        .map(str::to_owned)
        .collect()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn help_describes_every_option_and_completion_setup() {
    let o = run(&["--help"], &[]);
    assert!(o.status.success());
    let help = stdout(&o);
    for want in [
        "[SESSION]",
        "--block",
        "--detach-key",
        "--no-resize",
        "--socket",
        "REXATTACH_SOCKET",
        "COMPLETE=fish rexattach | source",
    ] {
        assert!(help.contains(want), "help is missing {want:?}:\n{help}");
    }
}

#[test]
fn version() {
    let o = run(&["--version"], &[]);
    assert!(o.status.success());
    assert_eq!(
        stdout(&o).trim(),
        format!("rexattach {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn a_bad_detach_key_is_a_usage_error() {
    let o = run(&["-e", "x"], &[]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("caret notation"), "{}", stderr(&o));
}

#[test]
fn an_unknown_option_is_a_usage_error() {
    let o = run(&["--frobnicate"], &[]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn it_needs_a_terminal() {
    let o = run(&[], &[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        stderr(&o).trim(),
        "rexattach: stdin and stdout must be a terminal"
    );
}

#[test]
fn completion_registration_scripts() {
    for (shell, want) in [
        (
            "fish",
            "complete --keep-order --exclusive --command rexattach",
        ),
        ("zsh", "compdef"),
        ("bash", "complete"),
    ] {
        let o = run(&[], &[("COMPLETE", shell)]);
        assert!(o.status.success(), "{shell}: {}", stderr(&o));
        let script = stdout(&o);
        assert!(
            script.contains(want),
            "{shell} script is missing {want:?}:\n{script}"
        );
    }
}

#[test]
fn options_complete_without_a_server() {
    let o = run(
        &["--", "rexattach", "--"],
        &[
            ("COMPLETE", "fish"),
            ("REXATTACH_SOCKET", "/nonexistent/rex.sock"),
        ],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    for want in [
        "--block",
        "--detach-key",
        "--no-resize",
        "--socket",
        "--help",
    ] {
        assert!(
            out.lines().any(|l| l.starts_with(want)),
            "missing {want:?}:\n{out}"
        );
    }
}

#[test]
fn sessions_complete_to_nothing_when_the_server_is_down() {
    let o = run(
        &["--", "rexattach", ""],
        &[
            ("COMPLETE", "fish"),
            ("REXATTACH_SOCKET", "/nonexistent/rex.sock"),
        ],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(values(&o).is_empty(), "{}", stdout(&o));
}

fn completion_env(mock: &Mock) -> Vec<(String, String)> {
    vec![
        ("COMPLETE".into(), "fish".into()),
        ("REXATTACH_SOCKET".into(), mock.sock().display().to_string()),
    ]
}

fn words(s: &str) -> Vec<String> {
    std::iter::once("--".to_owned())
        .chain(s.split(' ').map(str::to_owned))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_complete_from_the_server() {
    let mock = Mock::rex().await;
    let o = run_async(words("rexattach "), completion_env(&mock)).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(values(&o), ["test", "999999"]);

    let o = run_async(words("rexattach te"), completion_env(&mock)).await;
    assert_eq!(stdout(&o).lines().collect::<Vec<_>>(), ["test"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_complete_in_the_session_typed() {
    let mock = Mock::rex().await;
    let o = run_async(words("rexattach test -b "), completion_env(&mock)).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o).lines().collect::<Vec<_>>(), ["shell\twindow 1"]);
    let resolved: Vec<_> = mock
        .calls("target.resolve")
        .iter()
        .map(|p| p["queries"][0].clone())
        .collect();
    assert_eq!(resolved, ["test"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_socket_on_the_command_line_is_used_for_completion() {
    let mock = Mock::rex().await;
    let line = format!("rexattach -S {} ", mock.sock().display());
    let env = vec![("COMPLETE".to_owned(), "fish".to_owned())];
    let o = run_async(words(&line), env).await;
    assert_eq!(values(&o), ["test", "999999"]);
}

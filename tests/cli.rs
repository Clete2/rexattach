//! The binary's command line and shell completion.

mod support;

use std::process::{Command, Output, Stdio};

use support::Mock;

const BIN: &str = env!("CARGO_BIN_EXE_rexa");

fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .stdin(Stdio::null())
        .env_remove("COMPLETE")
        .env_remove("REXA_SERVER")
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
        "[BLOCK]",
        "--prefix",
        "--no-resize",
        "--server",
        "REXA_SERVER",
        "COMPLETE=fish rexa | source",
        "source <(COMPLETE=zsh rexa)",
        "eval \"$(COMPLETE=bash rexa)\"",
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
        format!("rexa {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn a_bad_prefix_is_a_usage_error() {
    let o = run(&["-p", "x"], &[]);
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
        "rexa: stdin and stdout must be a terminal"
    );
}

#[test]
fn completion_registration_scripts() {
    for (shell, want) in [
        ("fish", "complete --keep-order --exclusive --command rexa"),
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
        &["--", "rexa", "--"],
        &[
            ("COMPLETE", "fish"),
            ("REXA_SERVER", "/nonexistent/rex.sock"),
        ],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    for want in ["--prefix", "--no-resize", "--server", "--help"] {
        assert!(
            out.lines().any(|l| l.starts_with(want)),
            "missing {want:?}:\n{out}"
        );
    }
}

#[test]
fn sessions_complete_to_nothing_when_the_server_is_down() {
    let o = run(
        &["--", "rexa", ""],
        &[
            ("COMPLETE", "fish"),
            ("REXA_SERVER", "/nonexistent/rex.sock"),
        ],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(values(&o), ["hosts\tList, add or remove saved hosts"]);
}

fn completion_env(mock: &Mock) -> Vec<(String, String)> {
    vec![
        ("COMPLETE".into(), "fish".into()),
        ("REXA_SERVER".into(), mock.sock().display().to_string()),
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
    let o = run_async(words("rexa "), completion_env(&mock)).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        values(&o),
        [
            "hosts\tList, add or remove saved hosts",
            "test",
            "999999",
            "1\twindow 1",
            "2\tfish: ~/src, focused; window 2 \"work\"",
            "3\tclaude: Fixing the tests; window 2 \"work\""
        ]
    );

    let o = run_async(words("rexa te"), completion_env(&mock)).await;
    assert_eq!(stdout(&o).lines().collect::<Vec<_>>(), ["test"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_complete_in_the_session_typed() {
    let mock = Mock::rex().await;
    let o = run_async(words("rexa test "), completion_env(&mock)).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        values(&o),
        [
            "1\twindow 1",
            "2\tfish: ~/src, focused; window 2 \"work\"",
            "3\tclaude: Fixing the tests; window 2 \"work\""
        ]
    );
    let resolved: Vec<_> = mock
        .calls("target.resolve")
        .iter()
        .map(|p| p["queries"][0].clone())
        .collect();
    assert_eq!(resolved, ["test"]);

    let o = run_async(words("rexa test 3"), completion_env(&mock)).await;
    assert_eq!(
        values(&o),
        ["3\tclaude: Fixing the tests; window 2 \"work\""]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn help_lists_the_sessions_and_blocks_on_the_server() {
    let mock = Mock::rex().await;
    let env = vec![("REXA_SERVER".to_owned(), mock.sock().display().to_string())];
    let o = run_async(vec!["--help".into()], env).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let help = stdout(&o);
    let listing = help.split("On the server now:\n").nth(1).expect(&help);
    assert_eq!(
        listing.trim_end(),
        "  test  (default)\n    window 1\n      1\n    window 2 \"work\"\n      2  fish: ~/src, focused\n      3  claude: Fixing the tests\n  999999\n    window 1\n      1\n    window 2 \"work\"\n      2  fish: ~/src, focused\n      3  claude: Fixing the tests"
    );
}

#[test]
fn help_without_a_server_still_works() {
    let o = run(&["--help"], &[("REXA_SERVER", "/nonexistent/rex.sock")]);
    assert!(o.status.success());
    assert!(!stdout(&o).contains("On the server now"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_on_the_command_line_is_used_for_completion() {
    let mock = Mock::rex().await;
    let line = format!("rexa -S {} ", mock.sock().display());
    let env = vec![("COMPLETE".to_owned(), "fish".to_owned())];
    let o = run_async(words(&line), env).await;
    assert_eq!(
        values(&o),
        [
            "hosts\tList, add or remove saved hosts",
            "test",
            "999999",
            "1\twindow 1",
            "2\tfish: ~/src, focused; window 2 \"work\"",
            "3\tclaude: Fixing the tests; window 2 \"work\""
        ]
    );
}

/// zsh passes the whole line and the cursor's word index, and reads back
/// `value:description` lines.
#[tokio::test(flavor = "multi_thread")]
async fn zsh_completion() {
    let mock = Mock::rex().await;
    let mut env = completion_env(&mock);
    env[0].1 = "zsh".into();
    env.push(("_CLAP_IFS".into(), "\n".into()));
    env.push(("_CLAP_COMPLETE_INDEX".into(), "2".into()));
    let o = run_async(words("rexa test"), env.clone()).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let panes: Vec<_> = values(&o)
        .into_iter()
        .filter(|l| !l.starts_with('-'))
        .collect();
    assert_eq!(
        panes,
        [
            "1:window 1",
            "2:fish: ~/src, focused; window 2 \"work\"",
            "3:claude: Fixing the tests; window 2 \"work\""
        ]
    );
    // With the cursor on the session, the words after it don't count.
    env[3].1 = "1".into();
    let o = run_async(words("rexa te test"), env).await;
    assert!(values(&o).iter().any(|l| l == "test"), "{}", stdout(&o));
}

/// bash passes the whole line and the cursor's word index, and reads back
/// bare values.
#[tokio::test(flavor = "multi_thread")]
async fn bash_completion() {
    let mock = Mock::rex().await;
    let mut env = completion_env(&mock);
    env[0].1 = "bash".into();
    env.push(("_CLAP_IFS".into(), "\n".into()));
    env.push(("_CLAP_COMPLETE_INDEX".into(), "2".into()));
    let o = run_async(words("rexa test 3"), env).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o).lines().collect::<Vec<_>>(), ["3"]);
}

fn home(mock: &Mock) -> Vec<(String, String)> {
    vec![(
        "REX_SERVER".into(),
        format!("unix://{}", mock.sock().display()),
    )]
}

fn args(s: &str) -> Vec<String> {
    s.split(' ').map(str::to_owned).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_are_added_listed_and_removed() {
    let mock = Mock::rex().await;
    let o = run_async(args("hosts"), home(&mock)).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).contains("No saved hosts"), "{}", stdout(&o));

    let o = run_async(
        args("hosts add devbox ssh://me@devbox.example ssh://me@devbox.lan"),
        home(&mock),
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        stdout(&o).trim(),
        "Saved devbox. Attach with: rexa -S devbox"
    );
    let saved = mock.hosts();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0]["endpoints"],
        serde_json::json!(["ssh://me@devbox.example", "ssh://me@devbox.lan"])
    );
    assert_eq!(saved[0]["added_from"], "rexa");

    // Saving it again changes it in place, keeping its ID.
    let o = run_async(
        args("hosts add DevBox ssh://me@devbox.example"),
        home(&mock),
    )
    .await;
    assert!(stdout(&o).starts_with("Changed DevBox."), "{}", stdout(&o));
    assert_eq!(mock.hosts().len(), 1);
    assert_eq!(mock.hosts()[0]["id"], saved[0]["id"]);

    let o = run_async(args("hosts ls"), home(&mock)).await;
    assert_eq!(
        stdout(&o),
        "NAME    ENDPOINTS\nDevBox  ssh://me@devbox.example\n"
    );

    let o = run_async(args("hosts rm devbox"), home(&mock)).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o).trim(), "Removed DevBox.");
    assert!(mock.hosts().is_empty());

    let o = run_async(args("hosts rm devbox"), home(&mock)).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("no saved host \"devbox\""),
        "{}",
        stderr(&o)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_need_addresses() {
    let mock = Mock::rex().await;
    for bad in ["hosts add devbox devbox", "hosts add devbox /tmp/x.sock"] {
        let o = run_async(args(bad), home(&mock)).await;
        assert_eq!(o.status.code(), Some(1), "{bad}");
    }
    assert!(mock.hosts().is_empty());
    // An address only Rex can use is saved, with a note.
    let o = run_async(args("hosts add devbox devbox.example:7297"), home(&mock)).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stdout(&o).contains("only Rex can use devbox.example:7297"),
        "{}",
        stdout(&o)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_hosts_complete_after_dash_s() {
    let mock = Mock::rex().await;
    mock.put_host(serde_json::json!({"id": "host:1", "label": "devbox", "endpoints": ["ssh://me@devbox.example"]}));
    let mut env = completion_env(&mock);
    env.extend(home(&mock));
    let o = run_async(words("rexa -S "), env.clone()).await;
    assert_eq!(values(&o), ["devbox\tssh://me@devbox.example"]);
    let o = run_async(words("rexa hosts rm d"), env).await;
    assert_eq!(values(&o), ["devbox\tssh://me@devbox.example"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn completion_over_ssh_never_prompts() {
    let mock = Mock::rex().await;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ssh.log");
    let bin = support::fake_ssh(dir.path(), &log, mock.sock());
    let env = vec![
        ("COMPLETE".to_owned(), "fish".to_owned()),
        ("PATH".to_owned(), support::path_with(&bin)),
    ];
    let o = run_async(words("rexa -S ssh://me@completion.example test "), env).await;
    support::clean_fake_masters();
    assert_eq!(values(&o).len(), 3, "{}\n{}", stdout(&o), stderr(&o));
    let log = std::fs::read_to_string(&log).unwrap();
    for line in log.lines() {
        assert!(line.contains("BatchMode=yes"), "{line}");
    }
    // A shared master, started in the background so it can linger.
    assert!(
        log.contains("-f -N -o ControlMaster=yes -o ControlPersist=60"),
        "{log}"
    );
}

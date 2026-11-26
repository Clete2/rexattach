//! Command-line arguments.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueHint};
use clap_complete::engine::ArgValueCompleter;

use crate::complete;
use crate::keys::DetachKey;

const AFTER_HELP: &str = "\
Tab completion (session and block names come from the running server):
  fish  add to ~/.config/fish/config.fish:  COMPLETE=fish rexattach | source
  zsh   add to ~/.zshrc:                    source <(COMPLETE=zsh rexattach)
  bash  add to ~/.bashrc:                   source <(COMPLETE=bash rexattach)";

/// Attach this terminal to a Rex session, like `tmux attach`.
///
/// The block's output is drawn by this terminal and your keys are typed into
/// it. While attached, this client owns the block, so it takes this window's
/// size; ownership goes back when you detach.
#[derive(Parser, Debug)]
#[command(version, after_help = AFTER_HELP)]
pub struct Args {
    /// Session to attach to: its label, ID, or the end of its ID [default: the
    /// server's default session]
    #[arg(add = ArgValueCompleter::new(complete::sessions))]
    pub session: Option<String>,

    /// Block to attach to, by label or ID [default: the focused block of the
    /// session's active window]
    #[arg(short, long, add = ArgValueCompleter::new(complete::blocks))]
    pub block: Option<String>,

    /// Key that detaches, in caret notation, such as ^Q
    #[arg(short = 'e', long, value_name = "KEY", default_value = "^\\", value_parser = DetachKey::parse)]
    pub detach_key: DetachKey,

    /// Don't take ownership of the block, so it keeps the size another client set
    #[arg(long)]
    pub no_resize: bool,

    /// The Rex server's unix socket [default: from REX_SERVER, else the local
    /// server's: ~/Library/Application Support/rex/server.sock on macOS,
    /// $XDG_RUNTIME_DIR/rex/server.sock elsewhere]
    #[arg(short = 'S', long, value_name = "PATH", env = SOCKET_ENV, value_hint = ValueHint::FilePath)]
    pub socket: Option<PathBuf>,
}

pub const SOCKET_ENV: &str = "REXATTACH_SOCKET";

/// The variable `rex` itself reads to choose a server. Rex sets it in its own
/// terminals, naming the server they belong to.
pub const REX_SERVER_ENV: &str = "REX_SERVER";

/// The socket to use, chosen the way `rex` chooses: the one given (by
/// `--socket` or `REXATTACH_SOCKET`), else `REX_SERVER`, else the local
/// server's default.
pub fn socket_path(given: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = given {
        return Ok(p);
    }
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let rex_server = var(REX_SERVER_ENV).map(|v| v.to_string_lossy().into_owned());
    // SAFETY: getuid can't fail.
    let uid = unsafe { libc::getuid() };
    let env = Env {
        macos: cfg!(target_os = "macos"),
        home: var("HOME").map(PathBuf::from),
        xdg_runtime_dir: var("XDG_RUNTIME_DIR").map(PathBuf::from),
        uid,
    };
    resolve_socket(rex_server.as_deref(), &env)
}

/// What the default socket depends on.
#[derive(Debug, Clone)]
pub struct Env {
    pub macos: bool,
    pub home: Option<PathBuf>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub uid: u32,
}

pub fn resolve_socket(rex_server: Option<&str>, env: &Env) -> Result<PathBuf> {
    if let Some(s) = rex_server {
        return unix_endpoint(s);
    }
    if env.macos {
        let home = env.home.as_ref().context("HOME is not set")?;
        return Ok(home.join("Library/Application Support/rex/server.sock"));
    }
    Ok(match &env.xdg_runtime_dir {
        Some(dir) => dir.join("rex/server.sock"),
        None => PathBuf::from(format!("/run/user/{}/rex/server.sock", env.uid)),
    })
}

/// The socket a Rex server endpoint names: `unix:///path` (percent-encoded,
/// as `rex whoami` prints it) or a bare absolute path. Anything else is a
/// network address or a host label, which rexattach can't reach.
pub fn unix_endpoint(endpoint: &str) -> Result<PathBuf> {
    if let Some(path) = endpoint.strip_prefix("unix://") {
        let path = percent_decode(path)
            .with_context(|| format!("{REX_SERVER_ENV}={endpoint:?} is malformed"))?;
        if !path.starts_with('/') {
            bail!("{REX_SERVER_ENV}={endpoint:?} is malformed: the socket path must be absolute");
        }
        return Ok(PathBuf::from(path));
    }
    if endpoint.starts_with('/') {
        return Ok(PathBuf::from(endpoint));
    }
    bail!(
        "{REX_SERVER_ENV}={endpoint:?} isn't a unix socket; rexattach reaches only a server \
         on this machine, through its socket. Unset {REX_SERVER_ENV} or choose one with --socket"
    )
}

fn percent_decode(s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok());
            let byte = hex
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .context("bad %-escape")?;
            out.push(byte);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("not UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(std::iter::once("rexattach").chain(args.iter().copied()))
    }

    #[test]
    fn command_definition_is_valid() {
        Args::command().debug_assert();
    }

    #[test]
    fn defaults() {
        let a = parse(&[]).unwrap();
        assert_eq!(a.session, None);
        assert_eq!(a.block, None);
        assert_eq!(a.detach_key, DetachKey::parse("^\\").unwrap());
        assert!(!a.no_resize);
    }

    #[test]
    fn every_option() {
        let a = parse(&[
            "work",
            "-b",
            "logs",
            "-e",
            "^q",
            "--no-resize",
            "-S",
            "/x.sock",
        ])
        .unwrap();
        assert_eq!(a.session.as_deref(), Some("work"));
        assert_eq!(a.block.as_deref(), Some("logs"));
        assert_eq!(a.detach_key.byte(), 0x11);
        assert!(a.no_resize);
        assert_eq!(a.socket, Some(PathBuf::from("/x.sock")));
    }

    #[test]
    fn long_forms() {
        let a = parse(&["--block=logs", "--detach-key=^Q", "--socket=/y.sock"]).unwrap();
        assert_eq!(a.block.as_deref(), Some("logs"));
        assert_eq!(a.detach_key.byte(), 0x11);
        assert_eq!(a.socket, Some(PathBuf::from("/y.sock")));
    }

    #[test]
    fn bad_detach_key_is_a_usage_error() {
        let err = parse(&["-e", "q"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("caret notation"), "{err}");
    }

    #[test]
    fn only_one_session() {
        assert!(parse(&["a", "b"]).is_err());
    }

    #[test]
    fn explicit_socket_wins() {
        assert_eq!(socket_path(Some("/s".into())).unwrap(), PathBuf::from("/s"));
    }

    fn env(macos: bool) -> Env {
        Env {
            macos,
            home: Some("/Users/someone".into()),
            xdg_runtime_dir: Some("/run/user/1000".into()),
            uid: 1000,
        }
    }

    #[test]
    fn macos_default() {
        assert_eq!(
            resolve_socket(None, &env(true)).unwrap(),
            PathBuf::from("/Users/someone/Library/Application Support/rex/server.sock")
        );
        let no_home = Env {
            home: None,
            ..env(true)
        };
        assert!(resolve_socket(None, &no_home).is_err());
    }

    #[test]
    fn linux_default() {
        assert_eq!(
            resolve_socket(None, &env(false)).unwrap(),
            PathBuf::from("/run/user/1000/rex/server.sock")
        );
        let no_xdg = Env {
            xdg_runtime_dir: None,
            uid: 501,
            ..env(false)
        };
        assert_eq!(
            resolve_socket(None, &no_xdg).unwrap(),
            PathBuf::from("/run/user/501/rex/server.sock")
        );
    }

    #[test]
    fn rex_server_takes_precedence_over_the_default() {
        let endpoint = "unix:///Users/someone/Library/Application%20Support/rex/server.sock";
        assert_eq!(
            resolve_socket(Some(endpoint), &env(true)).unwrap(),
            PathBuf::from("/Users/someone/Library/Application Support/rex/server.sock")
        );
        assert_eq!(
            resolve_socket(Some("/var/rex/r.sock"), &env(false)).unwrap(),
            PathBuf::from("/var/rex/r.sock")
        );
    }

    #[test]
    fn rex_server_must_be_a_local_socket() {
        for remote in [
            "127.0.0.1:7297",
            "devbox",
            "https://devbox:7297",
            "unix://relative/x.sock",
            "unix:///bad%zzescape",
        ] {
            let err = resolve_socket(Some(remote), &env(true)).unwrap_err();
            assert!(
                format!("{err:#}").contains("REX_SERVER"),
                "{remote}: {err:#}"
            );
        }
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("/a%20b/%2Fc").unwrap(), "/a b//c");
        assert_eq!(percent_decode("/plain").unwrap(), "/plain");
        assert!(percent_decode("/x%2").is_err());
        assert!(percent_decode("/x%ff").is_err());
    }
}

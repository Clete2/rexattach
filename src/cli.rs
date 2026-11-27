//! Command-line arguments, and choosing the server they name.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use clap_complete::engine::ArgValueCompleter;

use crate::complete;
use crate::keys::Prefix;

const AFTER_HELP: &str = "\
Tab completion (session and pane names come from the running server):
  zsh   add to ~/.zshrc, after compinit:  source <(COMPLETE=zsh rexa)
  bash  add to ~/.bashrc:                 eval \"$(COMPLETE=bash rexa)\"
  fish  add to ~/.config/fish/config.fish: COMPLETE=fish rexa | source";

/// Attach this terminal to a Rex session, like `tmux attach`.
///
/// The session's focused pane is drawn full screen and your keys are typed
/// into it. Keys work as in tmux, after the prefix (Ctrl-b): d detaches, ?
/// shows help, o and the arrows move between panes, n, p and 1-9 between
/// windows. The shown pane takes this window's size; ownership goes back when
/// you move on or detach.
#[derive(Parser, Debug)]
#[command(
    name = "rexa",
    version,
    after_help = AFTER_HELP,
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true
)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Session to attach to: its label, ID, or the end of its ID [default: the
    /// server's default session]. A lone number is a pane of the default
    /// session
    #[arg(add = ArgValueCompleter::new(complete::sessions))]
    pub session: Option<String>,

    /// Pane to attach to: its number, label or ID [default: the session's
    /// focused pane]. `--help` lists the panes there are
    #[arg(add = ArgValueCompleter::new(complete::blocks))]
    pub block: Option<String>,

    /// Prefix key, in caret notation, such as ^A. As in tmux, prefix d
    /// detaches and prefix prefix types the prefix key itself
    #[arg(short, long, value_name = "KEY", default_value = "^B", value_parser = Prefix::parse)]
    pub prefix: Prefix,

    /// Don't take ownership of the block, so it keeps the size another client set
    #[arg(long)]
    pub no_resize: bool,

    /// The server: a saved host's name (see `rexa hosts`), an
    /// `ssh://[user@]host[:port]` address, or a unix socket [default: from
    /// REX_SERVER, else this machine's server]
    #[arg(
        short = 'S',
        long,
        value_name = "SERVER",
        env = SERVER_ENV,
        add = ArgValueCompleter::new(complete::hosts)
    )]
    pub server: Option<String>,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum Command {
    /// List, add or remove saved hosts
    ///
    /// Saved hosts are other machines' Rex servers, reached by name with -S.
    /// They're the same hosts `rex hosts` and the Rex app use, kept by this
    /// machine's Rex server.
    Hosts {
        #[command(subcommand)]
        action: Option<HostsAction>,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum HostsAction {
    /// List the saved hosts
    #[command(visible_alias = "ls")]
    List,
    /// Save a host under a name, reached at each endpoint in turn
    Add {
        /// The name to reach it by, as in `rexa -S NAME`
        label: String,
        /// Where it is, such as ssh://you@devbox
        #[arg(required = true, value_name = "ENDPOINT")]
        endpoints: Vec<String>,
    },
    /// Forget a saved host
    #[command(visible_alias = "rm")]
    Remove {
        /// The host's name
        #[arg(add = ArgValueCompleter::new(complete::host_labels))]
        label: String,
    },
}

pub const SERVER_ENV: &str = "REXA_SERVER";

/// The variable `rex` itself reads to choose a server. Rex sets it in its own
/// terminals, naming the server they belong to.
pub const REX_SERVER_ENV: &str = "REX_SERVER";

/// A server to connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Server {
    /// A unix socket on this machine.
    Unix(PathBuf),
    /// A Rex server over ssh, reached by forwarding its socket: an
    /// `ssh://[user@]host[:port]` destination.
    Ssh(String),
    /// A saved host, by its label.
    Host(String),
}

impl Server {
    /// Parse a server as `-S` and `rex -S` take it.
    pub fn parse(s: &str) -> Result<Server> {
        if let Some(path) = s.strip_prefix("unix://") {
            let path = percent_decode(path).with_context(|| format!("{s:?} is malformed"))?;
            if !path.starts_with('/') {
                bail!("{s:?} is malformed: the socket path must be absolute");
            }
            return Ok(Server::Unix(PathBuf::from(path)));
        }
        if s.starts_with('/') {
            return Ok(Server::Unix(PathBuf::from(s)));
        }
        if let Some(rest) = s.strip_prefix("ssh://") {
            let host = rest.rsplit('@').next().unwrap_or_default();
            if host.is_empty() || host.starts_with('-') || rest.contains(['/', ' ']) {
                bail!("{s:?} is malformed; use ssh://[user@]host[:port]");
            }
            return Ok(Server::Ssh(s.to_owned()));
        }
        if s.contains("://") || s.contains(':') || s.is_empty() {
            bail!(
                "rexa can't reach {s:?}; it reaches a Rex server through a unix socket, \
                 over ssh:// or by a saved host's name"
            );
        }
        Ok(Server::Host(s.to_owned()))
    }

    /// Whether reaching it may mean a network round trip.
    pub fn is_remote(&self) -> bool {
        !matches!(self, Server::Unix(_))
    }
}

/// The server to use, chosen the way `rex` chooses: the one given (by
/// `--server` or `REXA_SERVER`), else `REX_SERVER`, else this
/// machine's.
pub fn server(given: Option<&str>) -> Result<Server> {
    if let Some(s) = given.filter(|s| !s.is_empty()) {
        return Server::parse(s);
    }
    let env = Env::current();
    if let Some(s) = &env.rex_server {
        return Server::parse(s).with_context(|| format!("in {REX_SERVER_ENV}"));
    }
    local_socket(&env).map(Server::Unix)
}

/// This machine's server, which keeps the saved hosts: `REX_SERVER` when it
/// names a socket here, else the usual socket.
pub fn home_socket() -> Result<PathBuf> {
    let env = Env::current();
    if let Some(Ok(Server::Unix(p))) = env.rex_server.as_deref().map(Server::parse) {
        return Ok(p);
    }
    local_socket(&env)
}

/// What the default server depends on.
#[derive(Debug, Clone)]
pub struct Env {
    pub macos: bool,
    pub home: Option<PathBuf>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub uid: u32,
    pub rex_server: Option<String>,
}

impl Env {
    fn current() -> Env {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        Env {
            macos: cfg!(target_os = "macos"),
            home: var("HOME").map(PathBuf::from),
            xdg_runtime_dir: var("XDG_RUNTIME_DIR").map(PathBuf::from),
            // SAFETY: getuid can't fail.
            uid: unsafe { libc::getuid() },
            rex_server: var(REX_SERVER_ENV).map(|v| v.to_string_lossy().into_owned()),
        }
    }
}

/// This machine's server's usual socket.
pub fn local_socket(env: &Env) -> Result<PathBuf> {
    if env.macos {
        let home = env.home.as_ref().context("HOME is not set")?;
        return Ok(home.join("Library/Application Support/rex/server.sock"));
    }
    Ok(match &env.xdg_runtime_dir {
        Some(dir) => dir.join("rex/server.sock"),
        None => PathBuf::from(format!("/run/user/{}/rex/server.sock", env.uid)),
    })
}

/// The socket a `unix://` endpoint names, as `rex server status` prints it.
pub fn unix_endpoint(endpoint: &str) -> Result<PathBuf> {
    match Server::parse(endpoint)? {
        Server::Unix(p) => Ok(p),
        _ => bail!("{endpoint:?} isn't a unix socket"),
    }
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
        Args::try_parse_from(std::iter::once("rexa").chain(args.iter().copied()))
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
        assert_eq!(a.command, None);
        assert_eq!(a.prefix, Prefix::parse("^B").unwrap());
        assert!(!a.no_resize);
    }

    #[test]
    fn every_option() {
        let a = parse(&["work", "logs", "-p", "^a", "--no-resize", "-S", "/x.sock"]).unwrap();
        assert_eq!(a.session.as_deref(), Some("work"));
        assert_eq!(a.block.as_deref(), Some("logs"));
        assert_eq!(a.prefix.byte(), 0x01);
        assert!(a.no_resize);
        assert_eq!(a.server.as_deref(), Some("/x.sock"));
    }

    #[test]
    fn long_forms() {
        let a = parse(&["--prefix=^A", "--server=devbox", "work", "logs"]).unwrap();
        assert_eq!(a.block.as_deref(), Some("logs"));
        assert_eq!(a.prefix.byte(), 0x01);
        assert_eq!(a.server.as_deref(), Some("devbox"));
    }

    #[test]
    fn options_go_anywhere_and_there_is_no_block_option() {
        let a = parse(&["work", "--no-resize", "logs"]).unwrap();
        assert_eq!(
            (a.session.as_deref(), a.block.as_deref()),
            (Some("work"), Some("logs"))
        );
        assert!(parse(&["--block", "logs"]).is_err());
        assert!(parse(&["-b", "logs"]).is_err());
        assert!(parse(&["a", "b", "c"]).is_err());
    }

    #[test]
    fn hosts_commands() {
        let hosts = |action| Some(Command::Hosts { action });
        assert_eq!(parse(&["hosts"]).unwrap().command, hosts(None));
        assert_eq!(
            parse(&["hosts", "ls"]).unwrap().command,
            hosts(Some(HostsAction::List))
        );
        assert_eq!(
            parse(&[
                "hosts",
                "add",
                "devbox",
                "ssh://me@devbox",
                "ssh://me@devbox.lan"
            ])
            .unwrap()
            .command,
            hosts(Some(HostsAction::Add {
                label: "devbox".into(),
                endpoints: vec!["ssh://me@devbox".into(), "ssh://me@devbox.lan".into()],
            }))
        );
        assert!(parse(&["hosts", "add", "devbox"]).is_err());
        assert_eq!(
            parse(&["hosts", "rm", "devbox"]).unwrap().command,
            hosts(Some(HostsAction::Remove {
                label: "devbox".into()
            }))
        );
        // A session called `hosts` can still be attached to, after `--`.
        let a = parse(&["--", "hosts"]).unwrap();
        assert_eq!((a.command, a.session.as_deref()), (None, Some("hosts")));
    }

    #[test]
    fn bad_prefix_is_a_usage_error() {
        let err = parse(&["-p", "q"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("caret notation"), "{err}");
    }

    #[test]
    fn servers() {
        let p = |s| Server::parse(s).unwrap();
        assert_eq!(
            p("unix:///Users/someone/Library/Application%20Support/rex/server.sock"),
            Server::Unix("/Users/someone/Library/Application Support/rex/server.sock".into())
        );
        assert_eq!(p("/var/rex/r.sock"), Server::Unix("/var/rex/r.sock".into()));
        assert_eq!(
            p("ssh://me@devbox.example"),
            Server::Ssh("ssh://me@devbox.example".into())
        );
        assert_eq!(
            p("ssh://devbox:2222"),
            Server::Ssh("ssh://devbox:2222".into())
        );
        assert_eq!(p("devbox"), Server::Host("devbox".into()));
        assert!(!p("/x").is_remote());
        assert!(p("devbox").is_remote());
    }

    #[test]
    fn servers_rexa_cant_reach() {
        for bad in [
            "",
            "127.0.0.1:7297",
            "https://devbox:7297",
            "unix://relative/x.sock",
            "unix:///bad%zzescape",
            "ssh://",
            "ssh://me@",
            "ssh://-oProxyCommand=x",
            "ssh://devbox/path",
        ] {
            assert!(Server::parse(bad).is_err(), "{bad:?}");
        }
    }

    fn env(macos: bool) -> Env {
        Env {
            macos,
            home: Some("/Users/someone".into()),
            xdg_runtime_dir: Some("/run/user/1000".into()),
            uid: 1000,
            rex_server: None,
        }
    }

    #[test]
    fn macos_default() {
        assert_eq!(
            local_socket(&env(true)).unwrap(),
            PathBuf::from("/Users/someone/Library/Application Support/rex/server.sock")
        );
        let no_home = Env {
            home: None,
            ..env(true)
        };
        assert!(local_socket(&no_home).is_err());
    }

    #[test]
    fn linux_default() {
        assert_eq!(
            local_socket(&env(false)).unwrap(),
            PathBuf::from("/run/user/1000/rex/server.sock")
        );
        let no_xdg = Env {
            xdg_runtime_dir: None,
            uid: 501,
            ..env(false)
        };
        assert_eq!(
            local_socket(&no_xdg).unwrap(),
            PathBuf::from("/run/user/501/rex/server.sock")
        );
    }

    #[test]
    fn given_server_wins() {
        assert_eq!(server(Some("/s")).unwrap(), Server::Unix("/s".into()));
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("/a%20b/%2Fc").unwrap(), "/a b//c");
        assert_eq!(percent_decode("/plain").unwrap(), "/plain");
        assert!(percent_decode("/x%2").is_err());
        assert!(percent_decode("/x%ff").is_err());
    }
}

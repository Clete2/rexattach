//! Reaching a server: through its unix socket, or over ssh by forwarding the
//! remote server's socket to one here, as `rex -S ssh://...` does.
//!
//! For ssh, rexa runs `ssh` itself, so `~/.ssh/config`, keys, agents and
//! known hosts all work as usual:
//!
//! 1. A master connection (`ControlMaster`). This is where ssh asks for a
//!    password or passphrase, if it needs one.
//! 2. `rex server status --json` on the remote machine, over that
//!    connection, which says where the remote server's socket is.
//! 3. `ssh -O forward -L local:remote`, which forwards that socket to one in
//!    a private directory here, over the same connection.
//!
//! An attachment keeps its own master for as long as it lasts. Tab
//! completion shares one that lingers for a minute (`ControlPersist`), so
//! pressing Tab again doesn't connect again, and it never asks for anything
//! (`BatchMode`).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::process::{Child, Command};

use crate::cli::{self, Server};
use crate::control::Control;

/// What the connection is for, which decides how ssh may behave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// A person is waiting at a terminal: ssh may ask for a password.
    Attach,
    /// Tab completion or a listing: ssh must not ask anything.
    Quiet,
}

/// A way to the server: its socket here, and the ssh tunnel behind it if
/// there is one. The tunnel closes when this is dropped.
pub struct Link {
    pub sock: PathBuf,
    /// What to call the server in messages.
    pub name: String,
    _tunnel: Option<Tunnel>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link").field("sock", &self.sock).finish()
    }
}

/// Reach a server.
pub async fn open(server: &Server, how: Use) -> Result<Link> {
    match server {
        Server::Unix(p) => Ok(Link {
            sock: p.clone(),
            name: "this machine".into(),
            _tunnel: None,
        }),
        Server::Ssh(dest) => {
            let tunnel = Tunnel::open(dest, how).await?;
            Ok(Link {
                sock: tunnel.local.clone(),
                name: dest.clone(),
                _tunnel: Some(tunnel),
            })
        }
        Server::Host(label) => open_host(label, how).await,
    }
}

/// Reach a saved host, trying its endpoints in order.
async fn open_host(label: &str, how: Use) -> Result<Link> {
    let hosts = saved_hosts()
        .await
        .with_context(|| format!("looking up the host {label:?} on this machine's Rex server"))?;
    let host = find_host(&hosts, label)?;
    let mut failures = Vec::new();
    for endpoint in host["endpoints"].as_array().into_iter().flatten() {
        let Some(endpoint) = endpoint.as_str() else {
            continue;
        };
        let attempt = match Server::parse(endpoint) {
            Ok(Server::Unix(p)) if !p.exists() => Err(anyhow!("no socket here")),
            Ok(s @ (Server::Unix(_) | Server::Ssh(_))) => Box::pin(open(&s, how)).await,
            Ok(Server::Host(_)) => Err(anyhow!("an endpoint can't be another host")),
            Err(e) => Err(e),
        };
        match attempt {
            Ok(mut link) => {
                link.name = label.to_owned();
                return Ok(link);
            }
            Err(e) => failures.push(format!("  {endpoint}: {e:#}")),
        }
    }
    if failures.is_empty() {
        bail!("the host {label:?} has no endpoints");
    }
    bail!(
        "couldn't reach the host {label:?}:\n{}",
        failures.join("\n")
    )
}

/// The saved host with this label, ignoring case.
pub fn find_host<'a>(hosts: &'a [Value], label: &str) -> Result<&'a Value> {
    hosts
        .iter()
        .find(|h| {
            h["label"]
                .as_str()
                .is_some_and(|l| l.eq_ignore_ascii_case(label))
        })
        .ok_or_else(|| {
            let known: Vec<&str> = hosts.iter().filter_map(|h| h["label"].as_str()).collect();
            if known.is_empty() {
                anyhow!(
                    "no saved host {label:?}. Save one with: rexa hosts add {label} ssh://user@machine"
                )
            } else {
                anyhow!(
                    "no saved host {label:?}; the saved hosts are {}",
                    known.join(", ")
                )
            }
        })
}

/// The hosts this machine's Rex server keeps.
pub async fn saved_hosts() -> Result<Vec<Value>> {
    let (ctl, _events) = Control::connect(&cli::home_socket()?).await?;
    let r = ctl.call("hosts.list", json!({})).await?;
    Ok(r["hosts"].as_array().cloned().unwrap_or_default())
}

/// An ssh connection with the remote server's socket forwarded here.
struct Tunnel {
    dest: String,
    control: PathBuf,
    local: PathBuf,
    remote: PathBuf,
    /// The master connection, when this tunnel has its own.
    master: Option<Child>,
}

static NEXT: AtomicU32 = AtomicU32::new(0);

impl Tunnel {
    async fn open(dest: &str, how: Use) -> Result<Tunnel> {
        let dir = private_dir()?;
        let pid = std::process::id();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let (control, master) = match how {
            Use::Attach => {
                let control = dir.join(format!("m{pid}-{n}"));
                let master = start_master(dest, &control).await?;
                (control, Some(master))
            }
            Use::Quiet => {
                let control = dir.join(format!("c{}", short_hash(dest)));
                ensure_shared_master(dest, &control).await?;
                (control, None)
            }
        };
        let mut tunnel = Tunnel {
            dest: dest.to_owned(),
            local: dir.join(format!("s{pid}-{n}.sock")),
            control,
            remote: PathBuf::new(),
            master,
        };
        tunnel.remote = remote_socket(dest, &tunnel.control, how).await?;
        let forward = ssh_args(&tunnel.control, how)
            .into_iter()
            .chain(["-O".into(), "forward".into(), "-L".into()])
            .chain([format!(
                "{}:{}",
                tunnel.local.display(),
                tunnel.remote.display()
            )])
            .chain(["--".into(), dest.to_owned()]);
        let out = Command::new("ssh")
            .args(forward)
            .stdin(Stdio::null())
            .output()
            .await
            .context("running ssh")?;
        if !out.status.success() {
            bail!(
                "ssh couldn't forward the Rex server's socket from {dest}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(tunnel)
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        match &mut self.master {
            Some(master) => {
                let _ = master.start_kill();
                let _ = std::fs::remove_file(&self.control);
            }
            None => {
                // Take the forward back off the shared master.
                let _ = std::process::Command::new("ssh")
                    .args(ssh_args(&self.control, Use::Quiet))
                    .args(["-O", "cancel", "-L"])
                    .arg(format!(
                        "{}:{}",
                        self.local.display(),
                        self.remote.display()
                    ))
                    .args(["--", &self.dest])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        let _ = std::fs::remove_file(&self.local);
    }
}

/// The options every ssh command here shares.
fn ssh_args(control: &Path, how: Use) -> Vec<String> {
    let mut args: Vec<String> = [
        "-T",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ForwardX11=no",
        "-o",
        "StreamLocalBindUnlink=yes",
        "-o",
        "StreamLocalBindMask=0177",
    ]
    .map(String::from)
    .into();
    args.push("-o".into());
    args.push(format!("ControlPath={}", control.display()));
    if how == Use::Quiet {
        args.extend(["-o", "BatchMode=yes"].map(String::from));
    }
    args
}

/// Make sure a shared master is up for quiet use, starting one that stays a
/// minute after its last use if there's none. It's started on its own, with
/// nothing connected to it, since a lingering master holds on to whatever
/// output its starter gave it.
async fn ensure_shared_master(dest: &str, control: &Path) -> Result<()> {
    let check = Command::new("ssh")
        .args(ssh_args(control, Use::Quiet))
        .args(["-O", "check", "--", dest])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("running ssh")?;
    if check.success() {
        return Ok(());
    }
    let started = Command::new("ssh")
        .args(ssh_args(control, Use::Quiet))
        .args([
            "-f",
            "-N",
            "-o",
            "ControlMaster=yes",
            "-o",
            "ControlPersist=60",
        ])
        .args(["--", dest])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("running ssh")?;
    if !started.success() || !control.exists() {
        bail!("ssh to {dest} failed without asking (it may need a password)");
    }
    Ok(())
}

/// Start a master connection of our own, and wait until it's up. Its prompts,
/// if any, go to this terminal.
async fn start_master(dest: &str, control: &Path) -> Result<Child> {
    let mut master = Command::new("ssh")
        .args(ssh_args(control, Use::Attach))
        .args(["-N", "-o", "ControlMaster=yes", "-o", "ControlPersist=no"])
        .args(["--", dest])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("running ssh")?;
    loop {
        if control.exists() {
            return Ok(master);
        }
        if let Some(status) = master.try_wait()? {
            bail!("ssh to {dest} failed ({status})");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Ask the remote machine where its Rex server's socket is.
async fn remote_socket(dest: &str, control: &Path, how: Use) -> Result<PathBuf> {
    let out = Command::new("ssh")
        .args(ssh_args(control, how))
        .args(["--", dest, "sh -c 'rex server status --json'"])
        .stdin(Stdio::null())
        .output()
        .await
        .context("running ssh")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        if out.status.code() == Some(127) || stderr.contains("not found") {
            bail!("rex isn't installed on {dest}, or isn't on the PATH ssh commands get there");
        }
        if out.status.code() == Some(255) {
            bail!("ssh to {dest} failed: {}", stderr.trim());
        }
        bail!(
            "no Rex server is running on {dest}: {}",
            first_line(&stderr, &out.stdout)
        );
    }
    let status: Value = serde_json::from_slice(&out.stdout)
        .with_context(|| format!("reading `rex server status` from {dest}"))?;
    remote_endpoint(&status).with_context(|| format!("the Rex server on {dest}"))
}

/// The socket in a `rex server status --json`.
pub fn remote_endpoint(status: &Value) -> Result<PathBuf> {
    let endpoint = status["endpoint"]
        .as_str()
        .context("server status names no endpoint")?;
    cli::unix_endpoint(endpoint)
}

fn first_line(stderr: &str, stdout: &[u8]) -> String {
    let text = if stderr.trim().is_empty() {
        String::from_utf8_lossy(stdout).into_owned()
    } else {
        stderr.to_owned()
    };
    text.lines().next().unwrap_or("no reply").trim().to_owned()
}

/// A directory only this user can use, short enough for socket paths.
fn private_dir() -> Result<PathBuf> {
    // SAFETY: getuid can't fail.
    let uid = unsafe { libc::getuid() };
    let dir = PathBuf::from(format!("/tmp/rexa-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    check_private(&dir, uid)?;
    Ok(dir)
}

/// Refuse a directory someone else could have made or could get into.
fn check_private(dir: &Path, uid: u32) -> Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.permissions().mode() & 0o077 != 0 {
        bail!(
            "{} isn't a private directory of yours; remove it and try again",
            dir.display()
        );
    }
    Ok(())
}

fn short_hash(s: &str) -> String {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_ssh_never_asks() {
        let a = ssh_args(Path::new("/tmp/rexa-1/c"), Use::Quiet);
        let joined = a.join(" ");
        for want in [
            "BatchMode=yes",
            "ControlPath=/tmp/rexa-1/c",
            "StreamLocalBindMask=0177",
            "ForwardAgent=no",
        ] {
            assert!(joined.contains(want), "{want}: {joined}");
        }
        let a = ssh_args(Path::new("/c"), Use::Attach).join(" ");
        assert!(!a.contains("BatchMode"), "{a}");
    }

    #[test]
    fn the_remote_socket_comes_from_server_status() {
        let status = json!({"endpoint": "unix:///run/user/1000/rex/server.sock", "pid": 1});
        assert_eq!(
            remote_endpoint(&status).unwrap(),
            PathBuf::from("/run/user/1000/rex/server.sock")
        );
        assert!(remote_endpoint(&json!({})).is_err());
        assert!(remote_endpoint(&json!({"endpoint": "devbox:7297"})).is_err());
    }

    #[test]
    fn hosts_are_found_by_label_ignoring_case() {
        let hosts = vec![
            json!({"id": "host:1", "label": "Devbox", "endpoints": ["ssh://me@devbox"]}),
            json!({"id": "host:2", "label": "nas", "endpoints": ["ssh://nas"]}),
        ];
        assert_eq!(find_host(&hosts, "devbox").unwrap()["id"], "host:1");
        let err = find_host(&hosts, "nope").unwrap_err().to_string();
        assert!(err.contains("Devbox, nas"), "{err}");
        let err = find_host(&[], "nope").unwrap_err().to_string();
        assert!(err.contains("rexa hosts add nope"), "{err}");
    }

    #[test]
    fn a_private_dir_must_be_private() {
        let base = tempfile::tempdir().unwrap();
        // SAFETY: getuid can't fail.
        let uid = unsafe { libc::getuid() };
        let dir = base.path().join("d");
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        check_private(&dir, uid).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check_private(&dir, uid).is_err());
        let link = base.path().join("l");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(check_private(&link, uid).is_err());
    }

    #[test]
    fn hashes_are_short_and_stable() {
        assert_eq!(short_hash("ssh://a"), short_hash("ssh://a"));
        assert_ne!(short_hash("ssh://a"), short_hash("ssh://b"));
        assert_eq!(short_hash("ssh://a").len(), 12);
    }
}

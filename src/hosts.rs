//! `rexa hosts`: the saved hosts, kept by this machine's Rex server in
//! the same list `rex hosts` and the Rex app use.

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::cli::{self, HostsAction, Server};
use crate::control::Control;
use crate::link;

/// Run a `hosts` command and return what to print.
pub async fn run(action: Option<HostsAction>) -> Result<String> {
    match action.unwrap_or(HostsAction::List) {
        HostsAction::List => Ok(table(&link::saved_hosts().await?)),
        HostsAction::Add { label, endpoints } => add(&label, &endpoints).await,
        HostsAction::Remove { label } => remove(&label).await,
    }
}

async fn add(label: &str, endpoints: &[String]) -> Result<String> {
    // Rex checks the endpoints too; this catches what rexa itself
    // can't use, such as a host's name in place of an address.
    let mut notes = Vec::new();
    for e in endpoints {
        match Server::parse(e) {
            Ok(Server::Ssh(_)) => {}
            Ok(Server::Host(_)) => bail!("{e:?} isn't an address; give one such as ssh://user@{e}"),
            Ok(Server::Unix(_)) => {
                bail!("{e:?} is a socket on this machine; saved hosts are other machines")
            }
            Err(_) => notes.push(format!(
                "note: rexa reaches hosts over ssh://, so only Rex can use {e}"
            )),
        }
    }
    let (ctl, _events) = Control::connect(&cli::home_socket()?).await?;
    let hosts = list(&ctl).await?;
    let mut host = match link::find_host(&hosts, label) {
        // Keep the host's ID and every field Rex or another client stored.
        Ok(old) => old.clone(),
        Err(_) => json!({"added_from": "rexa"}),
    };
    let replacing = host.get("id").is_some();
    host["label"] = json!(label);
    host["endpoints"] = json!(endpoints);
    if let Some(h) = host.as_object_mut() {
        h.remove("source");
        h.remove("updated_at");
    }
    ctl.call("hosts.put", json!({"host": host})).await?;
    let verb = if replacing { "Changed" } else { "Saved" };
    notes.insert(0, format!("{verb} {label}. Attach with: rexa -S {label}"));
    Ok(notes.join("\n"))
}

async fn remove(label: &str) -> Result<String> {
    let (ctl, _events) = Control::connect(&cli::home_socket()?).await?;
    let hosts = list(&ctl).await?;
    let host = link::find_host(&hosts, label)?;
    let id = host["id"].as_str().unwrap_or_default();
    ctl.call("hosts.remove", json!({"id": id})).await?;
    Ok(format!(
        "Removed {}.",
        host["label"].as_str().unwrap_or(label)
    ))
}

async fn list(ctl: &Control) -> Result<Vec<Value>> {
    let r = ctl.call("hosts.list", json!({})).await?;
    Ok(r["hosts"].as_array().cloned().unwrap_or_default())
}

/// The saved hosts as a table.
pub fn table(hosts: &[Value]) -> String {
    if hosts.is_empty() {
        return "No saved hosts. Save one with: rexa hosts add NAME ssh://user@machine".into();
    }
    let label = |h: &Value| h["label"].as_str().unwrap_or_default().to_owned();
    let width = hosts
        .iter()
        .map(|h| label(h).len())
        .max()
        .unwrap_or(0)
        .max(4);
    let mut lines = vec![format!("{:width$}  ENDPOINTS", "NAME")];
    for h in hosts {
        let endpoints: Vec<&str> = h["endpoints"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        lines.push(format!("{:width$}  {}", label(h), endpoints.join(" ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_table() {
        let hosts = [
            json!({"label": "devbox", "endpoints": ["ssh://me@devbox", "ssh://me@devbox.lan"]}),
            json!({"label": "nas", "endpoints": ["ssh://nas"]}),
        ];
        assert_eq!(
            table(&hosts),
            "NAME    ENDPOINTS\ndevbox  ssh://me@devbox ssh://me@devbox.lan\nnas     ssh://nas"
        );
        assert!(table(&[]).contains("rexa hosts add"));
    }
}

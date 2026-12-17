use serde_json::Value;
use std::{env, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

pub type Result<T> = std::result::Result<T, &'static str>;

pub async fn run(args: &[&str]) -> Result<Value> {
    // Never inherit a coordinator's identity, terminal, or remote target.
    let mut command = Command::new("orca-ide");
    command.env_clear();
    for name in ["HOME", "PATH", "USER", "LANG", "XDG_RUNTIME_DIR"] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command
        .args(args)
        .args(["--environment", "local", "--json"])
        .current_dir(env::var_os("HOME").ok_or("missing_home")?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "cli_unavailable")?;
    let mut out = Vec::new();
    let stdout = child.stdout.take().unwrap();
    const MAX: u64 = 16 * 1024 * 1024;
    stdout
        .take(MAX + 1)
        .read_to_end(&mut out)
        .await
        .map_err(|_| "read_failed")?;
    if out.len() as u64 > MAX {
        return Err("too_large");
    }
    let status = child.wait().await.map_err(|_| "cli_failed")?;
    let mut v: Value = serde_json::from_slice(&out).map_err(|_| "invalid_response")?;
    if !status.success() || v["ok"] != true {
        return Err(match v["error"]["code"].as_str() {
            Some("runtime_unavailable" | "runtime_timeout" | "runtime_not_running") => {
                "unreachable"
            }
            Some("runtime_access_denied") => "runtime_access_denied",
            Some("agent_unknown" | "agent_not_found") => "session_not_found",
            Some("not_found" | "worktree_not_found") => "not_found",
            Some("invalid_arguments" | "invalid_argument") => "invalid_arguments",
            _ => "cli_failed",
        });
    }
    if v.get("result").is_none() {
        return Err("invalid_response");
    }
    Ok(v["result"].take())
}

pub async fn read(args: &[&str]) -> Result<Value> {
    timeout(Duration::from_secs(5), run(args))
        .await
        .map_err(|_| "unreachable")?
}

pub const PS: &[&str] = &["worktree", "ps", "--limit", "10000"];
pub const LIST: &[&str] = &["agent", "list"];
pub const INVENTORY: &[&str] = &["worktree", "list", "--limit", "10000"];

use serde_json::Value;
use std::{env, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

pub type Result<T> = std::result::Result<T, &'static str>;

pub async fn run(args: &[&str], input: Option<&str>) -> Result<Value> {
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
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "cli_unavailable")?;
    let mut out = Vec::new();
    let stdout = child.stdout.take().unwrap();
    let stdin = child.stdin.take();
    const MAX: u64 = 16 * 1024 * 1024;
    let write = async {
        if let (Some(mut pipe), Some(text)) = (stdin, input) {
            pipe.write_all(text.as_bytes())
                .await
                .map_err(|_| "input_failed")?;
        }
        Ok(())
    };
    let read = async {
        stdout
            .take(MAX + 1)
            .read_to_end(&mut out)
            .await
            .map_err(|_| "read_failed")?;
        if out.len() as u64 > MAX {
            return Err("too_large");
        }
        Ok(())
    };
    tokio::try_join!(read, write)?;
    let status = child.wait().await.map_err(|_| "cli_failed")?;
    let mut v: Value = serde_json::from_slice(&out).map_err(|_| "invalid_response")?;
    if !status.success() || v["ok"] != true {
        return Err(match v["error"]["code"].as_str() {
            Some("runtime_unavailable" | "runtime_timeout" | "runtime_not_running") => {
                "unreachable"
            }
            Some("no_active_sender_terminal") => "no_active_sender_terminal",
            Some("runtime_access_denied") => "runtime_access_denied",
            Some("not_found" | "agent_not_found" | "worktree_not_found") => "not_found",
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
    timeout(Duration::from_secs(5), run(args, None))
        .await
        .map_err(|_| "unreachable")?
}

pub const PS: &[&str] = &["worktree", "ps", "--limit", "10000"];
pub const LIST: &[&str] = &["agent", "list"];
pub const INVENTORY: &[&str] = &["worktree", "list", "--limit", "10000"];

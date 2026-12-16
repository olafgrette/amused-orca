use crate::{
    App,
    cli::{self, Result},
    config::canonical,
    delivery::{Chat, Failure},
    snapshot::{Listing, View},
};
use amused_sdk::{
    BoxFuture, Client, CommandSpec, InvokeRequest, ParamSpec, Provider, ProviderDescription,
    RpcError,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::time::timeout;

// Advertise and validate against the same fixed schema.
static CATALOG: LazyLock<ProviderDescription> = LazyLock::new(|| {
    let mut catalog = ProviderDescription::default();
    let mut add = |name: &str, desc: &str, required: &str, optional: &str| {
        let mut spec = CommandSpec::new(desc);
        spec.timeout_ms = Some(if optional.contains("timeout_ms") {
            120_000
        } else {
            15_000
        });
        for (names, map) in [
            (required, &mut spec.required),
            (optional, &mut spec.optional),
        ] {
            for key in names.split_whitespace() {
                let (kind, description) = match key {
                    "workers" => ("boolean", "Include attached workers (default false)."),
                    "steer" => ("boolean", "Steer the running turn instead of queueing."),
                    "all" => (
                        "boolean",
                        "True to acknowledge all current alerts in session_id.",
                    ),
                    "timeout_ms" => (
                        "integer",
                        "Positive CLI deadline in milliseconds, up to 120000.",
                    ),
                    "limit" => ("integer", "Newest entries, 1 to 100."),
                    "worktree" => (
                        "string",
                        "Exact identity: selector from orca.worktree.list.",
                    ),
                    "session_id" => ("string", "Canonical existing Muse side-chat UUID."),
                    "agent_id" => ("string", "Orca session ID from orca.agents.list."),
                    "surface" => ("string", "chat or terminal"),
                    _ => ("string", key),
                };
                map.insert(key.into(), ParamSpec::new(kind, description));
            }
        }
        catalog.commands.insert(format!("orca.{name}"), spec);
    };
    add("status", "Runtime, desktop and sample health.", "", "");
    add(
        "worktree.list",
        "Local worktree labels, selectors, unread and working flags, and current routes.",
        "",
        "",
    );
    add(
        "agents.list",
        "List coordinators, optionally filtered by tree or including workers.",
        "",
        "worktree workers",
    );
    add(
        "agent.read",
        "Read untrusted chat history or terminal transcript.",
        "agent_id",
        "limit timeout_ms",
    );
    add(
        "alerts.list",
        "List open alerts and acknowledgements.",
        "",
        "session_id",
    );
    add(
        "subscriptions.list",
        "List explicit worktree subscriptions.",
        "",
        "",
    );
    add(
        "subscribe",
        "Replace one route and send a snapshot of open questions.",
        "worktree session_id",
        "",
    );
    add(
        "unsubscribe",
        "Return a worktree to the default chat.",
        "worktree",
        "",
    );
    add(
        "ack",
        "Acknowledge by code or all=true and session_id. Does not answer an agent.",
        "",
        "code all session_id",
    );
    add(
        "agent.send",
        "Queue input to a chat or steer its current turn.",
        "agent_id text",
        "steer timeout_ms",
    );
    add(
        "agent.launch",
        "Launch an agent in an existing tree.",
        "worktree agent",
        "prompt surface model effort timeout_ms",
    );
    add(
        "worktree.create",
        "Create an independent local checkout.",
        "repo_id name base",
        "timeout_ms",
    );
    add(
        "orchestration.inbox",
        "Read Run mail without consuming it.",
        "run_id",
        "limit timeout_ms",
    );
    add(
        "orchestration.send",
        "Send mail to an Orca address.",
        "to subject body",
        "timeout_ms",
    );
    add(
        "orchestration.ask",
        "Ask a coordinator. Requires an Orca sender identity.",
        "run_id question",
        "timeout_ms",
    );
    add(
        "orchestration.reply",
        "Reply to mail. Requires an Orca sender identity.",
        "message_id body",
        "timeout_ms",
    );
    add(
        "orchestration.gate_list",
        "List decision gates in a Run.",
        "run_id",
        "timeout_ms",
    );
    add(
        "orchestration.gate_create",
        "Create a decision gate. Requires an Orca sender identity.",
        "task_id question",
        "timeout_ms",
    );
    add(
        "orchestration.gate_resolve",
        "Resolve a decision gate. Requires an Orca sender identity.",
        "gate_id resolution",
        "timeout_ms",
    );
    catalog
});

const INVALID: &str = "invalid_arguments";
fn validate(command: &str, args: &Value) -> Result<()> {
    let spec = CATALOG.commands.get(command).ok_or("unknown_command")?;
    let obj = args.as_object().ok_or(INVALID)?;
    if spec.required.keys().any(|k| !obj.contains_key(k)) {
        return Err(INVALID);
    }
    for (k, v) in obj {
        let p = spec
            .required
            .get(k)
            .or_else(|| spec.optional.get(k))
            .ok_or(INVALID)?;
        let valid = match p.param_type.as_str() {
            "integer" => v
                .as_u64()
                .is_some_and(|n| (1..=if k == "limit" { 100 } else { 120_000 }).contains(&n)),
            "boolean" => v.is_boolean(),
            _ => v.as_str().is_some_and(|s| {
                !s.trim().is_empty()
                    && s.len() <= 65536
                    && !s.contains('\0')
                    && (k == "body" || !s.starts_with('-'))
                    && match k.as_str() {
                        "worktree" => s.starts_with("identity:") && s.len() > 9,
                        "session_id" => canonical(s),
                        "surface" => matches!(s, "chat" | "terminal"),
                        _ => true,
                    }
            }),
        };
        if !valid {
            return Err(INVALID);
        }
    }
    Ok(())
}

pub struct Service(pub Arc<App>);

impl Provider for Service {
    fn describe(
        &self,
        _: Client,
    ) -> BoxFuture<'_, std::result::Result<ProviderDescription, RpcError>> {
        Box::pin(async { Ok(CATALOG.clone()) })
    }
    fn invoke(
        &self,
        req: InvokeRequest,
        client: Client,
    ) -> BoxFuture<'_, std::result::Result<Value, RpcError>> {
        Box::pin(async move {
            let requested = req.args["timeout_ms"].as_u64().unwrap_or(120_000);
            let ms = req
                .timeout_ms
                .unwrap_or(15_000)
                .saturating_sub(50)
                .min(requested);
            let result = if ms == 0 {
                Err("timeout")
            } else {
                timeout(
                    Duration::from_millis(ms),
                    execute(&self.0, &client, &req.command, &req.args),
                )
                .await
                .unwrap_or(Err("timeout"))
            };
            Ok(match result {
                Ok(value) if fits(&value) => value,
                Ok(_) => json!({"error":{"code":"result_too_large"}}),
                Err(code) => json!({"error":{"code":code}}),
            })
        })
    }
}

// Core wraps compact ASCII JSON in a 256 KiB upstream frame.
fn fits(v: &Value) -> bool {
    v.to_string()
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 6 * c.len_utf16() })
        .sum::<usize>()
        <= 250 * 1024
}

async fn fresh_view(list: bool) -> Result<View> {
    let listing = if list {
        Listing::parse(&cli::run(cli::LIST, None).await?)?
    } else {
        Listing::default()
    };
    View::parse(&cli::run(cli::PS, None).await?, &listing)
}

async fn execute(app: &App, chat: &impl Chat, name: &str, a: &Value) -> Result<Value> {
    validate(name, a)?;
    // All required strings and any supplied options have been checked above.
    let s = |k: &str| a[k].as_str().expect("validated string");
    let default = &app.cfg.default_session_id;
    match name {
        "orca.status" => {
            let v = cli::run(&["status"], None).await?;
            let store = app.store();
            Ok(
                json!({"runtime":v["runtime"]["state"],"reachable":v["runtime"]["reachable"],
                "desktop":v["app"]["desktopWindowStatus"],"source":store.health,
                "age_ms":store.last_good_ms.map(|ms|crate::now()-ms),"pending":store.pending.len()}),
            )
        }
        "orca.worktree.list" => {
            let v = fresh_view(false).await?;
            let store = app.store();
            let trees: Vec<_> = v
                .trees
                .iter()
                .filter(|(_, t)| !t.archived)
                .map(|(k, t)| {
                    json!({
                        "label": t.label, "worktree": t.selector, "repo_id": t.repo_id,
                        "unread": t.unread, "working": t.working,
                        "session_id": store.data.destination(k, &app.cfg)
                    })
                })
                .collect();
            Ok(json!({"trees":trees}))
        }
        "orca.agents.list" => {
            let v = fresh_view(true).await?;
            let filter = a["worktree"].as_str().map(|t| v.resolve(t)).transpose()?;
            let mut agents = vec![];
            for (id, t) in &v.trees {
                if t.archived || filter.is_some_and(|f| f != id) {
                    continue;
                }
                for (pane, g) in &t.agents {
                    if g.worker && a["workers"] != true {
                        continue;
                    }
                    agents.push(
                        json!({"agent_id":g.session,"pane":pane,"kind":g.kind,"worker":g.worker,
                        "worktree":t.selector,"state":g.state,"updated_ms":g.updated}),
                    );
                }
            }
            Ok(json!({"agents":agents}))
        }
        "orca.alerts.list" => Ok(app.store().data.alerts(a["session_id"].as_str(), &app.cfg)),
        "orca.subscriptions.list" => {
            let routes: Vec<_> = app
                .store()
                .data
                .routes
                .values()
                .map(|r| json!({"worktree":r.selector,"session_id":r.session}))
                .collect();
            Ok(json!({"default_session_id":default,"routes":routes}))
        }
        "orca.ack" => {
            let (code, session) = match (a.get("code"), a.get("all"), a.get("session_id")) {
                (Some(_), None, None) => (Some(s("code")), None),
                (None, Some(Value::Bool(true)), Some(_)) => (None, Some(s("session_id"))),
                _ => return Err(INVALID),
            };
            let count = app
                .store()
                .acknowledge(code, session)
                .map_err(|_| "storage_error")?;
            Ok(json!({"acknowledged":count}))
        }
        "orca.subscribe" | "orca.unsubscribe" => {
            let selector = s("worktree");
            let subscribe = name == "orca.subscribe";
            if subscribe {
                chat.lookup(s("session_id")).await.map_err(|e| {
                    if e == Failure::Missing {
                        "chat_missing"
                    } else {
                        "lookup_failed"
                    }
                })?;
            }
            let _guard = app.routing.lock().await;
            let mut store = app.store();
            let id = store
                .data
                .view
                .as_ref()
                .ok_or("no_snapshot")?
                .resolve(selector)?
                .to_owned();
            let result = if subscribe {
                let dest = s("session_id");
                let count = store.subscribe(&id, dest).map_err(|_| "storage_error")?;
                json!({"worktree":selector,"session_id":dest,"snapshot_count":count})
            } else {
                store.unsubscribe(&id).map_err(|_| "storage_error")?;
                json!({"worktree":selector,"session_id":default})
            };
            app.wake.notify_one();
            Ok(result)
        }
        _ => wrapper(name, a).await,
    }
}

async fn wrapper(name: &str, a: &Value) -> Result<Value> {
    let s = |k: &str| a[k].as_str().expect("validated string");
    let limit = a["limit"].as_u64().unwrap_or(20).to_string();
    let run = a["run_id"].as_str().map(|id| format!("run:{id}"));
    let repo = a["repo_id"].as_str().map(|id| format!("id:{id}"));
    let args = match name {
        "orca.agent.read" => vec!["agent", "read", s("agent_id"), "--limit", &limit],
        "orca.agent.send" => {
            let mut cmd = vec!["agent", "send", s("agent_id"), s("text")];
            if a["steer"] == true {
                cmd.push("--now");
            }
            cmd
        }
        "orca.agent.launch" => {
            let mut cmd = vec![
                "agent",
                "launch",
                "--worktree",
                s("worktree"),
                "--agent",
                s("agent"),
            ];
            for (field, flag) in [
                ("prompt", "--prompt"),
                ("surface", "--surface"),
                ("model", "--model"),
                ("effort", "--effort"),
            ] {
                if let Some(v) = a[field].as_str() {
                    cmd.extend([flag, v]);
                }
            }
            cmd
        }
        "orca.worktree.create" => vec![
            "worktree",
            "create",
            "--repo",
            repo.as_deref().unwrap(),
            "--name",
            s("name"),
            "--base-branch",
            s("base"),
            "--no-parent",
            "--setup",
            "skip",
        ],
        "orca.orchestration.inbox" => vec![
            "orchestration",
            "inbox",
            "--terminal",
            run.as_deref().unwrap(),
            "--limit",
            &limit,
        ],
        "orca.orchestration.send" => vec![
            "orchestration",
            "send",
            "--to",
            s("to"),
            "--subject",
            s("subject"),
            "--body-file",
            "-",
        ],
        "orca.orchestration.ask" => vec![
            "orchestration",
            "ask",
            "--to",
            run.as_deref().unwrap(),
            "--question",
            s("question"),
        ],
        "orca.orchestration.reply" => vec![
            "orchestration",
            "reply",
            "--id",
            s("message_id"),
            "--body-file",
            "-",
        ],
        "orca.orchestration.gate_list" => vec!["orchestration", "gate-list", "--run", s("run_id")],
        "orca.orchestration.gate_create" => vec![
            "orchestration",
            "gate-create",
            "--task",
            s("task_id"),
            "--question",
            s("question"),
        ],
        "orca.orchestration.gate_resolve" => vec![
            "orchestration",
            "gate-resolve",
            "--id",
            s("gate_id"),
            "--resolution",
            s("resolution"),
        ],
        _ => return Err("unknown_command"),
    };
    let value = cli::run(&args, a["body"].as_str()).await?;
    Ok(if value.is_object() {
        value
    } else {
        json!({"result":value})
    })
}

use crate::cli::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const INVALID: &str = "incomplete_snapshot";

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().filter(|s| !s.is_empty()).ok_or(INVALID)
}

fn rows<'a>(v: &'a Value, field: &str) -> Result<Vec<&'a Value>> {
    let scope = &v["hostScope"];
    let covered = scope["hostIds"].as_array().ok_or(INVALID)?;
    let omitted = scope["omittedHostIds"].as_array().ok_or(INVALID)?;
    let rows = v[field].as_array().ok_or(INVALID)?;
    if v["truncated"] != false
        || !covered.iter().any(|h| h == "local")
        || omitted.iter().any(|h| h == "local")
        || ((field == "worktrees" || v.get("totalCount").is_some())
            && v["totalCount"].as_u64() != Some(rows.len() as u64))
    {
        return Err(INVALID);
    }
    let mut local = Vec::new();
    for row in rows {
        if text(row, "hostId")? == "local" {
            local.push(row);
        }
    }
    Ok(local)
}

fn identity(installation: &str, row: &Value) -> Result<String> {
    let id = &row["identity"];
    let host = text(id, "executionHostId")?;
    if host != "local" {
        return Err(INVALID);
    }
    Ok(serde_json::to_string(&(installation, host, text(id, "instanceId")?)).unwrap())
}

pub fn inventory(installation: &str, v: &Value) -> Result<BTreeSet<String>> {
    let mut trees = BTreeSet::new();
    for row in rows(v, "worktrees")? {
        if !trees.insert(identity(installation, row)?) {
            return Err(INVALID);
        }
    }
    Ok(trees)
}

fn session(row: &Value) -> Result<Option<String>> {
    match row.get("orcaSessionId") {
        None | Some(Value::Null) => Ok(None),
        _ => Ok(Some(text(row, "orcaSessionId")?.into())),
    }
}

struct Listed {
    session: Option<String>,
    kind: String,
    updated: i64,
}

#[derive(Default)]
pub struct Listing(BTreeMap<(String, String), Listed>);
impl Listing {
    pub fn parse(value: &Value) -> Result<Self> {
        let mut list = Self::default();
        for row in rows(value, "agents")? {
            let key = (
                text(row, "worktreeId")?.into(),
                text(row, "paneKey")?.into(),
            );
            let kind = text(row, "kind")?;
            let agent = Listed {
                session: session(row)?,
                kind: kind.into(),
                updated: timestamp(row, "updatedAt")?,
            };
            if !matches!(kind, "chat" | "terminal")
                || row.get("orcaSessionId").is_none()
                || list.0.insert(key, agent).is_some()
            {
                return Err(INVALID);
            }
        }
        Ok(list)
    }

    pub fn contains_session(&self, id: &str) -> bool {
        let id = id.strip_prefix("orca_session_id:").unwrap_or(id);
        self.0.values().any(|a| a.session.as_deref() == Some(id))
    }
}

pub fn clean(s: &str, limit: usize) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = if c.is_control()
            || matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
        {
            ' '
        } else {
            c
        };
        if out.len() + c.len_utf8() > limit {
            break;
        }
        out.push(c);
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Agent {
    pub session: Option<String>,
    pub kind: Option<String>,
    pub state: String,
    pub started: i64,
    pub updated: i64,
    pub worker: bool,
    pub question: Option<String>,
    pub digest: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tree {
    pub selector: String,
    pub label: String,
    pub repo_id: Option<String>,
    pub archived: bool,
    pub unread: bool,
    pub reported: bool,
    pub working: bool,
    pub agents: BTreeMap<String, Agent>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct View {
    pub installation: String,
    pub trees: BTreeMap<String, Tree>,
}

fn state(row: &Value) -> Result<&str> {
    match text(row, "state")? {
        s @ ("working" | "waiting" | "blocked" | "done") => Ok(s),
        _ => Err(INVALID),
    }
}

fn timestamp(row: &Value, key: &str) -> Result<i64> {
    // Reject a unit change before second-valued updates look two hours old.
    row[key]
        .as_i64()
        .filter(|t| (1_000_000_000_000..10_000_000_000_000).contains(t))
        .ok_or(INVALID)
}

// Index every local pane before filtering. A Git worker's parent can be
// in a native folder, which has no subscribable worktree identity.
fn worker_panes<'a>(rows: &[&'a Value]) -> Result<BTreeSet<&'a str>> {
    let mut parents = BTreeMap::new();
    for row in rows {
        for a in row["agents"].as_array().ok_or(INVALID)? {
            let pane = text(a, "paneKey")?;
            let parent = match a.get("parentPaneKey") {
                Some(Value::Null) => None,
                Some(_) => Some(text(a, "parentPaneKey")?),
                None => return Err(INVALID),
            };
            if parents.insert(pane, parent).is_some() {
                return Err(INVALID);
            }
        }
    }
    let mut workers = BTreeSet::new();
    for (&pane, &direct) in &parents {
        if direct.is_some_and(|p| parents.contains_key(p)) {
            workers.insert(pane);
        }
        let mut parent = direct;
        let mut seen = BTreeSet::new();
        while let Some(p) = parent {
            if !seen.insert(p) {
                return Err(INVALID);
            }
            parent = parents.get(p).copied().flatten();
        }
    }
    Ok(workers)
}

impl View {
    pub fn parse(ps: &Value, listing: &Listing) -> Result<Self> {
        let installation = text(ps, "installationId")?.to_owned();
        let mut trees = BTreeMap::new();
        let mut selectors = BTreeSet::new();
        let workspaces = rows(ps, "worktrees")?;
        let workers = worker_panes(&workspaces)?;
        for row in workspaces {
            let worktree = text(row, "worktreeId")?;
            if row["workspaceKind"] == "folder-workspace"
                && worktree
                    .strip_prefix("folder:")
                    .is_some_and(|id| !id.is_empty())
                && row["identity"].is_null()
            {
                continue;
            }
            let id = identity(&installation, row)?;
            let selector = format!("identity:{}", text(&row["identity"], "key")?);
            if !selectors.insert(selector.clone()) || trees.contains_key(&id) {
                return Err(INVALID);
            }
            let mut tree = Tree {
                label: clean(text(row, "displayName")?, 128),
                repo_id: row["repoId"].as_str().map(str::to_owned),
                selector,
                archived: row["isArchived"].as_bool().ok_or(INVALID)?,
                unread: row["unread"].as_bool().ok_or(INVALID)?,
                reported: false,
                working: false,
                agents: BTreeMap::new(),
            };
            for a in row["agents"].as_array().ok_or(INVALID)? {
                let pane = text(a, "paneKey")?;
                let main = a.get("mainAgent").filter(|m| !m.is_null()).unwrap_or(a);
                let current = state(main)?;
                tree.working |= state(a)? == "working" || current == "working";
                let updated = timestamp(a, "updatedAt")?;
                let mut sid = session(a)?;
                // The list can be several ticks old. Only fill a missing session
                // when both commands saw the same pane update.
                let listed = listing
                    .0
                    .get(&(worktree.to_owned(), pane.to_owned()))
                    .filter(|entry| {
                        entry.session == sid || (sid.is_none() && entry.updated == updated)
                    });
                if sid.is_none() {
                    sid = listed.and_then(|entry| entry.session.clone());
                }
                let kind = listed.map(|entry| entry.kind.clone());
                let preview = match a.get("lastAssistantMessage") {
                    Some(Value::String(s))
                        if !s.is_empty() && matches!(current, "waiting" | "blocked") =>
                    {
                        Some(s.as_str())
                    }
                    Some(Value::Null | Value::String(_)) => None,
                    _ => return Err(INVALID),
                };
                tree.agents.insert(
                    pane.into(),
                    Agent {
                        session: sid,
                        kind,
                        state: current.into(),
                        started: timestamp(main, "stateStartedAt")?,
                        updated,
                        worker: workers.contains(pane),
                        question: preview.map(|s| clean(s, 256)),
                        digest: preview.map(|s| {
                            format!("{:x}", Sha256::digest(s.replace("\r\n", "\n").as_bytes()))
                        }),
                    },
                );
            }
            trees.insert(id, tree);
        }
        Ok(Self {
            installation,
            trees,
        })
    }

    pub fn resolve(&self, selector: &str) -> Result<&str> {
        self.trees
            .iter()
            .find(|(_, t)| !t.archived && t.selector == selector)
            .map(|(k, _)| k.as_str())
            .ok_or("unknown_worktree")
    }
}

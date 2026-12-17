use crate::{config::Config, snapshot::View};
use anyhow::{Result, ensure};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    os::unix::fs::MetadataExt,
    path::Path,
};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub tree: String,
    pub label: String,
    pub selector: String,
    pub pane: String,
    pub agent_id: Option<String>,
    pub kind: String,
    pub question: Option<String>,
    pub code: Option<String>,
    pub reminder: bool,
    pub snapshot: bool,
    pub leaked: bool,
    // Only queued notices can be deferred by the hourly fuse.
    #[serde(skip)]
    pub deferred: bool,
}

impl Notice {
    fn new(tree: &str, label: &str, pane: &str, kind: &str) -> Self {
        Self {
            tree: tree.into(),
            label: label.into(),
            selector: String::new(),
            pane: pane.into(),
            kind: kind.into(),
            agent_id: None,
            question: None,
            code: None,
            reminder: false,
            snapshot: false,
            leaked: false,
            deferred: false,
        }
    }

    pub fn payload(&self) -> Value {
        let mut row = json!({"kind":self.kind});
        if !self.tree.is_empty() {
            row["worktree"] = json!(self.label);
            row["selector"] = json!(self.selector);
        }
        if let Some(id) = &self.agent_id {
            row["agent_id"] = json!(id);
        }
        if let Some(code) = &self.code {
            row["code"] = json!(code);
        }
        if self.attention() {
            row["question"] = json!(self.question);
        }
        if self.reminder {
            row["reminder"] = json!(true);
        }
        if self.snapshot {
            row["snapshot"] = json!(true);
        }
        if self.leaked {
            row["note"] = json!("Subscription removed. Events now go to the default chat.");
        }
        row
    }

    fn attention(&self) -> bool {
        matches!(self.kind.as_str(), "waiting" | "blocked")
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub notice: Notice,
    pub fingerprint: String,
    pub ack: bool,
    pub next_ms: i64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub selector: String,
    pub session: String,
}

#[derive(Clone, Default)]
pub struct Data {
    pub view: Option<View>,
    pub episodes: BTreeMap<String, Episode>,
    pub routes: BTreeMap<String, Route>,
}

impl Data {
    pub fn destination<'a>(&'a self, tree: &str, cfg: &'a Config) -> &'a str {
        self.routes
            .get(tree)
            .map_or(&cfg.default_session_id, |r| &r.session)
    }

    pub fn alerts(&self, filter: Option<&str>, cfg: &Config) -> Value {
        let mut alerts = vec![];
        for e in self.episodes.values() {
            let dest = self.destination(&e.notice.tree, cfg);
            if filter.is_some_and(|id| id != dest) {
                continue;
            }
            let mut row = e.notice.payload();
            row["session_id"] = json!(dest);
            row["acknowledged"] = json!(e.ack);
            row["next_remind_ms"] = json!((!e.ack && e.next_ms > 0).then_some(e.next_ms));
            alerts.push(row);
        }
        json!({"alerts":alerts})
    }

    fn open(
        &mut self,
        subject: String,
        mut n: Notice,
        fp: String,
        clock: &Clock,
        out: &mut Vec<Notice>,
    ) {
        let old = self.episodes.get(&subject).filter(|e| e.fingerprint == fp);
        let mut next = old.map_or(0, |e| e.next_ms);
        let ack = old.is_some_and(|e| e.ack);
        n.code = old
            .and_then(|e| e.notice.code.clone())
            .or_else(|| Some(self.code()));
        if !ack && clock.now >= next && (!clock.shadow || old.is_none()) {
            let mut wake = n.clone();
            wake.reminder = next != 0;
            out.push(wake);
            if !clock.shadow {
                next = clock.now + clock.period;
            }
        }
        self.episodes.insert(
            subject,
            Episode {
                notice: n,
                fingerprint: fp,
                ack,
                next_ms: next,
            },
        );
    }

    fn code(&self) -> String {
        loop {
            let code = Uuid::new_v4().simple().to_string()[..8].to_ascii_uppercase();
            if !self
                .episodes
                .values()
                .any(|e| e.notice.code.as_ref() == Some(&code))
            {
                return code;
            }
        }
    }

    fn diff(&mut self, mut view: View, clock: &Clock) -> Vec<Notice> {
        let previous = self.view.take();
        let mut out = vec![];
        if self.episodes.remove("runtime").is_some() {
            out.push(Notice::new("", "", "", "recovered"));
        }
        let mut active = BTreeSet::new();
        for (id, t) in &mut view.trees {
            let old = previous.as_ref().and_then(|v| v.trees.get(id));
            // An archive may contain the final finish. Ignore later archived rows.
            if t.archived && old.is_none_or(|o| o.archived) {
                continue;
            }
            for (pane, a) in &mut t.agents {
                if a.worker {
                    continue;
                }
                let prior = old.and_then(|tree| tree.agents.get(pane)).filter(|p| {
                    p.session.is_none() || a.session.is_none() || a.session == p.session
                });
                if let Some(p) = prior {
                    if a.session.is_none() {
                        a.session = p.session.clone();
                    }
                    if p.state == a.state && a.digest.is_none() {
                        a.digest = p.digest.clone();
                        a.question = p.question.clone();
                    }
                }
                let mut n = Notice::new(id, &t.label, pane, &a.state);
                n.selector.clone_from(&t.selector);
                n.agent_id = a.session.clone();
                if a.state == "done" {
                    if previous.is_some()
                        && prior.is_none_or(|p| p.state != "done" || p.started < a.started)
                    {
                        out.push(n);
                    }
                    continue;
                }
                if t.archived {
                    continue;
                }
                if a.state == "working" {
                    if clock.now - a.updated <= 7_200_000 {
                        continue;
                    }
                    n.kind = "stuck".into();
                }
                n.question = a.question.clone();
                let subject = json!([id, pane]).to_string();
                active.insert(subject.clone());
                let fp = json!([id, pane, a.session, n.kind, a.digest]).to_string();
                // A terminal can acquire its first session ID after opening an alert.
                // Enrich that episode without losing its acknowledgement.
                if a.session.is_some()
                    && prior.is_some_and(|p| p.session.is_none() && p.digest == a.digest)
                    && let Some(e) = self.episodes.get_mut(&subject)
                    && e.notice.kind == n.kind
                {
                    e.fingerprint = fp.clone();
                }
                self.open(subject, n, fp, clock, &mut out);
            }
            t.reported =
                t.unread && ((previous.is_none() && !t.working) || old.is_some_and(|t| t.reported));
            if t.unread && !t.archived && !t.working && !t.reported {
                let mut n = Notice::new(id, &t.label, "", "unread");
                n.selector.clone_from(&t.selector);
                out.push(n);
                t.reported = true;
            }
        }
        self.episodes.retain(|k, _| active.contains(k));
        self.view = Some(view);
        out
    }
}

struct Clock {
    now: i64,
    period: i64,
    shadow: bool,
}

pub struct Store {
    _lock: File,
    db: Connection,
    pub data: Data,
    pub cfg: Config,
    pub pending: BTreeMap<u64, Notice>,
    sequence: u64,
    pub last_good_ms: Option<i64>,
    pub health: &'static str,
    pub shadow: bool,
}

impl Store {
    pub fn open(dir: &Path, cfg: Config, shadow: bool) -> Result<Self> {
        ensure!(
            dir.is_absolute() && dir.is_dir() && dir.metadata()?.mode() & 0o077 == 0,
            "STATE_DIRECTORY must be an absolute private directory (0700)"
        );
        let lock = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join("orca.lock"))?;
        FileExt::try_lock_exclusive(&lock)?;
        let db = Connection::open(dir.join("state.sqlite3"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS baseline(id INTEGER PRIMARY KEY CHECK(id=1), data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS episodes(subject TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS routes(tree TEXT PRIMARY KEY, data TEXT NOT NULL);")?;
        let view = db
            .query_row("SELECT data FROM baseline WHERE id=1", [], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .map(|s| serde_json::from_str(&s))
            .transpose()?;
        let mut data = Data {
            view,
            ..Default::default()
        };
        for r in db
            .prepare("SELECT tree,data FROM routes")?
            .query_map([], read_pair)?
        {
            let (k, v) = r?;
            data.routes.insert(k, serde_json::from_str(&v)?);
        }
        for r in db
            .prepare("SELECT subject,data FROM episodes")?
            .query_map([], read_pair)?
        {
            let (k, v) = r?;
            data.episodes.insert(k, serde_json::from_str(&v)?);
        }
        Ok(Self {
            _lock: lock,
            db,
            data,
            cfg,
            shadow,
            pending: BTreeMap::new(),
            sequence: 0,
            last_good_ms: None,
            health: "starting",
        })
    }

    // Publish an update in memory only after SQLite commits the complete change.
    fn commit(&mut self, next: Data) -> Result<()> {
        let tx = self.db.transaction()?;
        if self.data.view != next.view {
            tx.execute(
                "INSERT OR REPLACE INTO baseline VALUES(1,?)",
                [serde_json::to_string(&next.view)?],
            )?;
        }
        if self.data.routes != next.routes {
            tx.execute("DELETE FROM routes", [])?;
            for (k, v) in &next.routes {
                tx.execute(
                    "INSERT INTO routes VALUES(?,?)",
                    params![k, serde_json::to_string(v)?],
                )?;
            }
        }
        if self.data.episodes != next.episodes {
            tx.execute("DELETE FROM episodes", [])?;
            for (k, v) in &next.episodes {
                tx.execute(
                    "INSERT INTO episodes VALUES(?,?)",
                    params![k, serde_json::to_string(v)?],
                )?;
            }
        }
        tx.commit()?;
        self.data = next;
        // A late retry of a reminder must respect resolution or an intervening ack.
        self.pending.retain(|_, n| {
            !n.reminder
                || self
                    .data
                    .episodes
                    .values()
                    .any(|e| !e.ack && e.notice.code == n.code)
        });
        Ok(())
    }

    pub fn needs_inventory(&self, view: &View) -> bool {
        self.data
            .routes
            .keys()
            .any(|id| !view.trees.contains_key(id))
    }

    pub fn observe(
        &mut self,
        view: View,
        inventory: Option<&BTreeSet<String>>,
        now: i64,
    ) -> Result<()> {
        if self
            .data
            .view
            .as_ref()
            .is_some_and(|old| old.installation != view.installation)
            || self.data.routes.keys().any(|id| {
                !view.trees.contains_key(id) && inventory.is_none_or(|ids| ids.contains(id))
            })
        {
            self.health = "incomplete_snapshot";
            return Ok(());
        }
        let mut data = self.data.clone();
        for (id, route) in &mut data.routes {
            if let Some(tree) = view.trees.get(id) {
                route.selector.clone_from(&tree.selector);
            }
        }
        let events = data.diff(view, &self.clock(now));
        self.commit(data)?;
        self.health = "ready";
        self.last_good_ms = Some(now);
        self.enqueue(events);
        self.retire()
    }

    fn clock(&self, now: i64) -> Clock {
        Clock {
            now,
            period: self.cfg.remind_seconds * 1000,
            shadow: self.shadow,
        }
    }

    pub fn down(&mut self, now: i64) -> Result<()> {
        let mut data = self.data.clone();
        let mut out = vec![];
        data.open(
            "runtime".into(),
            Notice::new("", "", "", "unreachable"),
            "unreachable".into(),
            &self.clock(now),
            &mut out,
        );
        self.commit(data)?;
        self.health = "unreachable";
        self.enqueue(out);
        Ok(())
    }

    fn enqueue(&mut self, events: Vec<Notice>) {
        for event in events {
            // Fold a subscription snapshot into an outstanding question.
            if let Some((_, existing)) = self.pending.iter_mut().find(|(_, n)| {
                n.tree == event.tree
                    && n.pane == event.pane
                    && n.kind == event.kind
                    && n.code == event.code
            }) {
                // Use the current snapshot, including any newly learned session.
                // Only delivery flags carry over from a cancelable reminder.
                if event.snapshot {
                    *existing = Notice {
                        deferred: existing.deferred,
                        leaked: existing.leaked,
                        ..event
                    };
                }
                continue;
            }
            self.sequence += 1;
            self.pending.insert(self.sequence, event);
        }
    }

    // Keep the summary marker with each pending event across retries and reroutes.
    pub fn batch(&mut self, dest: &str, cutoff: u64, capped: bool) -> (Vec<u64>, Vec<Notice>) {
        let mut ids = Vec::new();
        let mut events = Vec::new();
        for (&id, n) in self.pending.range_mut(..=cutoff) {
            if self.data.destination(&n.tree, &self.cfg) != dest {
                continue;
            }
            if capped {
                n.deferred = true;
            } else {
                ids.push(id);
                events.push(n.clone());
            }
        }
        (ids, events)
    }

    pub fn subscribe(&mut self, id: &str, session: &str) -> Result<usize> {
        let mut data = self.data.clone();
        let tree = data
            .view
            .as_ref()
            .and_then(|v| v.trees.get(id))
            .ok_or_else(|| anyhow::anyhow!("unknown worktree"))?;
        data.routes.insert(
            id.into(),
            Route {
                selector: tree.selector.clone(),
                session: session.into(),
            },
        );
        let snapshot: Vec<_> = data
            .episodes
            .values()
            .filter(|e| e.notice.tree == id && e.notice.attention())
            .map(|e| Notice {
                snapshot: true,
                ..e.notice.clone()
            })
            .collect();
        let count = snapshot.len();
        self.commit(data)?;
        self.enqueue(snapshot);
        Ok(count)
    }

    pub fn unsubscribe(&mut self, id: &str) -> Result<()> {
        let mut data = self.data.clone();
        data.routes.remove(id);
        self.commit(data)
    }

    pub fn dead_chat(&mut self, session: &str) -> Result<()> {
        let mut data = self.data.clone();
        let lost: BTreeSet<_> = data
            .routes
            .iter()
            .filter(|(_, r)| r.session == session)
            .map(|(k, _)| k.clone())
            .collect();
        data.routes.retain(|k, _| !lost.contains(k));
        self.commit(data)?;
        for n in self.pending.values_mut().filter(|n| lost.contains(&n.tree)) {
            n.leaked = true;
        }
        Ok(())
    }

    pub fn retire(&mut self) -> Result<()> {
        // Only a complete observation confirms removal. A pending final
        // wake keeps its route until delivery, including across retries.
        let (Some(_), Some(view)) = (self.last_good_ms, &self.data.view) else {
            return Ok(());
        };
        let finished = |k: &String| {
            view.trees.get(k).is_none_or(|t| t.archived)
                && !self.pending.values().any(|n| &n.tree == k)
        };
        if !self.data.routes.keys().any(finished) {
            return Ok(());
        }
        let mut data = self.data.clone();
        data.routes.retain(|k, _| !finished(k));
        self.commit(data)
    }

    pub fn acknowledge(&mut self, code: Option<&str>, chat: Option<&str>) -> Result<usize> {
        let mut data = self.data.clone();
        let mut count = 0;
        for e in data.episodes.values_mut() {
            if !e.ack
                && (code.is_some_and(|c| e.notice.code.as_deref() == Some(c))
                    || chat == Some(self.data.destination(&e.notice.tree, &self.cfg)))
            {
                e.ack = true;
                count += 1;
            }
        }
        self.commit(data)?;
        Ok(count)
    }
}

fn read_pair(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String)> {
    Ok((row.get(0)?, row.get(1)?))
}

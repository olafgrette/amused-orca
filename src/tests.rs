use super::*;
use crate::delivery::{Chat, Failure};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeSet, fs, os::unix::fs::PermissionsExt};
use tempfile::TempDir;

const NOW: i64 = 1_800_000_000_000;
const FOUR_HOURS: i64 = 14_400_000;
const A: &str = "11111111-1111-4111-8111-111111111111";
const B: &str = "22222222-2222-4222-8222-222222222222";

fn fixture() -> (TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = Config::load(Path::new("config.example.toml")).unwrap();
    let s = Store::open(dir.path(), cfg, false).unwrap();
    (dir, s)
}

fn agent(pane: &str, state: &str, parent: Option<&str>) -> Value {
    json!({"paneKey":pane,"parentPaneKey":parent,"state":state,
        "stateStartedAt":NOW,"updatedAt":NOW,"orcaSessionId":format!("session-{pane}"),
        "lastAssistantMessage":"question?"})
}
fn tree(name: &str, agents: Vec<Value>) -> Value {
    json!({"hostId":"local","worktreeId":name,"displayName":name,"unread":false,
        "identity":{"executionHostId":"local","key":name,"instanceId":name},
        "isArchived":false,"agents":agents})
}
fn page(trees: Vec<Value>) -> Value {
    json!({"hostScope":{"hostIds":["local"],"omittedHostIds":[]},"installationId":"test",
        "truncated":false,"totalCount":trees.len(),"worktrees":trees})
}
fn parse(p: &Value) -> View {
    View::parse(p, &Listing::default()).unwrap()
}
fn observe(s: &mut Store, t: Value, now: i64) {
    s.observe(parse(&page(vec![t])), None, now).unwrap();
}
fn waiting() -> Value {
    tree("t", vec![agent("p", "waiting", None)])
}
fn code(s: &Store) -> String {
    s.data
        .episodes
        .values()
        .next()
        .unwrap()
        .notice
        .code
        .clone()
        .unwrap()
}
fn subscribe(s: &mut Store, chat: &str) -> usize {
    let id = s
        .data
        .view
        .as_ref()
        .unwrap()
        .resolve("identity:t")
        .unwrap()
        .to_owned();
    s.subscribe(&id, chat).unwrap()
}

#[derive(Default)]
struct Mock {
    sent: RefCell<Vec<(String, String)>>,
    bad: RefCell<Option<(String, Failure)>>,
}
impl Chat for Mock {
    async fn lookup(&self, _: &str) -> Result<(), Failure> {
        Ok(())
    }
    async fn send(&self, id: &str, text: &str) -> Result<(), Failure> {
        if self.bad.borrow().as_ref().is_some_and(|(x, _)| x == id) {
            return Err(self.bad.borrow_mut().take().unwrap().1);
        }
        self.sent.borrow_mut().push((id.into(), text.into()));
        Ok(())
    }
}
fn records(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|s| s.starts_with("    "))
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

#[test]
fn invalid_views_cannot_promote_orphans() {
    let ps = page(vec![waiting()]);
    for (key, bad) in [
        ("truncated", json!(true)),
        ("totalCount", json!(3)),
        (
            "hostScope",
            json!({"hostIds":["local"],"omittedHostIds":["local"]}),
        ),
    ] {
        let mut p = ps.clone();
        p[key] = bad;
        assert!(View::parse(&p, &Listing::default()).is_err());
    }
    let mut p = ps.clone();
    p["worktrees"][0]["agents"][0]
        .as_object_mut()
        .unwrap()
        .remove("parentPaneKey");
    assert!(View::parse(&p, &Listing::default()).is_err());
    for agents in [
        vec![agent("p", "waiting", Some("p"))],
        vec![agent("p", "bad", None)],
        vec![agent("p", "waiting", None), agent("p", "waiting", None)],
    ] {
        assert!(View::parse(&page(vec![tree("t", agents)]), &Listing::default()).is_err());
    }
    assert!(Listing::parse(&json!({"truncated":true,"agents":[]})).is_err());
}

#[test]
fn native_folder_participates_only_in_the_pane_graph() {
    let folder = json!({
        "hostId":"local", "workspaceKind":"folder-workspace", "worktreeId":"folder:f",
        "agents":[agent("parent", "waiting", None)]
    });
    let git = tree("t", vec![agent("child", "blocked", Some("parent"))]);
    let mut ps = page(vec![git, folder]);
    let view = parse(&ps);
    assert_eq!(view.trees.len(), 1);
    let id = view.resolve("identity:t").unwrap();
    assert!(view.trees[id].agents["child"].worker);
    let (_dir, mut store) = fixture();
    store.observe(view, None, NOW).unwrap();
    assert!(store.pending.is_empty());

    for invalid in [
        agent("child", "done", None),
        agent("parent", "done", Some("child")),
    ] {
        let mut bad = ps.clone();
        bad["worktrees"][1]["agents"][0] = invalid;
        assert!(View::parse(&bad, &Listing::default()).is_err());
    }
    ps["worktrees"][1]["agents"][0]
        .as_object_mut()
        .unwrap()
        .remove("parentPaneKey");
    assert!(View::parse(&ps, &Listing::default()).is_err());
}

#[test]
fn only_explicit_native_folders_may_lack_git_identity() {
    for (kind, id) in [
        ("git", "t"),
        ("git", "folder:f"),
        ("folder-workspace", "t"),
        ("folder-workspace", "folder:"),
    ] {
        let mut row = tree(id, vec![]);
        row["workspaceKind"] = json!(kind);
        row.as_object_mut().unwrap().remove("identity");
        assert!(View::parse(&page(vec![row]), &Listing::default()).is_err());
    }
}

#[test]
fn enrich_only_matching_panes_and_reject_partial_pages_or_timestamp_drift() {
    let mut page = page(vec![waiting()]);
    let mut list = json!({"truncated":false, "hostScope":page["hostScope"],"agents":[
        {"worktreeId":"t","paneKey":"p","kind":"chat","orcaSessionId":"enriched","hostId":"local","updatedAt":NOW}
    ]});
    let listing = Listing::parse(&list).unwrap();
    let first = |p: &Value| {
        View::parse(p, &listing)
            .unwrap()
            .trees
            .into_values()
            .next()
            .unwrap()
            .agents
            .remove("p")
            .unwrap()
    };
    assert_eq!(first(&page).session.as_deref(), Some("session-p"));
    assert_eq!(first(&page).kind, None);
    page["worktrees"][0]["agents"][0]["orcaSessionId"] = Value::Null;
    assert_eq!(first(&page).session.as_deref(), Some("enriched"));
    assert_eq!(first(&page).kind.as_deref(), Some("chat"));
    page["worktrees"][0]["agents"][0]["updatedAt"] = json!(NOW + 1);
    assert_eq!(first(&page).session, None);
    page["worktrees"][0]["agents"][0]["updatedAt"] = json!(NOW / 1000);
    assert!(View::parse(&page, &listing).is_err());
    list["totalCount"] = json!(2);
    assert!(Listing::parse(&list).is_err());
}

#[test]
fn cross_tree_parent_and_immediate_orphan() {
    let (_dir, mut s) = fixture();
    let child = tree("t", vec![agent("w", "blocked", Some("p"))]);
    s.observe(
        parse(&page(vec![
            child.clone(),
            tree("other", vec![agent("p", "working", None)]),
        ])),
        None,
        NOW,
    )
    .unwrap();
    assert!(s.pending.is_empty());
    observe(&mut s, child, NOW + 1);
    assert_eq!(s.pending.len(), 1);
    assert_eq!(s.pending.values().next().unwrap().pane, "w");
}

#[test]
fn question_dedupe_ack_reminders_and_resolution() {
    let (_dir, mut s) = fixture();
    let mut t = waiting();
    observe(&mut s, t.clone(), NOW);
    let original = code(&s);
    assert_eq!(s.pending.len(), 1);
    s.pending.clear();
    t["agents"][0]["updatedAt"] = json!(NOW + 30);
    t["agents"][0]["lastAssistantMessage"] = Value::Null;
    observe(&mut s, t, NOW + FOUR_HOURS - 1);
    assert!(s.pending.is_empty());
    observe(&mut s, waiting(), NOW + FOUR_HOURS);
    assert!(s.pending.values().next().unwrap().reminder);
    assert_eq!(s.acknowledge(Some(&original), None).unwrap(), 1);
    assert!(s.pending.is_empty());
    observe(&mut s, waiting(), NOW + 3 * FOUR_HOURS);
    assert!(s.pending.is_empty());
    let mut changed = waiting();
    changed["agents"][0]["lastAssistantMessage"] = json!("new");
    observe(&mut s, changed, NOW + 3 * FOUR_HOURS + 1);
    assert_ne!(code(&s), original);
    assert_eq!(s.pending.len(), 1);
    s.pending.clear();
    observe(
        &mut s,
        tree("t", vec![agent("p", "working", None)]),
        NOW + 3 * FOUR_HOURS + 2,
    );
    assert_eq!(s.data.episodes.len(), 1);
    assert!(s.data.episodes.values().all(|e| e.notice.kind == "stuck"));
    observe(&mut s, tree("t", vec![]), NOW + 3 * FOUR_HOURS + 3);
    assert!(s.data.episodes.is_empty());
}

#[test]
fn stuck_strict_threshold_then_fresh_update() {
    let (_dir, mut s) = fixture();
    let mut t = tree("t", vec![agent("p", "working", None)]);
    for dt in [7_199_999, 7_200_000] {
        observe(&mut s, t.clone(), NOW + dt);
        assert!(s.pending.is_empty());
    }
    observe(&mut s, t.clone(), NOW + 7_200_001);
    assert_eq!(s.pending.values().next().unwrap().kind, "stuck");
    s.pending.clear();
    t["agents"][0]["updatedAt"] = json!(NOW + 7_200_001);
    observe(&mut s, t, NOW + 7_200_002);
    assert!(s.pending.is_empty() && s.data.episodes.is_empty());
}

#[test]
fn worker_veto_unread_once_and_done_once() {
    let (_dir, mut s) = fixture();
    let mut t = tree(
        "t",
        vec![agent("p", "done", None), agent("w", "working", Some("p"))],
    );
    observe(&mut s, t.clone(), NOW);
    t["unread"] = json!(true);
    observe(&mut s, t.clone(), NOW + 1);
    assert!(s.pending.is_empty());
    t["agents"][1]["state"] = json!("done");
    observe(&mut s, t.clone(), NOW + 2);
    assert_eq!(s.pending.len(), 1);
    assert_eq!(s.pending.values().next().unwrap().kind, "unread");
    s.pending.clear();
    t["agents"][1]["state"] = json!("working");
    observe(&mut s, t.clone(), NOW + 3);
    t["agents"][1]["state"] = json!("done");
    observe(&mut s, t.clone(), NOW + 4);
    assert!(s.pending.is_empty());
    t["agents"][0]["stateStartedAt"] = json!(NOW + 5);
    observe(&mut s, t.clone(), NOW + 5);
    assert_eq!(s.pending.values().next().unwrap().kind, "done");
    s.pending.clear();
    observe(&mut s, t, NOW + 6);
    assert!(s.pending.is_empty());
}

#[test]
fn down_once_and_recovery_requires_complete_view() {
    let (_dir, mut s) = fixture();
    observe(&mut s, waiting(), NOW);
    s.pending.clear();
    s.down(NOW + 1).unwrap();
    assert_eq!(s.pending.len(), 1);
    s.pending.clear();
    s.down(NOW + 2).unwrap();
    let mut p = page(vec![]);
    p["installationId"] = json!("different");
    s.observe(parse(&p), None, NOW + 3).unwrap();
    assert!(s.pending.is_empty());
    assert_eq!(s.data.episodes.len(), 2);
    observe(&mut s, waiting(), NOW + 4);
    assert_eq!(s.pending.len(), 1);
    assert_eq!(s.pending.values().next().unwrap().kind, "recovered");
}

#[test]
fn restart_lock_and_ack_handoff() {
    let (dir, s) = fixture();
    assert!(Store::open(dir.path(), s.cfg.clone(), false).is_err());
    let cfg = s.cfg.clone();
    drop(s);
    let mut s = Store::open(dir.path(), cfg, true).unwrap();
    observe(&mut s, waiting(), NOW);
    let original = code(&s);
    let cfg = s.cfg.clone();
    drop(s);
    let mut s = Store::open(dir.path(), cfg.clone(), true).unwrap();
    assert_eq!(s.acknowledge(Some(&original), None).unwrap(), 1);
    subscribe(&mut s, A);
    drop(s);
    let mut s = Store::open(dir.path(), cfg, false).unwrap();
    observe(&mut s, waiting(), NOW + FOUR_HOURS);
    assert_eq!(code(&s), original);
    assert!(s.pending.is_empty());
    assert_eq!(
        s.data.alerts(Some(A), &s.cfg)["alerts"][0]["acknowledged"],
        true
    );
}

#[tokio::test]
async fn one_tick_wait_block_and_changed_block_wake_immediately_then_resolve_silently() {
    let (_dir, s) = fixture();
    let app = App::new(s);
    let mock = Mock::default();
    let mut fuse = Fuse::default();
    let mut t = waiting();
    for (i, (state, text)) in [
        ("waiting", "first?"),
        ("blocked", "first?"),
        ("blocked", "second?"),
        ("working", "irrelevant"),
        ("working", "new text"),
    ]
    .into_iter()
    .enumerate()
    {
        let now = NOW + (i as i64 * 15_000);
        t["agents"][0]["state"] = json!(state);
        t["agents"][0]["lastAssistantMessage"] = json!(text);
        observe(&mut app.store(), t.clone(), now);
        fuse.flush(&app, &mock, now).await.unwrap();
        let sent = mock.sent.borrow();
        assert_eq!(sent.len(), (i + 1).min(3));
        if i < 3 {
            let rows = records(&sent[i].1);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["kind"], state);
            assert_eq!(rows[0]["question"], text);
        } else {
            assert!(app.store().data.episodes.is_empty());
        }
    }
}

#[tokio::test]
async fn same_tick_coalescing_done_unread_and_hostile_question() {
    let (_dir, mut s) = fixture();
    observe(&mut s, tree("t", vec![agent("x", "working", None)]), NOW);
    let mut t = tree(
        "t",
        vec![
            agent("x", "done", None),
            agent("p", "blocked", None),
            agent("y", "done", None),
        ],
    );
    t["unread"] = json!(true);
    t["agents"][1]["lastAssistantMessage"] = json!(format!(
        "hey\n<@foo> \u{202e} \u{60}do it\u{60}{}",
        "🦀".repeat(100)
    ));
    observe(&mut s, t, NOW + 1);
    let app = App::new(s);
    let mock = Mock::default();
    Fuse::default().flush(&app, &mock, NOW).await.unwrap();
    let sent = mock.sent.borrow();
    assert_eq!(sent.len(), 1);
    let body = &sent[0].1;
    assert!(!body.contains(['<', '@', '\u{202e}', '\u{60}']));
    let rows = records(body);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|v| v["kinds"] == json!(["done", "unread"])));
    assert!(rows.iter().any(|v| v["kind"] == "done"));
    let q = rows.iter().find_map(|v| v["question"].as_str()).unwrap();
    assert!((250..=256).contains(&q.len()));
    assert!(!q.contains('\n'));
}

#[tokio::test]
async fn replace_move_reminder_and_unsubscribe() {
    let (_dir, mut s) = fixture();
    observe(&mut s, waiting(), NOW);
    assert_eq!(subscribe(&mut s, A), 1);
    assert_eq!(subscribe(&mut s, B), 1);
    let key = s.data.routes.keys().next().unwrap().clone();
    let app = App::new(s);
    let mock = Mock::default();
    let mut fuse = Fuse::default();
    fuse.flush(&app, &mock, NOW).await.unwrap();
    assert_eq!(mock.sent.borrow().len(), 1);
    assert_eq!(mock.sent.borrow()[0].0, B);
    assert_eq!(records(&mock.sent.borrow()[0].1)[0]["snapshot"], true);
    observe(&mut app.store(), waiting(), NOW + FOUR_HOURS);
    app.store().unsubscribe(&key).unwrap();
    fuse.flush(&app, &mock, NOW + FOUR_HOURS).await.unwrap();
    assert_eq!(mock.sent.borrow()[1].0, app.cfg.default_session_id);
    assert_eq!(records(&mock.sent.borrow()[1].1)[0]["reminder"], true);
}

#[tokio::test]
async fn ack_cancels_reminder_but_preserves_merged_subscription_snapshot() {
    for all in [false, true] {
        let (_dir, mut s) = fixture();
        observe(&mut s, waiting(), NOW);
        let original = code(&s);
        s.pending.clear();
        observe(&mut s, waiting(), NOW + FOUR_HOURS);
        assert!(s.pending.values().next().unwrap().reminder);
        assert_eq!(subscribe(&mut s, A), 1);
        assert_eq!(s.pending.len(), 1);
        let count = if all {
            s.acknowledge(None, Some(A))
        } else {
            s.acknowledge(Some(&original), None)
        };
        assert_eq!(count.unwrap(), 1);
        let app = App::new(s);
        let mock = Mock::default();
        let mut fuse = Fuse::default();
        fuse.flush(&app, &mock, NOW + FOUR_HOURS).await.unwrap();
        observe(&mut app.store(), waiting(), NOW + 2 * FOUR_HOURS);
        fuse.flush(&app, &mock, NOW + 2 * FOUR_HOURS).await.unwrap();
        let sent = mock.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, A);
        let rows = records(&sent[0].1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["code"], original);
        assert_eq!(rows[0]["snapshot"], true);
        assert_eq!(rows[0]["question"], "question?");
        assert!(rows[0].get("reminder").is_none());
    }
}

#[test]
fn subscription_refreshes_queued_question_after_session_enrichment() {
    let (_dir, mut s) = fixture();
    let mut unidentified = waiting();
    unidentified["agents"][0]["orcaSessionId"] = Value::Null;
    observe(&mut s, unidentified.clone(), NOW);
    s.pending.clear();
    observe(&mut s, unidentified, NOW + FOUR_HOURS);
    assert!(s.pending.values().next().unwrap().agent_id.is_none());
    observe(&mut s, waiting(), NOW + FOUR_HOURS + 1);
    assert_eq!(subscribe(&mut s, A), 1);
    assert_eq!(s.pending.len(), 1);
    let snapshot = s.pending.values().next().unwrap();
    assert_eq!(snapshot.agent_id.as_deref(), Some("session-p"));
    assert!(snapshot.snapshot && !snapshot.reminder);
}

#[tokio::test]
async fn retries_preserve_route_until_chat_specific_failure() {
    let (_dir, mut s) = fixture();
    observe(&mut s, waiting(), NOW);
    subscribe(&mut s, A);
    let app = App::new(s);
    let mock = Mock::default();
    let mut fuse = Fuse::default();
    for failure in [Failure::Retry, Failure::Unknown] {
        *mock.bad.borrow_mut() = Some((A.into(), failure));
        fuse.flush(&app, &mock, NOW).await.unwrap();
        assert_eq!(app.store().data.routes.len(), 1);
        assert!(mock.sent.borrow().is_empty());
    }
    app.store().down(NOW + 1).unwrap();
    *mock.bad.borrow_mut() = Some((A.into(), Failure::Missing));
    fuse.flush(&app, &mock, NOW + 2).await.unwrap();
    let sent = mock.sent.borrow();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, app.cfg.default_session_id);
    assert!(sent[0].1.contains("Subscription removed"));
    assert!(sent[0].1.contains("question?"));
    assert_eq!(records(&sent[0].1).len(), 2);
    assert!(app.store().data.routes.is_empty());
}

#[tokio::test]
async fn fuse_collapses_at_next_hour() {
    let (_dir, mut s) = fixture();
    s.cfg.fuse_wakes_per_chat_hour = 1;
    observe(&mut s, waiting(), NOW);
    let app = App::new(s);
    let mock = Mock::default();
    let mut fuse = Fuse::default();
    fuse.flush(&app, &mock, NOW).await.unwrap();
    for i in 1..=3 {
        let mut t = waiting();
        t["agents"][0]["lastAssistantMessage"] = json!(format!("q{i}"));
        observe(&mut app.store(), t, NOW + i);
        fuse.flush(&app, &mock, NOW + i).await.unwrap();
    }
    assert_eq!(mock.sent.borrow().len(), 1);
    fuse.flush(&app, &mock, NOW + 3_600_000).await.unwrap();
    let sent = mock.sent.borrow();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].1.contains("Hourly summary"));
    assert_eq!(records(&sent[1].1).len(), 3);
}

#[tokio::test]
async fn deferred_question_follows_route_and_retry_without_marking_later_wakes() {
    let (_dir, mut s) = fixture();
    s.cfg.fuse_wakes_per_chat_hour = 1;
    observe(&mut s, waiting(), NOW);
    let app = App::new(s);
    let mock = Mock::default();
    let mut fuse = Fuse::default();
    fuse.flush(&app, &mock, NOW).await.unwrap();

    let mut changed = waiting();
    changed["agents"][0]["lastAssistantMessage"] = json!("Another question?");
    observe(&mut app.store(), changed, NOW + 1);
    fuse.flush(&app, &mock, NOW + 1).await.unwrap();
    assert_eq!(mock.sent.borrow().len(), 1);
    assert_eq!(subscribe(&mut app.store(), A), 1);
    *mock.bad.borrow_mut() = Some((A.into(), Failure::Retry));
    fuse.flush(&app, &mock, NOW + 2).await.unwrap();
    fuse.flush(&app, &mock, NOW + 3).await.unwrap();
    assert!(app.store().pending.is_empty());

    observe(&mut app.store(), waiting(), NOW + 3_600_000);
    fuse.flush(&app, &mock, NOW + 3_600_000).await.unwrap();
    let sent = mock.sent.borrow();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].0, A);
    assert!(sent[1].1.contains("Hourly summary"));
    let rows = records(&sent[1].1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["snapshot"], true);
    assert_eq!(rows[0]["question"], "Another question?");
    assert!(!sent[2].1.contains("Hourly summary"));
}

#[tokio::test]
async fn archived_route_survives_failed_delivery_and_confirmed_removal() {
    let (_dir, mut s) = fixture();
    observe(&mut s, waiting(), NOW);
    subscribe(&mut s, A);
    s.pending.clear();
    let mut t = tree("t", vec![agent("p", "done", None)]);
    t["isArchived"] = json!(true);
    observe(&mut s, t, NOW + 1);
    let app = App::new(s);
    let mock = Mock::default();
    let mut fuse = Fuse::default();
    *mock.bad.borrow_mut() = Some((A.into(), Failure::Retry));
    fuse.flush(&app, &mock, NOW + 2).await.unwrap();
    app.store()
        .observe(parse(&page(vec![])), Some(&BTreeSet::new()), NOW + 3)
        .unwrap();
    assert_eq!(app.store().data.routes.len(), 1);
    fuse.flush(&app, &mock, NOW + 4).await.unwrap();
    let sent = mock.sent.borrow();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, A);
    assert_eq!(records(&sent[0].1)[0]["kind"], "done");
    assert!(app.store().data.routes.is_empty());
}

#[tokio::test]
async fn rename_archive_final_done_and_recreate() {
    let (_dir, mut s) = fixture();
    observe(&mut s, waiting(), NOW);
    subscribe(&mut s, A);
    s.pending.clear();
    let mut t = waiting();
    t["displayName"] = json!("new");
    t["isArchived"] = json!(true);
    t["agents"][0]["state"] = json!("done");
    observe(&mut s, t.clone(), NOW + 10);
    assert_eq!(s.data.routes.len(), 1);
    let app = App::new(s);
    let mock = Mock::default();
    Fuse::default().flush(&app, &mock, NOW + 10).await.unwrap();
    assert_eq!(mock.sent.borrow()[0].0, A);
    assert!(mock.sent.borrow()[0].1.contains("new"));
    assert!(app.store().data.routes.is_empty());
    t["identity"]["instanceId"] = json!("new-instance");
    t["isArchived"] = json!(false);
    t["agents"][0]["state"] = json!("waiting");
    observe(&mut app.store(), t, NOW + 11);
    Fuse::default().flush(&app, &mock, NOW + 11).await.unwrap();
    assert_eq!(mock.sent.borrow()[1].0, app.cfg.default_session_id);
}

#[test]
fn missing_route_requires_inventory_confirmation() {
    let (_dir, mut s) = fixture();
    observe(&mut s, waiting(), NOW);
    subscribe(&mut s, A);
    s.pending.clear();
    s.observe(parse(&page(vec![])), None, NOW + 1).unwrap();
    assert_eq!(s.data.routes.len(), 1);
    s.observe(parse(&page(vec![])), Some(&BTreeSet::new()), NOW + 2)
        .unwrap();
    assert!(s.data.routes.is_empty());
}

#[test]
fn session_enrichment_keeps_ack_but_replacement_reopens() {
    let (_dir, mut s) = fixture();
    let mut t = waiting();
    t["agents"][0]["orcaSessionId"] = Value::Null;
    observe(&mut s, t, NOW);
    let first = code(&s);
    s.acknowledge(Some(&first), None).unwrap();
    s.pending.clear();
    observe(&mut s, waiting(), NOW + 1);
    assert_eq!(code(&s), first);
    assert!(s.pending.is_empty());
    let mut replacement = waiting();
    replacement["agents"][0]["orcaSessionId"] = json!("new");
    observe(&mut s, replacement, NOW + 2);
    assert_ne!(code(&s), first);
    assert_eq!(s.pending.len(), 1);
}

#[test]
fn digest_precedes_excerpt_limit_and_ack_is_scoped() {
    let (_dir, mut s) = fixture();
    let mut t = waiting();
    let text = "z".repeat(256);
    t["agents"][0]["lastAssistantMessage"] = json!(format!("{text} one"));
    observe(&mut s, t.clone(), NOW);
    subscribe(&mut s, A);
    let first = code(&s);
    assert_eq!(s.acknowledge(None, Some(B)).unwrap(), 0);
    assert_eq!(s.acknowledge(None, Some(A)).unwrap(), 1);
    t["agents"][0]["lastAssistantMessage"] = json!(format!("{text} two"));
    observe(&mut s, t, NOW + 1);
    assert_ne!(code(&s), first);
    assert_eq!(
        s.data.alerts(Some(A), &s.cfg)["alerts"][0]["question"],
        text
    );
}

#[test]
fn initial_busy_unread_and_main_agent_override() {
    let (_dir, mut s) = fixture();
    let mut t = waiting();
    t["unread"] = json!(true);
    t["agents"][0]["mainAgent"] = json!({"state":"working","stateStartedAt":NOW});
    observe(&mut s, t.clone(), NOW);
    assert!(s.pending.is_empty());
    t["agents"][0]["mainAgent"]["state"] = json!("done");
    observe(&mut s, t, NOW + 1);
    assert_eq!(s.pending.len(), 2);
    assert!(s.data.episodes.is_empty());
}

#[test]
fn config_rejects_invalid_uuid_and_zero_fuse() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let valid = include_str!("../config.example.toml");
    for bad in [
        valid.replace("aaaaaaaa-", "AAAAAAAA-"),
        valid.replace("= 30", "= 0"),
        valid.replace("= 15", "= 0"),
    ] {
        fs::write(&path, bad).unwrap();
        assert!(Config::load(&path).is_err());
    }
}

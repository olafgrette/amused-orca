"""Synthetic rows only. Even the CLI tests use a stub process."""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
import subprocess
import unittest
from unittest.mock import patch

import spike

NOW = 1_800_000_000_000


def pane(name, state="working", parent=None, text=None, updated=NOW):
    return dict(paneKey=name, parentPaneKey=parent, state=state, updatedAt=updated,
                lastAssistantMessage=text)


def tree(name, *agents, unread=False):
    return dict(hostId="local", identity=dict(executionHostId="local", instanceId=name),
                worktreeId=name, unread=unread, agents=list(agents))


def pair(*trees):
    listing, ps = (dict(truncated=False, hostScope=dict(hostIds=["local"], omittedHostIds=[]))
                   for _ in range(2))
    listing["agents"] = [
        dict(worktreeId=t["worktreeId"], hostId=t["hostId"], paneKey=a["paneKey"],
             orcaSessionId=a.get("orcaSessionId"))
        for t in trees for a in t["agents"]
    ]
    ps.update(installationId="example", worktrees=list(trees), totalCount=len(trees))
    return listing, ps


def snapshot(*agents, unread=False):
    return spike.sample(*pair(tree("t", *agents, unread=unread)))


class ProbeTest(unittest.TestCase):
    def test_parent_in_another_tree_and_orphan(self):
        worker = pane("w", "waiting", parent="c")
        combined = spike.sample(*pair(tree("t", worker), tree("other", pane("c"))))
        self.assertEqual(combined.coverage["workers"], 1)
        self.assertEqual(spike.compare(None, combined, NOW), {})
        orphan = snapshot(worker)
        self.assertEqual(orphan.coverage["orphan_candidates"], 1)
        self.assertNotIn("waiting", spike.compare(combined, orphan, NOW))
        confirmed = spike.sample(*pair(tree("t", worker)), previous=orphan)
        self.assertEqual(spike.compare(orphan, confirmed, NOW)["waiting"], 1)
        repeated = spike.sample(*pair(tree("t", worker)), previous=confirmed)
        self.assertNotIn("waiting", spike.compare(confirmed, repeated, NOW))

    def test_question_changes_and_repeats(self):
        a = snapshot(pane("a", "waiting", text="one"))
        b = snapshot(pane("a", "waiting", text="two"))
        c = snapshot(pane("a", "blocked", text="two"))
        self.assertEqual(spike.compare(None, a, NOW), {"waiting": 1})
        self.assertNotIn("waiting", spike.compare(a, a, NOW))
        self.assertEqual(spike.compare(a, b, NOW)["waiting"], 1)
        self.assertEqual(spike.compare(b, c, NOW)["blocked"], 1)

    def test_temporary_missing_preview(self):
        first = snapshot(pane("a", "waiting", text="one\r\ntwo"))
        gap = spike.sample(*pair(tree("t", pane("a", "waiting"))), previous=first)
        last = snapshot(pane("a", "waiting", text="one\ntwo"))
        self.assertNotIn("waiting", spike.compare(first, gap, NOW))
        self.assertNotIn("waiting", spike.compare(gap, last, NOW))

    def test_non_atomic_pair_does_not_supply_ancestry(self):
        listing, ps = pair(tree("t", pane("c"), pane("w", "blocked", parent="c")))
        listing["agents"].pop(0)
        a = spike.sample(listing, ps)
        self.assertEqual(a.coverage["matched"], 1)
        self.assertEqual(a.coverage["workers"], 1)
        self.assertNotIn("blocked", spike.compare(None, a, NOW))
        listing["truncated"] = True
        with self.assertRaises(spike.InvalidSnapshot):
            spike.sample(listing, ps)

    def test_unread_includes_worker_activity_done_once(self):
        busy = snapshot(pane("a", "done"), pane("b", parent="a"), unread=True)
        done = snapshot(pane("a", "done"), unread=True)
        self.assertEqual(spike.compare(None, done, NOW), {})
        self.assertEqual(spike.compare(busy, done, NOW), {"unread_edges": 1})
        self.assertEqual(spike.compare(snapshot(pane("a")), done, NOW)["done"], 1)
        self.assertEqual(spike.compare(done, done, NOW), {"unread_edges": 0})

    def test_stuck_threshold_and_main_agent(self):
        row = pane("x", "waiting", updated=NOW - 7_200_000)
        row["mainAgent"] = {"state": "working"}
        a = snapshot(row)
        self.assertEqual(spike.compare(None, a, NOW), {})
        self.assertEqual(spike.compare(None, a, NOW + 1), {"stuck_now": 1})

    def test_session_replacement_and_null_id(self):
        row = pane("x", "waiting")
        a = snapshot(row)
        row["orcaSessionId"] = "first"
        b = snapshot(row)
        row["orcaSessionId"] = "second"
        self.assertNotIn("waiting", spike.compare(a, b, NOW))
        self.assertEqual(spike.compare(b, snapshot(row), NOW)["waiting"], 1)

    def test_scope_and_schema(self):
        for key, value in [("truncated", True), ("totalCount", 2),
                           ("hostScope", {"hostIds": [], "omittedHostIds": ["local"]})]:
            listing, ps = pair(tree("t"))
            ps[key] = value
            with self.assertRaises(spike.InvalidSnapshot):
                spike.sample(listing, ps)
        row = pane("x")
        del row["parentPaneKey"]
        for agents in [[row], [pane("x", "new")], [pane("x"), pane("x")],
                       [pane("x", parent="y"), pane("y", parent="x")]]:
            with self.assertRaises(spike.InvalidSnapshot):
                snapshot(*agents)

    @patch("spike.subprocess.run")
    def test_fixed_commands_and_no_payload_in_output(self, run):
        marker = "untrusted\n`do something`"
        data = pair(tree("t", pane(marker, "blocked", text=marker)))
        run.side_effect = [
            subprocess.CompletedProcess([], 0, json.dumps({"ok": True, "result": d}), marker)
            for d in data
        ]
        output = StringIO()
        with patch("sys.argv", ["spike.py", "--samples", "1"]), redirect_stdout(output):
            self.assertEqual(spike.main(), 0)
        self.assertEqual(json.loads(output.getvalue())["changes"], {"blocked": 1})
        self.assertNotIn("untrusted", output.getvalue())
        self.assertEqual([c.args[0] for c in run.call_args_list], [
            ["orca-ide", "agent", "list", "--environment", "local", "--json"],
            ["orca-ide", "worktree", "ps", "--environment", "local", "--limit", "10000", "--json"]
        ])

    @patch("spike.subprocess.run")
    def test_errors_are_redacted_and_stop_sampling(self, run):
        for code in (0, 1):
            run.return_value = subprocess.CompletedProcess([], code, b"untrusted", b"untrusted")
            output = StringIO()
            with patch("sys.argv", ["spike.py"]), redirect_stderr(output):
                self.assertEqual(spike.main(), 1)
            self.assertNotIn("untrusted", output.getvalue())
            self.assertIn("rejected", output.getvalue())

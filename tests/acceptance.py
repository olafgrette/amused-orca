"""Private AMuseD Unix broker, simulated Muse and a PATH containing only a stub Orca."""

import asyncio
from contextlib import asynccontextmanager, closing
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest

from amused.broker import serve_local
from amused.operator_api import OperatorAPI
from amused.providers import ProviderRegistry

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/release/amused-orca"
DEFAULT = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
SIDE = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
TREE = "identity:test"
SCOPE = {"hostIds": ["local"], "omittedHostIds": []}

STUB = r"""
import sys, json, time, os
from pathlib import Path
assert 'ORCA_TERMINAL_HANDLE' not in os.environ
assert sys.argv[-3:] == ['--environment', 'local', '--json']
args = sys.argv[1:-3]
body = sys.stdin.read()
with open('calls', 'a') as f:
    f.write(json.dumps(args) + '\n')
cmd = ' '.join(args[:2])
if cmd == "worktree ps":
    result = json.loads(Path('ps').read_text())
    if result == 'down':
        print(json.dumps({'ok':False, 'error':{'code':'runtime_unavailable'}}))
        sys.exit(1)
elif cmd == "agent list":
    result = json.loads(Path('agents').read_text())
elif cmd == "status":
    result = {'app':{'desktopWindowStatus':'blocked'},'runtime':{'state':'ready','reachable':True}}
elif cmd == "worktree list":
    result = json.loads(Path('ps').read_text())
elif cmd == "agent send" and args[2] == "stale":
    result = {"status":"admitted_submitted"}
elif cmd == "agent read" and args[2] == "stale":
    result = {"entries":["old history"]}
elif "slow" in args:
    time.sleep(5)
    result = {}
elif "refuse" in args:
    print('sensitive fixture', file=sys.stderr)
    code = "agent_unknown" if cmd == "agent send" else "agent_not_found"
    print(json.dumps({'ok':False,'error':{'code':code,'message':'sensitive fixture'}}))
    sys.exit(1)
else:
    result = {'args':args,'body':body}
print(json.dumps({'ok':True,'result':result}))
"""


class Muse:
    def __init__(self):
        self.registered = asyncio.Event()
        self.registered.set()
        self.active = {DEFAULT, SIDE}
        self.sent = asyncio.Queue()
        self.drop = False

    async def open_side_chat(self, session_id):
        return SimpleNamespace(session_id=session_id, exists=session_id in self.active)

    async def send_chat(self, text, session_id, **options):
        await self.sent.put((session_id, text))
        if self.drop:
            self.drop = False
            raise ConnectionError("drop simulated reply")
        ack = {"message_id": "fixture", "session_id": session_id, "is_thread": True}
        return {"ok": True, "status": 200, "response": {"result": ack}}


class ProviderTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)
        self.socket = self.dir / "broker.sock"
        self.config = self.dir / "orca.toml"
        self.config.write_text(
            f'default_session_id="{DEFAULT}"\npoll_seconds=1\n'
            "remind_seconds=14400\nfuse_wakes_per_chat_hour=30\n"
        )
        stub = self.dir / "orca-ide"
        stub.write_text(f"#!{sys.executable}\n{STUB}")
        stub.chmod(0o700)
        self.env = dict(
            HOME=str(self.dir),
            PATH=str(self.dir),
            ORCA_TERMINAL_HANDLE="must-not-inherit",
            STATE_DIRECTORY=str(self.dir),
            AMUSED_SOCKET=str(self.socket),
        )
        self.muse = Muse()
        self.registry = ProviderRegistry()
        host = SimpleNamespace(
            providers=self.registry,
            service=SimpleNamespace(shell=SimpleNamespace(session=self.muse)),
        )
        self.api = OperatorAPI(host)
        self.agent = dict(
            hostId="local",
            paneKey="pane",
            orcaSessionId="A",
            worktreeId="id",
            state="waiting",
            parentPaneKey=None,
            updatedAt=1800000000000,
            stateStartedAt=1800000000000,
            lastAssistantMessage="Read me?",
            kind="chat",
        )
        worker = dict(
            self.agent,
            paneKey="worker",
            parentPaneKey="pane",
            orcaSessionId="B",
            lastAssistantMessage="hidden worker",
        )
        tree = dict(
            identity=dict(key="test", instanceId="i", executionHostId="local"),
            hostId="local",
            worktreeId="id",
            displayName="Fixture",
            isArchived=False,
            unread=False,
            agents=[self.agent, worker],
        )
        self.page = dict(
            hostScope=SCOPE, installationId="test", truncated=False, totalCount=1, worktrees=[tree]
        )
        self.agents = dict(hostScope=SCOPE, truncated=False, agents=tree["agents"])
        self.write("ps", self.page)
        self.write("agents", self.agents)
        self.process = None
        self.addAsyncCleanup(self.stop)

    def write(self, name, data):
        tmp = self.dir / "next"
        tmp.write_text(json.dumps(data))
        tmp.replace(self.dir / name)

    @asynccontextmanager
    async def broker(self):
        async with serve_local(
            self.socket,
            dict,
            api=self.api,
            operator_uid=os.getuid(),
            provider_grants={os.getuid(): {"orca"}},
        ):
            yield

    async def command(self, *args):
        return await asyncio.create_subprocess_exec(
            BINARY,
            *args,
            self.config,
            env=self.env,
            cwd=self.dir,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )

    async def start(self):
        self.process = await self.command()
        await self.ready()

    async def ready(self):
        async with asyncio.timeout(8):
            while not self.registry.commands():
                if self.process.returncode is not None:
                    self.fail((await self.process.stderr.read()).decode())
                await asyncio.sleep(0.02)
        expected = {
            "status",
            "worktree.list",
            "worktree.create",
            "agents.list",
            "agent.read",
            "agent.send",
            "agent.launch",
            "alerts.list",
            "subscriptions.list",
            "subscribe",
            "unsubscribe",
            "ack",
        }
        self.assertEqual(set(self.registry.commands()), {"orca." + name for name in expected})

    async def stop(self):
        if self.process:
            if self.process.returncode is None:
                self.process.terminate()
            _, log = await asyncio.wait_for(self.process.communicate(), 5)
            self.assertNotIn(b"sensitive fixture", log)
            self.assertNotIn(b"Read me?", log)
            self.process = None

    async def invoke(self, name, /, **args):
        reply = await self.registry.invoke(
            "orca." + name, args, time.monotonic() + 3, self.registry.commands()
        )
        self.assertTrue(reply.get("ok"), reply)
        return reply["payload"]

    async def wake(self, session=DEFAULT):
        target, text = await asyncio.wait_for(self.muse.sent.get(), 8)
        self.assertEqual(target, session)
        self.assertNotIn("hidden worker", text)
        return [json.loads(line) for line in text.splitlines() if line.startswith("    ")]

    async def test_tools(self):
        async with self.broker():
            await self.start()
            (alert,) = await self.wake()
            self.assertEqual(alert["kind"], "waiting")
            self.assertEqual(alert["selector"], TREE)
            self.assertEqual((await self.invoke("status"))["desktop"], "blocked")
            (tree,) = (await self.invoke("worktree.list"))["trees"]
            self.assertEqual(tree["session_id"], DEFAULT)
            self.assertEqual(tree["worktree"], alert["selector"])
            self.assertFalse(tree["unread"])
            self.assertFalse(tree["working"])
            self.assertEqual(len((await self.invoke("agents.list"))["agents"]), 1)
            self.assertEqual(
                len((await self.invoke("agents.list", worktree=TREE, workers=True))["agents"]), 2
            )
            self.assertEqual((await self.invoke("alerts.list"))["alerts"][0]["code"], alert["code"])
            calls = [
                ("agent.read", dict(agent_id="A", limit=5), ["agent", "read", "A", "--limit", "5"]),
                ("agent.send", dict(agent_id="A", text="hi"), ["agent", "send", "A", "hi"]),
                (
                    "agent.send",
                    dict(agent_id="A", text="2", steer=True),
                    ["agent", "send", "A", "2", "--now"],
                ),
                (
                    "agent.send",
                    dict(agent_id="A", text="hi", steer=True),
                    ["agent", "send", "A", "hi", "--now"],
                ),
                (
                    "agent.launch",
                    dict(
                        worktree=TREE,
                        agent="codex",
                        surface="chat",
                        model="model",
                        effort="low",
                        prompt="go",
                    ),
                    [
                        "agent",
                        "launch",
                        "--worktree",
                        TREE,
                        "--agent",
                        "codex",
                        "--prompt",
                        "go",
                        "--surface",
                        "chat",
                        "--model",
                        "model",
                        "--effort",
                        "low",
                    ],
                ),
                (
                    "worktree.create",
                    dict(repo_id="P", name="demo", base="master"),
                    [
                        "worktree",
                        "create",
                        "--repo",
                        "id:P",
                        "--name",
                        "demo",
                        "--base-branch",
                        "master",
                        "--no-parent",
                        "--setup",
                        "skip",
                    ],
                ),
            ]
            for name, args, expected in calls:
                with self.subTest(command=name):
                    self.assertEqual(
                        await self.invoke(name, **args),
                        dict(args=expected, body=""),
                    )
            for name, args in [
                ("subscribe", dict(worktree=TREE, session_id="invalid")),
                ("ack", dict(all=True)),
                ("agent.send", dict(agent_id="A", text="--help")),
                ("agent.read", dict(agent_id="A", limit=True)),
                ("status", dict(unknown=1)),
            ]:
                self.assertEqual(
                    await self.invoke(name, **args), {"error": {"code": "invalid_arguments"}}
                )
            self.assertEqual(
                await self.invoke("agent.send", agent_id="A", text="slow", timeout_ms=100),
                {"error": {"code": "timeout"}},
            )
            self.assertEqual(await self.invoke("ack", code=alert["code"]), {"acknowledged": 1})

    async def test_current_session_required_before_read_queue_or_steer(self):
        async with self.broker():
            await self.start()
            await self.wake()
            # The sampled view still knows A. Only a different local session
            # and a remote namesake remain in the current listing.
            current = dict(self.agent, orcaSessionId="A2")
            remote = dict(self.agent, hostId="remote")
            self.write("agents", dict(self.agents, agents=[current, remote]))
            for name, args in [
                ("agent.send", dict(agent_id="stale", text="hi")),
                ("agent.send", dict(agent_id="stale", text="hi", steer=True)),
                ("agent.read", dict(agent_id="stale")),
                ("agent.send", dict(agent_id="A", text="hi")),
                ("agent.read", dict(agent_id="orca_session_id:A")),
            ]:
                with self.subTest(command=name, args=args):
                    self.assertEqual(
                        await self.invoke(name, **args), {"error": {"code": "session_not_found"}}
                    )
            self.write("agents", dict(self.agents, truncated=True))
            self.assertEqual(
                await self.invoke("agent.send", agent_id="A", text="hi", steer=True),
                {"error": {"code": "incomplete_snapshot"}},
            )
            calls = [json.loads(line)[:2] for line in (self.dir / "calls").read_text().splitlines()]
            self.assertNotIn(["agent", "send"], calls)
            self.assertNotIn(["agent", "read"], calls)

            self.write("agents", dict(self.agents, agents=[current]))
            result = await self.invoke("agent.read", agent_id="orca_session_id:A2")
            self.assertEqual(result["args"], ["agent", "read", "orca_session_id:A2", "--limit", "20"])
            # A session can disappear between the list and the command.
            self.write("agents", dict(self.agents, agents=[dict(current, orcaSessionId="refuse")]))
            self.assertEqual(
                await self.invoke("agent.read", agent_id="refuse"),
                {"error": {"code": "session_not_found"}},
            )
            self.assertEqual(
                await self.invoke("agent.send", agent_id="refuse", text="hi"),
                {"error": {"code": "session_not_found"}},
            )

    async def test_exclusive_routing_and_dead_chat(self):
        async with self.broker():
            await self.start()
            await self.wake()
            self.assertEqual(
                (await self.invoke("subscribe", worktree=TREE, session_id=SIDE))["snapshot_count"],
                1,
            )
            self.assertTrue((await self.wake(SIDE))[0]["snapshot"])
            self.assertEqual(
                (await self.invoke("subscriptions.list"))["routes"],
                [{"worktree": TREE, "session_id": SIDE}],
            )
            self.assertEqual(
                (await self.invoke("ack", all=True, session_id=DEFAULT))["acknowledged"], 0
            )
            self.assertEqual(
                (await self.invoke("ack", all=True, session_id=SIDE))["acknowledged"], 1
            )
            self.assertEqual(
                (await self.invoke("unsubscribe", worktree=TREE))["session_id"], DEFAULT
            )
            await self.invoke("subscribe", worktree=TREE, session_id=SIDE)
            await self.wake(SIDE)
            self.muse.active.remove(SIDE)
            self.agent["lastAssistantMessage"] = "Changed?"
            self.write("ps", self.page)
            (row,) = await self.wake()
            self.assertIn("removed", row["note"])
            self.assertEqual(row["question"], "Changed?")
            self.assertFalse((await self.invoke("subscriptions.list"))["routes"])
            self.assertEqual(
                await self.invoke("subscribe", worktree=TREE, session_id=SIDE),
                {"error": {"code": "chat_missing"}},
            )

    async def test_broker_restart_and_ambiguous_send(self):
        async with self.broker():
            await self.start()
            await self.wake()
        self.agent["state"] = "blocked"
        self.write("ps", self.page)
        self.muse.drop = True
        async with self.broker():
            await self.ready()
            (first,) = await self.wake()
            (second,) = await self.wake()
            self.assertEqual(first["kind"], "blocked")
            self.assertEqual(first, second)
            self.assertEqual((await self.invoke("status"))["source"], "ready")

    async def test_partial_freeze_cadence_and_recovery(self):
        async with self.broker():
            await self.start()
            await self.wake()
            self.write("ps", dict(self.page, truncated=True, worktrees=[], totalCount=0))
            await asyncio.sleep(1.4)
            self.assertEqual((await self.invoke("status"))["source"], "incomplete_snapshot")
            self.assertEqual(len((await self.invoke("alerts.list"))["alerts"]), 1)
            self.write("ps", "down")
            self.assertEqual((await self.wake())[0]["kind"], "unreachable")
            self.write("ps", self.page)
            self.write("agents", dict(self.agents, truncated=True))
            self.assertEqual((await self.wake())[0]["kind"], "recovered")
            await asyncio.sleep(1.25)
            self.assertEqual((await self.invoke("status"))["source"], "incomplete_snapshot")
            calls = [json.loads(line)[:2] for line in (self.dir / "calls").read_text().splitlines()]
            self.assertEqual(calls.count(["agent", "list"]), 2)
            self.assertEqual(calls.count(["worktree", "ps"]), 5)
            self.assertTrue(self.muse.sent.empty())

    async def test_shadow_cutover(self):
        async with self.broker():
            self.process = await self.command("--shadow")
            line = await asyncio.wait_for(self.process.stderr.readline(), 3)
            self.assertIn(b"source=ready", line)
            self.assertFalse(self.registry.commands())
            self.assertTrue(self.muse.sent.empty())
            await self.stop()
            proc = await self.command("--alerts")
            out, err = await proc.communicate()
            self.assertEqual(proc.returncode, 0, err)
            code = json.loads(out)["alerts"][0]["code"]
            proc = await self.command("--ack", code)
            _, err = await proc.communicate()
            self.assertEqual(proc.returncode, 0, err)
            await self.start()
            await asyncio.sleep(0.3)
            self.assertTrue((await self.invoke("alerts.list"))["alerts"][0]["acknowledged"])
            self.assertTrue(self.muse.sent.empty())
            with closing(sqlite3.connect(self.dir / "state.sqlite3")) as db:
                self.assertEqual(
                    {
                        row[0]
                        for row in db.execute("select name from sqlite_master where type='table'")
                    },
                    {"routes", "episodes", "baseline"},
                )


if __name__ == "__main__":
    unittest.main()

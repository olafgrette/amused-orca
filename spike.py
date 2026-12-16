"""Finite, local snapshot comparison. No AMuseD, file output or action path."""

import argparse
from collections import Counter
from dataclasses import dataclass
import hashlib
import json
import subprocess
import sys
import time

STATES = {"working", "waiting", "blocked", "done"}
LIST = ("agent", "list", "--environment", "local", "--json")
PS = ("worktree", "ps", "--environment", "local", "--limit", "10000", "--json")


class InvalidSnapshot(Exception):
    """Messages must contain only constant labels, never input data."""


def require(condition, reason):
    if not condition:
        raise InvalidSnapshot(reason)


def field(row, key, kind=str):
    require(type(row) is dict and type(row.get(key)) is kind, "invalid " + key)
    value = row[key]
    require(kind is not str or value, "empty " + key)
    return value


def read(args):
    command = " ".join(args[:2])
    try:
        process = subprocess.run(
            ["orca-ide", *args], stdin=subprocess.DEVNULL, capture_output=True, timeout=5
        )
    except subprocess.TimeoutExpired:
        raise InvalidSnapshot(command + " timed out") from None
    except OSError as error:
        raise InvalidSnapshot(f"{command} failed (errno {error.errno})") from None
    require(process.returncode == 0, f"{command} exit {process.returncode}")
    try:
        reply = json.loads(process.stdout)
    except (ValueError, RecursionError):
        raise InvalidSnapshot(command + " invalid JSON") from None
    require(field(reply, "ok", bool), command + " rejected")
    return field(reply, "result", dict)


def local_rows(result, name):
    require(not field(result, "truncated", bool), "truncated " + name)
    scope = field(result, "hostScope", dict)
    require("local" in field(scope, "hostIds", list), "local host absent")
    require("local" not in field(scope, "omittedHostIds", list), "local host omitted")
    rows = field(result, name, list)
    if name == "worktrees":
        require(field(result, "totalCount", int) == len(rows), "incomplete page")
    return [row for row in rows if field(row, "hostId") == "local"]


@dataclass(frozen=True)
class Agent:
    parent: str | None
    state: str
    updated: int
    session: str | None
    question: bytes | None


@dataclass
class Sample:
    installation: str
    agents: dict
    unread: set
    orphans: dict
    coverage: dict


def parse_agent(row, old):
    require("parentPaneKey" in row, "missing parentPaneKey")
    parent = row["parentPaneKey"]
    if parent is not None:
        field(row, "parentPaneKey")
    state = field(row.get("mainAgent", row), "state")
    require(state in STATES and field(row, "state") in STATES, "unknown state")
    session = row.get("orcaSessionId")
    if session is not None:
        field(row, "orcaSessionId")
    updated = field(row, "updatedAt", int)
    require(updated >= 10**12, "expected milliseconds")
    require("lastAssistantMessage" in row, "missing preview field")
    text = row["lastAssistantMessage"]
    require(text is None or type(text) is str, "invalid preview")
    digest = None
    if state in ("waiting", "blocked"):
        if text:
            # Neither the text nor this short-lived digest leaves the process.
            data = text.replace("\r\n", "\n").encode("utf-8", "surrogatepass")
            digest = hashlib.sha256(data).digest()
        elif old and old.session == session and state == old.state:
            digest = old.question
    return Agent(parent, state, updated, session, digest)


def sample(listing, ps, previous=None):
    # ps owns the graph. The separate list read measures coverage, never ancestry.
    listed = {}
    for row in local_rows(listing, "agents"):
        key = field(row, "worktreeId"), field(row, "paneKey")
        require(key not in listed, "ambiguous list pane")
        require("orcaSessionId" in row, "missing list session field")
        if row["orcaSessionId"] is not None:
            field(row, "orcaSessionId")
        listed[key] = row.get("orcaSessionId")

    agents, parents, unread, trees = {}, {}, set(), set()
    matches = 0
    for tree in local_rows(ps, "worktrees"):
        identity = field(tree, "identity", dict)
        require(field(identity, "executionHostId") == "local", "host mismatch")
        instance = field(identity, "instanceId")
        require(instance not in trees, "duplicate instance")
        trees.add(instance)
        worktree = field(tree, "worktreeId")
        working = False
        for row in field(tree, "agents", list):
            pane = field(row, "paneKey")
            require(pane not in parents, "ambiguous ps pane")
            old = previous.agents.get((instance, pane)) if previous else None
            agent = parse_agent(row, old)
            agents[instance, pane] = agent
            parents[pane] = agent.parent
            working |= "working" in (row["state"], agent.state)
            key = worktree, pane
            matches += key in listed and agent.session == listed[key]
        if field(tree, "unread", bool) and not working:
            unread.add(instance)

    for pane in parents:
        seen = set()
        while pane in parents:
            require(pane not in seen, "cyclic parent graph")
            seen.add(pane)
            pane = parents[pane]
    orphans = {}
    coordinators = {}
    for key, agent in agents.items():
        if agent.parent in parents:
            continue
        if agent.parent is not None:
            # Keep candidates out of the diff baseline until the second sample.
            orphans[key] = (agent.parent, agent.session)
            if not previous or previous.orphans.get(key) != orphans[key]:
                continue
        coordinators[key] = agent
    coverage = dict(
        trees=len(trees), listed=len(listed), matched=matches, panes=len(agents),
        workers=sum(p in parents for p in parents.values()),
        coordinators=len(coordinators), orphan_candidates=len(orphans),
    )
    return Sample(field(ps, "installationId"), coordinators, unread, orphans, coverage)


def compare(previous, current, now_ms):
    if previous:
        require(previous.installation == current.installation, "installation changed")
    counts = Counter()
    for key, agent in current.agents.items():
        old = previous.agents.get(key) if previous else None
        if old and old.session and agent.session and old.session != agent.session:
            old = None
        if old and old.updated != agent.updated:
            counts["updated"] += 1
        if agent.state in ("waiting", "blocked"):
            if (
                not old or old.state != agent.state
                or (agent.question and agent.question != old.question)
            ):
                counts[agent.state] += 1
        elif agent.state == "done" and previous and (not old or old.state != "done"):
            counts["done"] += 1
        elif agent.state == "working" and now_ms - agent.updated > 7_200_000:
            counts["stuck_now"] += 1
    if previous:
        counts["unread_edges"] = len(current.unread - previous.unread)
    return dict(counts)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--interval", type=int, default=15, help="seconds between starts")
    args = parser.parse_args()
    if not (1 <= args.samples <= 100 and 1 <= args.interval <= 300):
        parser.error("use 1–100 samples, interval 1–300 seconds")
    previous = None
    for number in range(1, args.samples + 1):
        start = time.monotonic()
        try:
            current = sample(read(LIST), read(PS), previous)
            changes = compare(previous, current, time.time_ns() // 1_000_000)
        except InvalidSnapshot as error:
            print(f"sample {number} rejected: {error}", file=sys.stderr)
            return 1
        elapsed = time.monotonic() - start
        summary = dict(sample=number, ms=round(elapsed * 1000),
                       **current.coverage, changes=changes)
        print(json.dumps(summary), flush=True)
        previous = current
        if number < args.samples:
            time.sleep(max(0, args.interval - elapsed))
    return 0


if __name__ == "__main__":
    sys.exit(main())

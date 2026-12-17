# amused-orca

A Rust provider samples local Orca worktrees every 15 seconds and exposes [12 tools](DESIGN.md#direct-tools) through AMuseD. It sends coordinator alerts to a configured Muse side chat. A subscription redirects one worktree to another side chat. If that chat disappears, the provider deletes the route and sends the records **including question excerpts** to the default chat. Runtime health always goes to the default chat. Transport retries may produce duplicates.

See the [design](DESIGN.md) for detection limits and routing, and the [Muse skill](skills/amused-orca/SKILL.md) for handling wakes. Replace the example UUID in your private configuration before enabling delivery.

## Build and verify

Use Linux, Rust 1.88+, pkg-config and SQLite development files. The crate uses published `amused-sdk` 0.1.0. Run from the standalone checkout. Add `--offline` to Cargo commands if the locked dependencies are already cached.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
python3 -B tests/acceptance.py -v
shellcheck scripts/install-user
```

Run the acceptance suite in a Python 3.12+ environment with AMuseD installed. Tests launch the release binary against a temporary Unix broker, fake Muse and a PATH containing only the fixture CLI. They verify the exact 12-tool catalog and exercise each tool without contacting the installed service, real agents or chats.

To check the unit before installing, substitute the local build for the future executable in a disposable copy.

```sh
mkdir -p target/verify
sed "s|%h/.local/bin/amused-orca|$PWD/target/release/amused-orca|" \
  systemd/amused-orca.service > target/verify/amused-orca.service
systemd-analyze --user --recursive-errors=no verify target/verify/amused-orca.service
```

## Run locally without delivery

As the Orca login, put the trusted `orca-ide` on PATH. Use a fresh private directory for an isolated trial. Stop with Ctrl-C. Only the bare config invocation connects to AMuseD.

```sh
export PATH="$HOME/.config/orca/cli/bin:$PATH"
export STATE_DIRECTORY="$(mktemp -d)"
target/release/amused-orca --shadow config.example.toml
target/release/amused-orca --alerts config.example.toml
```

Shadow reads the real local workspace graph and stores the baseline and open alerts. It prints counts and never connects to a broker. The offline `--alerts` command prints private data including bounded question previews. Keep output local. `--ack CODE CONFIG` marks one open code in that directory. All modes take the same lock. Stop the running instance first.

Use shadow for a dry run of the production sampler. It reads `worktree ps` every tick and `agent list` on startup and every fourth tick. A complete view promotes orphans immediately.

## Deploy runbook

Run the user steps as the Orca login. Confirm the destination, grants, skill path and cutover window before changing the host. Run only one live instance. The lock is per state directory. The commands below assume the AMuseD CLI is on PATH.

### 1. Stage the user files

For an existing installation, follow [Upgrade a running provider](#upgrade-a-running-provider) before stopping or replacing anything. For a first installation, the [installer](scripts/install-user) copies the release and [user unit](systemd/amused-orca.service), preserves an existing config and leaves activation to the operator. The user manager and shell must agree on XDG directories. Default paths follow.

```sh
scripts/install-user
systemctl --user daemon-reload
export PATH="$HOME/.config/orca/cli/bin:$HOME/.local/bin:$PATH"
export AMUSED_SOCKET=/run/amused/control.sock
export STATE_DIRECTORY="${XDG_STATE_HOME:-$HOME/.local/state}/amused-orca"
config="${XDG_CONFIG_HOME:-$HOME/.config}/amused-orca/config.toml"
binary="$HOME/.local/bin/amused-orca"
amused=$(command -v amused)
systemd-analyze --user --recursive-errors=no verify "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/amused-orca.service"
```

Edit `"$config"` locally. Set `default_session_id` to your existing side-chat UUID. Keep the placeholder in [config.example.toml](config.example.toml) and keep private values outside the repository. The four required keys are `default_session_id`, `poll_seconds`, `remind_seconds` and `fuse_wakes_per_chat_hour`. State defaults to `~/.local/state/amused-orca/` (0700). It contains `orca.lock` and `state.sqlite3` with WAL files. A restart retains routes, open alerts, acks and baseline. The hourly fuse and unsent notices are in memory. A crash can lose transient events. A partial view freezes reconciliation. Investigate repeated `incomplete_snapshot` before cutover.

### 2. Grant the catalog namespace

The login needs the `orca` namespace to publish tools. For chat lookup and sends, the login must also match the operator configured in `/etc/amused/operator`. Check both before rollout. AMuseD supplies no authenticated originating chat. Any gadget context with access to these tools can call them, including the mutating commands.

**Administrator step.** Merge only `orca` into the existing login’s array in the root-owned 0644 `/etc/amused/providers.json`. Preserve other entries. Run this Bash function from the working shell. It stages the replacement beside the original and signals the main process. This example assumes AMuseD 0.3.0, a root-owned 0644 grant file and a daemon that reloads grants on SIGHUP.

```bash
change_orca_namespace() (
    set -euo pipefail
    action=$1
    file=/etc/amused/providers.json
    original=$(sha256sum "$file")
    tmp=$(sudo mktemp /etc/amused/.providers.XXXXXXXX)
    jq -e --arg login "$(id -un)" --arg action "$action" '
      .providers[$login] |= (
        (. // []) |
        if $action == "add" then
          if index("orca") then . else . + ["orca"] end
        elif $action == "remove" then map(select(. != "orca"))
        else error("unknown action") end
      )' "$file" | sudo tee "$tmp" >/dev/null
    sudo jq -e '.providers | type == "object"' "$tmp" >/dev/null
    sudo chmod 0644 "$tmp"
    test "$original" = "$(sha256sum "$file")"
    sudo mv -T "$tmp" "$file"
    sudo systemctl kill --kill-whom=main --signal=HUP amused.service
)
change_orca_namespace add
```

Coordinate with other administrators. A changed checksum stops the replacement. If the grant already exists, skip this change and leave it in place on rollback. SIGHUP reloads namespaces only. The provider advertises its catalog automatically on connect. A changed catalog can briefly interrupt other gadget activity.

### 3. Verify destinations and upload the skill

Use separate existing chats for testing and routine delivery. Verify both lookups return the intended session and `exists:true`. Set `MUSE_SKILLS_DIR` to the custom skills directory relative to the VM file root. Upload only after checking for an existing copy.

```sh
: "${TEST_CHAT:?set the test side-chat UUID}"
: "${MUSE_SKILLS_DIR:?set the VM skills directory}"
default_chat=$(python3 -B -c 'import sys,tomllib;print(tomllib.load(open(sys.argv[1],"rb"))["default_session_id"])' "$config")
"$amused" sdk chat lookup --session "$TEST_CHAT"
"$amused" sdk chat lookup --session "$default_chat"
skill_path="$MUSE_SKILLS_DIR/amused-orca/SKILL.md"
"$amused" sdk file upload --input skills/amused-orca/SKILL.md --vm-path "$skill_path"
verify_dir=$(mktemp -d)
"$amused" sdk file download --vm-path "$skill_path" --output "$verify_dir/SKILL.md"
cmp skills/amused-orca/SKILL.md "$verify_dir/SKILL.md"
```

Check that the Muse agent can see the skill. The provider never uploads it on startup.

### 4. Shadow, then test one destination

Leave any existing monitor running. Start shadow with the production state directory and compare counts and open alerts over at least one monitoring cycle. Stop with Ctrl-C. No second instance may own this directory.

```sh
"$binary" --shadow "$config"
"$binary" --alerts "$config"
```

For the approved **live** test, use a separate fresh directory and a config whose default is the test chat. The process below publishes all tools and can send **every current open question** to that chat. Use a private chat approved for those contents. Keep production stopped. Do not enable overrides in this trial.

```sh
trial=$(mktemp -d) &&
python3 -B - "$TEST_CHAT" "$config" > "$trial/test.toml" <<'PY' &&
import pathlib, sys, tomllib, uuid
chat = str(uuid.UUID(sys.argv[1]))
config = pathlib.Path(sys.argv[2]).read_text()
default = tomllib.loads(config)["default_session_id"]
if chat == default:
    raise SystemExit("Use a separate test chat")
print(config.replace(default, chat))
PY
STATE_DIRECTORY="$trial" "$binary" "$trial/test.toml"
```

In another shell check the catalog after registration and again after production starts. Allow time for the gadget reconnect. Expect exactly the 12 [documented commands](DESIGN.md#direct-tools) on both sides and synchronization. If unavailable, check `catalog.rejected`, the account grant and an older claimant. The first claimant owns a name.

```sh
amused status | jq -e '
  .catalog | (.local | map(select(startswith("orca."))) | sort) as $local |
  (.acknowledged | map(select(startswith("orca."))) | sort) as $acked |
  (["status","worktree.list","worktree.create","agents.list","agent.read",
    "agent.send","agent.launch","alerts.list","subscriptions.list","subscribe",
    "unsubscribe","ack"] | map("orca." + .) | sort) as $expected |
  .synchronized and $local == $expected and $acked == $expected'
```

Have the Muse agent call `orca.status` and `orca.worktree.list`. Compare a naturally occurring alert with Orca. Verify that the agent checks state and stays silent on resolution. Stop the foreground trial with Ctrl-C. Keep trial state separate. Use `orca.agent.send` for chat input, including an explicitly chosen text option. Verify the result with `orca.agent.read`. A native dialog can remain pending after text is accepted.

### 5. Transfer acks and cut over

1. If replacing a monitor, resume shadow while saving the old monitor’s last snapshot and ack ledger. Agree on a cutover time. Pause the old monitor and stop shadow immediately after a complete sample. Keep the old ledger for rollback.
2. Run `"$binary" --alerts "$config"`. Compare each still-open old ack by selector, agent, kind and current question. Old short codes are unrelated. If the excerpt is ambiguous, verify the full question privately or leave it unacked. Never acknowledge a changed question. For each match set `NEW_CODE` to the new code and run the command below. Recheck the saved ack flags.

```sh
"$binary" --ack "$NEW_CODE" "$config"
"$binary" --alerts "$config"
```

3. Start production. Unacknowledged shadow episodes still present at the first complete poll wake immediately. Done and unread already captured by shadow remain quiet. Recheck catalog synchronization and destination, then compare the first production wake in the destination chat.

```sh
systemctl --user enable --now amused-orca.service
systemctl --user status amused-orca.service
journalctl --user -u amused-orca.service -n 30 --no-pager
```

For an approved worktree override, use `orca.subscribe` with the exact selector and explicit UUID. Check `orca.subscriptions.list`. A bad subscription falls back to monitoring with an inline note. Tool timeouts can leave writes completed. Inspect current state before repeating them.

### Upgrade a running provider

Keep the current binary and download a private backup of the installed skill before replacing either. Back up the live database to a private directory with the SQLite backup API, including committed WAL changes. Verify the new release against an isolated broker. Stage the binary alongside the installed file for an atomic rename. The unit and config can stay in place for a binary-only upgrade.

Use a quiet window. Pause routing changes and ask the gadget caller to check `orca.status` for a recent, ready sample with `pending:0`. Pending includes in-flight, retry and fuse-delayed notices. Defer the restart if the queue cannot be verified empty. Recheck if the sample or routes change. Do not start a second live instance. The queue is in memory and the old process cannot drain it on shutdown.

After replacement, restart the user unit, check the exact catalog above and verify a new wake in an approved test destination. Upload the matching skill with `--overwrite` only after confirming the installed copy is the expected predecessor. Download it again and compare bytes. If verification fails, drain the queue again before restoring the previous binary and skill, then restart and verify the previous catalog. Keep current SQLite state so a rollback preserves new acknowledgements. Only use the saved database if the prior release cannot read current state. In that case preserve both copies and reconcile later route and ack changes before resuming.

### Rollback a first installation

Stop production and verify the names disappear from the catalog. Preserve SQLite and the previous ledger. Map any new acks back by current fingerprint before resuming the old monitor. If this deployment added the grant, use the function in step 2 with `change_orca_namespace remove` under the same administrative approval. Leave other grants intact.

```sh
systemctl --user disable --now amused-orca.service
amused status | jq '.catalog'
```

Do not run the trial and production together. Restore the previous binary and config before any later restart. The user service follows the user manager. It cannot monitor while the host sleeps or the user manager is stopped.

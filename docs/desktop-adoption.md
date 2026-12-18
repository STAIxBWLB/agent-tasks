# Desktop and CLI adoption

**Decision for the pinned pair.** Maru and atask share one workspace lock
for task edits. Both check the displayed revision under that lock, and the
loser of a race gets an explicit conflict. Keep Maru as the only consumer of
web actions and the only place where a person accepts a protected
completion. The CLI does not touch web receipts.

This assessment pins Maru to `f92bb1b5fcd74f3675679b1929edbe837a7f79f1`
(desktop spec issue 753, PRs 757, 772 and 774) and atask 0.2.0 to its
release commit `8dbc94698de28005296babc5bcb28ccacc05b8a9` (tag `v0.2.0`).
Maru references are under `src-tauri/src/` at that commit unless they name
`README.md`. CLI references are under `crates/core/src/` at `v0.2.0`.

## Adoption and compatibility check (AC1)

1. Identify the desktop build by its full source commit from its build
   record. Match the CLI artifact to its release checksum and source
   revision. Run `atask manifest --json` and check the name and exact
   version. A matching version alone cannot establish which build is
   installed.
2. On the desktop, `make verify` checks that the atask release documented
   in Maru's `README.md` (**atask 0.2.0**) matches the lock implementation
   (`atask_lock.rs:12,541-548`, `README.md:665-668`). It needs no atask
   binary.
3. The desktop's pairing test against the released CLI is opt-in. From
   `src-tauri/`, pass the absolute path of the checksum-verified atask
   0.2.0 executable in the environment of the cargo process itself:

   ```bash
   ATASK_BIN=/absolute/path/to/atask cargo test --lib atask_lock -- --nocapture --test-threads=2
   ```

   A shell variable that is not exported never reaches the test, and the
   run still passes after skipping the release binary. Before recording a
   pass, check the output: it must not contain
   `Skipping released atask pair` (`atask_lock.rs:579-583`). The test
   requires `atask manifest --json` to report exactly name `atask` and
   version `0.2.0`. It then races the desktop and the CLI in both writer
   orders on disposable workspaces (`atask_lock.rs:555-596,341-406`,
   `README.md:668-674`). Without `ATASK_BIN` it prints a skip for the
   release binary, and only the desktop's own child-process peers run.
   Desktop CI does not set `ATASK_BIN` (no workflow under
   `.github/workflows/` and no `Makefile` target names it).
   **No recorded run of this paired test exists yet.** R2 in agent-tasks
   issue #20 is one recorded run of this test, without the skip line,
   covering both writer orders against the released atask 0.2.0
   executable. A platform with no released atask binary is not part of R2.
   Any check on another platform is separate evidence and does not stand in
   for R2. Until R2 is recorded, treat the pair as verified only by the
   fixture checks below and the desktop's own tests.
4. On the CLI side, run `cargo test --locked --test offline` (see
   [Fixture checks](#fixture-checks)).
5. Recheck after either build changes. If a check fails, stop concurrent
   writes, reconcile the files and use one writer at a time until the pair
   passes again. Do not assume a network share or two synced copies have the
   same lock (`README.md:320-325`).

For example, after verifying artifact digests, set `MARU_REVISION` and
`ATASK_REVISION` from the two build records and point `ATASK_BIN` at the
verified executable:

```bash
(
  set -euo pipefail
  test "$MARU_REVISION" = f92bb1b5fcd74f3675679b1929edbe837a7f79f1
  test "$ATASK_REVISION" = 8dbc94698de28005296babc5bcb28ccacc05b8a9
  "$ATASK_BIN" manifest --json | jq -e '.name == "atask" and .version == "0.2.0"'
  echo "Pinned pair identified. Record the ATASK_BIN pairing run (R2) before relying on it."
)
```

## Writer protocol (AC2)

### What the two builds do

| Writer | Evidence | Behavior |
| --- | --- | --- |
| atask 0.2.0 | `storage.rs:48-70` | Creation and mutation take an exclusive OS lock. Unix locks the open **directory** `.maru/`. Other platforms, including Windows, open or create **the file** `.maru/atask.lock` for reading and writing without truncating it, and lock that handle. |
| Maru | `atask_lock.rs:1-4,65-148`, `README.md:320-334` | `AtaskWorkspaceLock` takes the same lock on the same object: `.maru/` opened with `O_DIRECTORY` and `O_NOFOLLOW` on Unix, and `.maru/atask.lock` opened without truncation on other platforms. It refuses a missing, symlinked or reparse-point `.maru/`, or a lock path that is not a regular file. It is the outermost lock, taken before claim locks, path admission and the Today and event locks, and passed down instead of being reacquired. Provider calls run outside it. |
| Maru revision checks | `atask_lock.rs:157-198`, `README.md:330-334` | Under the lock the desktop rereads the note and compares its whole-file SHA-256 with the revision the editor displayed. It also checks again right before the atomic replace. A changed, moved or deleted note, or a destination that became occupied, returns `task_conflict`. A pending edit never adopts a newer revision. |

Both sides compute lowercase SHA-256 over the original UTF-8 note bytes,
including frontmatter, line endings and the trailing newline. The CLI
rechecks the source under its lock before preparing effects. Claim checks
and protected-completion checks stay with each writer: the CLI refuses tasks
with detected desktop claims, and only the desktop accepts a protected
completion.

### Fixture checks

Run `cargo test --locked --test offline`.

- `two_processes_block_then_one_conflicts` races two CLI processes.
- `desktop_lock_holder_wins_and_cli_reports_conflict` and
  `cli_wins_and_a_locked_desktop_peer_rejects_stale_revision` model a
  desktop peer that holds the same lock object on disposable files.

Both writers start from the same revision. The tests check both orders,
exactly one saved edit, an explicit conflict for the loser and unchanged
unrelated records. These are CLI contract tests. The desktop's matching
tests are `both_orders_share_one_lock_and_one_starting_revision` (always
run) and `released_atask_manifest_and_paired_race` (opt-in, see step 3
above) in `atask_lock.rs:550-596`.

## Web receipts (AC3)

**Keep a single desktop consumer per workspace.** Run the desktop's explicit
local apply after sync, and let receipts wait while the desktop is closed.
The CLI must leave pending and applied receipts, retry markers, receipt
intents and the applied ledger alone. atask 0.2.0 has no code that reads or
writes `shared/web/` or `.maru/today/web-actions/`. A lock on one machine
cannot deduplicate independent consumers on synced copies.

### Pinned desktop behavior

1. Maru loads `maru.web-task-action.v1` receipts from
   `shared/web/task-actions/pending/YYYY-MM/`. Applying them is an explicit
   user command. It never stages, commits or pushes. The task path from
   the receipt is checked against traversal, dotfiles, secret-shaped names
   and unknown buckets before anything reads it (`web_actions.rs:1-22`).
2. `web_actions_apply` takes the shared atask lock for the whole batch
   (`web_actions.rs:1258-1264`). Local outbox recovery takes it as well
   (`today_outbox.rs:553-554`).
3. Replay runs first. A receipt whose ID is already in
   `.maru/today/web-actions/applied.jsonl` with the same receipt digest,
   operation and task path is skipped without a blob check and moved to
   `applied/`, even if the note changed since. The same ID with different
   contents is held, not skipped (`web_actions.rs:816-826,1427-1436`,
   `web_actions/receipt_intent.rs:124-138,466-497`).
4. A receipt that was not acknowledged is applied only when the local note
   still hashes to `expectedTaskBlobSha`. This is the Git blob ID computed
   with `git hash-object`, not the CLI revision. If the note diverged, the
   apply fails, the receipt is marked `retry-needed` in place and nothing
   is applied (`web_actions.rs:19-22,827-839,1440-1443,561-614`).
5. Before the first effect, the desktop writes a receipt intent at
   `.maru/today/web-actions/<id>.json`. The intent stores the receipt
   digest, the before and after task revisions, the destination, whether
   the task was claimed and, when the action queues an outbox row, a
   fingerprint (`ready_record`) of that row in its ready state. It does not contain that row. The row
   itself lives in the shared outbox at `.maru/today/outbox/<record>.json`,
   so a missing outbox file cannot be rebuilt from the intent. A damaged
   intent or a reused receipt ID with different contents is held, never
   applied (`web_actions/receipt_intent.rs:200-300`,
   `today_outbox.rs:203-204`).
   After the effect, a row with the receipt digest is appended to
   `.maru/today/web-actions/applied.jsonl` and the intent is removed. The
   receipt then moves to `applied/` (`web_actions/receipt_intent.rs:172-198`,
   `web_actions.rs:508-560`).
6. An interrupted apply resumes from the recorded intent through
   `receipt_intent::replay`. Missing or inconsistent acknowledgements and
   unfinished intents are held for review in the desktop
   (`web_actions.rs:806-880`, `today_outbox.rs:1425-1446`).

The desktop decides whether a receipt's effect committed. The CLI never
settles, retries or moves a web receipt, and an atask outbox drain does not
stand in for the desktop's apply.

**Warning: let the desktop reconcile interrupted web actions before
running `atask google drain`.** Both tools read the same outbox directory.
The desktop's own drain leaves a ready row carrying a web action ID alone
until that receipt is acknowledged, because the row is evidence for
recovery (`today_outbox.rs:1433-1447`). atask 0.2.0 does not know about web
action IDs: its drain sends any due row from that directory and marks it
`synced` (crates/core `outbox.rs:414,902,977`). The desktop's replay then
finds a row that no longer matches the intent's fingerprint and holds the
receipt for review (`web_actions/receipt_intent.rs:553-557`). If Maru reports an unacknowledged or held web action,
apply or review it in the desktop first, and drain with atask only after
it is resolved.

## Remaining work

The shared lock, receipt intents and recovery have landed in the desktop at
the pinned revision. What remains is R2 in issue #20: one recorded run of
`released_atask_manifest_and_paired_race`, without the skip line, covering
both writer orders against the released atask 0.2.0 executable. This
document does not claim that run has happened.

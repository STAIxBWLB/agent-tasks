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
   The test uses its own disposable workspaces, so it does not check that both
   tools use the same task folder in your configuration. Any check on another
   platform is separate evidence and does not stand in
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

**Keep a single desktop consumer per workspace.** Let receipts wait while the
desktop is closed. **Do not run the desktop's apply action where it can reach
Google.** The same action then sends every due row of the outbox (issue #50).
The desktop takes gws from its own setting or from `PATH` and does not read
the `provider` of atask, so this holds for every workspace, one without
`provider: gws` included. No step here runs it. Leave a pending receipt as it
is and see "Checking for unfinished web actions" in [live-run.md](live-run.md).
The CLI must leave pending and applied receipts, retry markers, receipt
intents and the applied ledger alone. atask 0.2.0 has no code that reads or
writes `shared/web/` or `.maru/today/web-actions/`. A lock on one machine
cannot deduplicate independent consumers on synced copies.

### Facts the CLI depends on

These are the only desktop facts this guide relies on, each at Maru
f92bb1b5:

1. The desktop is the single consumer of web receipts. It applies them
   explicitly on one desktop per workspace (`README.md:336-340`,
   `web_actions.rs:1-22`).
2. atask 0.2.0 reads and writes none of the web receipt files: the
   receipts under `shared/web/task-actions/`, their `retry-needed` marker,
   the receipt intents under `.maru/today/web-actions/` and the applied
   ledger `.maru/today/web-actions/applied.jsonl`. No code in the atask
   crates names any of these paths.
3. The desktop holds a ready outbox row that carries a web action ID until
   its receipt is acknowledged, and does not send it while held
   (`today_outbox.rs:1433-1447`, `README.md:345-346`). This holds only for an
   ID that is a valid UUID. A row with an older ID of another form is sent
   like any other row (`web_actions/receipt_intent.rs:19-27`).
4. That ready row lives in the shared outbox directory
   `.maru/today/outbox/` (`today_outbox.rs:203-204`). The intent keeps only
   a fingerprint of it, not the row (`README.md:341-343`).

How the desktop replays, retries and recovers a receipt is described in
the desktop's own README at the pinned revision (`README.md:339-370`,
"Web actions are applied explicitly ..."). That text governs. This guide
does not restate it.

### Events that a person gave up

After v0.2.0, `atask calendar settle` marks a ledger entry in
`.maru/today/calendar-sync.json` with `releasedAt` when the person gives that
event of a note up. The mark is the time in UTC in exactly the form
`2026-07-21T10:00:00Z`. Any other text there is no mark, also another form of a
valid time. The entry keeps its `relPath`, or gets the new path if the note has
moved, and the mark says that the event no longer counts as an event of that
note: atask can insert or bind another one there. The next plan lists the delete
of the event.
atask removes the mark when `calendar settle` keeps the event, or when a
published plan accepts the link of a timed note to it, and the entry when the
delete is settled. The mark counts only on the default calendar: after
`default_calendar` was changed, no plan of atask deletes the event and the entry
stays.

That holds for atask only. The calendar sync of the pinned revision
(`calendar_sync_run` in `src-tauri/src/calendar_sync.rs`) deletes the event of
every ledger entry that no timed note on its destination calendar claims, unless
a change is queued for it. It uses the calendar of the entry and does not look at
`releasedAt`. So it can delete an event on an earlier default calendar that a
note still links, which atask leaves alone. Read "Starting the desktop app and the
syncs again" in [live-run.md](live-run.md) before that sync runs again.

A desktop that adopts this ledger keeps the field when it rewrites an entry. The
pinned revision does not know it. If the field is lost, the event counts as one
of the note again. That is the state before the decision, and the person settles
it again. As long as the entry is on the default calendar, is spelled with the
path of the note and no other note links its event, a new insert for the note is
held. Another note that links the event gets the entry in the same plan, which
can then list an `insert` for this one ("A note with two events" in
[live-run.md](live-run.md)). If `default_calendar` was changed since, the entry holds no planned
insert, with or without the field, and the next plan can list an `insert` for a
timed note without a link. Review the plan for that before it is published:
`google confirm` still refuses an insert for the path of such an entry.

### Draining with atask

On the offline fixture `atask google drain` sends every row in
`.maru/today/outbox/` that it finds eligible. With `provider: gws` it takes
only the rows named on the command line and holds each one that needs a call
and has no current `sendApproval`, which the app never writes. A person gives a
task row of the app one with `atask google approve`, as "Sending one record" in
`docs/live-run.md` describes. A calendar row gets none (issue #59). `atask google drain --dry-run` lists what each
row would do.
With `--settle-only` it sends nothing on the fixture either. The approval, the
names, the view, `--settle-only` and the rule for web actions below came
after v0.2.0. In v0.2.0, the version this guide pins, `atask google drain`
takes no arguments and with `provider: gws` it sends every eligible row. Do
not run it there: the steps in `docs/live-run.md` need the names and the
approval. A drain can exit with status 0 while leaving rows unsent. The command prints its
report as JSON: `synced`, `failed` and `discarded` are lists of record IDs,
and `held` is an object that maps each held record ID to its reason
(`outbox.rs:280-285`, crates/cli `main.rs:185`). Read all four before
concluding what changed.

**Rule after v0.2.0: atask leaves every row of a web action to the
desktop.** A row with any `webActionId`, UUID or not, is held until it is
`synced`. atask does not send, settle, discard or change it, whatever its
status. The rest of the queue is drained as usual. `held`, the view and
`webHold` of `google status` give the reason, and `google retry`,
`google confirm` and `google end` refuse the row with the same one. What to leave alone, and the
risks of opening the desktop, are under "Records of web actions" in
[outbox-recovery.md](outbox-recovery.md).

**Warning for v0.2.0: do not run `atask google drain` while a web action is
unfinished.** That version does not check for web
actions (crates/core `outbox.rs:414,902,977` at v0.2.0). If it sends a row
the desktop is holding for an unacknowledged web action, the desktop can no
longer match the row to its intent and holds the receipt for review. If Maru
reports an unacknowledged or held web action, drain only after it is resolved.

**Do not edit or move the note of an interrupted web action with any
version.** The desktop also compares the note with its intent. After an
interrupted web upsert, an edit or a move of its note with atask stops the
automatic acknowledgement just as a changed row does
(`web_actions/receipt_intent.rs:547-560`). atask does not check for this.
Leave the note alone until the desktop has finished the web action.

**The desktop drains more than the row you act on.** Apply web changes, Retry
on one row and Refresh all in Today > Sync status each end with a drain of
every due row, and so does the desktop's calendar sync
(`src/components/today/TodaySyncStatus.tsx:189,229,255`,
`calendar_sync.rs:621`). Only rows of an unacknowledged web action are left
out. Refresh all also puts every failed or blocked row back to `ready` first.
It refuses, and sends nothing, only if one of them is a create without an ID
whose `lastError` starts with `provider_outcome_unknown:`. Two texts that atask
0.2.0 left after a call of unknown outcome do not stop it:
`previous attempt failed` and `provider_rejected_not_found: the remote object
...`. Such a create goes back to `ready` and can be applied twice. A completion or reopening goes out as a PUT with only the status,
which can clear the title, notes and due date of the task in Google.
Use none of them where the desktop can reach Google. The risks are under
"Records of web actions" in [outbox-recovery.md](outbox-recovery.md).

## Remaining work

The shared lock, receipt intents and recovery have landed in the desktop at
the pinned revision. What remains is R2 in issue #20: one recorded run of
`released_atask_manifest_and_paired_race`, without the skip line, covering
both writer orders against the released atask 0.2.0 executable. This
document does not claim that run has happened.

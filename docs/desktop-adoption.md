# Desktop and CLI adoption

**Decision for the pinned build.** Use one writer at a time per workspace.
Keep Maru as the sole consumer of web actions and the only place for human
acceptance of protected completions. A CLI edit is safe to attempt only
after other writers have stopped. Do not enable concurrent desktop writes
on the strength of the CLI tests.

This assessment pins Maru to `6c66d26823f3139b99a7d4be9be34e6aebd096fa`
and atask 0.1.0 to `efa5f77780091ef1e1d44380e56c2fee7d03dbc9`.
Maru references below are under `src-tauri/src/` at that commit. CLI
references are under `crates/core/src/` unless otherwise qualified.

## Adoption and compatibility check (AC1)

1. Identify the desktop build by full source commit from its build record.
   Match the CLI artifact to its release checksum and source revision.
   Run `atask manifest --json` and check the name and exact version. This
   command runs before opening a workspace (`crates/cli/src/main.rs:108-123`).
   A matching version alone cannot establish which build is installed.
2. For the pinned pair above, record **single writer only**. Before using
   the CLI, finish desktop work, close the desktop and stop other writers,
   including sync and background edits. Read the task with `atask show`,
   pass its revision to the mutation and inspect the resulting path and
   revision. If the command warns of partial work, inspect the note, Today
   and outbox before retrying. End the CLI session and refresh the desktop
   from disk before it resumes writing. If exclusion is uncertain, keep
   edits in the desktop.
3. For future builds, the desktop release should publish a compatibility
   record with its full source commit, the exact tested atask version and
   artifact digest per platform, the lock target and revision algorithm
   below, receipt owner and a link to the paired test run. Verify the
   installed pair against that record. Missing evidence, a changed build,
   unsupported locking on the workspace filesystem or a failed check keeps
   concurrent writes disabled. Do not assume a network share or two synced
   copies have the same lock.
4. Before declaring a pair compatible, run the contention and receipt
   cases below on a disposable workspace with the **actual desktop build**
   and CLI for each supported OS. Use fake provider responses only. Record
   the winning revision, conflict, receipt locations and effect counts.
   Recheck after either build changes. If a check fails after adoption,
   stop concurrent writes, reconcile the files and return to step 2.

For example, after verifying artifact digests, set `MARU_REVISION` and
`ATASK_REVISION` from the two build records and point `ATASK_BIN` at the
verified executable. The following check identifies the baseline pair.
It never enables shared writes.

```bash
(
  set -euo pipefail
  test "$MARU_REVISION" = 6c66d26823f3139b99a7d4be9be34e6aebd096fa
  test "$ATASK_REVISION" = efa5f77780091ef1e1d44380e56c2fee7d03dbc9
  "$ATASK_BIN" manifest --json | jq -e '.name == "atask" and .version == "0.1.0"'
  echo "Pinned baseline verified. Use one writer at a time."
)
```

## Writer protocol (AC2)

### What the two builds do today

| Writer | Evidence | Consequence |
| --- | --- | --- |
| atask | `storage.rs:29-66`, `lib.rs:270-301,356-377` | The canonical workspace must contain `tasks/` and `.maru/`. Creation and mutation take an exclusive OS lock. Unix locks the open **directory** `.maru/`. Non-Unix systems, including Windows, open or create **the file** `.maru/atask.lock` without truncating it and lock that handle. |
| Maru | `atomic_file.rs:6-9,350-379,456-472`, `today_store.rs:338-359` | Path leases and Today mutexes coordinate threads inside one desktop process. They do not acquire either CLI lock. In particular this desktop does not honor `.maru/atask.lock`. |
| Maru execution claims | `task_execution_claims.rs:1863-1877,1941-1949,2038-2058` | Identity locks cover opted-in tasks. Ordinary notes can acquire no claim lock at all. The CLI refuses tasks with detected desktop claims (`lib.rs:304-322`). |

Both sides compute lowercase SHA-256 over the original UTF-8 note bytes,
including frontmatter, line endings and trailing newline (Maru
`document.rs:171-173`, `today_lifecycle.rs:85-101`, CLI
`lib.rs:20-22,160-168`). The desktop compares the loaded revision and
can report `task_conflict` (`ipc_error.rs:27`). The CLI rechecks the
source before preparing effects (`lib.rs:452-473`). Neither atomic
replacement alone nor an earlier hash comparison closes the gap between
the last check and replacement by an independent writer. For example,
Maru completion calls `write_atomic` after loading the note. Its wrapper
passes a no-op final check (`today_lifecycle.rs:199-220`,
`atomic_file.rs:864-887,931-937`). The CLI also stages and persists a
temporary file (`storage.rs:120-145`).

### Required desktop change

- Acquire the same workspace OS lock on the same object as the CLI before
  trusting a task read. Never replace the lock object during use. A
  Unix desktop locking only a file inside `.maru/` would still race.
  Refuse writes if the lock or a safe path cannot be obtained.
- Use one outer acquisition for each local transaction, including direct
  document saves, moves, completion, web apply and local outbox recovery
  or write-back. Pass the guard to nested operations. Inside it preserve
  the desktop order of claim locks, path admission, Today work lock and
  event append lock (`today_lifecycle.rs:413-416,500-505,558-576`,
  `web_actions.rs:1292-1309`). Do not wait on UI or network calls while
  holding this lock. Reacquire and revalidate for a later local write-back.
- Under lock re-resolve the workspace-relative path, read the entire note
  again and compare its revision with the one the editor actually saw.
  A move, deletion, changed bytes or a newly occupied chosen destination means
  conflict. Abort before side effects, refresh the task and ask for an
  intentional new edit. Never silently substitute the latest revision.
  Preserve claim and protected-completion checks (`lib.rs:304-354`,
  `today_lifecycle.rs:578-591`).
- Keep the lock through note publication, outbox promotion, moves and
  local Today and event updates. A linked completion prepares its record
  first, saves the note, marks the record ready and then moves the note
  (`today_lifecycle.rs:199-257`, `lib.rs:467-500`). This is a sequence
  of durable steps. A crash can leave partial work for recovery.

### Fixture checks

Run `cargo test --locked --test offline`. The existing
`two_processes_block_then_one_conflicts` races two CLI processes.
`desktop_lock_holder_wins_and_cli_reports_conflict` and
`cli_wins_and_a_locked_desktop_peer_rejects_stale_revision` model the
proposed desktop peer on disposable files. Both writers start with the
same revision. Check both orders, exactly one saved edit, an explicit
conflict for the loser and unchanged unrelated records. These are CLI
contract tests. The paired desktop run in step 4 remains required.

## Web receipts (AC3)

**Keep a single desktop consumer per workspace.** Headless processing
would shorten the wait while the desktop is closed, but it would also
need a second implementation of claim locking, human review, replay and
recovery. Run the desktop's explicit local apply after sync. Let receipts
wait when the desktop is unavailable. The CLI must leave pending and
applied receipts, retry markers and the applied ledger alone. A lock on
one machine cannot deduplicate independent consumers on synced copies.

### Pinned behavior

1. Maru loads `maru.web-task-action.v1` from
   `shared/web/task-actions/pending/`. It validates the UUID, operation
   (`complete` or `upsert`), requester, timestamp, expected blob and task
   path. It rejects unsafe paths, hidden segments, sensitive names and
   unknown buckets. Invalid receipts stay in place
   (`web_actions.rs:60-63,158-236,695-714,1378-1388`).
2. A known ID in the local `.maru/today/web-actions/applied.jsonl` ledger
   or a readable outbox record skips the effect **before** checking the
   blob. For a new ID the note must resolve inside the workspace and its
   bytes must match `expectedTaskBlobSha` using
   `git hash-object --no-filters --stdin`. This is a Git blob ID, distinct
   from the CLI revision (`web_actions.rs:550-578,602-651,838-851`,
   `today_outbox.rs:447-454`).
3. Upsert queues one ready operation carrying the web ID. Completion uses
   the desktop transition, the note's completion dates when present and
   its own freshly computed task revision. Protected completions still
   require desktop acceptance. The ledger append follows the effect,
   then the receipt moves to `applied/` with the retry marker removed.
   Skips also finish the move. Missing or changed notes and other apply
   errors leave a pending `retry-needed` receipt. This marker permits later
   validation and is not proof that no effect occurred
   (`web_actions.rs:119-139,522-598,736-784,852-895,1391-1423`).

### Conditions for exactly-once local application

The pinned build does **not** prove this guarantee across crashes.
The Git blob check and subsequent reads are separate. A prepared record
can match the ID even before the note changes, and recovery can later drop
that record. Unreadable records and malformed ledger lines may be missed.
Without a provider ID a completion can archive the note before appending
its only acknowledgement. The existing replay test starts after that
acknowledgement (`web_actions.rs:563-577,744,845-855,887,2632-2665`,
`today_outbox.rs:300-319,450-454,511-526`).

In the proposed desktop follow-up, hold the shared lock from duplicate
and blob checks through acknowledgement. Bind the ID to the receipt
contents and record durable intent before effects, including completions
without a provider ID. Recover interrupted work from the recorded before
and after states. Only a proven committed effect may finish the move
without reapplying. Hold conflicting IDs, unreadable evidence and
ambiguous outcomes for desktop review. Never apply a new effect on a
stale blob or automatically retarget a stale receipt to newer bytes.

Test valid upsert and completion twice, including reintroducing a receipt
after acknowledgement. Require one local effect and one applied ID.
Inject a stop after preparation, note write, archive and ledger append.
Check that recovery finishes once or explicitly holds ambiguity. Change
the blob before apply, remove the note, corrupt evidence and reuse an ID
with different contents. Require zero new effects and no false success.
These checks concern local acceptance, not delivery to an external service.

The shared lock, receipt recovery and paired desktop tests are proposed
Maru work. They require explicit approval for a multi-repository change
and a separate handoff. This change edits no desktop sources.

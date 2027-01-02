# Outbox recovery

Reviewed table for [#10](https://github.com/STAIxBWLB/agent-tasks/issues/10), T1.
The table describes automatic replay in an isolated fixture. The comparison is
Maru `6c66d26823f3139b99a7d4be9be34e6aebd096fa` against agent-tasks
`aa5479c83e814b1910e1cc524625dbf683a05ecd` and [#4](https://github.com/STAIxBWLB/agent-tasks/issues/4).
Clean preparations can proceed when the original note proves the change.
A verified receipt can finish a write locally. The 2026-12-16 review keeps
unconfirmed IDs and unresolved missing-note upserts on hold. A verified receipt
and one live event link can recover a move without modifying a note.
No row authorizes a live call.

## How to read the table

Each row specifies an expected fixture result. Read the sections as one table.
The inputs describe durable state **before** recovery. Verify the receipt
against the original record, including its path, before considering a move.

- `Error` is the leading, case-sensitive `lastError` prefix. A dash means absent.
  - `unknown` = `provider_outcome_unknown:`. This includes an outer unknown prefix around a commit error.
  - `commit` = `provider_succeeded_local_commit_failed:`.
  - `writeback` = `write_back_failed:`.
  - `failure` denotes a known fake failure with no effect. The adapter records
    `simulated failure. Run google retry with this id`. The fixtures also use
    `simulated failure`, `simulated auth failure` and `previous attempt failed`.
    With `provider: gws` the last one is an unknown outcome instead.
    A manually released calendar delete keeps its earlier outcome warning
    and cannot be superseded. Unrecognized errors cannot authorize a send.
    With `provider: gws` a calendar change is sent only with an approval:
    `google approve` gives it to an update of an event without a ledger entry,
    a reviewed plan to the other changes it queues. `google confirm` takes any
    change that was applied but an update without a ledger entry.
- `Receipt` is absent (-), verified (yes), or present with a mismatched intent or result (bad).
  A verified insert may have the original empty-ID intent if the result matches
  the saved ID. A web action ID, an event in the fixture map and a matching title
  each fall short of this proof.
- `ID` is the record's `googleTaskId`. A dash is an empty string, T a task ID,
  E an event ID owned by the default calendar ledger at the recorded path,
  U a saved event ID **absent** from the ledger. For an empty insert, N is the
  fake result ID. A note is at the recorded path unless the row says otherwise.
- `Calls` counts additional fake calls for this record through one successful
  drain. Preview, publication and a second drain add zero. A later sync of
  changed note content is a separate operation.
- `Final` describes the record, note, provider and ledger for the target ID.
  - `same` preserves all four, including absence. A **held** row preserves record bytes.
  - **local** with `discard` reports the ID in `discarded` and removes just the uncommitted prepared record. It creates no synced history. The report includes `"discarded": []` when drain discards nothing.
  - Other **local** rows finish a verified effect. **Sent** rows first perform the indicated operation. Both end synced with the result ID.
  - `completed` and `needsAction` retain T and its list, changing only provider status on send.
  - `bind X` leaves one provider object X and fills missing note links only. For events the ledger stores X, destination, path and the queued payload. Keep any subsequent edits for the next sync.
  - `move X` updates the outbox to synced with X and the ledger to the current path with the queued payload. The original receipt intent, recorded path and all note bytes stay intact.
  - `remove X` leaves no provider object X. For events clear only the matching inactive default-calendar links and remove X from the ledger. The synced record retains X.
  - **Replaced** means preview lists the old record in `superseded`. Simulation retires it and plans from the current note. Calls for a successor are counted separately. With `provider: gws` nothing is replaced: the old record is held.

## Evidence and checks shared by all rows

Maru line numbers below are relative to `src-tauri/src/` at the pin.

- **Prepare**. `today_outbox.rs:350-391,511-561,1646-1719` promotes a landed change to ready and drops an unlanded preparation. `today_lifecycle.rs:199-237,272-318` writes ready **before** the move. A reopen is queued only after a synced completion. Trash, web upsert and calendar drafts normally start ready (`today_lifecycle.rs:812-837`, `web_actions.rs:764-781`, `calendar_sync.rs:440-451,595-605`). The recovery predicate nevertheless covers all six operations.
- **Attempt**. `today_outbox.rs:482-509,833-845,918-931,1054-1096,1187-1237,1258-1268,1309-1339` marks the outcome unknown before dispatch, saves a returned ID before binding, backs off after failed write-back and blocks rejected local commits. A known ID can also have been the input to a patch. Neither zero attempts nor an ID proves success.
- **Link**. `today_outbox.rs:618-719,747-786` and `calendar_sync.rs:227-298` select insert or patch by ID, refuse conflicting links and write back at the recorded path. The note precedes the ledger. An event ID alone does not locate a moved, unlinked note.
- **Scan**. `calendar_sync.rs:319-400,477-492,510-606` recognizes a valid timed note unless cancelled. It tracks pending paths and IDs, follows an existing event backref, compares payloads, adopts an imported ID and sweeps only unclaimed events. Completion preserves a timed event. `done` and `cancelled` use trimmed ASCII case-insensitive comparisons in their respective predicates. Serialized operations, outbox states and IDs retain exact case.
- **Offline**. [Receipt verification](https://github.com/STAIxBWLB/agent-tasks/blob/aa5479c83e814b1910e1cc524625dbf683a05ecd/crates/core/src/simulation.rs#L197), [replay](https://github.com/STAIxBWLB/agent-tasks/blob/aa5479c83e814b1910e1cc524625dbf683a05ecd/crates/core/src/outbox.rs#L596) and [ownership checks](https://github.com/STAIxBWLB/agent-tasks/blob/aa5479c83e814b1910e1cc524625dbf683a05ecd/crates/core/src/calendar.rs#L99) implement #4. Apply these protections even where Maru's predicate alone is weaker.

Under the fixture lock, skip terminal `synced` history for every operation
(local no-op, zero calls, all IDs unchanged). Check contradictory
preparations and invalid receipts before allowing any effect. Finish valid
receipts before computing insert holds and considering sends. Preserve the
following checks on **every** path, including retries and replacements.

- Require valid paths, payloads and links. Require a writable default destination for calendar operations. A receipt cannot authorize overwriting another link. Before binding a known ID to an unlinked note, check other notes under `tasks/` and `calendar/`, including ignored notes. A conflict or unreadable link holds the binding. For #10 AC2, protect pending event IDs, including verified receipt results, from competing adoption.
- Require a unique task/list match and explicit valid status for a transition without a receipt. A desktop execution claim, even released, leaves it to Maru. With `provider: gws` keep Maru closed and stop until the person decides ("While a live record is not settled" in `docs/live-run.md`). Check claims before editing notes. For deletion, equal task IDs may alias unless both lists are explicit, non-default and different.
- Require a complete deletion scan and the old parent directory, even when empty. Any matching task link or live default event link vetoes deletion, including an ignored note. Missing folders, read errors and invalid links cannot prove absence. No foreign or read-only event is a write target.
- Keep #4's insert block for unresolved inserts of the same kind in either record order. This includes saved task IDs without a live link on the same list (no list means `@default`), calendar upserts with U in every unsynced state, empty-ID interrupted or uncertain inserts, unsettled insert receipts and missing calendar insert notes. Hold duplicate inserts for one note. Continue independent patches, deletes and the other kind. Recheck evidence before a call.
- Settle a calendar receipt only while its record names the calendar by the ID that `default_calendar` has (issue #59). A receipt does not say which calendar its call went to. If that ID became a key of the settings after the call, restore the settings. A record that was queued with a key settles only in the drain of its own call. If that settlement fails, the record keeps its receipt and stays held.
- On the real client and in a drain with named records, a record that no longer matches its receipt holds every call and every later receipt, of both kinds, until it is restored (issue #44). No command settles or ends a `prepared` record that has a receipt, restored or not, so what waits for one is sent to its own hold in `google drain --dry-run`: with `provider: gws` leave the record as it is, and in the fixture reconcile it as for P32 and P38 below. A record of a web action is not restored by hand, so it holds them until issue #49 is settled. This covers a record that keeps its ID and its file and is not marked `synced`: drain takes a `synced` record as settled and does not compare it with its receipt. A receipt without a record holds nothing, because finished records can be removed. Never rename a record, change its `id` or set its `status` to `synced` by hand.

### Failures with no provider effect

The allowlist in [`Record::uncertain`](../crates/core/src/outbox.rs)
matches the fake provider's `failOnce` outcome and the three
legacy fixture strings listed under `failure` above. [`Simulation::call`](../crates/core/src/simulation.rs)
consumes `failOnce` and returns before changing any task or event
(`simulation.rs:222-235`). Drain records `FAILED` on that path.
`RELEASED_DELETE` records an explicit calendar delete retry, a separate
case that still requires the deletion checks. With `provider: gws` it does
not say that nothing was applied, so the outcome counts as unknown.

Maru `6c66d26` has no equivalent allowlist of persisted errors proving
that nothing was sent. These branches in `src-tauri/src/today_outbox.rs`
explain the limits of the offline rule.

- `565-581,1272-1274`. A missing CLI stops drain before dispatch. This error never reaches the record's `lastError` field.
- `983-987,1174-1181`. `gws_spawn_failed:` covers any error from `Command::output()`. The marker alone cannot distinguish failure to start from failure to collect the result.
- `807-825,1098-1108,1165-1172`. Auth failures and other nonzero exits store subprocess output. Auth detection uses substring matches (`gmail_gws.rs:495-509`). Free text such as a rate limit does not establish whether a write took effect.
- `789-794,1108-1164,1825-1860`. Maru can clear a stale ID after a terminal patch failure and record `upsert_task_missing_recreating:`. Other terminal failures can retire the record or require local write-back. These paths establish no general permission to insert again offline.

## Prepared records

These are clean preparations (zero attempts, no error, no receipt, no retry
time) unless stated.
A sent preparation first becomes durably ready. An opposite status on the
same verified task is positive evidence for discard. Maru drops a preparation
when the predicate is false, even on a read failure. Offline, hold an ambiguous
or unreadable path and a missing subtree. Maru tests any extracted status
against done (`tasks.rs:1513-1524`). The offline reader requires a recognized
explicit status and excludes bucket defaults. Any such status other than done
matches P03 for reopen and P02 for complete. Reopen fixtures include the
earlier synced completion. A matching link elsewhere vetoes task deletion.
No row covers a record with a `webActionId`, which is always held. See
"Records of web actions" below.

| Case | Operation | Status | Error | Receipt | ID | Note or location | Result | Calls | Final | Evidence |
| --- | --- | --- | --- | --- | --- | --- | --- | ---: | --- | --- |
| P01 | complete | prepared | - | - | T | linked, DoNe | sent | 1 | completed | Prepare, done landed |
| P02 | complete | prepared | - | - | T | linked, active | local | 0 | discard | Prepare, still open |
| P03 | reopen | prepared | - | - | T | linked, ACTIVE | sent | 1 | needsAction | Prepare, explicit non-done |
| P04 | reopen | prepared | - | - | T | linked, dOnE | local | 0 | discard | Prepare, still done |
| P05 | complete | prepared | - | - | T | linked, no status | held | 0 | same | Offline, no explicit status |
| P06 | reopen | prepared | - | - | T | linked, invalid status | held | 0 | same | Offline, no valid transition |
| P07 | complete | prepared | - | - | T | moved, done | held | 0 | same | Prepare expects pre-move path |
| P08 | reopen | prepared | - | - | T | moved, active | held | 0 | same | Prepare expects pre-move path |
| P09 | complete | prepared | - | - | T | replacement at path | held | 0 | same | Offline, identity changed |
| P10 | reopen | prepared | - | - | T | linked, active, released claim | held | 0 | same | Offline, inspect in Maru |
| P11 | delete | prepared | - | - | T | same task at path | local | 0 | discard | Prepare, local removal never landed |
| P12 | delete | prepared | - | - | T | gone, parent present, no link | sent | 1 | remove T | Prepare, absence verified |
| P13 | delete | prepared | - | - | T | moved, same list, parent present | held | 0 | same | Offline, live task veto |
| P14 | delete | prepared | - | - | T | moved, default list, parent gone | held | 0 | same | Offline, possible same task and incomplete scan |
| P15 | delete | prepared | - | - | T | gone, parent gone | held | 0 | same | Offline, incomplete scan |
| P16 | delete | prepared | - | - | T | gone, ignored link unreadable | held | 0 | same | Offline, absence unproved |
| P17 | upsert | prepared | - | - | - | present, unlinked | sent | 1 | bind N | Prepare, Link, insert |
| P18 | upsert | prepared | - | - | T | present, linked T | sent | 1 | bind T | Prepare, Link, patch |
| P19 | upsert | prepared | - | - | - | gone, parent present | local | 0 | discard | Prepare, no note to mirror |
| P20 | upsert | prepared | - | - | T | present, T unlinked | held | 0 | same | Offline, unresolved saved ID |
| P21 | calendarUpsert | prepared | - | - | - | timed, unlinked | sent | 1 | bind N | Prepare, Link, insert |
| P22 | calendarUpsert | prepared | - | - | E | timed, linked E | sent | 1 | bind E | Prepare, Link, patch |
| P23 | calendarUpsert | prepared | - | - | - | gone, parent present | local | 0 | discard | Prepare, path absent before send |
| P24 | calendarUpsert | prepared | - | - | - | gone, parent gone | held | 0 | same | Offline, missing subtree |
| P25 | calendarUpsert | prepared | - | - | U | timed, unlinked | held | 0 | same | Offline, unresolved saved ID |
| P26 | calendarDelete | prepared | - | - | E | linked, CaNcElLeD, parent present | sent | 1 | remove E | Prepare, Scan, inactive |
| P27 | calendarDelete | prepared | - | - | E | moved, untimed, parent present | sent | 1 | remove E | Prepare, Offline, clear current inactive link |
| P28 | calendarDelete | prepared | - | - | E | gone, parent present | sent | 1 | remove E | Prepare, complete scan, no live link |
| P29 | calendarDelete | prepared | - | - | E | moved, timed DoNe, parent present | held | 0 | same | Scan, live event veto |
| P30 | calendarDelete | prepared | - | - | E | gone, parent gone | held | 0 | same | Offline, incomplete scan |
| P31 | calendarDelete | prepared | - | - | U | gone, parent present | held | 0 | same | Offline, no ledger ownership |
| P32 | delete | prepared | - | yes | T | gone, parent present | held | 0 | same | Receipt exists. Reconcile the deletion with the outbox and receipt |
| P33 | calendarUpsert | prepared | unknown | - | - | timed, unlinked | held | 0 | same | `lastError` records an unknown outcome. Clear it only after verifying the write was never sent |
| P34 | complete | prepared | - | - | T | linked, done, attempts 1 | held | 0 | same | Nonzero `attempts`. Reset to zero only after verifying the completion was never sent |
| P35 | delete | prepared | - | - | T | moved, default list, parent present | held | 0 | same | Offline, lists may alias |
| P36 | calendarDelete | prepared | - | - | E | moved, timed active, parent gone | held | 0 | same | Offline, live link and incomplete scan |
| P37 | calendarDelete | prepared | - | - | E | timed, active | held | 0 | same | Scan, live event veto |
| P38 | calendarUpsert | prepared | - | yes | - | timed, unlinked | held | 0 | same | Receipt exists. Reconcile the original note and outbox with the recorded event |
| P39 | upsert | prepared | - | - | - | missing, parent gone | held | 0 | same | Offline, missing subtree |
| P40 | complete | prepared | - | - | T | linked, done, claimed | held | 0 | same | Offline, inspect in Maru |

## Records of web actions

A record with a `webActionId` was queued by the desktop app (Maru) for an
action taken on the web. The app may only treat that action as done, or repeat
it, by comparing its own evidence with the record. atask therefore holds such a
record in every state until it is `synced`: it does not send, settle, discard or
change it, and `google retry`, `google confirm` and `google end` refuse it. This also covers a
clean preparation that the table above discards, and an ID that is not a UUID,
which the app itself would send. The record keeps blocking the records it would
block without the ID. A later change of the same item that nothing else holds is
still sent, so the two can reach Google in the wrong order.

**Leave the record, its note and its receipt as they are.** No atask command
settles it, and there is no safe procedure by hand yet (issue #49). Do not set
the record to `synced`, and do not clear its error, its `attempts` or its times
to make it look never tried. Either can let atask or the app send a change that
is outdated or was already applied. Never edit the files under
`.maru/today/web-actions/` either. If the record has a receipt, the records that
wait for that receipt stay held too. If the reason says that it no longer
matches its receipt, every other call and every later receipt waits on the real
client and in a drain with named records.

**Only the desktop app can finish the record, and atask cannot say that opening
the app is safe.** These risks are known for the version pinned in
[desktop-adoption.md](desktop-adoption.md), and other versions can differ:

- The app sends more than atask shows. Applying the web actions first queues
  those that are not in the outbox yet, and then sends every record that is due,
  also the ones that atask holds for a reason of its own. Retrying or refreshing
  puts failed and blocked records back in the queue as well.
- A completion or reopening goes out as a full update (PUT) that carries only
  the status. Google can then clear the title, notes and due date of the task.
- If a call was already made for the record, for example by atask 0.2.0, which
  does not hold these records, the app can hold it for review or send it again.
- If the app fails to finish one action, it still sends the other records. That
  can change the note that the next attempt has to compare, and the action then
  stays held.

The view of atask cannot rule out any of them. The person decides whether to
open the app. Until then keep it closed and pause every scheduled sync. Issue
#50 decides how the app can finish such a record safely.

## Replay and interrupted writes

The ordinary rows anchor #4 behavior. A due retry has a valid `nextRetryAt`
at or before the fixture clock. A missing retry time on a failed fake call
still requires explicit release. Markerless legacy `syncing` becomes ready
in Maru. Offline, the missing marker cannot exclude a lost result (see
`tests/reconciliation.rs:1913-1999`). Keep the explicit verification
step from #4. Never infer an empty-ID insert is safe from its attempt count.

| Case | Operation | Status | Error | Receipt | ID | Note or location | Result | Calls | Final | Evidence |
| --- | --- | --- | --- | --- | --- | --- | --- | ---: | --- | --- |
| A01 | complete | ready | - | - | T | moved, linked, DONE | sent | 1 | completed | Offline, unique pair and current status |
| A02 | reopen | ready | - | - | T | moved, linked, open | sent | 1 | needsAction | Offline, unique pair and current status |
| A03 | delete | ready | - | - | T | moved, same list | held | 0 | same | Offline, live task veto |
| A04 | delete | retryNeeded | failure | - | T | gone, parent present, due | sent | 1 | remove T | Offline, known failure and complete scan |
| A05 | delete | retryNeeded | failure | - | T | gone, parent present, future retry | held | 0 | same | Attempt, wait until due |
| A06 | delete | authBlocked | - | - | T | gone, parent present | held | 0 | same | Attempt, needs explicit reconciliation |
| A07 | upsert | ready | - | - | - | present, unlinked | sent | 1 | bind N | Link, new task |
| A08 | upsert | ready | - | - | T | present, T unlinked and unclaimed elsewhere | sent | 1 | bind T | Offline, #4 saved task exception |
| A09 | upsert | ready | - | - | T | T linked on another note | held | 0 | same | Offline, conflicting owner |
| A10 | complete | syncing | - | - | T | linked, done | held | 0 | same | Offline, legacy result unverified |
| A11 | reopen | syncing | - | - | T | linked, active | held | 0 | same | Offline, legacy result unverified |
| A12 | delete | syncing | - | - | T | gone, parent present | held | 0 | same | Offline, legacy result unverified |
| A13 | upsert | syncing | - | - | - | present, unlinked | held | 0 | same | Offline, possible insert |
| A14 | upsert | syncing | - | - | T | present, T unlinked | held | 0 | same | Offline, saved task without binding |
| A15 | calendarUpsert | syncing | - | - | - | timed, unlinked | held | 0 | same | Offline, possible insert |
| A16 | calendarUpsert | syncing | - | - | E | timed, linked E | held | 0 | same | Offline, legacy patch outcome unverified |
| A17 | calendarDelete | syncing | - | - | E | gone, parent present | held | 0 | same | Offline, legacy delete outcome unverified |
| A18 | complete | syncing | unknown | - | T | linked, done | held | 0 | same | Attempt, no proof of completion |
| A19 | complete | syncing | unknown | yes | T | moved, released claim | local | 0 | completed | Offline, receipt needs no note write |
| A20 | reopen | authBlocked | commit | yes | T | moved, active | local | 0 | needsAction | Offline, receipt proves transition |
| A21 | delete | syncing | unknown | yes | T | gone, parent present | local | 0 | remove T | Offline, receipt proves deletion |
| A22 | upsert | syncing | unknown | yes | - | present, unlinked | local | 0 | bind N | Offline, verified insert result |
| A23 | upsert | retryNeeded | writeback | yes | T | present, T unlinked | local | 0 | bind T | Link, verified saved ID |
| A24 | upsert | authBlocked | commit | - | T | present, T unlinked | held | 0 | same | Attempt, no verified fixture receipt |
| A25 | upsert | authBlocked | unknown | - | - | present, unlinked | held | 0 | same | Attempt, unknown insert |
| A26 | calendarDelete | syncing | unknown | yes | E | moved, cancelled, parent present | local | 0 | remove E | Offline, receipt and inactive link |
| A27 | calendarDelete | retryNeeded | writeback | - | E | gone, parent present | held | 0 | same | Attempt, deletion may already have landed |
| A28 | calendarDelete | ready | - | yes | E | moved, live, parent present | held | 0 | same | Offline, live link blocks cleanup |
| A29 | calendarDelete | ready | - | - | E | moved, live, parent present, pristine | replaced | 0 | keep E | Offline, visible current owner supersedes unsent delete |
| A30 | calendarDelete | ready | - | - | E | moved, live, parent present, attempts 1 | held | 0 | same | Attempt, cannot retire attempted delete |
| A31 | calendarDelete | ready | - | - | E | gone, parent present | sent | 1 | remove E | Scan, no live link |
| A32 | calendarDelete | ready | - | - | E | moved, ignored live link | held | 0 | same | Offline, veto even outside planning scan |
| A33 | calendarDelete | syncing | unknown | yes | U | gone, parent present | local | 0 | remove U | Offline, ledger removal already durable |
| A34 | upsert | syncing | - | - | T | present, linked T | held | 0 | same | Offline, legacy patch outcome unverified |
| A35 | upsert | ready | - | - | T | present, linked T | sent | 1 | bind T | Link, patch existing task |
| A36 | upsert | retryNeeded | writeback | - | T | present, T unlinked, due | held | 0 | same | Offline, restore receipt before binding |
| A37 | delete | ready | - | - | T | gone, parent present, no link | sent | 1 | remove T | Offline, verified absence |
| A38 | complete | authBlocked | unknown | bad | T | linked, done | held | 0 | same | Offline, result mismatch |
| A39 | reopen | ready | - | - | T | moved, linked, DoNe | held | 0 | same | Offline, transition became stale |
| A40 | complete | ready | - | - | T | moved, linked, active | held | 0 | same | Offline, transition became stale |

For A29 use the unchanged payload. Preview and simulation agree on the move,
the ledger follows E and no new record is due. If edited, the successor is
a patch of E. Direct drain before publication holds a live delete.
See [supersession](https://github.com/STAIxBWLB/agent-tasks/blob/aa5479c83e814b1910e1cc524625dbf683a05ecd/crates/core/src/calendar.rs#L610). Pristine here means
ready, zero attempts, no error, no retry time and no receipt. An operator
release must preserve evidence of any prior attempt.

## Saved calendar insert IDs

For U below the original timed note has neither an event link nor a competing
ledger entry unless specified. Even a matching fixture event map is insufficient.
Keep the original intent when checking the receipt. A successful insert can
leave the record ID saved before either local binding, or the note linked
before the ledger is saved. Both windows must converge on the same ID.

| Case | Operation | Status | Error | Receipt | ID | Note or location | Result | Calls | Final | Evidence |
| --- | --- | --- | --- | --- | --- | --- | --- | ---: | --- | --- |
| S01 | calendarUpsert | ready | - | - | U | timed, unlinked | held | 0 | same | Offline, no owner or receipt |
| S02 | calendarUpsert | syncing | - | - | U | timed, unlinked | held | 0 | same | Offline, legacy interruption |
| S03 | calendarUpsert | authBlocked | - | - | U | timed, unlinked | held | 0 | same | Attempt, no release or receipt |
| S04 | calendarUpsert | retryNeeded | - | - | U | timed, unlinked, no retry time | held | 0 | same | **Q1**, link U on the owner to reach S33. If U belongs elsewhere, clear the ID and look at `google drain --dry-run`, which names `google retry` if nothing else holds the record |
| S05 | calendarUpsert | retryNeeded | writeback | - | U | timed, unlinked, due | held | 0 | same | **Q1**, link U to reach S13. If U belongs elsewhere, verify the provider has no event for this note before clearing both the ID and marker |
| S06 | calendarUpsert | syncing | unknown | - | U | timed, unlinked | held | 0 | same | Attempt, marker precedes dispatch |
| S07 | calendarUpsert | authBlocked | unknown | - | U | timed, unlinked | held | 0 | same | Attempt, recovered unknown outcome |
| S08 | calendarUpsert | authBlocked | commit | - | U | timed, unlinked | held | 0 | same | Attempt, successful exit with rejected local commit |
| S09 | calendarUpsert | ready | unknown | - | U | timed, unlinked | held | 0 | same | Attempt, requeue retains marker |
| S10 | calendarUpsert | ready | commit | - | U | timed, unlinked | held | 0 | same | Attempt, requeue gives no receipt |
| S11 | calendarUpsert | authBlocked | unknown | - | - | timed, unlinked | held | 0 | same | Attempt, missing result ID |
| S12 | calendarUpsert | syncing | unknown | - | - | timed, unlinked | held | 0 | same | Attempt, in-flight insert |
| S13 | calendarUpsert | retryNeeded | writeback | - | U | timed, linked U, due | sent | 1 | bind U | **Q1**, one live owner confirms PATCH of U |
| S14 | calendarUpsert | syncing | unknown | yes | U | timed, unlinked | local | 0 | bind U | Offline, verified empty-ID intent |
| S15 | calendarUpsert | authBlocked | unknown | yes | U | timed, unlinked | local | 0 | bind U | Offline, verified result |
| S16 | calendarUpsert | authBlocked | commit | yes | U | timed, unlinked | local | 0 | bind U | Offline, finish rejected local commit |
| S17 | calendarUpsert | retryNeeded | writeback | yes | U | timed, unlinked | local | 0 | bind U | Link, repair both bindings |
| S18 | calendarUpsert | retryNeeded | writeback | yes | U | timed, linked U | local | 0 | bind U | Link, repair ledger only |
| S19 | calendarUpsert | ready | - | yes | U | timed, unlinked | local | 0 | bind U | Offline, receipt precedes status |
| S20 | calendarUpsert | syncing | - | yes | U | timed, unlinked | local | 0 | bind U | Offline, saved ID matches receipt |
| S21 | calendarUpsert | syncing | unknown | bad | U | timed, unlinked | held | 0 | same | Offline, result mismatch |
| S22 | calendarUpsert | authBlocked | commit | bad | U | timed, unlinked | held | 0 | same | Offline, intent mismatch |
| S23 | calendarUpsert | ready | - | yes | U | replacement at path, U linked elsewhere | held | 0 | same | Offline, competing backref |
| S24 | calendarUpsert | syncing | unknown | yes | U | timed, linked to different ID | held | 0 | same | Link, refuse to overwrite |
| S25 | calendarUpsert | syncing | unknown | yes | - | timed, unlinked | local | 0 | bind N | Offline, result survives lost record update |
| S26 | calendarUpsert | syncing | unknown | yes | E | timed, linked E | local | 0 | bind E | Link, binding survived status loss |
| S27 | calendarUpsert | syncing | unknown | - | E | timed, linked E | held | 0 | same | Attempt, patch outcome unknown |
| S28 | calendarUpsert | syncing | commit | - | U | timed, unlinked | held | 0 | same | Attempt, inconsistent phase and no receipt |
| S29 | calendarUpsert | retryNeeded | commit | - | U | timed, unlinked, due | held | 0 | same | Attempt, due time cannot verify success |
| S30 | calendarUpsert | retryNeeded | unknown | - | U | timed, unlinked, due | held | 0 | same | Attempt, unknown outcome survives retry |
| S31 | calendarUpsert | retryNeeded | - | - | U | timed, unlinked, due | held | 0 | same | **Q1**, link U on the owner to reach S34 |
| S32 | calendarUpsert | ready | writeback | - | U | timed, unlinked | held | 0 | same | Offline, requeue supplies no ownership |
| S33 | calendarUpsert | retryNeeded | - | - | U | timed, linked U, no retry time | sent | 1 | bind U | Q1, one live owner confirms PATCH of U |
| S34 | calendarUpsert | retryNeeded | - | - | U | timed, linked U, due | sent | 1 | bind U | Q1, one live owner confirms PATCH of U |
| S35 | calendarUpsert | retryNeeded | - | - | U | timed, linked U, second ignored link | held | 0 | same | Q1, two owners |
| S36 | calendarUpsert | retryNeeded | writeback | - | U | timed, linked U, conflicting event aliases, due | held | 0 | same | **Q1**, reconcile conflicting links. If U belongs elsewhere, verify the provider has no event for this note before clearing both the ID and marker |
| S37 | calendarUpsert | retryNeeded | - | - | U | timed, linked U, foreign calendar | held | 0 | same | Q1, wrong destination |
| S38 | calendarUpsert | retryNeeded | - | - | U | timed, linked U, cancelled | held | 0 | same | Q1, inactive owner |
| S39 | calendarUpsert | retryNeeded | - | - | U | timed, linked U, unreadable ignored link | held | 0 | same | Q1, incomplete scan |
| S40 | calendarUpsert | retryNeeded | writeback | - | U | timed, linked U, ignored, no retry time | sent | 1 | bind U | Q1, unique ignored owner |
| S41 | calendarUpsert | retryNeeded | - | - | U | moved, linked U, calendar root, due | sent | 1 | bind U | Q1, use current owner |
| S42 | calendarUpsert | retryNeeded | - | - | U | timed, linked U, future retry | held | 0 | same | Q1, wait until due |
| S43 | calendarUpsert | retryNeeded | unknown | - | U | timed, linked U, due | held | 0 | same | Attempt, outcome still unknown |
| S44 | calendarUpsert | retryNeeded | writeback | bad | U | timed, linked U, due | held | 0 | same | Offline, conflicting receipt |

## Calendar upserts across moves, completion and deletion

`Parent` refers to the old note's directory. For a move or deletion the old
path is absent. A move leaves a visible timed note elsewhere, a completion
moves it to the archive with status `DoNe`, and a deletion leaves no candidate.
For E the moved note carries E. For an empty or saved insert the moved note
is unlinked unless explicitly marked. The fixture knows the history. Replay
can observe only the links, paths and outbox evidence.

A pristine ready row models the window before the first send. A verified
receipt models a completed first send with local settlement still pending.
An attempted row without a receipt cannot establish the result. The
same-path controls use the queued snapshot, including when the current note
has changed. A cancelled note can be swept on the next sync after settlement.

| Case | Operation | Status | Error | Receipt | ID | Note or location | Result | Calls | Final | Evidence |
| --- | --- | --- | --- | --- | --- | --- | --- | ---: | --- | --- |
| M01 | calendarUpsert | ready | - | - | - | original, timed, pristine | sent | 1 | bind N | Scan, new event |
| M02 | calendarUpsert | ready | - | - | - | original, timed DoNe, pristine | sent | 1 | bind N | Scan, completion retains time |
| M03 | calendarUpsert | ready | - | yes | - | original, timed DoNe | local | 0 | bind N | Link, receipt at original path |
| M04 | calendarUpsert | ready | - | - | E | original, timed DoNe, pristine | sent | 1 | bind E | Link, patch owned event |
| M05 | calendarUpsert | ready | - | yes | E | original, timed DoNe | local | 0 | bind E | Link, receipt for owned event |
| M06 | calendarUpsert | ready | - | - | - | original, now cancelled, pristine | sent | 1 | bind N | #4, snapshot then sweep |
| M07 | calendarUpsert | ready | - | yes | - | original, now cancelled | local | 0 | bind N | #4, bind then sweep |
| M08 | calendarUpsert | ready | - | yes | - | original, edited time | local | 0 | bind N | #4, next sync patches N |
| M09 | calendarUpsert | ready | - | - | - | moved, unlinked, parent present, pristine | held | 0 | same | **Q2**, no rule to retire queued insert |
| M10 | calendarUpsert | ready | - | - | - | moved, unlinked, parent gone, pristine | held | 0 | same | **Q2**, no rule to retire queued insert |
| M11 | calendarUpsert | ready | - | - | - | completed, unlinked, parent present, pristine | held | 0 | same | **Q2**, no rule to retire queued insert |
| M12 | calendarUpsert | ready | - | - | - | completed, unlinked, parent gone, pristine | held | 0 | same | **Q2**, no rule to retire queued insert |
| M13 | calendarUpsert | ready | - | - | - | deleted, parent present, pristine | held | 0 | same | **Q2**, no rule to retire queued insert |
| M14 | calendarUpsert | ready | - | - | - | deleted, parent gone, pristine | held | 0 | same | Offline, incomplete scan |
| M15 | calendarUpsert | ready | - | yes | - | moved, unlinked, parent present | held | 0 | same | Link, no proven binding target |
| M16 | calendarUpsert | ready | - | yes | - | moved, unlinked, parent gone | held | 0 | same | Link, no proven binding target |
| M17 | calendarUpsert | ready | - | yes | - | completed, unlinked, parent present | held | 0 | same | Link, no proven binding target |
| M18 | calendarUpsert | ready | - | yes | - | completed, unlinked, parent gone | held | 0 | same | Link, no proven binding target |
| M19 | calendarUpsert | ready | - | yes | - | deleted, parent present | held | 0 | same | Link, no note for write-back |
| M20 | calendarUpsert | ready | - | yes | - | deleted, parent gone | held | 0 | same | Offline, incomplete scan |
| M21 | calendarUpsert | ready | - | - | E | moved, linked E, parent present, pristine | held | 0 | same | **Q2**, pending patch reserves E |
| M22 | calendarUpsert | ready | - | - | E | moved, linked E, parent gone, pristine | held | 0 | same | **Q2**, pending patch reserves E |
| M23 | calendarUpsert | ready | - | - | E | completed, linked E, parent present, pristine | held | 0 | same | **Q2**, pending patch reserves E |
| M24 | calendarUpsert | ready | - | - | E | completed, linked E, parent gone, pristine | held | 0 | same | **Q2**, pending patch reserves E |
| M25 | calendarUpsert | ready | - | - | E | deleted, parent present, pristine | held | 0 | same | **Q2**, pending patch reserves E |
| M26 | calendarUpsert | ready | - | - | E | deleted, parent gone, pristine | held | 0 | same | Offline, incomplete scan |
| M27 | calendarUpsert | ready | - | yes | E | moved, linked E, parent present | local | 0 | move E | **Q3**, verified receipt and unique live E link |
| M28 | calendarUpsert | ready | - | yes | E | moved, linked E, parent gone | local | 0 | move E | **Q3**, verified receipt and unique live E link |
| M29 | calendarUpsert | ready | - | yes | E | completed, linked E, parent present | local | 0 | move E | **Q3**, verified receipt and unique live E link |
| M30 | calendarUpsert | ready | - | yes | E | completed, linked E, parent gone | local | 0 | move E | **Q3**, verified receipt and unique live E link |
| M31 | calendarUpsert | ready | - | yes | E | deleted, parent present | held | 0 | same | Link, no note for write-back |
| M32 | calendarUpsert | ready | - | yes | E | deleted, parent gone | held | 0 | same | Offline, incomplete scan |
| M33 | calendarUpsert | authBlocked | unknown | - | U | moved, unlinked, parent present | held | 0 | same | Attempt, no verified outcome |
| M34 | calendarUpsert | authBlocked | commit | - | U | moved, unlinked, parent present | held | 0 | same | Attempt, no receipt or binding target |
| M35 | calendarUpsert | syncing | unknown | yes | U | moved, unlinked, parent present | held | 0 | same | Link, no proven binding target |
| M36 | calendarUpsert | authBlocked | unknown | - | U | moved, unlinked, parent gone | held | 0 | same | Attempt, no verified outcome |
| M37 | calendarUpsert | authBlocked | commit | - | U | moved, unlinked, parent gone | held | 0 | same | Attempt, no receipt or binding target |
| M38 | calendarUpsert | syncing | unknown | yes | U | moved, unlinked, parent gone | held | 0 | same | Link, no proven binding target |
| M39 | calendarUpsert | authBlocked | unknown | - | U | completed, unlinked, parent present | held | 0 | same | Attempt, no verified outcome |
| M40 | calendarUpsert | authBlocked | commit | - | U | completed, unlinked, parent present | held | 0 | same | Attempt, no receipt or binding target |
| M41 | calendarUpsert | syncing | unknown | yes | U | completed, unlinked, parent present | held | 0 | same | Link, no proven binding target |
| M42 | calendarUpsert | authBlocked | unknown | - | U | completed, unlinked, parent gone | held | 0 | same | Attempt, no verified outcome |
| M43 | calendarUpsert | authBlocked | commit | - | U | completed, unlinked, parent gone | held | 0 | same | Attempt, no receipt or binding target |
| M44 | calendarUpsert | syncing | unknown | yes | U | completed, unlinked, parent gone | held | 0 | same | Link, no proven binding target |
| M45 | calendarUpsert | authBlocked | unknown | - | U | deleted, parent present | held | 0 | same | Attempt, no verified outcome |
| M46 | calendarUpsert | authBlocked | commit | - | U | deleted, parent present | held | 0 | same | Attempt, no receipt or binding target |
| M47 | calendarUpsert | syncing | unknown | yes | U | deleted, parent present | held | 0 | same | Link, no proven binding target |
| M48 | calendarUpsert | authBlocked | unknown | - | U | deleted, parent gone | held | 0 | same | Attempt, no verified outcome |
| M49 | calendarUpsert | authBlocked | commit | - | U | deleted, parent gone | held | 0 | same | Attempt, no receipt or binding target |
| M50 | calendarUpsert | syncing | unknown | yes | U | deleted, parent gone | held | 0 | same | Link, no proven binding target |
| M51 | calendarUpsert | ready | - | - | - | moved, unlinked, parent present, attempts 1 | held | 0 | same | Attempt, cannot prove unsent |
| M52 | calendarUpsert | syncing | unknown | - | - | completed, unlinked, parent present | held | 0 | same | Attempt, possible insert |
| M53 | calendarUpsert | syncing | unknown | yes | - | moved, linked N, parent present | local | 0 | move N | **Q3**, verified receipt and unique live N link |
| M54 | calendarUpsert | retryNeeded | writeback | yes | U | completed, linked U, parent present | local | 0 | move U | **Q3**, verified receipt and unique live U link |
| M55 | calendarUpsert | ready | - | - | - | moved, unlinked, parent gone, attempts 1 | held | 0 | same | Attempt, cannot prove unsent |
| M56 | calendarUpsert | syncing | unknown | - | - | completed, unlinked, parent gone | held | 0 | same | Attempt, possible insert |
| M57 | calendarUpsert | syncing | unknown | yes | - | moved, linked N, parent gone | local | 0 | move N | **Q3**, verified receipt and unique live N link |
| M58 | calendarUpsert | retryNeeded | writeback | yes | U | completed, linked U, parent gone | local | 0 | move U | **Q3**, verified receipt and unique live U link |
| M59 | calendarUpsert | syncing | unknown | yes | - | moved, two live N links, one ignored | held | 0 | same | Q3, duplicate owner |
| M60 | calendarUpsert | syncing | unknown | yes | - | moved, linked N, replacement at old path | held | 0 | same | Q3, original path occupied |
| M61 | calendarUpsert | syncing | unknown | yes | - | moved, conflicting event aliases | held | 0 | same | Q3, conflicting link |
| M62 | calendarUpsert | syncing | unknown | yes | - | moved, linked N on another calendar | held | 0 | same | Q3, foreign owner |
| M63 | calendarUpsert | syncing | unknown | yes | - | moved, linked N, cancelled | held | 0 | same | Q3, inactive owner |
| M64 | calendarUpsert | syncing | unknown | yes | - | moved, unreadable ignored link | held | 0 | same | Q3, incomplete scan |
| M65 | calendarUpsert | syncing | unknown | bad | - | moved, linked N, invalid receipt intent | held | 0 | same | Q3, verify original intent |
| M66 | calendarUpsert | syncing | unknown | yes | - | moved, linked N, ignored live owner only | local | 0 | move N | Q3, unique owner in ignored notes |
| M67 | calendarUpsert | syncing | unknown | yes | - | moved, linked N, no time | held | 0 | same | Q3, inactive owner |

## Reviewed decisions

- **Q1. Unbound saved ID (S04, S05, S31).** All of this is for the offline fixture. With `provider: gws` none of these steps is allowed. The link of a note does not release the record there: it needs an approval for exactly this change, as "Sending one record" in [live-run.md](live-run.md) says, or it is given up with "Ending a record". The ledger gets its entry from the receipt of the call, not before it. Maru's crash test (`calendar_sync.rs:1237-1269`) expects a patch without either binding. Offline replay intentionally holds the record until ownership is confirmed. For `retryNeeded` with no receipt, no ledger entry and either no error or a write-back failure, first check the note. If it already carries a different `calendarEventId`, stop, keep the record held and reconcile both events by hand without replacing that link. Then compare the queued `calendar` fields with the event and the note as they are now, because the drain sends them over whatever the event holds. If the note no longer asks for them or a difference is unexplained, keep the hold and leave the note unlinked. Otherwise confirm the event belongs to the note, set its `calendarEventId` and run `google drain --dry-run`, which shows whether `google drain` sends the update now. One live, unambiguous link across both roots, including ignored notes, authorizes one PATCH of U when due or when no retry time is set. Drain saves the owner's current path in the record and binds U in the ledger before the PATCH. A known failure leaves that binding intact for retry. A conflicting or unreadable link, an invalid receipt or an unknown outcome keeps the hold. Only clear the record's ID if the event does not belong to that note. Replaying an empty ID creates a new event. After clearing it, run `google drain --dry-run`, as the hold message says. It shows whether `google retry ID` or `google drain` comes next, or what else the record needs. For any other status or error, and for a delete, that link does not release the record. Restore the event's entry (event ID with `calendarId`, `relPath` and `payload`) in `.maru/today/calendar-sync.json` from a backup, check that the event still belongs to the note at that path, then follow the recovery its hold names. Without a backup, keep the record held.
  - With `write_back_failed:` (S05, S36), clearing the ID alone leaves an uncertain insert. Drain and retry both hold it. If the event belongs elsewhere, first verify the provider has no event created for this note. Then empty `googleTaskId`, remove the entire `lastError` field and run `google drain --dry-run`, which shows whether `google retry ID` or `google drain` comes next. The ordinary retry and ownership checks still apply.
- **Q2. Missing original note (M09-M13, M21-M25).** Keep queued upserts held. With `provider: gws` the retry named here is refused, and "Sending one record" in [live-run.md](live-run.md) takes its place for a task. A calendar change is given up with "Ending a record" there, and only a new reviewed plan queues it again. Explicit retry can return an old upsert to ready with zero attempts and no error. Replacing it could create a second event. Only a proven unsent calendar delete can be superseded, and only offline. P23 discards an uncommitted preparation before it enters ready.
- **Q3. Moved owner (M27-M30, M53-M54, M57-M58).** Verify the original receipt before resolving the owner. Require an absent original path and one unambiguous live backref to the result ID across both note roots, including ignored files. Reject unreadable links, conflicting destinations and conflicting ledger owners. Preserve the original intent on restart, even if the ledger move already landed. The ledger follows the current path without any note edit or provider call. A matching title, payload or archive location alone cannot establish ownership.

## Fallback and fixture checks

Retain ordinary #4 replay outside the recovery cases. In particular, the
verified-receipt path covers ready, syncing, retryNeeded and authBlocked with
any marker if the original target and result validate. A due known failure
uses the same checks as a ready send. All shared checks and specific holds
above take precedence.
A prepared record with any receipt, error, prior attempt or retry deadline
is contradictory. No automatic recovery rule applies to it.

For any other unlisted recovery combination, preserve the record byte for
byte in `held`, make **zero** calls and change no IDs. Identify the record,
the failing evidence and a concrete next step. Never remove a marker or
turn a hold into a fresh insert during retry.

With `provider: gws`, keep the desktop app and every scheduled sync stopped
while a record is held. Where a step below or under "Reviewed decisions" above
retries, releases or sends a record, follow "Sending one record" in
[live-run.md](live-run.md) instead: clear no field and run no `google retry`.
An update of an event that the ledger does not have can be sent that way too. Any
other calendar record is sent only while the plan that queued it approves it
("Publishing a plan" there). Otherwise it stays held, is settled from its receipt, is confirmed if its change was applied, or is
ended.
Any other `google drain` takes `--settle-only`, the name of the record and its
own approval. See "Rules for every live drain" there.

None of these steps, and none under "Reviewed decisions" above, applies to a
record with a `webActionId`. Do not edit it. See "Records of web actions".

- For the `unknown`, `commit` and `writeback` markers or a conflicting receipt, verify the fixture result, restore the matching receipt and look at `google drain --dry-run`, subject to the reviewed Q1 exception above.
- For an unrecognized `lastError`, inspect the record with `google status`. Keep it held unless you can verify nothing was applied for that record. If it is a calendar update with a saved event ID and neither a ledger entry nor a receipt, leave `lastError` as it is and follow Q1. Otherwise, after verification, clear `lastError` and run `google drain --dry-run`, which shows whether `google retry ID` or `google drain` comes next. All ownership and note checks still apply.
- For a missing write-back target, restore the original note and links, then run `google drain --dry-run`, which shows what a drain then does. Move the note again only when the record is synced or gone. For a missing deletion parent, restore the folder or create it empty only after confirming intentional removal.
- For a live or ambiguous link, name the conflicting path and reconcile its task/list or event link. For an unreadable link, name the note to repair. For a claim, finish in Maru, but only on the offline fixture. With `provider: gws` keep Maru closed, leave the claim and the record as they are and stop until the person decides.
- For a contradictory preparation (P32-P34, P38), `google drain` names each conflicting field or receipt. Reconcile the original note with the outbox and fixture result. Only after verifying the change was never sent may you reset `attempts` to zero and clear an erroneous `lastError`, `nextRetryAt` or receipt. Then run `google drain --dry-run`, which shows the next step. `google retry` refuses prepared records and directs you to `google drain --dry-run`.
- For an unrecognized state combination, use `google status` to inspect the record and reconcile it against the original fixture.

The `recovery_matrix` test in [reconciliation.rs](../tests/reconciliation.rs)
reads these rows. Run `cargo test --locked --test reconciliation` to check
the result of each case, its call delta and exact record,
provider, note and ledger IDs. Repeat the drain and check that the call log
and IDs stay fixed. Compare a read-only preview with simulation before
drain. Run insert blockers with reversed record IDs, an independent
operation and a second candidate for the same note. Include duplicate and
ignored links, bad receipts, missing parents and an unlisted combination.
Assert zero duplicate events, zero live-link deletions and no repeated
uncertain effect, even when a local write fails after the receipt is saved.

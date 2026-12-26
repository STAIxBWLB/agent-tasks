# The gws provider and live calls

This describes the provider for a real Google account, how its failures are recorded and how to check a call whose outcome is unknown. It also has the procedure for a live drain and for the first live run, which nobody may use yet. Nothing in this repository starts a live run, and no schedule is enabled.

## No live drain yet

Do not run `google drain` with `provider: gws`, for any record and for any reason, until items 7 to 15 of issue #43 are done. Do not run `calendar sync --simulate` with it either: the desktop app would send the records it queues on its next sync. `google drain --dry-run` makes no call and is allowed. atask does not enforce this rule. It refuses a live drain only when no record is named.

This also applies wherever a table or step below, `docs/outbox-recovery.md`, `docs/desktop-adoption.md`, `README.md` or a message of atask says to run `google drain`. With `provider: gws`, you may fix the cause outside atask, such as an expired login, and record an applied change with `google confirm`. Do not clear `lastError` and do not run `google retry ID` to queue a record again. On a record held as an uncertain call `google retry ID` only prints the recovery message and changes nothing, so use it there to get the `google confirm` command. The record then waits, and "While a live record is not settled" below applies. Once live drains are allowed, every `google drain` in those places needs names from the view and its own approval, as "Choosing what a live drain sends" describes.

`calendar sync --dry-run` and `google status` make zero provider calls and write nothing. The first preview with `provider: gws` still takes the person's approval (issue #19).

## Choosing what a live drain sends

These steps apply once live drains are allowed, and to every one of them.

**Until the first live write is verified, a drain may only settle.** The first drain that can send a record, one in a recovery included, is step 3 of "The first live run", and it starts only when no older record is waiting (issue #19). It is verified when at least one call was made in step 3 and step 4 has passed. Before that, name only records the view lists as `settle` or `discard`. If an older record would have to be sent, such as one you would release or a landed `prepared` one, send nothing: leave it held or queued, keep the desktop app quit, and the person decides what to do with it. The same goes for a record that the first live write itself leaves held.

1. Run `google drain --dry-run`. It runs the checks of a drain on copies, makes no provider call and writes nothing. It lists every record in the order a drain takes them, with its `outcome`:
   - `send`: the drain makes a provider call for it. A landed `prepared` record is one of these. If the row also has a `reason`, the drain still makes the call, but the note or the ledger cannot take the result, so the record is held afterwards. Do not name it until you repaired what the reason says.
   - `settle`: atask holds its receipt, so the drain records the result without a call.
   - `hold`: the drain leaves it unchanged. `reason` says why and what to do.
   - `discard`: a preparation whose note edit never landed. The drain removes it without a call.
   - `none`: it is already `synced`.

   `receipt` says whether atask holds a receipt that matches the record. `name` is the argument that selects the record for a drain. It has the record's ID and its intent, a hash of the queued change.
2. Choose the records to settle or send, and run the view again with only their names: `google drain --dry-run -- NAME...`. A record can have another outcome when an earlier one is left out. Go on only if every outcome is what you want and no `send` has a `reason`.
3. **Approval: this drain.** The person approves these names with their outcomes, and the approval is recorded before the next step (issue #19). Every live drain needs its own, also one that only settles, one in a recovery and one repeated with other names. Approving `google confirm` or `google retry ID` does not include it.
4. Run `google drain -- NAME...` with the same names. The drain settles, sends, holds or discards those records and leaves every other record as it is, also when settling a named one stops blocking it. If a named record is gone or its queued change is no longer the one in its name, the whole drain is refused and nothing is sent. Start again at step 1.

The view takes every call as successful. If a call fails, a later record it listed as `send` can be held instead, for example a new insert behind one with an unknown outcome. It checks `nextRetryAt` at the time it runs, so a record it holds as not due yet can be sent by the same name once that time has passed. Receipts for the same note or item settle in the order of their records, before any new call for it. A record behind a receipt that is not named, or that is named and held, is therefore held as well.

The drain works through all named records before it reports. When it shows a failed or held record, later independent records may already have been sent, so check the result of every record. To be able to stop between two calls, drain one record at a time.

Without names a live drain is refused before it settles or sends anything. The offline fixture still drains the whole queue without names.

## What the adapter does

- `task_management.provider: gws` in `workspace.config.yaml` selects the real provider. Without that key every calendar and Google command stays on the offline fixture (`atask-fixture.json` with `gws_binary: fake-gws`) exactly as before.
- With `provider: gws`, `gws_binary` must be an absolute path to the Google Workspace CLI. `gws_timeout_seconds` bounds each call: it defaults to 30 and allows 1 to 300. A call that runs out of time is stopped together with every process it started (its process group on Unix; on Windows a kill-on-close job object the client is placed in while still suspended, before it runs) and recorded as an unknown outcome. atask has no signal handler. On Unix the client runs in a process group of its own, so interrupting or killing atask during a call (Ctrl-C, SIGTERM, a closed terminal) does not stop it, and it can still apply the call. On Windows it ends with atask. Either way the record stays held as an unknown outcome, and recovery starts by checking for a client that is still running.
- The arguments match the desktop (`src-tauri/src/today_outbox.rs` `gws_args` at Maru 6c66d26): `calendar events insert|patch|delete` and `tasks tasks insert|patch|delete`, with `--params`, `--json` and `--format json`. One verb differs: a completion or reopening uses `patch` where the desktop uses `update`, because that PUT can clear the fields a status-only body leaves out.
- Before each call the record is saved as `syncing` with a `provider_outcome_unknown:` marker that says a client may still be running. A crash during the call therefore leaves a held record, never a resend. A confirmed effect is written to `.maru/today/gws-receipts.json` before any local settlement. The ownership, ledger and hold rules from #4 and #10 apply unchanged.
- Credentials stay wherever gws keeps them. The adapter passes no tokens and copies nothing from gws stdout or stderr into records, reports or errors. Only an outcome class and an exit code are kept. As on the desktop, the event summary and task title travel as command arguments, so other local users who can list processes can see them during the call.

### How failures map to `lastError`

| gws result | status | `lastError` | next step |
| --- | --- | --- | --- |
| success with the item's ID, or a delete success (Google returns no body for it) | synced | removed | none |
| success without a readable ID on anything but a delete, one that names more than one item or another item than the saved ID on either stream, or output that is more than 1 MiB on one stream or cannot be read to the end | authBlocked | `provider_outcome_unknown: ...` | see "Recovering an uncertain live call" below |
| timeout, killed by a signal, an exit that left a process of the call running, a structured 5xx (even beside rate-limit text), structured errors that disagree or stand beside an `error` of another shape such as a string, one 403 whose reasons have different remedies (such as a rate limit and a missing permission), a rejection whose exit status belongs to another kind of failure (gws exits with 1 for an API error, 2 for a login and 3 for bad input), a failure that also printed a result ID (before or after the rejection), a success or a failure that also printed a JSON object that is cut off or malformed, or any other unclassified failure, including a rejection gws reports only as loose text | authBlocked | `provider_outcome_unknown: ...` | same as above |
| 403 `accessNotConfigured` (the Calendar or Tasks API is disabled) | authBlocked | `provider API disabled. ...` (recognized, no effect) | enable the API for the gws project, wait a few minutes, then `google retry ID` and `google drain` |
| 403 or 429 for `rateLimitExceeded`, `userRateLimitExceeded`, `quotaExceeded` or `dailyLimitExceeded` | authBlocked | `provider rate limited. ...` (recognized, no effect) | wait for the limit to reset, then `google retry ID` and `google drain` |
| 401, `invalid_grant` or an expired login | authBlocked | `provider login expired. ...` (recognized, no effect) | sign in to gws again with the same account, then `google retry ID` and `google drain` |
| any other 403, such as `forbiddenForNonOrganizer` or a missing calendar permission | authBlocked | `provider_permission_denied: ...` (deliberately not recognized) | held. For Calendar, get edit access to the calendar, or for an event you do not organize, ask its organizer to allow the change. If the organizer makes the change instead, keep the record held and reconcile the note by hand. If `lastError` names a missing scope, sign in to gws again with the same account and the Calendar scope. For Tasks, do the same with the Tasks scope and check `googleTaskListId`. Once access is there, clear `lastError`, `google retry ID` and `google drain` |
| 400 or invalid argument | authBlocked | `provider rejected the request as invalid. ...` (recognized, no effect) | inspect the queued payload in the record file. `google retry ID` sends the same request again, so editing the note does not change it. Retry only for a transient rejection, otherwise a person reconciles the record |
| a structured 404 or 410 | authBlocked | `provider_rejected_not_found: Google reported ...` (deliberately not recognized) | held on the same drain, and sending it again fails the same way. Check the record's calendar or list and that the gws login can open it. For a record with a saved `googleTaskId`, check that ID as well and, unless `op` is `delete` or `calendarDelete`, that the note still carries it. Once the target can be found again, clear `lastError`, `google retry ID` and `google drain`. If it is gone for good, keep the record held and reconcile the note by hand. For a delete whose item is already gone nothing is left to do, but no command settles the record yet, so keep it held |
| none: a record that atask 0.2.0 left after a live call | retryNeeded, authBlocked or ready | `provider_rejected_not_found: the remote object ...` or `previous attempt failed` | the call may have been applied, and the desktop app can send the record again. Follow "Records left by atask 0.2.0" below |
| gws cannot be started | authBlocked | `gws could not be started. ...` (recognized, no effect) | fix `gws_binary`, then `google retry ID` and `google drain` |

The values marked "recognized, no effect" are the ones that mean "nothing was applied". atask also accepts the older `previous attempt failed` as one of them, which is right for the offline fixture but not proven for a live call of atask 0.2.0. `google drain` lists those records under `failed`, and they wait for an explicit `google retry ID` before the next drain sends them. Every other value is listed under `held` with its reason and keeps the record held. An insert held this way also holds every later insert of its kind in the same drain. The call ends when gws exits. If a process it started is still running then, atask stops it at once and holds the record as unknown, whatever gws printed or returned. It finds such processes by gws's process group (on Windows, its job object), so a client that starts work outside of it is not supported. A process that ends in the same instant as gws can go unseen, which is why every success but a delete also has to print the item's ID.

Never sign in to gws with another account while records are queued. A record does not say which account it was made for, and `google drain` sends every record you name with the current login, where `@default` and `primary` name that account's own list and calendar.

Before `google retry ID` on an `upsert` or `calendarUpsert`, whatever the `lastError`, check that its original note is still at the record's `taskPath` and put it back if it moved. If another note is there, do not retry: an insert is linked to whatever unlinked note is at that path, and atask cannot tell it from the original.

Some hold messages and `docs/outbox-recovery.md` still name the offline fixture. With `provider: gws` the evidence is the real calendar or task list instead.

### While a live record is not settled

These rules hold from the moment a live call fails or is held, whatever the reason, until `google status` shows every record in the outbox as `synced`:

- Keep the desktop app quit and every scheduled sync paused, `maru calendar-sync` included. They do not read atask's receipts or know its holds. They can send a held record again, a new insert for a note that moved, or a change you already recorded with `google confirm`. A confirmation alone does not settle a record, so it does not end this.
- "Keep the record held" or "leave the record held", here, in `docs/outbox-recovery.md` or in a message, means change nothing in the record and keep all of them stopped. Do not edit its `status` or delete its file so that they can start again. No command settles a record whose change can neither be sent nor confirmed, so they stay stopped until the person decides what to do.
- atask does not check for unfinished web actions. If a record that is not `synced` has a `webActionId` in its `recordFile`, do not edit it, unless Maru showed that action as applied before you quit it. See "Draining with atask" in `docs/desktop-adoption.md`.

### Recovering an uncertain live call

A record held with `provider_outcome_unknown:`, `provider_succeeded_local_commit_failed:` or `write_back_failed:` and no receipt may or may not have reached Google. `google drain` and `google retry ID` give the same message for every operation and state, with one command to record an effect you found applied. `google retry` prints it as plain text. Copy the command from there, because the JSON of `google drain` escapes its quotes. Nobody writes a receipt by hand.

1. Quit the desktop app and pause every scheduled sync, and follow "While a live record is not settled" above until every record is `synced`. Then make sure no `gws` or `node` process from that call is still running. One that is could apply the call after you looked.
2. Run `google status`. It lists the record's `op`, `googleTaskId`, `calendarId`, `googleTaskListId`, `taskPath`, `recordFile` and `intent`. The destination is `calendarId` for a calendar record and `googleTaskListId` (`@default` when absent) for a task. What was sent is in `recordFile`. An item matches only if every field that was sent does:
   - **`calendarUpsert`**: the title (`calendar.summary`), the start (`startIso`), the end (`endIso`) and the time zone of both the start and the end (`timeZone`). The zone is a field of its own: the same instant shown in another zone does not match.
   - **`upsert`**: the title and the notes (empty `notes` clear them) and the date of `due` in `payload`. With a saved `googleTaskId` and no `due`, the call clears the due date, so an item that still has one does not match.
   - **`complete` or `reopen`**: only the status, `completed` or `needsAction`. It is not in the record.
3. For any `op` but `delete` and `calendarDelete`, open the record's original note, which may have moved. For an `upsert` or `calendarUpsert`, with or without a saved `googleTaskId`, that note must be at the record's `taskPath`, so put it back there before you confirm or release. If another note is at that path, leave the record held: an insert is linked to whatever unlinked note is there, and atask cannot tell it from the original. If a task record has a saved `googleTaskId` and its note carries a different `googleTaskId`, stop: another change linked it since. Leave the record held, reconcile both items by hand and never replace the ID on the note.
4. For a calendar record with a saved `googleTaskId`, check that `.maru/today/calendar-sync.json` has an entry for that ID. Without one, `google confirm` and the replay refuse the record, so follow Q1 in `docs/outbox-recovery.md` first. If the note already carries a different `calendarEventId`, stop before Q1: another event was linked since. Leave the record held, reconcile both events by hand and never replace the ID on the note.
5. Look in the destination and pick the first case that fits:
   - **Delete** (`op` is `delete` or `calendarDelete`): if the item is already gone, confirm it with the record's `googleTaskId`. If it still exists, release the record.
   - **New insert** (empty `googleTaskId`): if an item created for the record exists and matches it, confirm it with that item's ID. If none exists, release the record. Replay inserts once.
   - **Calendar patch, or a task update, completion or reopening its note already carries**: compare the item with every field step 2 lists for the `op`. If all of them match, confirm it with the record's `googleTaskId`, even if the note has changed since. If it does not, and the note still asks for that change (for a completion or reopening, its status still matches the `op`), release the record. If you cannot tell, or the note has moved on, leave the record held, because a record without its marker can no longer be confirmed.
   - **Task upsert whose saved ID no note carries** (the desktop saves a new task's ID before it links the note): if the item exists and matches, confirm it with that ID, and the drain links the note. If it exists but does not match, and the note still asks for that change, add its ID to the original note at `taskPath` as `googleTaskId`, only when that note has none and no other note carries the ID, then release the record. If the note has moved on, or you cannot tell why the item differs, leave the record held, because the replay would overwrite newer fields of the item with the queued ones. If neither it nor another item for the record exists, empty the record's `googleTaskId`, then release the record.

**Confirm** means set `REMOTE_ID` to the item's ID, run the printed command, then, once a live drain is allowed, `google drain` with the name of this record, which settles it without another call. First check that the view lists it as `settle` and get the approval for this drain (see "Choosing what a live drain sends"). If the drain lists the record under `held` instead, for example with `receipt saved but local settlement failed`, the effect is recorded but not settled: repair what the message names, take the name from a new view, get a new approval and run `google drain` again. The printed command has this form:

```sh
atask --workspace "$WS" google confirm --intent "$INTENT" --remote-id="$REMOTE_ID" -- "$ID"
```

It is refused, and changes nothing, unless the record was attempted, is held with one of the three markers, has no receipt, still has that exact intent and passes every replay guard. A saved ID must equal `REMOTE_ID`. One that cannot be a Google ID, such as a quoted or padded one, has to be corrected in the record file first. A calendar insert or patch needs its note at `taskPath`. A calendar event also needs its ledger entry, and a completion or reopening exactly one note with the task's ID and list, where a missing list means `@default`. For those two, atask also has to read the task links of every note, so one with broken YAML, a YAML merge or text that is not UTF-8 refuses the confirmation and is named. Repair it and run the same command again.

**Release** means that the record may be sent again, so it waits until live drains are allowed and the first live write is verified (see "Choosing what a live drain sends"). Leave the record held until then. After that, remove `lastError` from the record file, run `google retry ID` (skip it for a record already in `ready`), then `google drain` with its name from the view, which must list it as `send` without a `reason`. This drain needs its own approval too (see "Choosing what a live drain sends"). An ID that starts with `-` goes after `--`, as in `google retry -- ID`.

### Records left by atask 0.2.0

atask 0.2.0 saved two values for loose text in the output of gws, even beside the ID of an insert that had landed: `provider_rejected_not_found: the remote object or list does not exist. ...` and `previous attempt failed`. After a live call neither proves that nothing was applied. The desktop app sends a `ready` record, and a `retryNeeded` one without `nextRetryAt`, on its next sync, whichever record that sync was for. Handle every record that has one of these values and is not `synced` before anything else is sent. Skip one that was only ever tried on the offline fixture. If you cannot tell, treat it as a live call.

1. Quit the desktop app and pause every scheduled sync. Do not run `google retry` or `google drain` yet.
2. In the file of each such record, put `provider_outcome_unknown: ` in front of the text in `lastError` and change nothing else. atask then holds the record in any state, and `google confirm` accepts it.
3. Follow "Recovering an uncertain live call" above for each record: confirm it if the change was applied, release it if you verified that it was not. If you cannot tell, keep the record held.

### Ending a recovery

Start the desktop app and the scheduled syncs again only when `google status` shows every record as `synced`. Otherwise keep them stopped and repeat the steps for each record that is left.

## The first live run

Nobody may start this until live drains are allowed (see "No live drain yet"). Each approval is given by the person and recorded before its step runs. Issue #19 tracks them.

1. **Approval: first live preview.** Work on the real workspace with a backup of `.maru/today/` taken just before, or on a copy of its notes and ledger. A copy has no outbox and no receipts, so use one only for this preview or against a dedicated test calendar. Add `provider: gws` and the absolute `gws_binary`, then run `calendar sync --dry-run` and keep the output.
2. **Human review of the plan.** Check every insert, patch and delete, the destination calendar, and that `deletes` has no foreign event ID. The plan does not show changes queued earlier, so the outbox must have no waiting record:
   - The plan output names only the note and the action. For every insert and patch, record the title, start, end and time zone the event should have, read from the note, together with the note's path. Without a title the event gets the file name. Without a valid end after the start it lasts one hour. Without a valid `timezone` in the note it uses the one configured in the workspace, or UTC. Step 3 compares the queued change with this record.
   - Run `google drain --dry-run`. If every `outcome` is `none`, or there is no record, go on.
   - The desktop app may finish its own queue only if the view shows no `receipt: true` on a waiting record, no `hold`, and no waiting record that atask ever tried to send live. If you cannot tell, treat it as one that atask tried. In all of these cases leave the desktop app quit and follow "Recovering an uncertain live call" or the reason in the view. A drain here may only settle or discard, with its own approval. If a record would have to be sent, stop: the first live run waits until the person decides what to do with it.
   - Check that the desktop reports no unfinished web action, quit it and pause every scheduled sync. Then run the view again. Go on only if every `outcome` is `none`, and keep the app and the jobs stopped.
   - If the desktop sent anything, make a new preview and review that one.
3. **Approval: first live write.** It covers queueing the reviewed plan and nothing else. The names do not exist yet, so sending needs a second approval below.
   - Skip this step if the plan has no insert, patch or delete. Only those are queued: an adoption or an unchanged note has nothing to send. The first live write then stays pending until a later plan has a change that is approved, sent and verified.
   - Publish once with `calendar sync --simulate`. It queues the changes and sends nothing.
   - Run `google drain --dry-run`. Compare each record that is not `none` with the reviewed plan, and the queued values in the `recordFile` that `google status` names (`calendar.summary`, `startIso`, `endIso`, `timeZone`) with the ones recorded in step 2. Stop if one is not in the plan, if an insert, patch or delete in the plan has no record, if a value differs, for example because the note changed after the review, or if any outcome is not `send` or has a `reason`. Stop as well if nothing was queued. Then send nothing and keep the desktop app quit, because it would send the queued records, until the person decides what to do with them.
   - **Approval: these names.** Run the view again with the names of exactly these records. The person approves the names with their outcomes, and that is recorded (see "Choosing what a live drain sends").
   - Run `google drain -- NAME...` once with these names and keep the output. The drain sends all of them before it reports, so check every record in the output. If one is held or failed, send nothing more and follow "While a live record is not settled".
4. **Convergence check.** A second `calendar sync --dry-run` shows zero inserts, patches, deletes and pending records, and `google drain --dry-run` shows only `none`. The person checks the calendar for duplicates and that foreign events are untouched. Only then may the desktop app start again.
5. **Approval: enabling a schedule.** This is a separate decision after step 4 is recorded. A scheduled job cannot run `google drain` without names, so the decision includes how it would choose them.

## Open questions: proposals for the person to decide

1. **Which client and how failures map.** Proposal: drive the `gws` CLI the desktop already uses, with the desktop's argument shape, so both writers produce identical calls. Failures map as in the table above. Only definite rejections (4xx) count as no effect, and everything ambiguous is held. 404/410 stays held rather than being dropped or recreated as the desktop does, until the person decides how the CLI should discharge them.
2. **How the first run is fenced.** Proposal: a dedicated test calendar first. Point `default_calendar` at a new empty calendar for the whole first run, verify convergence there, then repeat it against the real default calendar with its own approvals. The alternative is a read-only preview against the real default calendar first. That is cheaper but puts the first write directly on the real calendar.
3. **Where the review record is kept.** Proposal: a comment on issue #19 for each approval. It holds the date, the workspace commit or backup name, the SHA-256 of the saved preview and the counts it showed, and which step is approved. The outputs stay in a private location outside the repository because they contain event summaries. Only their hashes and counts go in the comment.

## Not covered

Reverse calendar synchronization, desktop UI, the bridge's live sources (`calendar bridge` refuses with `provider: gws`) and enabling a schedule.

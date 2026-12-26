# First live run with the gws provider

This is the plan for the first live run against a real Google account. Each step that reaches the account needs the person's explicit approval, recorded as described below. Nothing in this repository runs these steps for you, and no schedule is enabled.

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
| none: a record that atask 0.2.0 left after a live call | retryNeeded, authBlocked or ready | `provider_rejected_not_found: the remote object ...` or `previous attempt failed` | the call may have been applied, and the desktop app can send the record again. Quit the app, pause any scheduled `maru calendar-sync` and follow "Records left by atask 0.2.0" below |
| gws cannot be started | authBlocked | `gws could not be started. ...` (recognized, no effect) | fix `gws_binary`, then `google retry ID` and `google drain` |

The values marked "recognized, no effect" are the ones that mean "nothing was applied". atask also accepts the older `previous attempt failed` as one of them, which is right for the offline fixture but not proven for a live call of atask 0.2.0. `google drain` lists those records under `failed`, and they wait for an explicit `google retry ID` before the next drain sends them. Every other value is listed under `held` with its reason and keeps the record held. An insert held this way also holds every later insert of its kind in the same drain. The call ends when gws exits. If a process it started is still running then, atask stops it at once and holds the record as unknown, whatever gws printed or returned. It finds such processes by gws's process group (on Windows, its job object), so a client that starts work outside of it is not supported. A process that ends in the same instant as gws can go unseen, which is why every success but a delete also has to print the item's ID.

Never sign in to gws with another account while records are queued. A record does not say which account it was made for, and `google drain` sends the whole queue with the current login, where `@default` and `primary` name that account's own list and calendar.

Before `google retry ID` on an `upsert` or `calendarUpsert`, whatever the `lastError`, check that its original note is still at the record's `taskPath` and put it back if it moved. If another note is there, do not retry: an insert is linked to whatever unlinked note is at that path, and atask cannot tell it from the original.

Every failed live call is left in `authBlocked`, which the desktop app does not send on its own. `google retry ID` puts the record back in the queue that the desktop also reads, so quit the desktop app and pause any scheduled `maru calendar-sync` before a retry. Run `google drain` and keep both stopped until `google status` shows the record as `synced`, or as `authBlocked` again.

Some hold messages and `docs/outbox-recovery.md` still name the offline fixture. With `provider: gws` the evidence is the real calendar or task list instead, and "keep the record held", on this page, there or in a message, means **Leave held** as defined under "Recovering an uncertain live call".

### Recovering an uncertain live call

A record held with `provider_outcome_unknown:`, `provider_succeeded_local_commit_failed:` or `write_back_failed:` and no receipt may or may not have reached Google. `google drain` and `google retry ID` print the same message for every operation and state, with one command to record an effect you found applied. `google retry` prints it as plain text. Copy the command from there, because the JSON of `google drain` escapes its quotes. Nobody writes a receipt by hand.

1. Quit the desktop app and pause any scheduled `maru calendar-sync`. Both send every `ready` record and every `retryNeeded` one, at once or when its retry time comes, whatever its `lastError` says and even if you have confirmed it, because they do not read atask's receipts. Start them again only when `google status` shows every record in the outbox as `synced` or `authBlocked`, not only the ones you handled. A `google drain` that has finished is not enough. Then make sure no `gws` or `node` process from that call is still running. One that is could apply the call after you looked.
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

**Confirm** means set `REMOTE_ID` to the item's ID, run the printed command, then `google drain`, which settles this record without another call. The same drain also sends every other record that is ready, including inserts this hold was blocking, so read the rest of `google status` before you run it. If the drain lists the record under `held` instead, for example with `receipt saved but local settlement failed`, the effect is recorded but the desktop can still send it again: repair what the message names and run `google drain` again, or leave the record held until you can. The printed command has this form:

```sh
atask --workspace "$WS" google confirm --intent "$INTENT" --remote-id="$REMOTE_ID" -- "$ID"
```

It is refused, and changes nothing, unless the record was attempted, is held with one of the three markers, has no receipt, still has that exact intent and passes every replay guard. A saved ID must equal `REMOTE_ID`. One that cannot be a Google ID, such as a quoted or padded one, has to be corrected in the record file first. A calendar insert or patch needs its note at `taskPath`. A calendar event also needs its ledger entry, and a completion or reopening exactly one note with the task's ID and list, where a missing list means `@default`. For those two, atask also has to read the task links of every note, so one with broken YAML, a YAML merge or text that is not UTF-8 refuses the confirmation and is named. Repair it and run the same command again.

**Release** means remove `lastError` from the record file, run `google retry ID` (skip it for a record already in `ready`), then `google drain`. An ID that starts with `-` goes after `--`, as in `google retry -- ID`.

**Leave held** means write down the record's `status`, then set it to `authBlocked` in the record file while the desktop app and the scheduled job are stopped, and change nothing else. `lastError` in particular stays. Neither atask nor the desktop sends the record on its own in that state, and you can still confirm or release it later. Three things to know:

- In the app, "Retry" on the record and "Refresh all" in the sync status put `authBlocked` records back in the queue without these checks. Use neither while a record is left held.
- Q1 in `docs/outbox-recovery.md` applies only to a `retryNeeded` record. To resume it, stop the app and the job as in step 1 and set `status` back to `retryNeeded`, only if that is the status you wrote down.
- An insert that is held keeps later inserts of its kind waiting in `ready`. Leave those held as well before you start the app or the job. `google retry ID` puts one that was never sent back in the queue. Do not do this to a `prepared` record: settle it as its message says while the app and the job stay stopped.

### Records left by atask 0.2.0

atask 0.2.0 saved two values for loose text in the output of gws, even beside the ID of an insert that had landed: `provider_rejected_not_found: the remote object or list does not exist. ...` and `previous attempt failed`. After a live call neither proves that nothing was applied. The desktop app sends a `ready` record, and a `retryNeeded` one without `nextRetryAt`, on its next sync, whichever record that sync was for. Handle every record that has one of these values and is not `synced` before anything else is sent. Skip one that was only ever tried on the offline fixture. If you cannot tell, treat it as a live call.

1. Quit the desktop app and pause any scheduled `maru calendar-sync`. Do not run `google retry` or `google drain` yet.
2. In the file of each such record, set `status` to `authBlocked` and put `provider_outcome_unknown: ` in front of the text in `lastError`. Neither atask nor the desktop app sends the record in that state, and `google confirm` accepts it.
3. Follow "Recovering an uncertain live call" above for each record: confirm it if the change was applied, release it if you verified that it was not. If you cannot tell, or the change was applied but cannot be confirmed, leave it as step 2 left it.
4. Start the app and the job again only under the condition in step 1 of that section. What it says about "Retry" and "Refresh all" applies to these records too.

## The fenced first run

Each **Approval** line is a separate go-ahead from the person. Record it before the step runs.

1. **Approval: first live preview.** Copy the real workspace's notes and ledger into a working checkout, or work on the real workspace with a backup of `.maru/today/` taken just before. Add `provider: gws` and the absolute `gws_binary`, then run:

   ```sh
   atask --workspace "$WS" calendar sync --dry-run > first-preview.json
   ```

   The preview reads only local notes and the ledger. It makes zero provider calls and writes nothing. The same notes and ledger in the fake fixture produce the same plan, which the tests check.
2. **Human review of the plan.** The person reads `first-preview.json`: every insert, patch and delete, the destination calendar, and no foreign event IDs in `deletes`. The review is recorded as described under "Where the review is kept".

   The first drain also sends changes that were queued earlier, task changes included, and the preview does not list those. Quit the desktop app, pause any scheduled `maru calendar-sync` and list them:

   ```sh
   atask --workspace "$WS" google status > first-outbox.json
   ```

   This makes zero provider calls. The person also reads every record there that is not `synced`: its `op`, its destination, its note and what is queued in `recordFile`. Settle or leave held, as described above, each one that must not be sent now. Handle those of atask 0.2.0 first. A working checkout made without `.maru/today/outbox/` has none.
3. **Approval: first live write.** It covers the plan and the queued records reviewed in step 2, and nothing else. The app and the job stay stopped. Publish once and list the outbox again:

   ```sh
   atask --workspace "$WS" calendar sync --simulate > first-publish.json
   atask --workspace "$WS" google status > first-queue.json
   ```

   If a record that is not `synced` is neither in the reviewed plan nor in the reviewed `first-outbox.json`, stop before the drain. Otherwise drain once and keep the output:

   ```sh
   atask --workspace "$WS" google drain > first-drain.json
   atask --workspace "$WS" google status > first-status.json
   ```

   `--simulate` is the existing publish flag. With `provider: gws` the following drain calls the real client. Stop at the first held or failed record and resolve it with "Recovering an uncertain live call" above and `docs/outbox-recovery.md` before draining again. Start the app and the job again only under the condition in step 1 of that section.
4. **Convergence check.** Run a second preview:

   ```sh
   atask --workspace "$WS" calendar sync --dry-run > second-preview.json
   ```

   It must show zero inserts, patches, deletes and pending records. The person checks the calendar for duplicates and confirms that foreign events are untouched. This closes AC2.
5. **Approval: enabling a schedule.** This happens only after step 4 is recorded, as a separate decision. Scheduled runs use the same commands and take the same workspace lock.

## Open questions: proposals for the person to decide

1. **Which client and how failures map.** Proposal: drive the `gws` CLI the desktop already uses, with the desktop's argument shape, so both writers produce identical calls. Failures map as in the table above. Only definite rejections (4xx) count as no effect, and everything ambiguous is held. 404/410 stays held rather than being dropped or recreated as the desktop does, until the person decides how the CLI should discharge them.
2. **How the first run is fenced.** Proposal: a dedicated test calendar first. Point `default_calendar` at a new empty calendar for steps 1 to 4, verify convergence there, then repeat steps 1 to 4 against the real default calendar with its own approvals. The alternative is a read-only preview against the real default calendar first. That is cheaper but puts the first write directly on the real calendar.
3. **Where the review record is kept.** Proposal: a comment on issue #19 for each approval. It holds the date, the workspace commit or backup name, the SHA-256 of `first-preview.json` and the counts it showed, and the words "approved for step N". Outputs from steps 1 to 4 stay in a private location outside the repository because they contain event summaries. Only their hashes and counts go in the comment.

## Not covered

Reverse calendar synchronization, desktop UI, the bridge's live sources (`calendar bridge` refuses with `provider: gws`) and enabling a schedule.

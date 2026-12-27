# The gws provider and live calls

This describes the provider for a real Google account, how its failures are recorded, how to check a call whose outcome is unknown, the steps for a drain that settles such a call, those for the first live run and those for sending or giving up one record. Nothing in this repository starts one, and no schedule is enabled.

## Rules for every live drain

**With `provider: gws`, atask calls Google only for a record that has a current approval.** The view and every drain hold each other record that needs a call. The approval is the field `sendApproval` in the record file, with the `intent` of the record, the time and, for a publication, the fingerprint of the reviewed plan:

- `calendar sync --simulate --plan FINGERPRINT` gives it to each record it queues. Without `--plan` it is refused.
- `google approve` gives it to one record, as described in "Sending one record" below. That is the only way for a task change, a record of the desktop app or of an older version, one whose call failed and one whose hour has passed.
- It counts for one hour, and only while the record still has that intent.
- It is good for one call. The drain removes it before it calls gws, so a call that fails, or whose outcome is unknown, uses it up.

A `google retry ID` that would release a record is refused before it changes anything. No option, setting or environment variable of a release build sends a record without an approval.

The approval guards against accidents. It does not prove who gave it, so nobody writes or changes it by hand. The desktop app does not read it and can send a record without one, which is why the app stays quit.

A live drain is any `google drain` with `provider: gws` but `google drain --dry-run`, which changes nothing.

1. **A person approves each one.** The approval names the exact command, and it is recorded before the command runs (issue #19). It covers that command once. One in a recovery and one repeated with other names each need their own. Approving `google confirm` or `google approve` does not include the drain after it.
2. **Every live drain uses `--settle-only`, except the sending drains in step 5 of "The first live run" and in step 8 of "Sending one record".** Do not prepare a record for sending in another way: do not clear its `lastError`, do not empty its `googleTaskId` and do not run `google retry ID` to queue it again. The desktop app does not know the approval and could send it.
3. **atask is a released binary, and `atask --version` shows 0.3.0 or later.** A build that reports 0.2.0 does not count, whatever source it comes from, and neither does a debug build, which contains the switch the tests use to send. Publishing and sending need a later release than 0.3.0, which refuses both. The released 0.2.0 has neither approvals nor names nor `--settle-only`, and a drain there sends every eligible record.

These rules also apply wherever a table or step below, `docs/outbox-recovery.md`, `docs/desktop-adoption.md`, `README.md` or a message of atask names a next step. With `provider: gws`, `google confirm` is allowed, `google end` and `google approve` are allowed as in "Ending a record" and "Sending one record", and any other `google drain` means one of the named record with `--settle-only`, chosen and approved as in "Choosing what a live drain settles". Where a text says to retry or release a record, or to clear its `lastError` or its ID so that a drain sends it, follow "Sending one record" instead. Change a note or a `calendarEventId` or `googleTaskId` link of a queued record only where a section here or the reason in the view says so. `google retry ID` has one use there: when `google drain --dry-run` says that the gws call of a record "may or may not have been applied" or that the item of a delete was not found, it prints that message and changes nothing. The message contains the `google confirm` command only if the checks of a confirmation pass: a delete without a ledger entry, for example, gets none. The preview prints the same, so the retry is never needed. Write `google retry -- ID` for an ID that starts with `-`. Do not run it on any other record.

`calendar sync --dry-run` and `google status` make zero provider calls and write nothing. The first preview with `provider: gws` still takes the person's approval (issue #19).

## What the view and a named drain do

`google drain --dry-run` runs the checks of a drain on copies, makes no provider call and writes nothing. It lists every record in the order a drain takes them, with its `outcome`:

- `send`: the drain makes a provider call for it. With `provider: gws` only a record with a current approval has this outcome, and every other one that needs a call is a `hold`. A landed `prepared` record needs a call too. If the row also has a `reason`, the drain still makes the call, but the note or the ledger cannot take the result, so the record is held afterwards.
- `settle`: atask holds its receipt, so the drain records the result without a call.
- `hold`: the drain leaves it unchanged. `reason` says why and what to do. A record of a web action (`webActionId` in its file) is always one of these until it is `synced`, because only the desktop app may finish it.
- `discard`: a preparation whose note edit never landed. The drain removes it without a call.
- `none`: it is already `synced`.

`receipt` says whether atask holds a receipt that matches the record. `name` is the argument that selects the record for a drain. It has the record's ID and its intent, a hash of the queued change.

`google drain -- NAME...` settles, holds, discards or sends the named records and leaves every other record as it is, also when settling a named one stops blocking it. If a named record is gone or its queued change is no longer the one in its name, the whole drain is refused and nothing is sent. With `provider: gws` a drain without names is refused before it settles anything, and the message prints only commands that settle. The offline fixture still drains the whole queue without names.

`--settle-only` makes no provider call for any record and holds each one that needs a call. The view takes the same names and the same option and then shows that drain.

What the view does not promise:

- A name does not fix the outcome, which can change with the note, the retry time or another record. A record shown as `discard` can be sent by the same name once its note edit lands, and one shown as `hold` once the cause is gone, for example when its retry time has passed. With `provider: gws` that also takes a current approval, and a `send` becomes a `hold` when its hour ends, also in the middle of a drain. Only `--settle-only` rules a call out.
- The view takes every call as successful. If a call fails, a later record it listed as `send` can be held instead, for example a new insert behind one with an unknown outcome.
- The drain works through all named records before it reports. When it shows a failed or held record, later independent records may already have been settled or sent.

Receipts for the same note or item settle in the order of their record IDs, before any new call for it. A record behind a receipt that is not named, or that is named and held, is therefore held as well. Tasks and calendar events count separately here: a task completion does not wait for the calendar receipt of the same note.

A record that was changed after its call no longer matches its receipt, and none of its fields says what the call was for. It holds every call and every receipt of a later record ID, tasks and calendar events alike, so it stops unrelated records too. A prepared record whose change never landed is still discarded, whatever else is held, because that makes no call. The exception is a prepared record of a web action, which stays held. If the changed record belongs to a web action, leave it held (issue #49). Otherwise restore its original values, settle it with `--settle-only`, then run the view again. The fixture's drain without names does not wait for a receipt it cannot settle.

## Checking for unfinished web actions

A drain can write into a note, and the desktop app then refuses a web action that waits for the same note. The outbox does not show an action that the app has not applied yet, and the app's own list can be out of date. So look at the files, with the app closed and every sync and pull stopped, from the workspace root. The command leaves out only the app's own log, `applied.jsonl`, when that is a regular file:

    find shared/web/task-actions/pending .maru/today/web-actions ! -type d ! \( -type f -path .maru/today/web-actions/applied.jsonl \)

Go on only if it prints nothing. An error that one of the two directories does not exist is fine. With anything in the output, a link included, or another error, nothing is settled. Leave the files as they are, do not open the app for this check, and stop until the person decides: there is no safe way to finish a web action yet (issues #49 and #50).

## Checking the Google account

A record names a calendar or a task list but not the account, and no view or fingerprint shows it. `primary` and `@default` are those of whatever account gws uses, and credentials in the environment or in a `.env` file can select another one than the last login, without anyone signing in again. So the person asks gws itself, with the configured `gws_binary`, in the shell and folder in which atask makes its calls, before any item is compared or taken as missing. This only reads:

    GWS_BINARY calendar calendars get --params '{"calendarId": "primary"}'

Replace `GWS_BINARY` with the absolute path from `gws_binary`, because a plain `gws` can be another program with another login.

The `id` in the answer identifies the primary calendar of the signed-in account. Compare it with the ID of the primary calendar of the account the records are meant for, which that calendar's settings show under "Integrate calendar". Google's documentation does not promise that this ID is the address of the account. If it is another calendar, or you cannot establish either ID, stop: nothing is confirmed, and no item is taken as missing.

## Choosing what a live drain settles

1. Do the check under "Checking for unfinished web actions", then run `google drain --dry-run --settle-only`.
2. Choose only records listed as `settle` or `discard`.
   - For an `upsert` or `calendarUpsert` listed as `settle`, first compare the note at its `taskPath` in `google status` with the queued values in its `recordFile`. Unless the note already carries the ID of the item, atask links whatever unlinked note is at that path, and the views do not show that another note has taken it. If it is another note, or you are not sure, do not name the record and stop until the person decides.
   - Only a calendar receipt can also settle after its note moved, when nothing is at the `taskPath`. Then check that exactly one live note under `tasks/` or `calendar/` carries the `result` of this record in `.maru/today/gws-receipts.json` as its `calendarEventId` (Q3 in `docs/outbox-recovery.md`), and otherwise stop the same way.
3. Run the view again with only these names: `google drain --dry-run --settle-only -- NAME...`. A record can have another outcome when an earlier one is left out. Go on only if every named record still has the outcome you chose it for.
4. **Approval: this drain.** The person approves the exact command with these names and their outcomes.
5. Run the approved command once: `google drain --settle-only -- NAME...`. If atask refuses it, its approval is used up. Start again at step 1.
6. Check the result of every named record. If one is neither `synced` nor discarded, follow "While a live record is not settled" below, and repeat these steps only for records that can still settle.

The desktop app and the scheduled syncs stay stopped until the person starts them as described next.

## Starting the desktop app and the syncs again

This is a decision of its own that the person makes, and no other approval includes it. It can be made only when both of these hold:

- `google status` shows every record as `synced`.
- `held` is empty in a new `calendar sync --dry-run`. It can name an event although no record waits, for example when the note of a synced event is now all-day. Repair what each reason says first.

Until then the app and every scheduled sync, `maru calendar-sync` included, stay stopped, also when a run ends early. The two checks are necessary, but they do not show that starting is safe: atask cannot see everything that the app and the syncs do. The person reads the risks under "Records of web actions" in `docs/outbox-recovery.md` before deciding.

## The first live run

The first live run publishes a reviewed plan and sends it. Each approval is given by the person and recorded before its step runs (issue #19). The desktop app and every scheduled sync, `maru calendar-sync` included, stay stopped from step 1 until the person starts them as described above, however the run ends. Before the first approval, weigh what can keep them stopped for long: a record whose call fails, or that is not sent within its hour, stays held until the person has dealt with it, each step with an approval of its own. After a failed call, first find out what it did with "Recovering an uncertain live call" below: a change that was applied, and a delete whose item is gone, are confirmed. Any other such record is sent as in "Sending one record" or given up as in "Ending a record" below.

1. **Approval: first live preview.** It covers steps 1 and 2, but no drain.
   - Quit the app and pause every scheduled sync, pulls of the workspace included. Change no task in the web app until the run has ended.
   - Do the check under "Checking for unfinished web actions".
   - Back up `workspace.config.yaml` and, if it exists, `.maru/today/`.
   - Set `provider: gws` and the absolute `gws_binary` under `task_management`. Do not run a drain without `provider: gws` here. If the workspace has a fixture file, it works on this same outbox with a fake client and can mark real records as `synced`.
   - Run `google drain --dry-run`. It refuses a `gws_binary` that is not an absolute path to a file. It does not start gws, so it does not check the login.
   - Go through the records by `outcome`:
     - `none`: there is nothing to do.
     - `settle` or `discard`: follow "Choosing what a live drain settles", with an approval of its own.
     - `hold`: if the record has a `webActionId`, leave it as it is, and the run waits. Otherwise follow its `reason`, or "Recovering an uncertain live call" if the reason names an uncertain call. If the reason says that the record needs a call without a current approval, the run waits until the person has it sent as in "Sending one record" or gives it up as in "Ending a record". If it is a step in the desktop app, or the reason names a desktop execution claim, even a released one, stop as well: keep the app closed, leave the claim and the record as they are, and wait until the person decides.
     - `send`: another publication has queued it within the last hour. Stop until the person decides.
   - Run the view again. Go on only if every `outcome` is `none` or there is no record.
2. **Preview.** Run `calendar sync --dry-run` and keep the output.
3. **Human review of the plan.** Check the destination calendar, every insert, patch and delete, and that no delete names a foreign event.
   - `calendar` in each insert, patch and `adopt` holds the values: the title (`summary`), `startIso`, `endIso` and `timeZone`. Compare them with what the event should have, because defaults fill what the note leaves out: the file name for a title, one hour for an end and the configured time zone or UTC.
   - The plan does not show which account it is for. Do the check under "Checking the Google account", which reads from Google. With `primary` as the destination, the events go to the calendar of that account.
   - Compare each patch and delete with the event as it is in Google now. The call overwrites or removes what is there.
   - An `adopt` action queues no call, but publishing the plan saves it to the ledger, and atask can patch or delete the event from then on. For each one, compare its `eventId`, its note (`relPath`), the destination and the `calendar` values with the real event. atask takes these values as what the event has, so a later plan does not show a difference you leave.
   - Read `held` as well: what it lists is not queued. The app and every sync stay stopped as long as `held` has an entry, and one that waits for a record that is already queued ends only once that record is sent, confirmed or ended. Weigh this before the approval in step 4.
   - If the plan has no insert, patch or delete, the run ends here without a live write, and nothing is published. A later plan with a change starts again at step 1.
4. **Approval: queueing the reviewed plan.** The approval names the `fingerprint` of the reviewed plan and the account. It does not include sending, although the command also marks each record as approved for one hour. Give it only when step 5 can follow at once. Run `calendar sync --simulate --plan FINGERPRINT` once. It sends nothing.
   - If atask refuses because the plan has changed, go back to step 3 with a new preview. If a record is waiting, go back to step 1. If it refuses for any other reason before it writes, nothing was queued: stop, and once the person has dealt with what the message names, begin again at step 1. For a desktop execution claim on a note, keep the app closed and leave the claim as it is until the person decides.
   - If a file could not be written, the command was interrupted, or you cannot tell a failure from a refusal, a part of the plan can be queued, and the `adopt` actions can be saved without it. Do not publish again. The actions do not depend on each other, so go on to step 5 with the records that are there. What was not queued needs a new plan, from step 1, once these are `synced`.
5. **Approval: live write.** Before any name is chosen or approved, compare the outbox with the saved output of the plan that step 4 queued. Run `google drain --dry-run` and `google status` and take every record that is not `none`. Stop if one of them is not a `send` without a `reason`, or if their number is not the sum of the `inserts`, `patches` and `deletes` in the `counts` of the plan. Only after a step 4 that stopped part way can it be lower. Then match each record in `google status` with an `insert`, `patch` or `delete` action of its own. The other actions queue nothing. Stop if one of these differs:
   - `op` is `calendarDelete` for a `delete` and `calendarUpsert` for an `insert` or a `patch`.
   - `taskPath` is the `relPath` of the action.
   - `calendarId` is the `destination` of the plan.
   - `googleTaskId` is the `eventId` of the action. An insert has neither: `googleTaskId` is empty.
   - For an `insert` or a `patch`, every value under `calendar` in the `recordFile` is the one under `calendar` in the action.
   - `sendApproval` in the `recordFile` has the `fingerprint` of the plan as its `plan`.

   Only when all of this matches:
   - Run the view with the names of all these records: `google drain --dry-run -- NAME...`. Go on only if each is still a `send` without a `reason`.
   - Do the check under "Checking the Google account" again.
   - The person approves the exact command with these names and the account. The drain works through all of them without a stop between two calls. If you do not want to send every one of them, do not start it.
   - Run the approved command once, in the shell and folder of that check: `google drain -- NAME...`.

   If atask refuses the drain before any call, its approval is used up. Make this whole comparison again before a new one: names from a new view alone are not enough, because when a record is gone they name only a part of the plan. If a record is gone or changed by then, the outbox is no longer the plan: stop, and do not send the rest.

   A drain that has made a call is not repeated. If it does not list every named record under `synced`, or if you stop here or do not get the approval, send nothing more, leave the records as they are and follow "While a live record is not settled". A record that was not sent within its hour stays held until the person has it sent as in "Sending one record" or gives it up as in "Ending a record".
6. **Convergence check.** A second `calendar sync --dry-run` shows zero inserts, patches, deletes and pending records, unless step 4 stopped part way, and `google drain --dry-run` shows only `none`. The person checks the calendar for duplicates and that foreign events are untouched. Record the calls of step 5 and the result of these checks (issue #19). Only when step 5 made at least one call and all checks pass is the live write verified. Otherwise the person decides what to do next.
7. **Approval: enabling a schedule.** Not allowed yet. It is a separate decision and needs a verified first live write. A scheduled job cannot publish without the fingerprint of a reviewed plan or drain without names, so the decision includes how it would get them.

A later plan takes the same steps, each with a new approval, and only after the last live write was verified. Steps 1 to 3 alone are a live preview: they make no Google call but the read in step 3, and end without a change to the outbox.

## What the adapter does

- `task_management.provider: gws` in `workspace.config.yaml` selects the real provider. Without that key every calendar and Google command stays on the offline fixture (`atask-fixture.json` with `gws_binary: fake-gws`) exactly as before. The key selects the client and its receipts, not the outbox: both providers read and write `.maru/today/outbox/`, so offline work needs a workspace of its own.
- With `provider: gws`, `gws_binary` must be an absolute path to the Google Workspace CLI. `gws_timeout_seconds` bounds each call: it defaults to 30 and allows 1 to 300. A call that runs out of time is stopped together with every process it started (its process group on Unix; on Windows a kill-on-close job object the client is placed in while still suspended, before it runs) and recorded as an unknown outcome. atask has no signal handler. On Unix the client runs in a process group of its own, so interrupting or killing atask during a call (Ctrl-C, SIGTERM, a closed terminal) does not stop it, and it can still apply the call. On Windows it ends with atask. Either way the record stays held as an unknown outcome, and recovery starts by checking for a client that is still running.
- The arguments match the desktop (`src-tauri/src/today_outbox.rs` `gws_args` at Maru 6c66d26): `calendar events insert|patch|delete` and `tasks tasks insert|patch|delete`, with `--params`, `--json` and `--format json`. One verb differs: a completion or reopening uses `patch` where the desktop uses `update`, because that PUT can clear the fields a status-only body leaves out.
- Before each call the record is saved as `syncing` with a `provider_outcome_unknown:` marker that says a client may still be running. A crash during the call therefore leaves a held record, never a resend. A confirmed effect is written to `.maru/today/gws-receipts.json` before any local settlement. The ownership, ledger and hold rules from #4 and #10 apply unchanged.
- Credentials stay wherever gws keeps them. The adapter passes no tokens and copies nothing from gws stdout or stderr into records, reports or errors. Only an outcome class and an exit code are kept. As on the desktop, the event summary and task title travel as command arguments, so other local users who can list processes can see them during the call.

### How failures map to `lastError`

| gws result | status | `lastError` | next step |
| --- | --- | --- | --- |
| success with the item's ID, or a delete success (Google returns no body for it) | synced | removed | none |
| success without a readable ID on anything but a delete, one that names more than one item or another item than the saved ID on either stream, or output that is more than 1 MiB on one stream or cannot be read to the end | authBlocked | `provider_outcome_unknown: ...` | see "Recovering an uncertain live call" below |
| timeout, killed by a signal, an exit that left a process of the call running, a structured 5xx (even beside rate-limit text), structured errors that disagree or stand beside an `error` of another shape such as a string, one 403 whose reasons have different remedies (such as a rate limit and a missing permission), a rejection whose exit status belongs to another kind of failure (gws exits with 1 for an API error, 2 for a login and 3 for bad input), a failure that also printed a result ID (before or after the rejection), a success or a failure that also printed a JSON object that is cut off or malformed or gives `error`, `code`, `reason`, `errors`, `details`, `message` or `id` twice in one object, or any other unclassified failure, including a rejection gws reports only as loose text | authBlocked | `provider_outcome_unknown: ...` | same as above |
| 403 `accessNotConfigured` (the Calendar or Tasks API is disabled) | authBlocked | `provider API disabled. ...` (recognized, no effect) | enable the API for the gws project, wait a few minutes, then send it again as in "Sending one record" below |
| 403 or 429 for `rateLimitExceeded`, `userRateLimitExceeded`, `quotaExceeded` or `dailyLimitExceeded` | authBlocked | `provider rate limited. ...` (recognized, no effect) | wait for the limit to reset, then send it again as in "Sending one record" below |
| 401, `invalid_grant` or an expired login | authBlocked | `provider login expired. ...` (recognized, no effect) | sign in to gws again with the same account, then send it again as in "Sending one record" below |
| any other 403, such as `forbiddenForNonOrganizer` or a missing calendar permission | authBlocked | `provider_permission_denied: ...` (deliberately not recognized) | held. For Calendar, get edit access to the calendar, or for an event you do not organize, ask its organizer to allow the change. If the organizer makes the change instead, keep the record held and reconcile the note by hand. If `lastError` names a missing scope, sign in to gws again with the same account and the Calendar scope. For Tasks, do the same with the Tasks scope and check `googleTaskListId`. Once access is there, send it again as in "Sending one record" below |
| 400 or invalid argument | authBlocked | `provider rejected the request as invalid. ...` (recognized, no effect) | inspect the queued payload in the record file. Editing the note does not change it, and the same payload is likely to be rejected again. If the payload is wrong, end the record and correct the note. Otherwise send it again as in "Sending one record" below |
| a structured 404 or 410 | authBlocked | `provider_rejected_not_found: Google reported ...` (deliberately not recognized) | held on the same drain. Check the record's calendar or list and that the gws login can open it. For a record with a saved `googleTaskId`, check that ID as well and, unless `op` is `delete` or `calendarDelete`, that the note still carries it. Once the target can be found again, send it again as in "Sending one record" below. If it is gone for good, step 4 there says what is left to do. For a delete where the calendar or list, the ID and the login are right and only the item is gone, nothing is left to do: confirm it as in step 5 of "Recovering an uncertain live call" |
| none: a record that atask 0.2.0 left after a live call | retryNeeded, authBlocked or ready | `provider_rejected_not_found: the remote object ...` or `previous attempt failed` | an unknown outcome: the call may have been applied, and the desktop app can send the record again. Follow "Records left by atask 0.2.0" below |
| gws cannot be started | authBlocked | `gws could not be started. ...` (recognized, no effect) | fix `gws_binary`, then send it again as in "Sending one record" below |

Instead of sending a record again, the person can decide to give its change up: see "Ending a record" below.

None of these next steps applies to a record with a `webActionId`. Leave it as it is and see "Records of web actions" in `docs/outbox-recovery.md`.

The values marked "recognized, no effect" are the ones that mean "nothing was applied". The older `previous attempt failed` is one of them only on the offline fixture. With `provider: gws` atask holds it as an unknown outcome. `google drain` lists those records under `failed` in the run that made the call. No later drain sends them without a new approval, because the call used up theirs. Every other value is listed under `held` with its reason and keeps the record held. An insert held this way also holds every later insert of its kind in the same drain. The call ends when gws exits. If a process it started is still running then, atask stops it at once and holds the record as unknown, whatever gws printed or returned. It finds such processes by gws's process group (on Windows, its job object), so a client that starts work outside of it is not supported. A process that ends in the same instant as gws can go unseen, which is why every success but a delete also has to print the item's ID.

Never sign in to gws with another account while records are queued. A record does not say which account it was made for, and whatever sends it later, the desktop app included, uses the current login, where `@default` and `primary` name that account's own list and calendar.

`docs/outbox-recovery.md` and some messages about a receipt or a note name the offline fixture. With `provider: gws` the evidence is the real calendar or task list instead.

### While a live record is not settled

These rules hold from the moment a live call fails or is held, whatever the reason, until `google status` shows every record in the outbox as `synced`. Even then the app and the syncs start only as "Starting the desktop app and the syncs again" describes.

- Keep the desktop app quit and every scheduled sync paused, `maru calendar-sync` included. They do not read atask's receipts or know its holds. They can send a held record again, a new insert for a note that moved, or a change you already recorded with `google confirm`. A confirmation alone does not settle a record, so it does not end this.
- "Keep the record held" or "leave the record held", here, in `docs/outbox-recovery.md` or in a message, means change nothing in the record and keep all of them stopped. Do not edit its `status` or delete or move its file so that they can start again: only `google end` moves it and only `google approve` clears its ID, after their checks. Never set it to `synced` by hand either: atask then takes the record as settled, does not compare it with its receipt and can send other records. Never rename its file or change its `id`: atask finds a receipt by the ID, so it would no longer see that receipt. Other records could then be sent, and this one a second time if its `status` changes too. A record keeps them stopped until its change is sent as in "Sending one record", confirmed and settled, or given up as in "Ending a record" below.
- If a reason names a desktop execution claim, even a released one, or a step in the desktop app, do not take that step. Keep the app quit, leave the claim, the note and the record as they are, and stop until the person decides. The app does not read atask's receipts, so opening it can send the change again. This comes before every step below, and before every message, that has you edit, link, unlink or move a note: first look whether `.maru/task-execution/<taskId>.json` exists for the `taskId` in that note. If it does, leave the note alone and stop.
- A record with a `webActionId` in its `recordFile` stays held here until it is `synced`. No command settles it, and nobody edits it. Only the desktop app can finish it, and opening the app has risks of its own. See "Records of web actions" in `docs/outbox-recovery.md`.

### Recovering an uncertain live call

A record without a receipt may or may not have reached Google when it is still `syncing` or its `lastError` does not show that nothing was applied, such as `provider_outcome_unknown:`, `provider_succeeded_local_commit_failed:`, `write_back_failed:` or a text atask does not know. `google drain` and `google retry ID` give the same message for every operation and state. Before they show the command that records an effect you found applied, they run its checks on what is on disk, without saving anything. If a check fails, the message names the reason and shows no command. Correct that if you can, and run `google drain --dry-run` again: it shows the command once the checks pass. For an insert without a saved ID, the command still checks the ID you give it, which nothing can do earlier. `google retry` prints it as plain text. Copy the command from there, because the JSON of `google drain` escapes its quotes. A record with a `webActionId` has a message of its own, without a command. Nothing in this section applies to it: do not edit, confirm or release it (see above). If `google drain` shows no command for another record, `google retry` can still print one, and it does not apply: leave that record as it is until the cause in the message of `google drain` is gone. Nobody writes a receipt by hand.

1. Quit the desktop app and pause every scheduled sync, and follow "While a live record is not settled" above until every record is `synced`. Then make sure no `gws` or `node` process from that call is still running. One that is could apply the call after you looked. Do the check under "Checking for unfinished web actions" before you edit or move a note, confirm or settle anything below. If it does not pass, do none of these and stop as it says.
2. Run `google status`. It lists the record's `op`, `googleTaskId`, `calendarId`, `googleTaskListId`, `taskPath`, `recordFile`, `intent` and `webHold`. Leave a record alone if its `webHold` is not null. Before you look at any item, do the check under "Checking the Google account". If you cannot tell which account the call was made with, leave the record held. The destination is `calendarId` for a calendar record and `googleTaskListId` (`@default` when absent) for a task. What was sent is in `recordFile`. An item matches only if every field that was sent does:
   - **`calendarUpsert`**: the title (`calendar.summary`), the start (`startIso`), the end (`endIso`) and the time zone of both the start and the end (`timeZone`). The zone is a field of its own: the same instant shown in another zone does not match.
   - **`upsert`**: the title and the notes (empty `notes` clear them) and the date of `due` in `payload`. With a saved `googleTaskId` and no `due`, the call clears the due date, so an item that still has one does not match.
   - **`complete` or `reopen`**: only the status, `completed` or `needsAction`. It is not in the record.
3. For a calendar record with a saved `googleTaskId`, first check that `.maru/today/calendar-sync.json` has an entry for that ID on the calendar of the record (its `calendarId`). If its entry is for another calendar, nothing here can confirm or send the record: leave every note and its link as they are and end it ("Ending a record" below). Without any entry, `google confirm` refuses the record. Do not add the entry by hand and skip the steps below: whether a `calendarUpsert` was applied or not, its event is known, so compare it and either send the queued values once more ("Sending one record" below, which also says how to link the event) or end the record ("Ending a record" below). A `calendarDelete` without an entry cannot be sent, because nothing shows that the event belongs to atask: end it. If the note already carries a different `calendarEventId`, stop: another event was linked since. Leave the record held, reconcile both events by hand and never replace the ID on the note.
4. For any `op` but `delete` and `calendarDelete`, open the record's original note, which may have moved. For an `upsert` or `calendarUpsert`, with or without a saved `googleTaskId`, that note must be at the record's `taskPath`, so put it back there before you confirm. If another note is at that path, leave the record held: an insert is linked to whatever unlinked note is there, and atask cannot tell it from the original. Leave the note there until the record shows `synced`. The note of a new task must also be on the list the record was sent to. If it names another `googleTaskListId` than the record (`@default` when the record has none), `google confirm` and the drain refuse to link it. If the task is still on the record's list, set the note back to that list. If it was moved, or you cannot tell, leave both as they are and reconcile them by hand. If a task record has a saved `googleTaskId` and its note carries a different `googleTaskId`, stop: another change linked it since. Leave the record held, reconcile both items by hand and never replace the ID on the note.
5. Look in the destination. Then pick the first case that fits. "Not applied" means that the call left nothing at Google. The record then stays held until the person has it sent as in "Sending one record" with `--not-applied`, or gives it up as in "Ending a record", both below. If you cannot tell, keep the record held:
   - **Delete** (`op` is `delete` or `calendarDelete`): if the item is already gone, confirm it with the record's `googleTaskId`. Do not end the record in that case: the next plan would queue the delete of an event again. `google confirm` refuses a delete that no call can have applied, because it was never called or its call was rejected without an effect, even if you see that the item is gone. "Sending one record" below says how such a delete is settled. The confirmation of a deleted event is refused while a note on its calendar that is timed or all-day and not cancelled links it, so remove the link (`calendarEventId` or `calendar_event_id`) from the note that the refusal names first, unless the note has a desktop execution claim. An item also looks gone in the wrong calendar or list, or with a login that cannot open it, so check those first. If it still exists, the delete was not applied.
   - **New insert** (empty `googleTaskId`): if an item created for the record exists and matches it, confirm it with that item's ID. If none exists, the insert was not applied, or its item was deleted since. If one exists that differs from what was sent, someone may have changed it since: keep the record held until you know.
   - **Calendar patch, or a task update, completion or reopening its note already carries**: compare the item with every field step 2 lists for the `op`. If all of them match, confirm it with the record's `googleTaskId`, even if the note has changed since. If a field still has the value from before the call, it was not applied. If the item has other values, someone changed it since: sending the record would overwrite them. If you confirm a completion or reopening and the note's status has changed since, look in `google status` for the queued record of that newer change. If there is none, nothing will send it: the confirmed record becomes `synced` while Google keeps the older status. Reconcile the newer status separately, for example in Google Tasks.
   - **Task upsert whose saved ID no note carries** (the desktop saves a new task's ID before it links the note): if the item exists and matches, confirm it with that ID, and the drain links the note. If it exists with other values, put the ID into the original note as `googleTaskId` only if no note carries it and that note has none, then treat it as the update above. If it is gone for good, nothing of the call is left, and step 4 of "Sending one record" says how the record creates a new task. Do not add the ID to any other note, and do not empty its `googleTaskId`: the ID is the only saved target and part of the intent that `google confirm` needs.

**Confirm** means set `REMOTE_ID` to the item's ID, run the printed command, then, with an approval of its own, `google drain --settle-only` with the name the view shows for this record, which settles it without another call. If the drain lists the record under `held` instead, for example with `receipt saved but local settlement failed`, the effect is recorded but not settled: repair what the message names and run `google drain --settle-only` again with the name from a new view. The printed command has this form:

```sh
atask --workspace "$WS" google confirm --intent "$INTENT" --remote-id="$REMOTE_ID" -- "$ID"
```

It is refused, and changes nothing, unless the call of the record may have been applied, as described at the start of this section, or the record is a delete whose item Google did not find (`provider_rejected_not_found: Google reported ...`). It also has to have no receipt, still have that exact intent and pass every replay guard. The messages of `google drain` and `google retry` run these same checks before they show the command. A saved ID must equal `REMOTE_ID`. One that cannot be a Google ID, such as a quoted or padded one, has to be corrected in the record file first. A calendar insert or patch needs its note at `taskPath`. A new task is refused when its note names another list than the record. A calendar record with a saved ID also needs its ledger entry, on the calendar of the record, and a completion or reopening exactly one note with the task's ID and list, where a missing list means `@default`. For those two, atask also has to read the task links of every note, so one with broken YAML, a YAML merge or text that is not UTF-8 refuses the confirmation and is named. Repair it and run the same command again.

### Sending one record

`google approve` lets the next drain that names a record send it once. It is for a record that needs a call and has no current approval: a task change, one the desktop app or an older version queued, one whose call failed or was not applied, and one whose hour has passed. The call sends the values in the record, not those the note has now. Take one record at a time. The person decides for each one, and both the approval and the drain are recorded before they run (issue #19). Nothing here applies to a record with a `webActionId`.

1. Follow step 1 of "Recovering an uncertain live call" above: the app quit, every scheduled sync paused, no process of an earlier call left and the check under "Checking for unfinished web actions" passed. If the `gws_binary` or the login has changed since the record was queued, make sure that it is still the right account.
2. Run `google status` and `google drain --dry-run`. The `reason` of the record has to lead here. If it names something to repair first, do that and run the view again.
   - If it says that the call "may or may not have been applied", follow steps 2 to 5 of "Recovering an uncertain live call" first. Go on only if you found there that the call was not applied, or if step 3 there sent you here. Someone who only assumes it can create a second item.
   - Two new inserts of one kind that may both have been applied wait for each other, so neither can be approved. Confirm or end one of them first.
3. Do the check under "Checking the Google account".
4. Compare the queued values in `recordFile` with the note as it is now and with the item in Google. If the note no longer asks for the change, or you cannot explain a difference, do not send it: end the record or keep it held.
   - **New insert** (empty `googleTaskId`): no item for this note may exist yet, also none that someone added by hand.
   - **Update, completion or reopening**: the call overwrites the fields that step 2 of "Recovering an uncertain live call" lists. Nothing newer may be lost by that.
   - **Delete**: it has to be the item that should go. If it is gone already, `google confirm` settles the record after a call that did not find the item or whose outcome is unknown. A delete whose call was never made or was rejected for another reason is sent all the same: the call reports the item as missing, and then it can be confirmed. Ending a `calendarDelete` instead brings the same delete back with the next plan.
   - **The saved item of any `op` but a delete is gone for good**, in the right account and the right calendar or list: for an `upsert`, take the `googleTaskId` out of the note that carries it, if one does, and add `--new-item` in step 6. The record then creates a new task. An event, a completion or a reopening cannot be sent any more: end the record and reconcile the note by hand.
5. Check the note.
   - For an insert or a `calendarUpsert` the original note has to be at the `taskPath`. Put it back if it moved. If another note is there, stop.
   - For an `upsert` with a saved ID, a completion or a reopening, exactly one note carries that ID.
   - For a `calendarUpsert` whose saved ID has no entry in `.maru/today/calendar-sync.json`, the event has to be linked on exactly one live note with `calendarEventId`. If the note carries another `calendarEventId`, stop and reconcile both events by hand. If it has none and you have confirmed that the event belongs to it, add the link.
6. **Approval: sending this record.** Set `ID` and `INTENT` to the `id` and `intent` in `google status` and run the command that the reason in the view shows. It has this form:

```sh
atask --workspace "$WS" google approve --intent "$INTENT" -- "$ID"
```

   Add an option only when its step is done for this record. Each is your statement that you looked, and atask cannot check it:

   - `--not-applied`: step 2 has shown that the earlier call left nothing at Google. A calendar record that step 3 of "Recovering an uncertain live call" sent here does not need it.
   - `--new-item`: step 4 has shown that the saved task is gone for good. It clears the ID in the record, which changes its `intent` and its name.

   The command makes no call and prints the `name` of the record. It is refused, and changes nothing, if the record changed since, or if a drain would not send it. The approval counts for one hour and one call.
7. Run the view with that name: `google drain --dry-run -- NAME`. Go on only if the record is a `send` without a `reason`.
8. **Approval: live write.** The person approves the exact command with this name and the account. Run it once, in the shell and folder of step 3: `google drain -- NAME`.
9. Check that the drain lists the record under `synced` and compare the item in Google with the queued values. If it is not `synced`, do not repeat the drain: the call has used up the approval. Go by its new `lastError` in the table above, and begin again at step 1 if it is to be sent again.

If you stop between step 6 and step 8, nothing has to be undone: the approval ends with its hour, and the record is held again.

### Ending a record

`google end` gives one queued change up. It moves the record as it is to `.maru/today/outbox-ended/`, which neither atask nor the desktop app reads. It sends nothing, changes no note and undoes nothing at Google. It is the way out for a change that nobody wants any more and for one that can neither be sent nor confirmed, such as one whose note is now all-day or has another link. It refuses a record that is `synced`, that has a receipt or that has a `webActionId`: settle the first two, and leave the last one as it is. A `prepared` record that has a receipt also stays as it is: no command settles or ends it. The person decides for each record.

1. Follow step 1 of "Recovering an uncertain live call" above: the app quit, every scheduled sync paused, no process of the call left and the check under "Checking for unfinished web actions" passed.
2. If the record is a `calendarUpsert` or `upsert` that was never called and has no saved `googleTaskId`, go on with step 4. For every other record, follow steps 2 to 5 there first. If the change was applied and matches, or if it is a delete whose item is gone, confirm it instead. A delete that no call can have applied cannot be confirmed. If its item is gone, a `delete`, or a `calendarDelete` without a ledger entry on its calendar, goes on with step 3. Do not end a `calendarDelete` with one, because the next plan would queue it again: have it sent as "Delete" in step 4 of "Sending one record" above says, and confirm it after that call. Otherwise go on only if you know what the change did, and it is one of these: nothing was applied, nobody needs what it left, step 3 shows that a note or the ledger still names the item, or it is a delete whose calendar or list can no longer be reached. If you cannot tell, keep the record held. A calendar record whose saved `googleTaskId` has no entry on its calendar in `.maru/today/calendar-sync.json` cannot be confirmed, even if its change was applied. Then only step 2 there applies to it, and you go on with step 3 here.
3. If the record has a saved `googleTaskId`, find out what still names that item after the end. The ended file does, but nothing reads it:
   - **`calendarUpsert`**: a ledger entry for the ID on the record's calendar still names the event. Without one, the next plan takes the event over as an `adopt` if exactly one note links it, that note is timed, not cancelled, not ignored and on the record's calendar, and that calendar is the current `default_calendar`. Otherwise, or if the ledger has an entry for the ID on another calendar, no plan takes the event over, so nothing names the event on the record's calendar.
   - **`calendarDelete`**: with a ledger entry, the next plan can queue the delete again. Without one, look whether the event still exists. If it is gone, look at every note that links its ID (`calendarEventId` or `calendar_event_id`) before you end the record, because the next plan can take the gone event over as an `adopt`. Remove the link only from a note that is on the calendar of the record (its `calendarId`). A note names its calendar in `calendarId` or `calendar_id`, by its key or its ID in `workspace.config.yaml`. A note with neither field is on the current `default_calendar`, which may be another one than when the delete was queued. On another calendar the same ID is another event, so leave that link as it is. If you cannot tell which calendar a note or the record means, leave the link and keep the record held. If a note whose link has to go has a desktop execution claim, stop instead. If it still exists, the end keeps it, and nothing deletes it later.
   - **Task**: a note names the task if it carries the ID and names the record's list, where a missing list means `@default` on both. After a `delete` usually no note does.

   If only the ended file would name the item, look at the item first. Go on only if it does not exist, nobody needs it, or it is a delete whose calendar or list can no longer be reached. Otherwise keep the record held, and do not change the ledger by hand.
4. Decide what the note should say, because ending the record does not change what the note asks for:
   - **Calendar**: the next plan queues the change again if the note still calls for it. To drop the change for good, change the note first. If the next plan takes the event over (step 3), it shows it as `adopt`. That makes no call and takes the values of the note as those of the event, so a difference between them is never sent. Compare the two and correct one of them before you publish that plan.
   - **Task**: no plan queues it again. The note and Google Tasks stay different until someone changes one of them.
5. Set `ID` and `INTENT` to the `id` and `intent` in `google status` and run the command:

```sh
atask --workspace "$WS" google end --intent "$INTENT" -- "$ID"
```

As it stands, it takes only an insert that was never called: one that has no saved `googleTaskId`, is `ready` or `prepared`, and shows no trace of a call (no attempt, `lastError` or `nextRetryAt`). Every other record is refused, and nothing changes. For those, add `--not-applied` only once steps 2 and 3 are done for this record. The option is your statement that you looked and that the end leaves nothing unknown, and atask cannot check it: nothing was applied, nobody needs what the change left, a note or the ledger still names it as step 3 says, or it is a delete whose calendar or list can no longer be reached. The third one covers an event that a note links and that the next plan adopts. None of this covers a `calendarDelete` whose event is gone and still has its ledger entry: do not end it, because the next plan would queue it again. Correct what the message names and confirm it. If no call can have applied it, have it sent first, as "Delete" in step 4 of "Sending one record" above says. For any other delete that Google did not find, the option says that you found the item still there, that its calendar or list cannot be reached, or that the item is gone and the record cannot be confirmed, also not after you corrected what the message names. The command is also refused if what the record asks for changed since you read `intent`, or if its file changes while the command runs. It does not notice a call made after you looked at the item, which is why step 1 comes first and nothing else may run until you are done. It refuses to replace an earlier file with the same name in `.maru/today/outbox-ended/`, but it can still replace one that another program puts there while it runs.

6. Check that `google status` no longer lists the record and run `google drain --dry-run` again: records that waited for this one can have another outcome now. If you ended an event that the next plan takes over, run `calendar sync --dry-run` too and check that it shows an `adopt` for it. If it does not, a note or the ledger changed since: look at the points in step 3, and publish nothing before that `adopt` is there. `skipForeign` means that the ledger has the ID on another calendar. No plan adopts the event then, so stop and let the person decide. The app and the syncs stay stopped until every other record is `synced` or ended too.

Never move an ended file back into the outbox. The desktop app could send it, and so could atask while the approval in the file is not an hour old.

### Records left by atask 0.2.0

atask 0.2.0 saved two values for loose text in the output of gws, even beside the ID of an insert that had landed: `provider_rejected_not_found: the remote object or list does not exist. ...` and `previous attempt failed`. After a live call neither proves that nothing was applied. This version saves another text for an item that Google reports as missing (`provider_rejected_not_found: Google reported ...`), which is not one of the two. With `provider: gws` this version holds both as an unknown outcome, and `google confirm` accepts them as they are. The desktop app sends a `ready` record, and a `retryNeeded` one without `nextRetryAt`, on its next sync, whichever record that sync was for. Handle every record that has one of these values and is not `synced` before anything else is sent. Skip one that was only ever tried on the offline fixture. If you cannot tell, treat it as a live call.

1. Quit the desktop app and pause every scheduled sync. Do not run `google retry` or `google drain` yet. Do the check under "Checking for unfinished web actions", and if it does not pass, change nothing below and stop as it says. Leave every record out of the steps below whose `webHold` in `google status` is not null. Do not edit its `lastError` or anything else in it, keep the app quit and see "Records of web actions" in `docs/outbox-recovery.md`.
2. Follow "Recovering an uncertain live call" above for each of the other records: confirm it if the change was applied. If it was not, have it sent as in "Sending one record" with `--not-applied`, end it or keep it held. If you cannot tell, keep it held.

## Open questions: proposals for the person to decide

1. **Which client and how failures map.** Proposal: drive the `gws` CLI the desktop already uses, with the desktop's argument shape, so both writers produce identical calls. Failures map as in the table above. Only definite rejections (4xx) count as no effect, and everything ambiguous is held. 404/410 stays held rather than being dropped or recreated as the desktop does, until the person confirms it (a delete), has it sent again or ends it.
2. **How the first run is fenced.** Proposal: a dedicated test calendar first. Point `default_calendar` at a new empty calendar for the whole first run, verify convergence there, then repeat it against the real default calendar with its own approvals. The alternative is a read-only preview against the real default calendar first. That is cheaper but puts the first write directly on the real calendar.
3. **Where the review record is kept.** Proposal: a comment on issue #19 for each approval. It holds the date, the workspace commit or backup name, the SHA-256 of the saved preview and the counts it showed, and which step is approved. The outputs stay in a private location outside the repository because they contain event summaries. Only their hashes and counts go in the comment.

## Not covered

Reverse calendar synchronization, desktop UI, the bridge's live sources (`calendar bridge` refuses with `provider: gws`) and enabling a schedule.

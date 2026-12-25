# First live run with the gws provider

This is the plan for the first live run against a real Google account. Each step that reaches the account needs the person's explicit approval, recorded as described below. Nothing in this repository runs these steps for you, and no schedule is enabled.

## What the adapter does

- `task_management.provider: gws` in `workspace.config.yaml` selects the real provider. Without that key every calendar and Google command stays on the offline fixture (`atask-fixture.json` with `gws_binary: fake-gws`) exactly as before.
- With `provider: gws`, `gws_binary` must be an absolute path to the Google Workspace CLI. `gws_timeout_seconds` bounds each call: it defaults to 30 and allows 1 to 300. A call that runs out of time is stopped together with every process it started (its process group on Unix; on Windows a kill-on-close job object the client is placed in while still suspended, before it runs) and recorded as an unknown outcome. On Unix, interrupting atask (Ctrl-C, SIGTERM or SIGHUP) during a call also stops the client group before atask exits; the record stays held as an unknown outcome. No later record is sent, discarded or changed in that run, and a call that had not started yet leaves its record as it was. If the client had already exited with success and printed the item's ID when it was stopped or timed out, because a process it left behind kept its output open, that result is kept.
- The arguments match the desktop (`src-tauri/src/today_outbox.rs` `gws_args` at Maru 6c66d26): `calendar events insert|patch|delete` and `tasks tasks insert|patch|update|delete`, with `--params`, `--json` and `--format json`.
- Before each call the record is saved as `syncing` with a `provider_outcome_unknown:` marker. A crash during the call therefore leaves a held record, never a resend. A confirmed effect is written to `.maru/today/gws-receipts.json` before any local settlement. The ownership, ledger and hold rules from #4 and #10 apply unchanged.
- Credentials stay wherever gws keeps them. The adapter passes no tokens and copies nothing from gws stdout or stderr into records, reports or errors. Only an outcome class and an exit code are kept. As on the desktop, the event summary and task title travel as command arguments, so other local users who can list processes can see them during the call.

### How failures map to `lastError`

| gws result | status | `lastError` | next step |
| --- | --- | --- | --- |
| success with an ID, or a patch/update/delete success | synced | removed | none |
| success without a readable ID on an insert | authBlocked | `provider_outcome_unknown: ...` | follow the recovery `google retry ID` prints (see below) |
| timeout, killed by a signal, a structured 5xx (even beside rate-limit text), structured errors that disagree, a failure that also printed a result ID, or any other unclassified failure, including a rejection gws reports only as loose text | authBlocked | `provider_outcome_unknown: ...` | same as above |
| 403 `accessNotConfigured` (the Calendar or Tasks API is disabled) | retryNeeded | `provider API disabled. ...` (recognized, no effect) | enable the API for the gws project, wait a few minutes, then `google retry ID` and `google drain` |
| 403 or 429 for `rateLimitExceeded`, `userRateLimitExceeded`, `quotaExceeded` or `dailyLimitExceeded` | retryNeeded | `provider rate limited. ...` (recognized, no effect) | wait for the limit to reset, then `google retry ID` and `google drain` |
| 401, `invalid_grant` or an expired login | authBlocked | `provider login expired. ...` (recognized, no effect) | re-authenticate gws, then `google retry ID` and `google drain` |
| any other 403, such as `forbiddenForNonOrganizer` or a missing calendar permission | retryNeeded | `provider_permission_denied: ...` (deliberately not recognized) | held. For Calendar, get edit access to the calendar or change an event you do not organize from the organizer's account. If `lastError` names a missing scope, sign in to gws again with the Calendar scope. For Tasks, sign in to gws again with the Tasks scope and check `googleTaskListId`. Then reconcile the record |
| 400 or invalid argument | retryNeeded | `previous attempt failed` | `google retry ID` resends the same queued request, so editing the note does not change it. Retry only for a transient rejection, otherwise a person reconciles the record |
| 404/410 or a plain `not found` (the desktop's terms) | retryNeeded | `provider_rejected_not_found: ...` (deliberately not recognized) | held on the same drain. `google retry` refuses it until a person reconciles the note and the outbox |
| gws cannot be started | retryNeeded | `gws could not be started. ...` (recognized, no effect) | fix `gws_binary`, then `google retry ID` and `google drain` |

`previous attempt failed` and the values marked "recognized, no effect" are the ones that mean "nothing was applied". `google drain` lists those records under `failed`, and they wait for an explicit `google retry ID` before the next drain sends them. Every other value is listed under `held` with its reason and keeps the record held. An insert held this way also holds every later insert of its kind in the same drain. The timeout also bounds collecting output, so a descendant that keeps a pipe open cannot hold the workspace lock.

Some hold messages and `docs/outbox-recovery.md` still name the offline fixture. With `provider: gws` the evidence is the real calendar or task list instead.

**Recovering an uncertain live call.** `google retry ID` on a record held with `provider_outcome_unknown:`, `provider_succeeded_local_commit_failed:` or `write_back_failed:` prints steps by operation and record state, with `--workspace` commands and the record's file path. `google status` lists each record's `calendarId`, `googleTaskListId`, `taskPath`, `recordFile` and `intent`. Nobody writes a receipt by hand. An effect you found applied is recorded with `google confirm ID --intent INTENT --remote-id REMOTE_ID`, where `INTENT` is the value `google status` shows for that record. It is refused unless the record is held with one of those three markers, has no receipt, still has that exact intent and passes every replay guard; a saved ID must equal `REMOTE_ID`. A refusal names the step that record needs instead. It writes the existing receipt format, and the next `google drain` settles it without another call.

- New insert: look in the destination for an item created for the record. If one exists and matches the record, confirm it with its ID, then drain. If none exists, remove `lastError` from the record file, then `google retry ID` and `google drain`. Replay inserts once. A record that is already `ready` needs no retry, here and below, and the printed steps leave it out.
- Patch or update: replay sends the same fields to the same ID, so it is safe either way. Remove `lastError`, then retry and drain.
- Task with a saved `googleTaskId` that no live note carries (the desktop saves a new task's ID before it links the note): look for the item with that ID. If it exists and matches, confirm it with that ID, then drain, which links the note without a call. If it exists but does not match, put its ID on the note as `googleTaskId`. If neither it nor another item for the record exists, empty the record's `googleTaskId`. After either change remove `lastError`, then retry and drain.
- Delete: if the item still exists, remove `lastError`, then retry and drain. If it is already gone, confirm it with the record's `googleTaskId`, then drain.

If the timeout says stopping child processes could not be confirmed, check for leftover `gws` or `node` processes before any of this.

## The fenced first run

Each **Approval** line is a separate go-ahead from the person. Record it before the step runs.

1. **Approval: first live preview.** Copy the real workspace's notes and ledger into a working checkout, or work on the real workspace with a backup of `.maru/today/` taken just before. Add `provider: gws` and the absolute `gws_binary`, then run:

   ```sh
   atask --workspace "$WS" calendar sync --dry-run > first-preview.json
   ```

   The preview reads only local notes and the ledger. It makes zero provider calls and writes nothing. The same notes and ledger in the fake fixture produce the same plan, which the tests check.
2. **Human review of the plan.** The person reads `first-preview.json`: every insert, patch and delete, the destination calendar, and no foreign event IDs in `deletes`. The review is recorded as described under "Where the review is kept".
3. **Approval: first live write.** Run exactly one publication and one drain, and keep both outputs:

   ```sh
   atask --workspace "$WS" calendar sync --simulate > first-publish.json
   atask --workspace "$WS" google drain > first-drain.json
   atask --workspace "$WS" google status > first-status.json
   ```

   `--simulate` is the existing publish flag. With `provider: gws` the following drain calls the real client. Stop at the first held or failed record and resolve it with `docs/outbox-recovery.md` before draining again.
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

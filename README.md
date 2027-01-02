# atask

Offline task editing for an existing workspace. Requires Rust 1.93. The frontmatter editor and task core have no desktop runtime dependency.

## Install

### Standalone from source

Use Rust 1.93 or later from the repository root. Put Cargo's binary directory (normally `$HOME/.cargo/bin`) on `PATH`.

```sh
cargo install --locked --path crates/cli --bin atask
command -v atask
atask --help
```

### Suite availability

The [Agent Suite catalog](https://github.com/STAIxBWLB/agent-suite/blob/main/catalog/v1.toml) offers `atask` as an opt-in tool, installed with `asuite install atask`. Compare `atask --version` with the version a guide asks for: `docs/live-run.md` needs 0.4.0 or later.

## Try it on synthetic data

Run from the repository root. The example creates a temporary workspace.

```sh
cargo build --locked
demo=$(mktemp -d)
mkdir -p "$demo/tasks/active" "$demo/.maru"
cp tests/fixtures/active.md "$demo/tasks/active/task.md"
target/debug/atask --workspace "$demo" list
target/debug/atask --workspace "$demo" show tasks/active/task.md
target/debug/atask --workspace "$demo" create "Check the draft" --status backlog
```

- The workspace defaults to the current directory and must contain real `tasks/` and `.maru/` directories. Supply paths relative to that workspace with forward slashes.
- Use the SHA-256 `revision` from `show` or `list` as `--expected-revision` for each edit. Read the returned path and revision before the next edit. A conflict requires a fresh read.
- `update PATH --title TEXT` edits a single title. `update PATH --status STATUS` selects the corresponding bucket only when the status changes. An active calendar task stays in its folder on a title edit with the same status. The two flags can be combined. Write active, in-progress, backlog or cancelled. Reading open yields active.
- On read, missing, unknown and non-string statuses default to active in active and calendar, backlog in backlog, and done in archive. An explicit status edit can repair an unknown scalar. `list` reports unreadable notes on stderr and keeps the other rows. Repair malformed YAML before editing.
- As in desktop task details, `update --status cancelled` edits the note and moves it to archive when the status changes. Updates into or out of cancelled leave Today events, snapshots and the outbox untouched. The separate desktop cancel action records a Today transition.
- `move PATH BUCKET` moves the file with its contents intact. An occupied name receives a numeric suffix. Protected tasks require desktop acceptance before archival unless cancelled.
- `complete PATH` sets done and archives the note. `reopen PATH` restores active and removes the two completion dates. Both accept `--day YYYY-MM-DD` to choose the Today logical day explicitly. Use the desktop app to review and accept protected completions.

### Choosing the Today logical day

On macOS and Linux, `complete` and `reopen` without `--day` read
`tasks.timezone` and `tasks.today.dayStart` from `~/.maru/settings.json`.
A valid `workspace.config.yaml` can override the zone with
`task_management.timezone`. The day starts at the configured local wall
time. For example, with a 03:30 start in Seoul, 03:29 belongs to the
previous day and 03:30 belongs to the new day. Saved snapshots do not set
the clock.

Pass `--day` on other platforms, with an unset, empty or relative `HOME`,
or if the settings cannot be read or validated. A Today override in
`.maru/workspace-state.json`, a workspace config the desktop would reject
or an unsupported time zone alias also requires an explicit day. In these
cases the command stops before writing. An explicit day bypasses settings
entirely. `update` and `move` do not read these settings either.

## MCP over stdio

Start one server per workspace with `atask --workspace "$demo" mcp`. The
workspace defaults to the launch directory. Clients cannot change it in a
tool call. Discovery and `atask_manifest` work in an empty directory.
Agent Suite owns host registration.

Send one JSON-RPC 2.0 message per line on stdin, up to 1 MiB including
the newline. Use `initialize`, `notifications/initialized`, `tools/list`
and `tools/call`. Each success carries the CLI JSON as text in
`result.content[0].text`. Core refusals set `result.isError` and return
the reason there. Invalid requests return JSON-RPC errors. Warnings go
to stderr. Closing stdin stops the server.

Requests are answered under their own string or integer `id`. Any other
`id` is refused with error `-32600` and a null `id`, because MCP requires a
string or integer: null, a boolean, an array, an object, or a number not
read as an integer (such as `1.5`, `1.0` or `1e3`). The server keeps no session
state: `tools/list` and `tools/call` are answered with or without a prior
`initialize` and `notifications/initialized`, and every tool call applies
the same guards either way.

| Tool | CLI operation | Arguments |
| --- | --- | --- |
| `atask_list` | `list` | None |
| `atask_show` | `show` | `path` |
| `atask_create` | `create` | `title`, optional `status` |
| `atask_update` | `update` | `path`, `expectedRevision`, optional `title` and `status` |
| `atask_move` | `move` | `path`, `expectedRevision`, `bucket` |
| `atask_complete` | `complete` | `path`, `expectedRevision`, optional `day` |
| `atask_reopen` | `reopen` | `path`, `expectedRevision`, optional `day` |
| `atask_calendar_sync` | `calendar sync` | `mode` set to `dry-run` or `simulate`, optional `destination`, optional `plan` with `simulate` |
| `atask_calendar_bridge` | `calendar bridge --dry-run` | Optional `destination` |
| `atask_google_status` | `google status` | None |
| `atask_google_retry` | `google retry` | `id` |
| `atask_google_drain` | `google drain` | None, offline fixture only |
| `atask_manifest` | `manifest --json` | None |

Use the latest `revision` as `expectedRevision` and keep the returned path
after a move. The same locks, revision checks, execution claims, desktop
acceptance rules and Today settings apply to both interfaces. Simulation
and retry can change the local outbox. MCP refuses to drain through a
configured live client. A later CLI drain can send queued operations on
the fixture. With `provider: gws` atask calls Google only for a record that a person
approved, for one hour and one call. `google approve` does that for a Google
Tasks record or an update of an event that the ledger does not have, and
`calendar sync --simulate --plan FINGERPRINT` for the inserts, updates and
deletes of a plan that the person reviewed.
`google confirm` records one that a person found applied. MCP gives no approval
and confirms nothing. `docs/live-run.md` has the steps and approvals.

## Storage boundaries

- The editor splices top-level scalar fields and verifies the resulting mapping and body. Unsupported edit targets such as multiline values fail before publication. The input must be UTF-8 with valid YAML when a header is present.
- If a task has a desktop execution claim in `.maru/task-execution/<taskId>.json`, make all changes in Maru, even for a released claim. While a record of `provider: gws` is not settled, keep Maru closed instead and stop until the person decides (see [live-run.md](docs/live-run.md)). The desktop maintains the claim path and lifecycle. The CLI refuses edits before writing the note or related records and never writes claims.
- Writers hold a workspace advisory lock through revision verification and publication. The lock covers cooperating processes only. Files are replaced atomically, with separate steps for pending outbox state, the note, the bucket move and projections. Other editors may ignore the lock.
- For linked tasks, completion prepares a record, writes the note, marks the record ready and then moves the note. Reopening queues an operation only after a matching synced completion. To find it, reopening a linked task reads the outbox, and changes nothing when a record there has a `googleTaskListId` or `calendarId` that is neither text nor null. No provider is contacted. If publication fails, inspect the current path, note and outbox before retrying.
- Monthly JSONL events and matching yesterday entries in existing desktop snapshots are best effort. The revision hash uses desktop field order and pretty JSON with a blank revision. Existing revision history and task logs are left intact.

## Preview and replay offline

Use only a disposable workspace with synthetic data. The following example starts with an empty ledger. It reads the sample configuration, selects the fake adapter and previews one timed note.

```sh
fixture=$(mktemp -d)
mkdir -p "$fixture/.maru" "$fixture/tasks/active"
touch "$fixture/.maru/atask.lock"
echo '{"schema":"atask.fake.v1"}' > "$fixture/atask-fixture.json"
awk '{print} /^task_management:/ {print "  gws_binary: fake-gws"}' tests/fixtures/calendar/workspace.config.yaml > "$fixture/workspace.config.yaml"
cat > "$fixture/tasks/active/example.md" <<'NOTE'
---
title: Focus block
calendarStart: "2026-07-21T10:00:00+09:00"
---
NOTE
target/debug/atask --workspace "$fixture" calendar sync --dry-run
```

After reviewing the plan, publish to the fixture outbox, replay locally and inspect the next preview.

```sh
target/debug/atask --workspace "$fixture" calendar sync --simulate
target/debug/atask --workspace "$fixture" google status
target/debug/atask --workspace "$fixture" google drain
target/debug/atask --workspace "$fixture" calendar sync --dry-run
```

- All calendar and Google commands require the fixture JSON and use the task writer lock. Windows fixtures need the empty lock file in advance so a preview never creates it. Writes require the literal adapter name `fake-gws`. The adapter stores calls, receipts, tasks and events in the JSON file. It never runs an executable or contacts a provider.
- `calendar sync` scans Markdown under `tasks/` and `calendar/`. Only the configured writable default is accepted by key or ID with `--destination`. Simulation adopts existing backrefs without a call. It queues inserts for new timed notes and patches or deletes only for owned events in `.maru/today/calendar-sync.json`. With `provider: gws`, `--simulate` needs `--plan` with the fingerprint of a reviewed preview and an outbox in which every record is settled. It approves each insert, update and delete that it queues for one call within an hour ("Publishing a plan" in [live-run.md](docs/live-run.md)). An event that no note asks for is a `delete` in the plan, or listed under `held` if the ledger, a note or a missing folder speaks against it ("Deleting an event" there). Foreign events are skipped. Preview marks only visible timed notes as `pending`. Check `google status` before draining to see every outstanding record, including queued deletes and operations for cancelled or ignored notes.
- The preview shows the values each action queues under `calendar`, and a `fingerprint` of what publishing it would queue, adopt and move. `--simulate --plan FINGERPRINT` publishes only if the plan is still the same, and changes nothing otherwise. A tracked note that moved is listed under `moves` with its old and new path, and publishing saves the new path in the ledger without a call.
- A note whose start is a date without a time (`calendarStart: 2026-07-21`) is an all-day note. All-day events are not supported, so the note is listed as `skipAllDay` and counted in `skippedAllDay`, and the scan continues. Any other start that is not a valid time still stops the scan. If the note already has a synced event, `held` shows `calendarEvent:ID` and the event is neither changed nor deleted. An update or insert that is already queued for the note is held too, unless its receipt is already saved. Foreign and cancelled notes keep their usual handling and are not counted in `skippedAllDay`. The event link decides ownership: if the note no longer has `calendarEventId`, its event is planned for deletion as for any unlinked note. With `provider: gws` that delete is under `held`, because the event may still belong to the note at its path.
- An event ID may be linked by only one note. If a live note shares its event ID with another note, including an ignored, cancelled or foreign one, `held` shows `calendarEvent:ID` with every path, and nothing is adopted, patched or deleted for that event. If `.maru/today/calendar-sync.json` names another event for one of these notes, leave every link and that file as they are until the person has decided which event belongs to the note. With `provider: gws`, "A note with two events" in [live-run.md](docs/live-run.md) describes the one case that the person can repair by hand. Otherwise, if the notes stand for the same event on the same calendar, keep the link on one of them and preview again. If they may name different calendars, the ID may mean another event on each: leave every link as it is until the person has decided which event belongs to each note. With `provider: gws`, if a change of that event or of one of those notes is already queued, repairing the notes sends nothing. Run `google drain --dry-run` again and go by its reason: a change with a receipt can settle then. Any other change stays held, applied or not, until it is given up ("Ending a record" in [live-run.md](docs/live-run.md)). The exception is an update of an event that the ledger does not have: it can be sent after an approval ("Sending one record" there). A change with a current approval, of a reviewed plan ("Publishing a plan" there) or of `google approve`, shows `send` once the notes are repaired. Replay makes the same check before it sends an update. The preview also lists, under its record ID, each queued calendar operation that replay would hold, including new inserts that wait for an unresolved one. It lists no task operations: `google drain --dry-run` shows those. It judges them as they stand once replay has settled the saved receipts. It does not predict a hold caused by a call in that same replay, such as a rejected insert or a second insert for one note.
- Preview and simulation apply all ledger path changes before checking new inserts. If an unlinked note's path still belongs to an event, `held` shows `calendarInsert:PATH`. Leave the link of the note, the ledger and any queued record of the note as they are, until you have decided which event belongs to the note. The hold does not stop the other actions of the plan. On the offline fixture the delete of an event named there can be one of them, so do not publish it before that decision.
- As an intentional difference from Maru, a missing parent folder for a deletion candidate stops the scan before publication. With `provider: gws` it holds only that delete, which is listed under `held`. Restore the folder after an incomplete checkout. If the notes really were removed, create the folder empty to preview the deletions. Missing folders without deletion candidates are harmless.
- `calendar bridge --dry-run` previews normalized busy intervals from the fixture's `bridge` object. Supply `complete: true`, RFC3339 `start` and `end`, a `sources` map from allowed keys to pages, and `destination` pages. Each page has `items` and optional `pageToken` and `nextPageToken`. Only [verified mirrors](tests/fixtures/calendar/README.md) entirely inside the horizon qualify for deletion. See [the inline example](tests/reconciliation.rs).
- Expand top-level YAML merge keys before calendar sync or replay. The note editor cannot verify inherited event IDs, destinations, times or Google task links. Task upserts wait until those links are explicit.
- A note without a title uses its file stem for the event summary. For example, `Focus.MD` becomes `Focus` and `focus.md.md` becomes `focus.md`. A writable alias for the default calendar is valid in a note.
- Calendar upserts replay the queued snapshot. After editing a queued note, drain the snapshot and preview again to see the patch or cancellation. A missing note does not authorize replacing a queued upsert, even with zero attempts. If replay cannot identify its owner under the rules below, restore the original note and run `google drain --dry-run`, which shows what a drain then does with the record. Move the note again only when the record is synced or gone. An unresolved insert blocks new calendar inserts. Independent patches and deletes can continue.
- A live timed note pointing to the event on the default calendar blocks deletion even after a move. For a visible live note, preview lists its never-sent delete under `superseded`, and simulation drops that delete and replans. With `provider: gws` the delete is listed under `held` instead and keeps waiting, because nobody reviewed dropping it. To drop a delete without a `webActionId`, leave the note and its link as they are and follow "Ending a record" in [live-run.md](docs/live-run.md). An attempted or uncertain delete stays queued for review. After a successful deletion, drain clears links from cancelled and untimed notes at their current paths.
- Sync skips notes matched by `.maruignore` or its fallback `.anchorignore` when planning new inserts and patches. Their live links still block deletion and count when drain checks ownership of queued records. If an ignored note is unreadable or its links cannot be verified, sync holds deletions and continues other work. With `provider: gws` it also holds every insert and update then, and so does the drain. Before a delete has an outbox ID, preview identifies it in `held` as `calendarDelete:EVENT_ID`.

### Replay in the fixture

- `google drain --dry-run` lists what the next drain does with each record (`send`, `settle`, `hold`, `discard` or `none`) without a call or a write. `google drain -- NAME...` settles and sends only the records with the `name` values shown there, and is refused if one of them changed since. A name does not fix the outcome: one shown as `discard` or `hold` can be sent later. `--settle-only` makes no call and holds each record that needs one. The offline fixture drains the whole queue without names. With `provider: gws` names are required, and each record that needs a call is held unless it has a current approval, which `google approve` gives to a task change or an update of an event that the ledger does not have, and the publication of a reviewed plan to the other inserts and updates and the deletes of events that it queues.
- `google drain` always returns three ID arrays (`synced`, `discarded`, `failed`) and a `held` object in its JSON report. The `discarded` array is empty when drain removes no uncommitted preparations. Check each result even on a successful exit. A record held before a call keeps its original bytes. A call uses up the approval and can change the record, also if the record is then listed as held. Its ID maps to a cause and recovery step. With `provider: gws`, a drain that made a call points to `google drain --dry-run` for that step instead. Two new inserts for the same note are held together. Malformed queue or ledger files and storage failures can stop the run. One record whose `googleTaskListId` or `calendarId` is neither text nor null stops every command that reads the outbox, also reopening a linked task.
- Drain first settles receipts locally, then processes the remaining records in ID order. An unfinished insert blocks all new inserts of its kind, including unrelated notes, until the original outcome is resolved. Updates, deletes and inserts of the other kind can continue.
- A saved task ID without a live note link or a saved event ID without a ledger entry blocks new inserts of that kind in every unsynced state. A ready task with a saved ID can still run its own checks and bind the note. Run `google drain --dry-run` after binding, which then shows the other inserts. An empty-ID insert is unfinished if it is syncing, has an uncertain outcome or has an unsettled receipt. With `provider: gws`, a new task that Google refused for a missing permission or a not-found holds only itself.
- A clean `prepared` record has zero attempts and no error, retry time or receipt. Drain checks the original path and operation. When the local change landed and ownership checks pass, drain promotes it to `ready` before publishing the fake write. If the change demonstrably never landed, drain discards the preparation without a call or synced history. Ambiguous evidence stays held. See the [recovery table](docs/outbox-recovery.md).
- Ready completions and reopens follow the task and list links across moves and check the current status. Without a receipt, any desktop execution claim on the matched task, including a released claim, leaves the change to Maru. With `provider: gws` keep Maru closed instead and see [live-run.md](docs/live-run.md).
- Task deletion requires the recorded note's parent folder to exist. Restore it or create it empty if the notes were removed. A matching task ID blocks deletion unless both list IDs are explicit and different. A missing list ID or `@default` cannot distinguish two tasks.
- A verified receipt lets drain finish local changes without another call. If the original path is absent, one live note linking that event, timed or all-day, under `tasks/` or `calendar/` (including ignored notes) lets drain move the ledger binding without editing any note. Duplicate, conflicting or unreadable links block recovery. A completed timed note is live unless cancelled.
- None of the recovery steps below applies to a record with a `webActionId`. Only the desktop app may finish it, so do not edit it. See "Records of web actions" in the [recovery table](docs/outbox-recovery.md#records-of-web-actions).
- The steps below that clear a field, retry or drain without names are for the offline fixture. With `provider: gws` a record is sent only with an approval, which `google approve ID --intent INTENT` gives for one call within an hour, to a task record or an update of an event that the ledger does not have. Any other insert, update or delete of an event is approved only by the reviewed plan that queues it. Keep the record held and follow "Sending one record" or "Publishing a plan" in [live-run.md](docs/live-run.md).
- If a `retryNeeded` upsert has a saved event ID outside the ledger, no receipt and either no error or a `write_back_failed:` error, confirm ownership. With `provider: gws` follow "Sending one record" in [live-run.md](docs/live-run.md), which gives such a record an approval. What follows is for the fixture only. Link the event on exactly one live note with `calendarEventId` and run `google drain --dry-run`, which shows whether `google drain` sends the update now. Once due, or with no retry time, drain binds the ledger to the current note and updates that same event once.
- **Clear the record's ID only if the event does not belong to the note.** Replaying an empty ID creates a new event. With `write_back_failed:`, clearing the ID alone leaves the record held. First verify the provider has no event created for this note. Then empty `googleTaskId` and remove `lastError`. Then run `google drain --dry-run`, which shows whether `google retry ID` or `google drain` comes next. For uncertain outcomes, restore the matching fixture receipt and look at `google drain --dry-run`.
- For an unrecognized `lastError`, inspect `google status`. Keep the record held until you can verify that nothing was applied. If it is a calendar update with a saved event ID outside the ledger and no receipt, leave `lastError` as it is and follow Q1 in the [recovery table](docs/outbox-recovery.md). Otherwise clear `lastError` once that is verified and run `google drain --dry-run`, which shows whether `google retry ID` or `google drain` comes next.
- To give a queued change up, run `google end --intent INTENT -- ID` with the `intent` from `google status`. It moves the record to `.maru/today/outbox-ended/`, makes no call and changes no note. The next calendar plan queues the change again if the note still calls for it. No plan queues a task change again. It refuses records with a receipt. Without `--not-applied` it takes only an insert that was never called and has no saved ID. With the option you state that you checked and that the end leaves nothing unknown at Google. See "Ending a record" in [live-run.md](docs/live-run.md).
- To simulate a known failure, put a ready ID in the fixture's `failOnce` array. Inspect `google status`, run `google retry ID`, then `google drain`. For `authBlocked` or unmarked `syncing` records without receipts, first verify that no effect occurred. Retry can release an interrupted insert with no ID. For an interrupted task with an unlinked saved ID, restore the matching receipt or the note link and look at `google drain --dry-run`, which shows the next step. Retry refuses prepared records, uncertain outcomes and records with receipts.
- The [schedule example](examples/calendar-preview.disabled.yaml) is disabled and has no installer. Any future live run needs separate authorization and human review of the initial plan. Scheduling must wait for verification of the first run and its replay.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked -- --test-threads=2
```

See [synthetic fixture sources](tests/README.md). Full-corpus validation requires an authorized isolated copy before migration.

## AGENTS.md background

See [AGENTS.md](AGENTS.md) for the development instructions.

### Change history

- 2026-12-16. A replay refusal asked for a receipt even when no write was sent. The outbox regression test now checks the recovery command for that case alongside receipt-based recovery.

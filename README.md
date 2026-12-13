# atask

Offline task editing for an existing workspace. Requires Rust 1.93. The frontmatter editor and task core have no desktop runtime dependency.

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
- `complete PATH` sets done and archives the note. `reopen PATH` restores active and removes the two completion dates. Both accept `--day YYYY-MM-DD` for the Today logical day, defaulting to the UTC date. Use the desktop app to review and accept protected completions.

## Storage boundaries

- The editor splices top-level scalar fields and verifies the resulting mapping and body. Unsupported edit targets such as multiline values fail before publication. The input must be UTF-8 with valid YAML when a header is present.
- If a task has a desktop execution claim in `.maru/task-execution/<taskId>.json`, make all changes in Maru, even for a released claim. The desktop maintains the claim path and lifecycle. The CLI refuses edits before writing the note or related records and never writes claims.
- Writers hold a workspace advisory lock through revision verification and publication. The lock covers cooperating processes only. Files are replaced atomically, with separate steps for pending outbox state, the note, the bucket move and projections. Other editors may ignore the lock.
- For linked tasks, completion prepares a record, writes the note, marks the record ready and then moves the note. Reopening queues an operation only after a matching synced completion. No provider is contacted. If publication fails, inspect the current path, note and outbox before retrying.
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
- `calendar sync` scans Markdown under `tasks/` and `calendar/`. Only the configured writable default is accepted by key or ID with `--destination`. Simulation adopts existing backrefs without a call. It queues inserts for new timed notes and patches or deletes only for owned events in `.maru/today/calendar-sync.json`. Foreign events are skipped. Outstanding operations appear as pending.
- As an intentional difference from Maru, a missing parent folder for a deletion candidate stops the scan before publication. Restore the folder after an incomplete checkout. If the notes really were removed, create the folder empty to preview the deletions. Missing folders without deletion candidates are harmless.
- `calendar bridge --dry-run` previews normalized busy intervals from the fixture's `bridge` object. Supply `complete: true`, RFC3339 `start` and `end`, a `sources` map from allowed keys to pages, and `destination` pages. Each page has `items` and optional `pageToken` and `nextPageToken`. Only [verified mirrors](tests/fixtures/calendar/README.md) entirely inside the horizon qualify for deletion. See [the inline example](tests/reconciliation.rs).
- Expand top-level YAML merge keys before calendar sync or replay. Inherited event IDs, destinations and times cannot be classified safely by the note editor.
- Prepared task deletes replay only when the note is gone. If the note remains, the fixture keeps the record in `held` for inspection. Prepared calendar deletes always enter preflight, where ownership and live-note checks still apply. Complete and reopen calls require a matching task link and current status.
- Calendar upserts replay the queued snapshot. After editing a queued note, drain the snapshot and preview again to see the patch or cancellation. A writable alias for the default calendar is valid in a note. The destination option still takes only the default key or ID.
- If the desktop saved a new event ID before updating the note and ledger, replay can finish the local bindings without a provider call. It checks the exact event ID and payload in the default calendar's fake event map and requires a verified receipt or interrupted write. A matching note alone cannot authorize recovery.
- A live timed note pointing to the event on the default calendar blocks deletion even after a move. Preview lists its never-sent delete under `superseded`, and simulation drops that delete and replans. An attempted or uncertain delete stays queued for review. After a successful deletion, drain clears links from cancelled and untimed notes at their current paths.
- When a note moves, preview lists never-sent upserts with a missing note and an existing parent under `superseded`. Simulation removes those records and plans from the current paths. If a missing note's insert may already have run, `held` identifies the record and old path. Restore the note there, reconcile any uncertain outcome, run `google drain`, then move it again. Until then, new calendar inserts wait while patches and deletes can proceed.
- `google drain` returns JSON with `synced`, `failed` and `held`. Inspect all three even on a successful exit. A record that fails its own preflight stays unchanged, with the reason under its ID in `held`. Unreadable or malformed queue files, an invalid ledger or duplicate inserts for one note stop the batch.
- To simulate a failure, put a ready ID in the fixture's `failOnce` array. Inspect `google status`, use `google retry ID` to requeue a known failure, then drain again. A committed receipt lets replay finish the local binding without repeating a call. Reconcile uncertain outcomes or duplicate inserts for the same note before retrying.
- The [schedule example](examples/calendar-preview.disabled.yaml) is disabled and has no installer. Any future live run needs separate authorization and human review of the initial plan. Scheduling must wait for verification of the first run and its replay.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked -- --test-threads=2
```

See [synthetic fixture sources](tests/README.md). Full-corpus validation requires an authorized isolated copy before migration.

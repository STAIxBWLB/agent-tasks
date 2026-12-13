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
- `update PATH --title TEXT` edits a single title. `update PATH --status STATUS` also selects the corresponding bucket. The two flags can be combined. Write active, in-progress, backlog or cancelled. Reading open yields active.
- `move PATH BUCKET` moves the file with its contents intact. An occupied name receives a numeric suffix. Protected tasks require desktop acceptance before archival unless cancelled.
- `complete PATH` sets done and archives the note. `reopen PATH` restores active and removes the two completion dates. Both accept `--day YYYY-MM-DD` for the Today logical day, defaulting to the UTC date. Use the desktop app to review and accept protected completions.

## Storage boundaries

- The editor splices top-level scalar fields and verifies the resulting mapping and body. Unsupported edit targets such as multiline values fail before publication. The input must be UTF-8 with valid YAML when a header is present.
- Writers hold a workspace advisory lock through revision verification and publication. The lock covers cooperating processes only. Files are replaced atomically, with separate steps for pending outbox state, the note, the bucket move and projections. Other editors may ignore the lock.
- For linked tasks, completion prepares a record, writes the note, marks the record ready and then moves the note. Reopening queues an operation only after a matching synced completion. No provider is contacted. If publication fails, inspect the current path, note and outbox before retrying.
- Monthly JSONL events and matching yesterday entries in existing desktop snapshots are best effort. The revision hash uses desktop field order and pretty JSON with a blank revision. Existing revision history and task logs are left intact.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked -- --test-threads=2
```

See [synthetic fixture sources](tests/README.md). Full-corpus validation requires an authorized isolated copy before migration.

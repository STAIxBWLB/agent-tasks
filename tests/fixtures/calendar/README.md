# Calendar reconciliation cases (issue #4, AC1)

Synthetic inputs and frozen expected action lists for `calendar sync --dry-run`. They contain no workspace records, real calendars or accounts. Expected results come from the documented contract in the Maru source tree at commit `6c66d26823f3139b99a7d4be9be34e6aebd096fa`, `src-tauri/src/calendar_sync.rs`: the header comment, `CalendarDestinations::resolve` and `is_destination`, `Ledger` (schema 1), `scan_notes` and `calendar_sync_run`. They were also checked against the decisions and design in issue #4.

## Layout

- `workspace.config.yaml` has the default write calendar (`team`), a second writable calendar (`other`) and two read-only calendars (`shared` and `primary`) in Asia/Seoul.
- `no-ledger.json`, `with-ledger.json` and `foreign-ledger.json` each contain `notes` (relative path to exact file bytes), an optional `ledger`, an empty `outbox`, and `expected`.
- `read-only.json` lists destination runs that must fail before planning.

`expected.actions` is ordered. Scan order is `tasks/` then `calendar/`, with sorted paths in each root. Ledger sweep deletes follow in event-id order. An absent `eventId` means none. Unchanged notes produce no action. `postState` requires zero writes: the ledger is absent or byte-identical, the outbox stays empty, notes stay byte-identical, and there are zero provider calls.

## Contract points exercised

- A note without `calendarEventId` is an `insert`.
- An event id unknown to the ledger is an `adopt` with no provider call, because the backref counts as ownership.
- A ledger payload that differs from the note is a `patch`.
- A ledger event no live timed note claims is a `delete`. That covers a deleted note, removed times and a `cancelled` status. The ledger rel path is used when no backref remains.
- A note whose `calendarId` is not the destination, given by key or id, is a `skipForeign` and is never touched. Remote events absent from both the notes and the ledger never appear.
- A read-only destination, given by key or id, and a missing `default_calendar` are rejected with zero writes.

## Bridge ownership

Bridge cases are not frozen here. They are tested inline in `tests/reconciliation.rs` (task #3). An event is bridge-owned only if all of the following hold:

- Its private `bridgeOwner` is `calendar-bridge-v1`.
- `bridgeSource` is an allowed source key.
- `bridgeOccurrence` is 64 lowercase hex characters.
- Its id equals `cb` + sha256(`<owner>:<source>:<occurrence>`).

An incomplete fetch plans no writes or deletes. A foreign event on a computed id is an error. Only owned events fully inside the horizon may be deleted.

## Intended differences from Maru 6c66d26

Issue #4 is stricter than Maru and takes precedence.

- Only the configured default calendar may be written, named by its key or its id. Maru's `resolve` also accepts an unconfigured literal id and other keys under `calendars`. Here both are rejected before planning with `calendar_destination_not_default` and zero writes (`read-only.json`).
- Maru does not plan a note whose start is only a date, and its sweep then deletes the event. Here the note is a `skipAllDay` and its synced event is held (issue #41).
- When several notes link one event, Maru gives it to the first path in scan order. Here the event is held and every path is named (issue #41).
- Maru's sweep deletes on the ledger entry's own `calendarId`, and patches go to the current destination without comparing the two. Here a ledger entry whose `calendarId` is not the default is never patched or deleted. It is reported as `skipForeign` with its event id, and the entry stays unchanged (`foreign-ledger.json`). The drain must not send a queued record whose `calendarId` is not the default. It keeps the record and reports it (tested in task #3).

# Calendar reconciliation cases (issue #4, AC1)

Synthetic inputs and frozen expected action lists for `calendar sync --dry-run`. They contain no workspace records, real calendars or accounts. Expected results come from the documented contract in the Maru source tree at commit `6c66d26823f3139b99a7d4be9be34e6aebd096fa`, `src-tauri/src/calendar_sync.rs`: the header comment, `CalendarDestinations::resolve` and `is_destination`, `Ledger` (schema 1), `scan_notes` and `calendar_sync_run`. They were also checked against the decisions and design in issue #4.

## Layout

- `workspace.config.yaml` has one write calendar (`team`) and two read-only calendars (`shared` and `primary`) in Asia/Seoul.
- `no-ledger.json` and `with-ledger.json` each contain `notes` (relative path to exact file bytes), an optional `ledger`, an empty `outbox`, and `expected`.
- `read-only.json` lists destination runs that must fail before planning.

`expected.actions` is ordered. Scan order is `tasks/` then `calendar/`, with sorted paths in each root. Ledger sweep deletes follow in event-id order. An absent `eventId` means none. Unchanged notes produce no action. `postState` requires zero writes: the ledger is absent or byte-identical, the outbox stays empty, notes stay byte-identical, and there are zero provider calls.

## Contract points exercised

- A note without `calendarEventId` is an `insert`.
- An event id unknown to the ledger is an `adopt` with no provider call, because the backref counts as ownership.
- A ledger payload that differs from the note is a `patch`.
- A ledger event no live timed note claims is a `delete`. That covers a deleted note, removed times and a `cancelled` status. The ledger rel path is used when no backref remains.
- A note whose `calendarId` is not the destination, given by key or id, is a `skipForeign` and is never touched. Remote events absent from both the notes and the ledger never appear.
- A read-only destination, given by key or id, and a missing `default_calendar` are rejected with zero writes.

## Unresolved, deliberately not encoded

- Bridge ownership: defined outside this contract in `work/_meta/scripts/calendar_bridge.py` at `3d1d507a85891bd032c3cc2c2a2857319ce54c2b` (`owned`, `event_id`, `plan_changes`). The rules are private `bridgeOwner=calendar-bridge-v1`, an allowed `bridgeSource`, a 64-hex lowercase `bridgeOccurrence`, a recomputed id and a complete horizon. The test is inline in `tests/reconciliation.rs` (task #3), not frozen here.
- Literal destination override: `resolve` accepts an unconfigured literal calendar id, while issue #4 says to write only to the configured default calendar. No case freezes either behavior.

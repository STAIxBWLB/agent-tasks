# Synthetic desktop contracts

All paths below refer to the Maru source tree at commit `6c66d26823f3139b99a7d4be9be34e6aebd096fa`. The fixtures are independently constructed examples of those contracts. They contain no workspace records. The integration suite uses temporary directories and a fixed clock for transition comparisons.

- `fixtures/active.md`, `fixtures/done.md` and inline CRLF, alias and nested-path cases
  - `src-tauri/src/today_lifecycle.rs` in completed_task_content, run_complete and run_reopen
  - `src-tauri/src/frontmatter/ops.rs` and `src-tauri/src/frontmatter/yaml.rs` for field placement and timestamp quoting
  - `src-tauri/src/tasks.rs` in parse_task_status, target_path_for_bucket and conflict_free_path
  - `src-tauri/src/document.rs` in revision_for for byte hashes
- `fixtures/today.json`, `fixtures/completed.json` and `fixtures/reopened.json`
  - `src-tauri/src/today.rs` in TodaySnapshot and YesterdayItem
  - `src-tauri/src/today_store.rs` in note_task_transition, canonical_json and persist_snapshot. The fixture clock stands in for the wall clock when setting generatedAt. This path updates matching yesterday items and leaves the separate revisions directory alone.
- `fixtures/events.jsonl`
  - `src/components/today/TodayExecute.tsx` in runTransition supplies displayTitle, taskId and the logical day
  - `src-tauri/src/today_lifecycle.rs` in run_complete and run_reopen and `src-tauri/src/today_store.rs` in append_task_event_for. JSON object order is immaterial.
- `fixtures/outbox.json`
  - `src-tauri/src/today_outbox.rs` in enqueue_record_in_transaction, set_record_status_in_transaction and has_synced_complete
  - Each array member represents one file. The test checks the generated id against the filename, then compares all remaining fields. It marks a synthetic completion synced locally to exercise reopening.
- `fixtures/tasks-log.md`
  - `src-tauri/src/tasks.rs` in read_tasks_log and parse_tasks_log_line, plus `src/components/tasks/TasksPane.tsx` and `src/components/tasks/TasksRunsPanel.tsx` for the sync and apply lines
  - All seven commands preserve structured entries, legacy lines with and without a leading dash, and blank lines byte for byte. An absent log stays absent. The desktop lifecycle writes events separately. New task log emission remains open.
- Inline protected tasks and policy records
  - `src-tauri/src/task_completion.rs` in policy, policy_path, guard_managed_task_write_with_permit and guard_managed_task_move. No desktop approval is simulated.
- Inline status, calendar and cancellation cases
  - `src-tauri/src/tasks.rs` in task_status_from_content, default_status_for_bucket_enum, update_task_details_in_transaction and update_task_details_does_not_move_calendar_when_status_is_unchanged. The CLI follows task details for cancellation. The separate run_cancel action in `src-tauri/src/today_lifecycle.rs` records a Today event.
- Inline execution claim
  - `src-tauri/src/task_execution_claims.rs` in valid_task_id, claim_path, guard_task_mutation and TaskMutationGuard::after_mutation. The CLI checks existence only. Tests cover refusal without parsing or changing the claim, including completion and reopening during replay. Existing receipts still settle locally without a second call.

## Offline reconciliation

- [Frozen sync previews](fixtures/calendar/README.md) cover the schema 1 ledger and destination selection in `src-tauri/src/calendar_sync.rs`. Time conversion and the one-hour default follow `src-tauri/src/today_calendar.rs`. The CLI suite materializes each case in a temporary directory and compares the entire file tree before and after each preview.
- The scanner follows `src-tauri/src/vault.rs` for ignore patterns in `.maruignore`, falling back to `.anchorignore`. As in `src-tauri/src/calendar_sync.rs`, an invalid note time zone falls back to the configured default and an absent, invalid or non-positive end defaults to one hour after the start. One intentional difference from Maru is that an invalid start on a visible live destination note stops the scan. Skipping that note could incorrectly schedule its ledger event for deletion.
- `reconciliation.rs` exercises the operations and states in `src-tauri/src/today_outbox.rs`. It races separate CLI processes behind the task writer lock, injects a partial failure and reconstructs the interval between provider commit and note publication. Assertions cover calls, IDs, ledger bindings, retained extensions and retry. The replay matrix varies task and calendar record order, saved IDs, receipts and note moves. It checks that receipts settle before new calls, that an unfinished insert blocks only inserts of its own kind, and that retry releases empty-ID interruptions and known failures. Unlinked saved IDs block new inserts in every unsynced state, while linked updates can run alongside inserts.
- Ledger cases compare preview with publication after loss of a backref, an edited move in both path orders and a move into an ignored location. Each case also queues an unrelated note.
- Under the narrowed issue #4, only ledger-owned events can be patched. This differs from the interrupted-insert fallback in `src-tauri/src/today_outbox.rs`. Tests require a matching fake receipt for local settlement, even with an exact event map match. Prepared operations stay held with or without a receipt. Tests distinguish an explicit release of unmarked `syncing` from uncertain writes and cover future and due retries.
- The missing-note cases check inserts and patches both with and without a parent directory. They compare preview and publication, verify the insert hold and restore the original path before draining. Only never-sent deletes can be superseded when the event is live again, and only in the offline fixture. Title fallback strips only the final file extension.
- Delete checks include ignored live calendar links at preview and drain. Cancelled and untimed links allow deletion. Unreadable or ambiguous ignored notes hold deletions while unrelated inserts proceed. Task tests distinguish a missing parent from an empty one, verify that only distinct explicit list IDs disambiguate a shared task ID across moves, and check that YAML merges cannot trigger an upsert.
- Before attaching a saved or receipted ID to an unlinked note, replay checks other notes, including ignored paths. Replacement-note tests compare complete fixture snapshots while held and confirm that restoring the original note needs no second call. Unreadable links hold binding while first inserts and already-linked updates proceed.
- Replay tests compare held record bytes, fake calls and final IDs across an insert collision, an invalid fake task and failures writing task or event links. A later delete must still settle. Later inserts of that kind wait until the binding succeeds. A receipt must allow the first binding to finish after repair without repeating its effect. Automatic recovery remains outside this suite under #10.
- The bridge contract is separate from Maru. The inline examples use the calendar-bridge-v1 ownership rules documented in the [fixture notes](fixtures/calendar/README.md). They cover normalized synthetic intervals, page continuity, a foreign collision and the deletion horizon. They exercise no account access or event extraction.

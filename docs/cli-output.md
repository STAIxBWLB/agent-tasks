# atask and CLI Output Standard v1

This file audits `atask` against [CLI Output Standard v1](https://github.com/STAIxBWLB/cli-output/blob/v0.1.4/docs/standard-v1.md) (agent-hub `docs/design/cli-output.md`). It records what conforms, what this change fixed and what stays different on purpose.

`atask` has no human report view. Each one-shot data command prints one JSON document on stdout. The `mcp` subcommand streams newline-delimited JSON-RPC responses. Most of the standard's report layout, color and marker rules therefore have nothing to apply to.

## Per-command audit

Columns: **stdout** = what a success prints; **exit** = success / failure / usage; **stderr** = diagnostics on success.

| Command | stdout | exit | stderr on success | Notes |
| --- | --- | --- | --- | --- |
| `list` | JSON array of rows | 0 / 1 / 2 | `skipping ...` lines for unreadable notes | View command: exits 0 when it can list, even with skipped notes |
| `show PATH` | JSON row | 0 / 1 / 2 | none | A missing note exits 1 on stderr |
| `create TITLE` | JSON row | 0 / 1 / 2 | none | |
| `update PATH` | JSON row | 0 / 1 / 2 | none | A stale revision exits 1 |
| `move PATH BUCKET` | JSON row | 0 / 1 / 2 | none | |
| `complete PATH` | JSON row | 0 / 1 / 2 | `warning: ...` when a Today projection or Google link could not be updated | The note is saved. The warning names the next step |
| `reopen PATH` | JSON row | 0 / 1 / 2 | same as `complete` | |
| `calendar sync --dry-run\|--simulate [--plan FINGERPRINT]` | JSON plan | 0 / 1 / 2 | none | One of the two flags is required. `calendar` in an action has the values it queues. `--plan` needs `--simulate` (exit 2 without it): if the plan no longer has that `fingerprint`, the command exits 1 and changes nothing. `moves` lists the tracked notes whose path changes in the ledger, and is absent when there are none. With `provider: gws`, `--simulate` exits 1 and changes nothing without `--plan` or while a record in the outbox is not `synced`. Otherwise it approves each record it queues for one call within an hour |
| `calendar bridge --dry-run` | JSON plan | 0 / 1 / 2 | none | |
| `google status` | JSON array | 0 / 1 / 2 | none | View command. `lastError` is shown in its present wording: one that an earlier version saved with the advice to retry has that advice replaced, while the record file keeps the saved text. On the fixture, a `simulated failure` of a record that `google retry` refuses shows the reason of that refusal. For a record with a `webHold` it says only that an error is recorded. `webHold` is null, or the reason why only the desktop app may finish the record |
| `google drain [--settle-only] [ID=INTENT...]` | JSON report (`synced`, `failed`, `held`, `discarded`) | 0 / 1 / 2 | none | Held and failed records are results, not a failed invocation. See differences. A name that matches no record exits 1 and changes nothing, and so does `provider: gws` without names. With `--settle-only` a record that needs a provider call is held instead, and with `provider: gws` also each one without a current approval. After a call with `provider: gws`, a `held` reason names no next step but `google drain --dry-run`. Only for a record whose file was gone after its call and could not be written back it names a section of `docs/live-run.md` instead, because no view shows that record. If the file is there but could not be read, the next command that reads the outbox is refused because of it, and names a section if the attempt of the call was saved beside it |
| `google drain --dry-run [--settle-only] [ID=INTENT...]` | JSON object (`dryRun`, `records`) | 0 / 1 / 2 | none | View command. Each record has `id`, `op`, `outcome`, `receipt` and `name`, and a `reason` when held. A `send` with a `reason` is held after its call. With `--settle-only` it shows that drain, which has no `send`. With `provider: gws` only a record with a current approval is a `send`: a task record or an update of an event that the ledger does not have, which `google approve` approves, or another insert or update or a delete of an event that a reviewed plan queued |
| `google retry ID` | `{"requeued": ID}` | 0 / 1 / 2 | none | A refusal exits 1 with the reason. With `provider: gws` it releases no record: see `google approve` |
| `google approve ID --intent HASH [--not-applied] [--new-item]` | `{"approved": ID, "name": "ID=INTENT"}` | 0 / 1 / 2 | none | Only with `provider: gws`. Allows one call for the record within an hour and makes none itself. A calendar record is refused unless it updates an event that the ledger does not have, no plan's approval is in the record, exactly one active timed note links that event and that note is at the `taskPath`. It takes no option, and `--not-applied` is refused for it. `--new-item` clears the saved task ID, so the name is a new one, and the record is a new insert from then on. For a task `upsert`, no call is made while the note names another list than when it was approved. A refusal exits 1 with the reason and changes nothing |
| `google confirm ID --intent HASH --remote-id ITEM` | `{"confirmed": ID, "remoteId": ITEM}` | 0 / 1 / 2 | none | Only with `provider: gws`. Saves a receipt for a task or calendar record and makes no provider call. A calendar record is refused while another calendar record has a receipt that is not settled, or a task record has one that cannot be read or matched. A refusal exits 1 with the reason and changes nothing |
| `google end ID --intent HASH [--not-applied]` | `{"ended": ID, "recordFile": PATH}` | 0 / 1 / 2 | none | Moves the record to `PATH` and makes no provider call. A refusal exits 1 with the reason and changes nothing |
| `manifest --json` | JSON manifest | 0 / - / 2 | none | Opens no workspace |
| `mcp` | One JSON-RPC response per request | 0 / 1 / 2 | Core warnings and skipped notes | Tool refusals set `isError` and leave the session open. EOF ends the session |
| `--help`, `help`, `-h`, `--version` | text | 0 | none | |

## Rule by rule

| Rule | Status |
| --- | --- |
| stdout carries the result, stderr the diagnostics | Conforms. Results are only on stdout. Errors, warnings and skipped notes are only on stderr |
| Exit 0 / 1 / 2 | Conforms. 0 on success, 1 for any failure or refusal, 2 for usage errors (clap). 75 is not used |
| View commands exit 0 with problems listed | Conforms for `list`, `google status` and `google drain --dry-run` |
| `--json` is one document with no ANSI escape | Conforms. The manifest probe returns one JSON document. Other data commands emit JSON by default, with one document per response for MCP |
| Error line `<tool>: <what failed>: <why>` | **Fixed here.** Before this change a failure printed Rust's `Error: ...` followed by a `Caused by:` block. Now it is one line, `atask: <message>: <cause>`, with exit 1 and nothing on stdout |
| Next step on failure | Conforms in wording. Messages already name the command or setting that fixes them (for example `Run atask show again`). They are part of the sentence rather than a separate `→` line |
| Help: one-line summary per command, within 80 columns | **Fixed here.** `list`, `show`, `create`, `update`, `move`, `complete`, `reopen` and the `calendar` and `google` subcommands had no summary. Long `calendar`/`google` text moved out of the overview into `help <command>`. Help lines now fit 80 columns, except the one noted below |
| Color policy, roles, markers, `--color`, `--ascii`, `NO_COLOR` | Not applicable. `atask` never emits color or glyphs, so `NO_COLOR=1` and `LANG=C` hold trivially |
| Layout grammar, summary line, progress | Not applicable. There is no human report and no long-running progress output |

## Intentional differences

1. **JSON is the only data output.** The desktop and agents parse stdout. `manifest` takes `--json` because Agent Suite's probe passes it. `mcp` reserves stdout for protocol messages and returns the CLI data as JSON text within each tool result.
2. **Warnings and skip lines keep their current prefix.** Today they read `warning: ...` and `skipping ...` without the `atask: ` prefix or a TTY marker. They come from `atask-core` (outside this change's scope), and each already names its cause and next step. Adding the prefix is a cheap follow-up in `crates/core/src/lib.rs` and `crates/core/src/today.rs`.
3. **No `✗` marker on a TTY error line.** The standard allows the plain `atask: ` form on a pipe, which is how agents and the desktop call `atask`. A TTY marker would add terminal detection for a human view the tool does not have.
4. **Usage errors use clap's format.** They print `error: ...`, the usage and `For more information, try '--help'.` rather than `Run 'atask help <command>' for details.`. They still exit 2 and print nothing on stdout. Replacing clap's renderer is not cheap.
5. **`google drain` exits 0 when records are held or failed.** It is an operation, not a check. The JSON report lists each held or failed record with its reason, and a non-zero exit would read as "nothing was attempted".
6. **One clap usage line exceeds 80 columns.** `atask move --help` prints an 81-character usage line. clap builds it from the argument names, and wrapping it needs clap's `wrap_help` feature, which adds a dependency.

## Checks

`tests/offline.rs` `output_follows_the_cli_output_standard` covers the following:

- JSON on stdout with no ESC byte for `list` and `show`.
- A failing `show` and a stale `complete` print exactly one `atask: ` line on stderr, exit 1 and print nothing on stdout.
- Usage errors exit 2 with nothing on stdout.
- Every command in the overview has a summary.
- Every help screen except `move` fits 80 columns.

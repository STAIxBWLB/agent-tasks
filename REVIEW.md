# Review instructions

Read by every reviewer of this repository, agent or human.

## Passes

Run these passes and tag every finding with its pass:

- Bugs: logic errors, broken edge cases, regressions. Error messages: a new or changed error, refusal or
  failure message a person or agent sees names the cause (what failed and why) and the next step (the
  command, setting or target that fixes it). When secrets, ids or paths must stay out, it names the cause
  class and how to check it. A message missing either is a finding; Important when it is the only signal
  of a blocked action (a CLI exit, a refused tool call), otherwise a nit.
- Security: injection, auth gaps, secrets or PII in logs and diffs.
- Compliance: the change matches the issue spec and the approved plan. Workflow changes
  (`.github/workflows/`) set timeouts and concurrency, and build each commit once.
- Instruction prose (changes to AGENTS.md, REVIEW.md, SKILL.md, or prompts): for each "do not X", would
  "do Y" alone keep the force and the boundary? Keep it for safety, permission, and contract
  boundaries. Does a new directive name the failure it prevents? Did rationale or history land in the
  agent doc instead of README.md? Nits unless runtime behavior changes.

## Findings

Each finding carries its pass, severity, evidence (`file:line` or a reproduction), and provenance:
introduced by this change, pre-existing, or indeterminate. Pre-existing findings go to a follow-up
issue instead of widening the change. Report what was reviewed and what was not reached.

## Re-review

Hand the reviewer the diff, the spec, and this file, and let it read the rest of the repo (AGENTS.md
included). Do not hand it fix-status claims, earlier dispositions, or do-not-reflag notes. Judge
recurrence by the violated invariant, not by wording.

## What Important means here

Reserve Important for findings that break behavior, leak data, or breach a policy.
Style and naming are nits.

## Cap the nits

Report at most 5 nits per review; summarize the rest as a count.

## Do not report

- Generated paths: `Cargo.lock`.
  Lockfiles are skipped for style only: a lockfile change without a matching manifest change stays
  in the Security pass.
- Anything the workflows in `.github/workflows/` of the reviewed head already enforce. With no
  workflow there, failures the local checks would catch stay reportable unless the PR shows their
  passing output.

## Feedback into AGENTS.md

When the same finding appears twice, the correction goes into `AGENTS.md` in the same PR.

---
name: tripline
description: Use when the user asks to choose, add or review Tripline locks.
version: "0.1.0"
---

# Tripline

Help the user decide what should require review and what should stay easy to change.

## Working contract

- Give advice by default. Add or change locks only when the user or an approved
  spec explicitly requests it. Respect existing locks.
- During unrelated work, don't scan for locks to add, pause for approval or
  expand the task. If you notice a concrete risk, you may mention it briefly
  in the final response. Finish the requested work first.
- Start from the user's decision, not the current implementation. If no lock
  would help, say so.

## Choose the boundary

1. State one change that needs review and one legitimate refactor that should
   still pass. Check the relevant tests, callers, docs and history for evidence
   and exceptions. Note any existing locks.
2. Trace the relevant input through to the observable outcome. Could a caller,
   decoder or helper change the outcome while the proposed item stays intact?
3. Prefer an existing regression test with an independent expectation. If none
   covers the decision, propose a focused test rather than freezing the call
   chain. Use `#[tripline::locked(reason = "...")]` above `#[test]`.
4. Use `#[tripline::locked_signature(reason = "...")]` for a function or method
   with a body when only the declaration needs review. Lock a whole item when
   its representation or implementation itself requires review.
5. Drop any candidate for which you can't name a distinct unwanted edit it
   catches. If it blocks the legitimate refactor, narrow it or explain the cost.

## Explain the trade-off

For each recommendation, point to the item, explain what the lock catches and
what stays editable. Write the reason as **what must stay true and why**.

For example: "I'd protect the test that sends an untyped error containing
'try again' through the decoder and checks that the client doesn't retry a
charge. Locking `is_retryable` alone misses a decoder that relabels the error.
Both functions can stay editable."

## Apply only when requested

Work within the approved scope without requiring a separate planning round.

- Follow the project's build instructions. Check the current diff and run the
  relevant tests first. Use the project's Tripline CLI and macro versions. For
  first adoption, add `tripline` to the consuming crate, as a dev-dependency if
  only tests use it.
- Add only agreed annotations and tests. Use `id` only for an unnamed item or to
  resolve a key collision. Format before previewing; the reason is protected too.
- Run `cargo tripline update` without keys to preview. Compare against the plan.
  Check the full diff of each item, not just its key. Only accept explicitly
  approved changes, using the exact keys from the preview, for example:
  `cargo tripline update client::untyped_error_stays_permanent --human-confirmed`.
  Leave unrelated changes pending. Never hand-edit `tripline.lock`.
- Review the diff, including the lockfile. Run the relevant tests and confirm
  the protected test actually ran. Check the relevant features and targets;
  pass Cargo options after `--` to Tripline. A compiled lock is not a test run.
- `cargo tripline verify HEAD` compares against the committed baseline. Expect a
  difference for uncommitted lock changes; don't commit just to make it pass.
  Report accepted keys, pending changes, checks run and any unverified paths.

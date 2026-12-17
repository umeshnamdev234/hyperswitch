# How Claude Code was used on this assignment

> **Reconstructed after the session.** This file did not exist while the work was done. The rules
> below were given to Claude as prompts during the session; they are written down here afterwards so
> reviewers can see the workflow. The full session is in `.claude/transcripts/`.

## Roles
- **The human** decided scope, approved every step before work started, reviewed every diff, and
  made every commit and push. Outward-facing actions (PRs, GitHub settings, package visibility) were
  done by the human. The exception: Claude re-ran failed GitHub Actions jobs twice, each time at
  the human's request.
- **Claude** read the code, wrote plans, specs, code, tests, scripts and docs, ran builds and
  tests, and reported results. Claude never committed: `.claude/settings.json` denies `git commit`,
  and the same rule was set in the user's settings during the session. One read-only helper agent
  (Explore) was used early on to map the routing code; its transcript is included.

## Workflow
1. **Spec first.** `SPEC.md` was written and reviewed before any code, then corrected when
   implementation or tests showed it was wrong.
2. **One step at a time.** For each step: Claude wrote a plan, the human approved or changed it,
   Claude implemented it, showed the complete diff and test results, and stopped. The human
   committed, then asked for the next step.
3. **Review before moving on.** The human asked for targeted reviews (for example: "what happens if
   the marker is set but the counter increment fails?") and decided between documenting and fixing.

## Rules given during the session
- Inspect the actual code before using a type or API; never invent behaviour or APIs. If information
  is missing, stop and say what is needed.
- Do not change existing routing behaviour when cost-aware routing is disabled; keep the existing
  retry mechanism unchanged; ranking failures must never fail a payment.
- Do not modify unrelated files; no new features or refactoring beyond the approved step.
- Return an error on integer overflow; never saturate silently.
- Do not commit. Do not claim something passed until it was run (for example: Docker verification
  only counted once the published image ran the demo successfully).
- Report blockers immediately instead of working around them.
- Explain in simple English.

## Local build notes (from Claude's working notes)
- Disk was limited: builds ran with `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
  CARGO_PROFILE_TEST_DEBUG=0` and a guard script that stopped cargo below 5 GB free.
- Router lib tests need `--features email` (upstream test-compile issue); 9 upstream router lib tests
  fail before and after this change.
- Running the router natively against the Docker stack: the debug binary needs
  `RUST_MIN_STACK=33554432`; admin calls use `Authorization: admin-api-key=...`.

## Where Claude's output was corrected
See the last section of `DECISIONS.md`.

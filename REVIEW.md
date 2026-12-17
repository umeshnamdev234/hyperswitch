# Final review: `feat/success-rate-store` vs Hyperswitch v1.131.0

Review of every change on this branch compared with upstream **v1.131.0** (`6eaaaa2f4`), done at
commit `8e288b805`. Design: [`SPEC.md`](SPEC.md). Trade-offs: [`DECISIONS.md`](DECISIONS.md).

**Result:** no bugs found in the routing logic, the Redis success-rate store or the error handling.
44 files changed at review time (29 new, 15 modified, 5 335 lines added, 6 removed), plus this file.
No accidental modifications.

---

## 1. What changed

### Our feature (new files)

| Files | What and why |
|---|---|
| `crates/cost_aware_routing/` (8 source + 7 test files) | Ranking engine as a separate crate with no I/O: fee table, success-rate floor, window and buckets, decision trace. 66 tests |
| `crates/router/src/core/payments/routing/cost_aware.rs` | Glue: copies amount, currency, BIN and card network from the routing input, reads stats, calls `rank`, logs the decision |
| `crates/router/src/core/payments/routing/cost_aware/stats.rs` | Redis success-rate store: status classification, count-once marker, bucketed counters, time-limited read (50 ms), background recording |
| `crates/router/src/core/payments/routing/tests/cost_aware.rs`, `cost_aware_stats.rs` | 46 router tests, using an in-memory stand-in for Redis |
| `scripts/cost_aware_demo.sh` | Demo with three scenarios; fails if a decision line, an expected connector or the Redis counters are missing |
| `docker-compose.cost-aware.yml` | Compose override: runs this branch's router image |
| `.github/workflows/cost-aware-image.yml` | Builds the router image (amd64 + arm64), checks it contains the feature, publishes it to GHCR |
| `SPEC.md`, `DECISIONS.md`, `REVIEW.md` | Design, decisions, this review |
| `.claude/settings.json`, `.claude/CLAUDE.md`, `.claude/scripts/clean_transcript.sh` | AI workflow files and the transcript cleanup script |

### Small edits to upstream files (all intentional)

| File | Change | Why |
|---|---|---|
| `crates/router/src/core/payments.rs` | +21 lines in `decide_connector` | The hook: re-rank after the eligibility filter |
| `crates/router/src/core/payments/operations/payment_response.rs` | +12 lines | Recording point 1: saves the previous status, records the change in the background |
| `crates/router/src/core/payments/retry.rs` | +19 lines | Recording point 2: a failed attempt that is retried on another connector |
| `crates/router/src/configs/settings.rs`, `validations.rs`, `secrets_transformers.rs` | New `[cost_aware_routing]` section, startup validation, pass-through | Configuration; off by default |
| `crates/router/src/core/payments/routing.rs`, `routing/tests.rs` | Module declarations | Wiring |
| `crates/router/Cargo.toml`, `Cargo.lock` | Adds the new crate | Dependency only; no other versions changed |
| `config/docker_compose.toml` | `[cost_aware_routing]` with `enabled = true` and demo fees | Demo configuration |
| `docker-compose.yml`, `docker-compose-development.yml` | Migration and seed fixes (`rustfmt`, `postgresql-client`, `payment_callback` seed, bash for the Superposition seed) | Upstream setup bug; the seed SQL uses `ON CONFLICT`, so re-running is safe |
| `Makefile`, `README.md` | Lines added only | Demo targets and docs; upstream targets and text unchanged |

**Accidental modifications: none.** Every changed line traces to the feature, its configuration, the
demo or the upstream setup fix. No upstream code was deleted; the only removed lines are the two
replaced compose commands.

---

## 2. Routing algorithm and Redis logic

Verified correct:
- **Integer math only.** Cost uses checked `u128` arithmetic with round-up. Success rates are
  compared by cross-multiplication (`success × 10 000 < floor × total`), so there is no float rounding.
- **The floor applies only after `min_samples` attempts.** Below-floor connectors move last, in their
  original order, and are never dropped.
- **Fee rules cannot tie.** Two different rules cannot both match one payment, and exact duplicates
  are rejected at startup.
- **Deterministic tie-break:** priced before unpriced, then cost, then known success rate, then
  original position.
- **Each attempt is counted once.** It is recorded only when its status first moves from
  "not counted" to "counted", plus a `SET NX` marker per profile and attempt. `total` is
  incremented before `success`, so `success > total` cannot happen.
- **Reads fail safe.** One multi-key read with a 50 ms limit. An error, timeout or wrong number of
  values gives cost-only ranking; a connector with invalid counts is left out on its own.
- **Redis Cluster works.** `redis_interface` uses individual GETs in cluster mode, so there is no
  cross-slot error.

## 3. Error handling, retries and connector order

- Every failure path returns the original order or "stats unavailable". No `unwrap`, `expect` or
  `panic` in production code. The one cast (`as u16` in `policy.rs`) is safe because the value is
  validated to be between 0.0 and 1.0 first.
- Recording runs in a background task, so it can never fail or slow a payment.
- The existing retry mechanism is unchanged. The re-ranked list is the retry order, with below-floor
  connectors as last resorts.
- In `retry.rs` the comment matches the code: `Ok(_)` returns early, and errors save `Failure`.

## 4. Tests

66 crate tests and 46 router tests, all passing.

| Kind | Covered |
|---|---|
| Happy path | Cheapest first; cost order; demo scenario end to end |
| Edge cases | Equal cost; known vs unknown rate; rate exactly at the floor; too few samples; unpriced connectors; zero amount; cost overflow; BIN rule specificity; window boundaries; time zero; largest timestamp; duplicate connectors; manual capture; pending then charged; other profiles |
| Failure modes | Every candidate below the floor; Redis read error or stall; marker, increment or read failure; negative counts; invalid config; disabled; explicit connector; non-card payment; malformed BIN; negative amount |
| Invariants | Output is always a permutation of the input; deterministic; no card number in the trace; all 29 attempt statuses classified |

**Gap:** the `retry.rs` recording point (a failed attempt retried on another connector) has no test
of the hook itself. The shared logic behind it is tested, but the demo does not trigger automatic
retries.

## 5. Security and performance

**Security:** no problems found.
- Only the 6-digit BIN and the card network are logged, never the card number; a test checks this.
- Redis keys are built from server-side IDs only.
- The image workflow uses minimal permissions and only `GITHUB_TOKEN`.
- Minor: GitHub actions are pinned by version tag, not by commit SHA.

**Performance:** acceptable.
- Each card payment with 2 or more connectors does one Redis read of `connectors × 15 × 2` keys and
  waits at most 50 ms.
- Each final attempt does 2–3 background Redis writes.
- Minor: the fee table is rebuilt from config on every payment.
- Minor: the count-once marker is one Redis key per attempt, kept for 16 minutes (about 1 million keys
  at 1 000 payments per second).

---

## 6. Remaining risks

Not covered elsewhere:
- **When enabled, cost order overrides the merchant's routing setup.** Priority rules, volume split,
  dynamic success-rate routing and the preferred connector all run before cost-aware ranking, and it
  re-orders their result. Only straight-through routing (an explicit connector) is respected. This is
  the design (re-order what routing allowed), but it is a real behaviour change for merchants who rely
  on those methods.
- **The stored routing approach does not mention cost-aware ranking.** The attempt still records the
  original routing method, so analytics will not show that cost changed the order.
- **8-digit BIN rules cannot match today.** The router passes a 6-digit BIN, so a fee rule with an
  8-digit `bin_prefix` passes validation but never applies.
- **Specificity weights:** a rule with a BIN prefix plus a card network outranks a rule with a longer
  BIN prefix alone, which is stricter than the code comment "among BIN prefixes the longer one wins".
- **`skipped_disabled`** is listed as an outcome in `SPEC.md` §5, but the router never logs it: when
  disabled, it returns before ranking.
- **`config/docker_compose.toml` turns the feature on** for anyone using that file (intentional for
  the demo).
- **Timing:** `make demo` took 404 s with only the router image pulled fresh and 172 s on a later run.
  It has not been timed on a machine with no images cached.

Already documented in `DECISIONS.md`:
- An attempt is lost if the marker is written but the `total` increment fails (future fix: one Lua
  script).
- Issuer declines count as connector failures.
- Debit routing may re-order after cost-aware ranking.
- No trace endpoint and no metrics.
- Demo fees are illustrative.

---

## 7. Pre-submission items

Both items found at review time (`8e288b805`) are resolved:

| Item | At review time | Resolution |
|---|---|---|
| Latest commits on GitHub | Not pushed: the remote branch was at `1fb53bf` | Pushed (`3e4e43cff`). The published image did not need a rebuild: nothing under `crates`, `config`, `Cargo.*` or `Dockerfile` changed after `1fb53bf` |
| `.claude/transcripts/` | Missing, although `.claude/CLAUDE.md` refers to it | Added: `session.jsonl` and `explore-subagent.jsonl`, cleaned with `.claude/scripts/clean_transcript.sh`; its scan and an independent search both find no personal values |

**Recommendation:** READY TO SUBMIT.

# DECISIONS

Cost-aware routing with a success-rate floor, on Hyperswitch v1.131.0. Full design: [`SPEC.md`](SPEC.md).

## What and where
- **Rule:** the first connector is the cheapest one whose success rate is unknown (fewer than
  `min_samples` attempts) or at least `min_success_rate`. Connectors below the floor go last.
- **Hook:** `decide_connector` (`core/payments.rs`), after the eligibility filter, so it only re-orders
  connectors the existing routing already allowed. Skipped for an explicit (straight-through)
  connector, non-card payments and fewer than two candidates.
- **Split:** the ranking is a pure crate (`crates/cost_aware_routing`: no I/O, no clock, 66 tests).
  The router glue (`routing/cost_aware.rs`, `cost_aware/stats.rs`) only maps inputs and talks to Redis.

## Decisions and trade-offs
| Decision | Why | Cost |
|---|---|---|
| Re-order, never drop | Below-floor connectors stay as last-resort retries; the output is always a permutation of the input (tested invariant) | A bad connector can still be tried after the others fail |
| Fees from config, not hard-coded | No `if currency == ...`; rules match on connector + currency / card network / BIN, most specific wins | No per-merchant fees or admin API |
| Integer cost math (`u128`, checked) | No float rounding; overflow is reported in the trace, not hidden | None |
| Floor only after `min_samples` | Two failures must not exile a connector | Slower reaction for low-volume profiles |
| Redis counters, 1-minute buckets over 15 minutes, per `profile_id + connector` | Reuses the router's Redis; one `MGET` per payment; keys expire on their own | Window moves in 1-minute steps |
| Stats read limited to 50 ms; any error gives cost-only ranking | Ranking must never fail or slow down a payment | Brief Redis trouble disables the floor |
| Recording is fire-and-forget, counted once per attempt (`SET NX` marker) and only on a not-counted to counted transition | Retries, webhooks and manual capture (`Authorized` then `Charged`) must not double count | See limitation 1 |
| One global `enabled` flag, off by default | Off means the connector order is untouched and Redis is never read | No per-profile switch |
| Demo uses a prebuilt GHCR image | Reviewers never compile Rust; `make demo` stays well under 10 minutes | Image must be rebuilt (about 65 min in CI) after code changes |

## Known limitations
1. **Lost attempt on partial write.** If the count-once marker is set but the `total` increment fails,
   that attempt is never counted (the marker blocks a retry). Tested and documented (SPEC 6.B.3).
   **Future fix:** one Lua script (marker + both counters) so the three writes are atomic.
2. **Declines count as connector failures.** A card declined by the issuer lowers the connector's
   rate. Fine for the demo; production would separate issuer declines from connector errors.
3. **Debit routing may re-order after us** (`perform_debit_routing` runs later).
4. **Not implemented:** the trace endpoint `GET /payments/{id}/routing-trace` and the metrics in
   SPEC 8. The decision is visible in the structured log line `cost_aware_routing: decision`, which
   carries the full trace JSON.
5. Fee numbers in the demo config are illustrative, not real PSP pricing.
6. **When enabled, cost order wins** over the profile's priority / volume-split rules and a preferred
   connector for the first attempt. There is one global switch, no per-profile one.

## What I'd do with another 4 hours
1. One Lua script for the three Redis writes (fixes limitation 1), and a per-profile `enabled` flag.
2. The trace endpoint: store each decision trace in Redis with a TTL, serve it at
   `GET /payments/{id}/routing-trace`; plus a Prometheus counter per connector and outcome.
3. Count only connector-side failures (timeouts, 5xx, connector errors), not issuer declines.
4. A k6 load test (100 RPS for 60 s) to measure the p99 cost of the Redis read on the payment path.

## Upstream issues found on the way
- `docker compose` migrations failed on a fresh setup (missing `rustfmt`/`postgresql-client`, missing
  `payment_callback` seed, Superposition seed needed bash); fixed in `docker-compose*.yml`.
- `cargo test -p router --lib` does not compile with default features (`analytics_report.rs` needs
  `email`); run with `--features email`. 9 upstream router lib tests fail locally, before and after this
  change (config `duplicate field`, webhook verification, timing).
- The `release` feature set lacks `dummy_connector`, `retry` and `olap`, so the image adds
  `common_default`. GitHub's 16 GB runners ran out of memory compiling `router` (fixed with swap), and
  parallel pushes to a new GHCR package hit `unknown blob` once (a rerun fixed it).
- The image has the `email` feature, which removes `/user/signup`, so upstream's `create-default-user`
  could not create the dashboard login (and still exits 0). The demo script creates it instead.

## Where Claude's output was corrected
- It first gave the wrong root cause for the `docker compose` migration failure; corrected on review.
- An invariant test exposed a contradiction in an early SPEC ranking rule; the SPEC was fixed.
- I rejected silent `saturating_add` (must error on overflow) and removed unused imports it added.
- Against the real router: wrong admin auth header, wrong demo numbers (0/5 instead of 1/5), and a
  CI plan that blamed disk when the runner was out of memory.

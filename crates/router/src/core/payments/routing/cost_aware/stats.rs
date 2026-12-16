//! Success-rate counters for cost-aware routing (SPEC 6.B).
//!
//! The logic is in [`record_attempt`] and [`read_snapshot`], generic over [`CounterBackend`], so
//! tests run the same code against an in-memory backend. [`RedisBackend`] maps each backend method
//! to one `redis_interface` call.
//!
//! Keys (the Redis connection adds the tenant prefix):
//! - `cost_routing:sr:seen:{profile_id}:{attempt_id}`: count-once marker (6.B.3)
//! - `cost_routing:sr:{profile_id}:{connector}:{bucket_start}:total` and `:success` (6.B.4)

use std::{collections::HashMap, time::Duration};

use common_enums::AttemptStatus;
use cost_aware_routing::{sum_buckets, ConnectorName, StatsSnapshot, Window};
use hyperswitch_domain_models::payments::payment_attempt::PaymentAttempt;
use redis_interface::{RedisConnectionWithContext, RedisKey, SetnxReply};
use router_env::logger;
use tracing_futures::Instrument;

use crate::{configs::settings::CostAwareRoutingConfig, routes::SessionState};

/// How a final attempt counts towards its connector's success rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    Success,
    Failure,
}

/// Classifies an attempt status (SPEC 6.B.1). `None` means the attempt is not counted, or not yet.
///
/// No catch-all arm: a status added to `AttemptStatus` must be classified here before it compiles.
pub fn attempt_outcome(status: AttemptStatus) -> Option<AttemptOutcome> {
    match status {
        AttemptStatus::Charged
        | AttemptStatus::Authorized
        | AttemptStatus::PartialCharged
        | AttemptStatus::PartiallyAuthorized
        | AttemptStatus::PartialChargedAndChargeable => Some(AttemptOutcome::Success),
        AttemptStatus::Failure | AttemptStatus::AuthorizationFailed => {
            Some(AttemptOutcome::Failure)
        }
        // Declined by Hyperswitch before any connector was called.
        AttemptStatus::RouterDeclined
        // 3DS failed: the cardholder, not the connector.
        | AttemptStatus::AuthenticationFailed
        // After routing: not part of choosing a connector.
        | AttemptStatus::CaptureFailed
        | AttemptStatus::VoidFailed
        // Not a final result of the routing decision.
        | AttemptStatus::Started
        | AttemptStatus::AuthenticationPending
        | AttemptStatus::AuthenticationSuccessful
        | AttemptStatus::Authorizing
        | AttemptStatus::CodInitiated
        | AttemptStatus::Voided
        | AttemptStatus::VoidedPostCharge
        | AttemptStatus::VoidInitiated
        | AttemptStatus::CaptureInitiated
        | AttemptStatus::AutoRefunded
        | AttemptStatus::Unresolved
        | AttemptStatus::Pending
        | AttemptStatus::PaymentMethodAwaited
        | AttemptStatus::ConfirmationAwaited
        | AttemptStatus::DeviceDataCollectionPending
        | AttemptStatus::IntegrityFailure
        | AttemptStatus::Expired
        | AttemptStatus::CaptureReview => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StatsError {
    #[error("stats backend: {0}")]
    Backend(String),
    #[error("ttl {0} s does not fit in i64")]
    TtlTooLarge(u64),
    #[error("invalid config: {0}")]
    Config(String),
}

/// The three storage operations the counters need (SPEC 3).
#[async_trait::async_trait]
pub trait CounterBackend: Send + Sync {
    /// Creates `key` with `ttl_secs` if it does not exist. `true` if this call created it.
    async fn set_if_absent(&self, key: &str, ttl_secs: u64) -> Result<bool, StatsError>;
    /// Adds 1 to `key`. A new key gets `ttl_secs`, set in the same atomic step.
    async fn increment(&self, key: &str, ttl_secs: u64) -> Result<(), StatsError>;
    /// Values of `keys`, in the same order. `None` for a missing key.
    async fn get_many(&self, keys: &[String]) -> Result<Vec<Option<i64>>, StatsError>;
}

pub struct RedisBackend(pub RedisConnectionWithContext);

fn ttl_i64(ttl_secs: u64) -> Result<i64, StatsError> {
    i64::try_from(ttl_secs).map_err(|_| StatsError::TtlTooLarge(ttl_secs))
}

fn backend_error(error: impl std::fmt::Debug) -> StatsError {
    StatsError::Backend(format!("{error:?}"))
}

#[async_trait::async_trait]
impl CounterBackend for RedisBackend {
    async fn set_if_absent(&self, key: &str, ttl_secs: u64) -> Result<bool, StatsError> {
        let reply = self
            .0
            .set_key_if_not_exists_with_expiry(
                &RedisKey::from(key),
                "1".to_string(),
                Some(ttl_i64(ttl_secs)?),
            )
            .await
            .map_err(backend_error)?;
        Ok(matches!(reply, SetnxReply::KeySet))
    }

    async fn increment(&self, key: &str, ttl_secs: u64) -> Result<(), StatsError> {
        self.0
            .increment_key_with_expiry(&RedisKey::from(key), ttl_i64(ttl_secs)?)
            .await
            .map(|_| ())
            .map_err(backend_error)
    }

    async fn get_many(&self, keys: &[String]) -> Result<Vec<Option<i64>>, StatsError> {
        let keys = keys.iter().map(RedisKey::from).collect::<Vec<_>>();
        self.0
            .get_multiple_keys::<i64>(&keys)
            .await
            .map_err(backend_error)
    }
}

pub fn seen_key(profile_id: &str, attempt_id: &str) -> String {
    format!("cost_routing:sr:seen:{profile_id}:{attempt_id}")
}

pub fn total_key(profile_id: &str, connector: &str, bucket_start: u64) -> String {
    format!("cost_routing:sr:{profile_id}:{connector}:{bucket_start}:total")
}

pub fn success_key(profile_id: &str, connector: &str, bucket_start: u64) -> String {
    format!("cost_routing:sr:{profile_id}:{connector}:{bucket_start}:success")
}

/// What [`record_attempt`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Counted(AttemptOutcome),
    /// The marker already existed: another flow counted this attempt before.
    AlreadyCounted,
    /// Nothing to count: disabled, not a not-counted → counted change, or the status does not
    /// count (yet). No marker was written.
    NotCounted,
}

/// The attempt to record.
#[derive(Debug, Clone, Copy)]
pub struct AttemptRecord<'a> {
    pub profile_id: &'a str,
    pub connector: &'a str,
    pub attempt_id: &'a str,
    pub status: AttemptStatus,
}

/// Counts a final attempt once (SPEC 6.B.3, 6.B.4).
///
/// The marker is written first; if that fails, nothing is counted (an undercount, never a double
/// count). `total` is incremented before `success`, so a failure in between can only undercount
/// successes, never leave `success > total`.
pub async fn record_attempt<B: CounterBackend>(
    backend: &B,
    window: &Window,
    attempt: AttemptRecord<'_>,
    now_unix_secs: u64,
) -> Result<Recorded, StatsError> {
    let Some(outcome) = attempt_outcome(attempt.status) else {
        return Ok(Recorded::NotCounted);
    };
    let ttl = window.ttl_secs();
    let first_time = backend
        .set_if_absent(&seen_key(attempt.profile_id, attempt.attempt_id), ttl)
        .await?;
    if !first_time {
        return Ok(Recorded::AlreadyCounted);
    }
    let bucket = window.bucket_start(now_unix_secs);
    backend
        .increment(
            &total_key(attempt.profile_id, attempt.connector, bucket),
            ttl,
        )
        .await?;
    if outcome == AttemptOutcome::Success {
        backend
            .increment(
                &success_key(attempt.profile_id, attempt.connector, bucket),
                ttl,
            )
            .await?;
    }
    Ok(Recorded::Counted(outcome))
}

/// `true` if the attempt moved from a not-counted status to a counted one (SPEC 6.B.3, check 1).
///
/// `Pending → Charged` is recorded; `Authorized → Charged` (manual capture) is not, because the
/// attempt was already counted when it became `Authorized`.
pub fn should_record(previous: AttemptStatus, current: AttemptStatus) -> bool {
    attempt_outcome(previous).is_none() && attempt_outcome(current).is_some()
}

/// Records `attempt` if cost-aware routing is enabled and its status change should be counted.
pub async fn record_transition<B: CounterBackend>(
    config: &CostAwareRoutingConfig,
    backend: &B,
    previous: AttemptStatus,
    attempt: AttemptRecord<'_>,
    now_unix_secs: u64,
) -> Result<Recorded, StatsError> {
    if !config.enabled || !should_record(previous, attempt.status) {
        return Ok(Recorded::NotCounted);
    }
    let window = Window::new(config.window_secs, config.bucket_secs)
        .map_err(|error| StatsError::Config(error.to_string()))?;
    record_attempt(backend, &window, attempt, now_unix_secs).await
}

/// Current Unix time from the replay-safe clock. `None` before 1970, which cannot happen.
pub fn now_unix_secs() -> Option<u64> {
    u64::try_from(common_utils::date_time::now_unix_timestamp()).ok()
}

/// Records the attempt's status change in a background task (SPEC 6.B.6).
///
/// Returns at once. Does nothing when disabled, when the change is not counted, or when the attempt
/// has no connector. A Redis error is logged and never reaches the payment.
pub fn spawn_record_transition(
    state: &SessionState,
    previous: AttemptStatus,
    attempt: &PaymentAttempt,
) {
    let config = &state.conf.cost_aware_routing;
    if !config.enabled || !should_record(previous, attempt.status) {
        return;
    }
    let Some(connector) = attempt.connector.clone() else {
        return;
    };
    let Some(now) = now_unix_secs() else {
        return;
    };
    let backend = match state.store.get_redis_conn() {
        Ok(connection) => RedisBackend(connection),
        Err(error) => {
            logger::warn!(error = ?error, "cost_aware_routing: no Redis connection to record attempt");
            return;
        }
    };
    let config = config.clone();
    let profile_id = attempt.profile_id.get_string_repr().to_owned();
    let attempt_id = attempt.attempt_id.clone();
    let status = attempt.status;
    tokio::spawn(
        async move {
            let record = AttemptRecord {
                profile_id: &profile_id,
                connector: &connector,
                attempt_id: &attempt_id,
                status,
            };
            match record_transition(&config, &backend, previous, record, now).await {
                Ok(recorded) => logger::debug!(
                    recorded = ?recorded,
                    connector = %connector,
                    "cost_aware_routing: attempt recorded"
                ),
                Err(error) => logger::warn!(
                    error = %error,
                    connector = %connector,
                    "cost_aware_routing: could not record attempt"
                ),
            }
        }
        .in_current_span(),
    );
}

/// Reads the window for `connectors` in one `get_many` call (SPEC 6.B.5).
///
/// Timeout or backend error: [`StatsSnapshot::Unavailable`]. A connector with a negative value or
/// invalid sums is left out of the snapshot, which the ranker treats as "no data".
pub async fn read_snapshot<B: CounterBackend>(
    backend: &B,
    window: &Window,
    profile_id: &str,
    connectors: &[ConnectorName],
    now_unix_secs: u64,
    timeout: Duration,
) -> StatsSnapshot {
    // The same connector can appear twice (two accounts); its counters are per connector.
    let mut unique: Vec<&ConnectorName> = Vec::with_capacity(connectors.len());
    for connector in connectors {
        if !unique.contains(&connector) {
            unique.push(connector);
        }
    }
    let buckets = window.bucket_starts(now_unix_secs);
    // Per connector, per bucket: total, then success.
    let keys = unique
        .iter()
        .flat_map(|connector| {
            buckets.iter().flat_map(move |bucket| {
                [
                    total_key(profile_id, connector.as_str(), *bucket),
                    success_key(profile_id, connector.as_str(), *bucket),
                ]
            })
        })
        .collect::<Vec<_>>();

    let values = match tokio::time::timeout(timeout, backend.get_many(&keys)).await {
        Ok(Ok(values)) if values.len() == keys.len() => values,
        Ok(Ok(values)) => {
            logger::error!(
                expected = keys.len(),
                received = values.len(),
                "cost_aware_routing: stats read returned the wrong number of values"
            );
            return StatsSnapshot::Unavailable;
        }
        Ok(Err(error)) => {
            logger::warn!(error = %error, "cost_aware_routing: stats read failed");
            return StatsSnapshot::Unavailable;
        }
        Err(_elapsed) => {
            logger::warn!(
                timeout_ms = timeout.as_millis(),
                "cost_aware_routing: stats read timed out"
            );
            return StatsSnapshot::Unavailable;
        }
    };

    let per_connector = buckets.len() * 2;
    let mut stats = HashMap::with_capacity(unique.len());
    if per_connector == 0 {
        return StatsSnapshot::Available(stats);
    }
    for (connector, chunk) in unique.into_iter().zip(values.chunks(per_connector)) {
        match connector_stats(chunk) {
            Some(connector_stats) => {
                stats.insert(connector.clone(), connector_stats);
            }
            None => logger::warn!(
                connector = %connector,
                "cost_aware_routing: invalid success-rate counts, connector left out"
            ),
        }
    }
    StatsSnapshot::Available(stats)
}

/// Sums one connector's `[total, success, total, success, ...]` values. `None` if invalid.
fn connector_stats(chunk: &[Option<i64>]) -> Option<cost_aware_routing::SuccessStats> {
    let count = |value: &Option<i64>| u64::try_from(value.unwrap_or(0)).ok();
    let pairs = chunk
        .chunks(2)
        .map(|pair| match pair {
            [total, success] => Some((count(success)?, count(total)?)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    sum_buckets(pairs).ok()
}

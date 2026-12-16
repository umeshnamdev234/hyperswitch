#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

//! Success-rate store (`routing::cost_aware::stats`), run against an in-memory `CounterBackend`.
//! The functions under test are the ones the router calls; only the storage is replaced.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use api_models::routing::{RoutableChoiceKind, RoutableConnectorChoice};
use common_enums::{AttemptStatus, CardNetwork, Currency, PaymentMethod};
use common_utils::types::MinorUnit;
use cost_aware_routing::{ConnectorName, FeeRuleConfig, StatsSnapshot, SuccessStats, Window};
use euclid::enums::RoutableConnectors;

use crate::{
    configs::settings::CostAwareRoutingConfig,
    core::payments::routing::cost_aware::{
        load_stats, rerank,
        stats::{
            attempt_outcome, read_snapshot, record_attempt, record_transition, seen_key,
            should_record, success_key, total_key, AttemptOutcome, AttemptRecord, CounterBackend,
            Recorded, StatsError,
        },
        RankingInputs,
    },
};

/// A Unix time that starts a minute (`% 60 == 0`).
const NOW: u64 = 1_700_000_040;
const TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Default)]
struct State {
    values: HashMap<String, i64>,
    ttls: HashMap<String, u64>,
    get_many_calls: usize,
}

/// In-memory backend. Each `fail_*` makes that operation return an error.
#[derive(Default)]
struct MemoryBackend {
    state: Mutex<State>,
    fail_set_if_absent: bool,
    /// Keys ending with this suffix fail to increment.
    fail_increment_suffix: Option<&'static str>,
    fail_get_many: bool,
    stall_get_many: bool,
}

impl MemoryBackend {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("lock")
    }

    fn value(&self, key: &str) -> Option<i64> {
        self.state().values.get(key).copied()
    }

    fn set(&self, key: String, value: i64) {
        self.state().values.insert(key, value);
    }
}

#[async_trait::async_trait]
impl CounterBackend for MemoryBackend {
    async fn set_if_absent(&self, key: &str, ttl_secs: u64) -> Result<bool, StatsError> {
        if self.fail_set_if_absent {
            return Err(StatsError::Backend("set_if_absent failed".into()));
        }
        let mut state = self.state();
        if state.values.contains_key(key) {
            return Ok(false);
        }
        state.values.insert(key.to_string(), 1);
        state.ttls.insert(key.to_string(), ttl_secs);
        Ok(true)
    }

    async fn increment(&self, key: &str, ttl_secs: u64) -> Result<(), StatsError> {
        if self
            .fail_increment_suffix
            .is_some_and(|suffix| key.ends_with(suffix))
        {
            return Err(StatsError::Backend("increment failed".into()));
        }
        let mut state = self.state();
        if !state.values.contains_key(key) {
            state.ttls.insert(key.to_string(), ttl_secs);
        }
        *state.values.entry(key.to_string()).or_insert(0) += 1;
        Ok(())
    }

    async fn get_many(&self, keys: &[String]) -> Result<Vec<Option<i64>>, StatsError> {
        self.state().get_many_calls += 1;
        if self.stall_get_many {
            std::future::pending::<()>().await;
        }
        if self.fail_get_many {
            return Err(StatsError::Backend("get_many failed".into()));
        }
        let state = self.state();
        Ok(keys
            .iter()
            .map(|key| state.values.get(key).copied())
            .collect())
    }
}

fn window() -> Window {
    Window::new(900, 60).unwrap()
}

fn name(value: &str) -> ConnectorName {
    ConnectorName::new(value).unwrap()
}

fn attempt<'a>(
    profile_id: &'a str,
    connector: &'a str,
    attempt_id: &'a str,
    status: AttemptStatus,
) -> AttemptRecord<'a> {
    AttemptRecord {
        profile_id,
        connector,
        attempt_id,
        status,
    }
}

async fn record(backend: &MemoryBackend, connector: &str, attempt_id: &str, status: AttemptStatus) {
    record_attempt(
        backend,
        &window(),
        attempt("pro_1", connector, attempt_id, status),
        NOW,
    )
    .await
    .unwrap();
}

async fn read(backend: &MemoryBackend, connectors: &[&str]) -> StatsSnapshot {
    let connectors = connectors.iter().map(|c| name(c)).collect::<Vec<_>>();
    read_snapshot(backend, &window(), "pro_1", &connectors, NOW, TIMEOUT).await
}

fn counts(snapshot: &StatsSnapshot, connector: &str) -> Option<(u64, u64)> {
    match snapshot {
        StatsSnapshot::Available(map) => map
            .get(&name(connector))
            .map(|stats: &SuccessStats| (stats.success(), stats.total())),
        StatsSnapshot::Unavailable => panic!("expected Available, got Unavailable"),
    }
}

// ---------- status classification (SPEC 6.B.1) ----------

/// The SPEC 6.B.1 table, one row per `AttemptStatus` (29). A status added later fails to compile
/// in `attempt_outcome` (no catch-all arm) until it is classified there and added here.
#[test]
fn every_attempt_status_is_classified_as_specified() {
    use AttemptOutcome::{Failure, Success};
    use AttemptStatus as S;
    let table = [
        (S::Charged, Some(Success)),
        (S::Authorized, Some(Success)),
        (S::PartialCharged, Some(Success)),
        (S::PartiallyAuthorized, Some(Success)),
        (S::PartialChargedAndChargeable, Some(Success)),
        (S::Failure, Some(Failure)),
        (S::AuthorizationFailed, Some(Failure)),
        (S::RouterDeclined, None),
        (S::AuthenticationFailed, None),
        (S::CaptureFailed, None),
        (S::VoidFailed, None),
        (S::Started, None),
        (S::AuthenticationPending, None),
        (S::AuthenticationSuccessful, None),
        (S::Authorizing, None),
        (S::CodInitiated, None),
        (S::Voided, None),
        (S::VoidedPostCharge, None),
        (S::VoidInitiated, None),
        (S::CaptureInitiated, None),
        (S::AutoRefunded, None),
        (S::Unresolved, None),
        (S::Pending, None),
        (S::PaymentMethodAwaited, None),
        (S::ConfirmationAwaited, None),
        (S::DeviceDataCollectionPending, None),
        (S::IntegrityFailure, None),
        (S::Expired, None),
        (S::CaptureReview, None),
    ];
    assert_eq!(table.len(), 29);
    for (status, expected) in table {
        assert_eq!(attempt_outcome(status), expected, "{status:?}");
    }
}

// ---------- recording (SPEC 6.B.3, 6.B.4) ----------

#[tokio::test]
async fn success_increments_total_and_success_with_window_ttl() {
    let backend = MemoryBackend::default();
    record(&backend, "stripe_test", "pay_1_1", AttemptStatus::Charged).await;

    let total = total_key("pro_1", "stripe_test", NOW);
    let success = success_key("pro_1", "stripe_test", NOW);
    assert_eq!(backend.value(&total), Some(1));
    assert_eq!(backend.value(&success), Some(1));
    assert_eq!(backend.state().ttls.get(&total), Some(&960));
    assert_eq!(backend.state().ttls.get(&success), Some(&960));
    assert_eq!(
        backend.state().ttls.get(&seen_key("pro_1", "pay_1_1")),
        Some(&960)
    );
}

#[tokio::test]
async fn failure_increments_total_only() {
    let backend = MemoryBackend::default();
    record(&backend, "stripe_test", "pay_1_1", AttemptStatus::Failure).await;
    assert_eq!(
        backend.value(&total_key("pro_1", "stripe_test", NOW)),
        Some(1)
    );
    assert_eq!(
        backend.value(&success_key("pro_1", "stripe_test", NOW)),
        None
    );
}

#[tokio::test]
async fn recorded_attempts_read_back_as_success_rate() {
    let backend = MemoryBackend::default();
    for i in 0..20 {
        let status = if i < 18 {
            AttemptStatus::Charged
        } else {
            AttemptStatus::Failure
        };
        record(&backend, "stripe_test", &format!("pay_{i}_1"), status).await;
    }
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((18, 20))
    );
}

#[tokio::test]
async fn same_attempt_is_counted_once() {
    let backend = MemoryBackend::default();
    let first = record_attempt(
        &backend,
        &window(),
        attempt("pro_1", "stripe_test", "pay_1_1", AttemptStatus::Authorized),
        NOW,
    )
    .await
    .unwrap();
    // A later capture moves the same attempt to Charged.
    let second = record_attempt(
        &backend,
        &window(),
        attempt("pro_1", "stripe_test", "pay_1_1", AttemptStatus::Charged),
        NOW + 5,
    )
    .await
    .unwrap();
    assert_eq!(first, Recorded::Counted(AttemptOutcome::Success));
    assert_eq!(second, Recorded::AlreadyCounted);
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((1, 1))
    );
}

#[tokio::test]
async fn same_attempt_id_in_another_profile_is_counted_separately() {
    let backend = MemoryBackend::default();
    for profile in ["pro_1", "pro_2"] {
        let recorded = record_attempt(
            &backend,
            &window(),
            attempt(profile, "stripe_test", "pay_1_1", AttemptStatus::Charged),
            NOW,
        )
        .await
        .unwrap();
        assert_eq!(recorded, Recorded::Counted(AttemptOutcome::Success));
    }
}

#[tokio::test]
async fn pending_writes_nothing_and_is_counted_when_it_becomes_final() {
    let backend = MemoryBackend::default();
    let pending = record_attempt(
        &backend,
        &window(),
        attempt("pro_1", "stripe_test", "pay_1_1", AttemptStatus::Pending),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(pending, Recorded::NotCounted);
    assert!(backend.state().values.is_empty(), "no marker, no counters");

    record(&backend, "stripe_test", "pay_1_1", AttemptStatus::Charged).await;
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((1, 1))
    );
}

#[tokio::test]
async fn marker_failure_counts_nothing() {
    let backend = MemoryBackend {
        fail_set_if_absent: true,
        ..Default::default()
    };
    let result = record_attempt(
        &backend,
        &window(),
        attempt("pro_1", "stripe_test", "pay_1_1", AttemptStatus::Charged),
        NOW,
    )
    .await;
    assert!(result.is_err());
    assert!(backend.state().values.is_empty());
}

#[tokio::test]
async fn failed_success_increment_undercounts_and_never_leaves_success_above_total() {
    let backend = MemoryBackend {
        fail_increment_suffix: Some(":success"),
        ..Default::default()
    };
    let result = record_attempt(
        &backend,
        &window(),
        attempt("pro_1", "stripe_test", "pay_1_1", AttemptStatus::Charged),
        NOW,
    )
    .await;
    assert!(result.is_err());
    assert_eq!(
        backend.value(&total_key("pro_1", "stripe_test", NOW)),
        Some(1)
    );
    assert_eq!(
        backend.value(&success_key("pro_1", "stripe_test", NOW)),
        None
    );
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((0, 1))
    );
}

/// SPEC 6.B.3 failure case: the marker is created, then the `total` increment fails. The marker
/// stays, so a later flow for the same attempt is told "already counted" and the attempt is never
/// counted. Accepted undercount; this test pins it so a change is a deliberate decision.
#[tokio::test]
async fn marker_set_but_total_increment_failed_loses_the_attempt_permanently() {
    let mut backend = MemoryBackend {
        fail_increment_suffix: Some(":total"),
        ..Default::default()
    };
    let charged = attempt("pro_1", "stripe_test", "pay_1_1", AttemptStatus::Charged);

    let first = record_attempt(&backend, &window(), charged, NOW).await;
    assert!(first.is_err());
    assert!(
        backend.value(&seen_key("pro_1", "pay_1_1")).is_some(),
        "marker left behind"
    );
    assert_eq!(backend.value(&total_key("pro_1", "stripe_test", NOW)), None);
    assert_eq!(
        backend.value(&success_key("pro_1", "stripe_test", NOW)),
        None
    );

    // Redis is healthy again and a later flow (psync) records the same attempt.
    backend.fail_increment_suffix = None;
    let second = record_attempt(&backend, &window(), charged, NOW + 5)
        .await
        .unwrap();
    assert_eq!(second, Recorded::AlreadyCounted);
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((0, 0))
    );
}

// ---------- reading the window (SPEC 6.B.5) ----------

#[tokio::test]
async fn buckets_in_the_window_are_summed_and_older_ones_ignored() {
    let backend = MemoryBackend::default();
    for (age, success, total) in [(0, 5, 5), (14, 3, 5), (15, 0, 100)] {
        let bucket = NOW - age * 60;
        backend.set(total_key("pro_1", "stripe_test", bucket), total);
        backend.set(success_key("pro_1", "stripe_test", bucket), success);
    }
    // Bucket 15 (exactly 900 s ago) is outside the window.
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((8, 10))
    );
}

#[tokio::test]
async fn all_connectors_are_read_in_one_call() {
    let backend = MemoryBackend::default();
    record(&backend, "stripe_test", "pay_1_1", AttemptStatus::Charged).await;
    record(&backend, "adyen_test", "pay_2_1", AttemptStatus::Failure).await;

    let snapshot = read(&backend, &["stripe_test", "adyen_test", "checkout_test"]).await;
    assert_eq!(backend.state().get_many_calls, 1);
    assert_eq!(counts(&snapshot, "stripe_test"), Some((1, 1)));
    assert_eq!(counts(&snapshot, "adyen_test"), Some((0, 1)));
    assert_eq!(counts(&snapshot, "checkout_test"), Some((0, 0)));
}

#[tokio::test]
async fn duplicate_connectors_are_read_once() {
    let backend = MemoryBackend::default();
    record(&backend, "stripe_test", "pay_1_1", AttemptStatus::Charged).await;
    let snapshot = read(&backend, &["stripe_test", "stripe_test"]).await;
    assert_eq!(counts(&snapshot, "stripe_test"), Some((1, 1)));
}

#[tokio::test]
async fn read_error_gives_unavailable() {
    let backend = MemoryBackend {
        fail_get_many: true,
        ..Default::default()
    };
    assert!(matches!(
        read(&backend, &["stripe_test"]).await,
        StatsSnapshot::Unavailable
    ));
}

#[tokio::test]
async fn stalled_read_times_out_and_gives_unavailable() {
    let backend = MemoryBackend {
        stall_get_many: true,
        ..Default::default()
    };
    assert!(matches!(
        read(&backend, &["stripe_test"]).await,
        StatsSnapshot::Unavailable
    ));
}

#[tokio::test]
async fn negative_value_drops_only_that_connector() {
    let backend = MemoryBackend::default();
    backend.set(total_key("pro_1", "stripe_test", NOW), -1);
    record(&backend, "adyen_test", "pay_2_1", AttemptStatus::Charged).await;

    let snapshot = read(&backend, &["stripe_test", "adyen_test"]).await;
    assert_eq!(counts(&snapshot, "stripe_test"), None);
    assert_eq!(counts(&snapshot, "adyen_test"), Some((1, 1)));
}

#[tokio::test]
async fn success_above_total_drops_only_that_connector() {
    let backend = MemoryBackend::default();
    backend.set(total_key("pro_1", "stripe_test", NOW), 1);
    backend.set(success_key("pro_1", "stripe_test", NOW), 5);
    record(&backend, "adyen_test", "pay_2_1", AttemptStatus::Charged).await;

    let snapshot = read(&backend, &["stripe_test", "adyen_test"]).await;
    assert_eq!(counts(&snapshot, "stripe_test"), None);
    assert_eq!(counts(&snapshot, "adyen_test"), Some((1, 1)));
}

#[tokio::test]
async fn other_profiles_are_not_read() {
    let backend = MemoryBackend::default();
    record_attempt(
        &backend,
        &window(),
        attempt("pro_2", "stripe_test", "pay_1_1", AttemptStatus::Failure),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((0, 0))
    );
}

// ---------- configuration ----------

#[test]
fn default_config_is_valid_and_matches_spec() {
    let config = CostAwareRoutingConfig::default();
    assert_eq!(
        (
            config.window_secs,
            config.bucket_secs,
            config.stats_read_timeout_ms
        ),
        (900, 60, 50)
    );
    config.validate().expect("defaults are valid");
}

#[test]
fn window_that_is_not_a_multiple_of_the_bucket_is_rejected() {
    let config = CostAwareRoutingConfig {
        bucket_secs: 70,
        ..Default::default()
    };
    let error = config.validate().expect_err("900 / 70 must be rejected");
    assert!(error.to_string().contains("bucket_secs 70"), "{error}");
}

#[test]
fn zero_or_too_long_read_timeout_is_rejected() {
    for timeout in [0, 1001] {
        let config = CostAwareRoutingConfig {
            stats_read_timeout_ms: timeout,
            ..Default::default()
        };
        assert!(config.validate().is_err(), "timeout {timeout}");
    }
}

// ---------- step 4: status transitions (SPEC 6.B.3, check 1) ----------

#[test]
fn only_a_not_counted_to_counted_change_is_recorded() {
    use AttemptStatus as S;
    let table = [
        (S::Pending, S::Charged, true),               // psync finds the result
        (S::Started, S::Failure, true),               // authorize fails
        (S::Authorizing, S::Authorized, true),        // authorize succeeds (manual capture)
        (S::AuthenticationPending, S::Charged, true), // after 3DS
        (S::Authorized, S::Charged, false),           // manual capture: already counted
        (S::Charged, S::Charged, false),              // psync of a finished payment
        (S::Pending, S::Pending, false),              // still not final
        (S::Charged, S::Failure, false),              // already counted
        (S::Started, S::CaptureFailed, false),        // not a counted status
    ];
    for (previous, current, expected) in table {
        assert_eq!(
            should_record(previous, current),
            expected,
            "{previous:?} -> {current:?}"
        );
    }
}

fn enabled_config() -> CostAwareRoutingConfig {
    let rule = |connector: &str, fixed_minor, bps| FeeRuleConfig {
        connector: connector.to_string(),
        currency: None,
        card_network: None,
        bin_prefix: None,
        fixed_minor,
        bps,
    };
    CostAwareRoutingConfig {
        enabled: true,
        // stripe_test 30 + 2.90% = 320, adyen_test 10 + 2.50% = 260 on 100.00; checkout_test unpriced.
        fees: vec![rule("stripe_test", 30, 290), rule("adyen_test", 10, 250)],
        ..Default::default()
    }
}

async fn transition(
    config: &CostAwareRoutingConfig,
    backend: &MemoryBackend,
    previous: AttemptStatus,
    current: AttemptStatus,
    attempt_id: &str,
) -> Recorded {
    record_transition(
        config,
        backend,
        previous,
        attempt("pro_1", "stripe_test", attempt_id, current),
        NOW,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn manual_capture_is_not_counted_again_even_after_the_marker_expired() {
    let config = enabled_config();
    let backend = MemoryBackend::default();
    let authorized = transition(
        &config,
        &backend,
        AttemptStatus::Authorizing,
        AttemptStatus::Authorized,
        "pay_1_1",
    )
    .await;
    assert_eq!(authorized, Recorded::Counted(AttemptOutcome::Success));

    // Two hours later the marker has expired.
    backend.state().values.remove(&seen_key("pro_1", "pay_1_1"));
    let captured = transition(
        &config,
        &backend,
        AttemptStatus::Authorized,
        AttemptStatus::Charged,
        "pay_1_1",
    )
    .await;

    assert_eq!(captured, Recorded::NotCounted);
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((1, 1))
    );
}

#[tokio::test]
async fn pending_then_psync_charged_is_counted_once() {
    let config = enabled_config();
    let backend = MemoryBackend::default();
    let pending = transition(
        &config,
        &backend,
        AttemptStatus::Started,
        AttemptStatus::Pending,
        "pay_1_1",
    )
    .await;
    let charged = transition(
        &config,
        &backend,
        AttemptStatus::Pending,
        AttemptStatus::Charged,
        "pay_1_1",
    )
    .await;
    let synced_again = transition(
        &config,
        &backend,
        AttemptStatus::Charged,
        AttemptStatus::Charged,
        "pay_1_1",
    )
    .await;

    assert_eq!(pending, Recorded::NotCounted);
    assert_eq!(charged, Recorded::Counted(AttemptOutcome::Success));
    assert_eq!(synced_again, Recorded::NotCounted);
    assert_eq!(
        counts(&read(&backend, &["stripe_test"]).await, "stripe_test"),
        Some((1, 1))
    );
}

#[tokio::test]
async fn disabled_records_nothing() {
    let config = CostAwareRoutingConfig {
        enabled: false,
        ..enabled_config()
    };
    let backend = MemoryBackend::default();
    let recorded = transition(
        &config,
        &backend,
        AttemptStatus::Started,
        AttemptStatus::Charged,
        "pay_1_1",
    )
    .await;
    assert_eq!(recorded, Recorded::NotCounted);
    assert!(backend.state().values.is_empty());
}

// ---------- step 4: stats feed the ranking ----------

fn choice(connector: RoutableConnectors) -> RoutableConnectorChoice {
    RoutableConnectorChoice {
        choice_kind: RoutableChoiceKind::FullStruct,
        connector,
        merchant_connector_id: None,
    }
}

/// stripe_test, adyen_test, checkout_test, as routing would produce them.
fn eligible() -> Vec<RoutableConnectorChoice> {
    vec![
        choice(RoutableConnectors::DummyConnector4),
        choice(RoutableConnectors::DummyConnector5),
        choice(RoutableConnectors::DummyConnector6),
    ]
}

fn card_payment() -> RankingInputs {
    RankingInputs {
        amount: MinorUnit::new(10_000),
        currency: Currency::USD,
        payment_method: Some(PaymentMethod::Card),
        card_bin: Some("424242".to_string()),
        card_network: Some(CardNetwork::Visa),
    }
}

fn order(list: &[RoutableConnectorChoice]) -> Vec<String> {
    list.iter()
        .map(|choice| choice.connector.to_string())
        .collect()
}

async fn record_many(backend: &MemoryBackend, connector: &str, success: usize, failure: usize) {
    for i in 0..success + failure {
        let status = if i < success {
            AttemptStatus::Charged
        } else {
            AttemptStatus::Failure
        };
        record(backend, connector, &format!("{connector}_{i}"), status).await;
    }
}

async fn ranked(
    config: &CostAwareRoutingConfig,
    backend: &MemoryBackend,
    inputs: &RankingInputs,
    is_explicit: bool,
) -> Vec<String> {
    let stats = load_stats(
        config,
        backend,
        "pro_1",
        &eligible(),
        inputs,
        is_explicit,
        NOW,
    )
    .await;
    order(&rerank(config, eligible(), inputs, is_explicit, &stats))
}

#[tokio::test]
async fn cheapest_connector_below_the_floor_moves_to_the_end() {
    let config = enabled_config();
    let backend = MemoryBackend::default();
    record_many(&backend, "adyen_test", 3, 17).await; // 15%, below the 80% floor
    record_many(&backend, "stripe_test", 20, 0).await;

    assert_eq!(
        ranked(&config, &backend, &card_payment(), false).await,
        vec!["stripe_test", "checkout_test", "adyen_test"]
    );
}

#[tokio::test]
async fn too_few_samples_keep_the_cost_order() {
    let config = enabled_config();
    let backend = MemoryBackend::default();
    record_many(&backend, "adyen_test", 0, 19).await; // 19 < min_samples 20

    assert_eq!(
        ranked(&config, &backend, &card_payment(), false).await,
        vec!["adyen_test", "stripe_test", "checkout_test"]
    );
}

#[tokio::test]
async fn stats_read_failure_gives_cost_only_order() {
    let config = enabled_config();
    let backend = MemoryBackend {
        fail_get_many: true,
        ..Default::default()
    };
    record_many(&backend, "adyen_test", 3, 17).await;

    assert_eq!(
        ranked(&config, &backend, &card_payment(), false).await,
        vec!["adyen_test", "stripe_test", "checkout_test"]
    );
}

#[tokio::test]
async fn stats_are_not_read_when_ranking_will_not_use_them() {
    let backend = MemoryBackend::default();
    let disabled = CostAwareRoutingConfig {
        enabled: false,
        ..enabled_config()
    };
    let wallet = RankingInputs {
        payment_method: Some(PaymentMethod::Wallet),
        ..card_payment()
    };
    let single = vec![choice(RoutableConnectors::DummyConnector4)];

    let skipped = [
        load_stats(
            &disabled,
            &backend,
            "pro_1",
            &eligible(),
            &card_payment(),
            false,
            NOW,
        )
        .await,
        load_stats(
            &enabled_config(),
            &backend,
            "pro_1",
            &eligible(),
            &card_payment(),
            true,
            NOW,
        )
        .await,
        load_stats(
            &enabled_config(),
            &backend,
            "pro_1",
            &eligible(),
            &wallet,
            false,
            NOW,
        )
        .await,
        load_stats(
            &enabled_config(),
            &backend,
            "pro_1",
            &single,
            &card_payment(),
            false,
            NOW,
        )
        .await,
    ];

    assert!(skipped
        .iter()
        .all(|snapshot| matches!(snapshot, StatsSnapshot::Unavailable)));
    assert_eq!(backend.state().get_many_calls, 0);
}

#[tokio::test]
async fn floor_never_removes_a_connector() {
    let config = enabled_config();
    let backend = MemoryBackend::default();
    for connector in ["stripe_test", "adyen_test", "checkout_test"] {
        record_many(&backend, connector, 0, 20).await; // all below the floor
    }
    let mut output = ranked(&config, &backend, &card_payment(), false).await;
    output.sort();
    assert_eq!(output, vec!["adyen_test", "checkout_test", "stripe_test"]);
}

//! Glue between `decide_connector` and the pure `cost_aware_routing` crate.
//!
//! [`rerank`] takes the connectors left after eligibility filtering and returns them in a new
//! order. It only re-orders: the output always holds the same connectors as the input, so the
//! first one is still the connector charged and the rest are still the retry order.
//!
//! Ranking never fails a payment. If anything goes wrong, the original order is returned.

pub mod stats;

use std::time::Duration;

use api_models::routing::RoutableConnectorChoice;
use common_enums::{CardNetwork, Currency, PaymentMethod};
use common_utils::{id_type, types::MinorUnit};
use cost_aware_routing::{
    Candidate, CardBin, ConnectorName, CurrencyCode, Decision, FeeTable, Policy, SkipReason,
    StatsSnapshot, TxnInput, Window,
};
use euclid::backend::inputs as dsl_inputs;
use router_env::logger;

use self::stats::{CounterBackend, RedisBackend};
use crate::{configs::settings::CostAwareRoutingConfig, routes::SessionState};

/// The transaction fields ranking needs, copied from the routing `BackendInput`.
#[derive(Debug, Clone)]
pub struct RankingInputs {
    pub amount: MinorUnit,
    pub currency: Currency,
    pub payment_method: Option<PaymentMethod>,
    /// First 6 digits of the card number, as used by routing rules.
    pub card_bin: Option<String>,
    pub card_network: Option<CardNetwork>,
}

impl RankingInputs {
    pub fn from_backend_input(input: &dsl_inputs::BackendInput) -> Self {
        Self {
            amount: input.payment.amount,
            currency: input.payment.currency,
            payment_method: input.payment_method.payment_method,
            card_bin: input.payment.card_bin.clone(),
            card_network: input.payment_method.card_network.clone(),
        }
    }
}

/// Success-rate stats for ranking `connectors`, read from Redis.
///
/// Disabled: returns `Unavailable` without getting a Redis connection. A connection error is
/// logged and gives `Unavailable` (cost-only ranking).
pub async fn stats_for_routing(
    state: &SessionState,
    profile_id: &id_type::ProfileId,
    connectors: &[RoutableConnectorChoice],
    inputs: &RankingInputs,
    is_explicit_connector: bool,
) -> StatsSnapshot {
    let config = &state.conf.cost_aware_routing;
    if !config.enabled {
        return StatsSnapshot::Unavailable;
    }
    let Some(now) = stats::now_unix_secs() else {
        return StatsSnapshot::Unavailable;
    };
    let backend = match state.store.get_redis_conn() {
        Ok(connection) => RedisBackend(connection),
        Err(error) => {
            logger::warn!(error = ?error, "cost_aware_routing: no Redis connection for stats");
            return StatsSnapshot::Unavailable;
        }
    };
    load_stats(
        config,
        &backend,
        profile_id.get_string_repr(),
        connectors,
        inputs,
        is_explicit_connector,
        now,
    )
    .await
}

/// Reads the success-rate window for `connectors` (SPEC 6.B.5).
///
/// Returns `Unavailable` without calling the backend when ranking will not use the stats:
/// disabled, straight-through routing, a non-card payment, or fewer than two connectors.
pub async fn load_stats<B: CounterBackend>(
    config: &CostAwareRoutingConfig,
    backend: &B,
    profile_id: &str,
    connectors: &[RoutableConnectorChoice],
    inputs: &RankingInputs,
    is_explicit_connector: bool,
    now_unix_secs: u64,
) -> StatsSnapshot {
    let is_card = inputs.payment_method == Some(PaymentMethod::Card);
    if !config.enabled || is_explicit_connector || !is_card || connectors.len() < 2 {
        return StatsSnapshot::Unavailable;
    }
    let window = match Window::new(config.window_secs, config.bucket_secs) {
        Ok(window) => window,
        Err(error) => {
            logger::error!(error = %error, "cost_aware_routing: invalid window config");
            return StatsSnapshot::Unavailable;
        }
    };
    let names = match connector_names(connectors) {
        Ok(names) => names,
        Err(error) => {
            logger::error!(error = %error, "cost_aware_routing: invalid connector name");
            return StatsSnapshot::Unavailable;
        }
    };
    stats::read_snapshot(
        backend,
        &window,
        profile_id,
        &names,
        now_unix_secs,
        Duration::from_millis(config.stats_read_timeout_ms),
    )
    .await
}

fn connector_names(
    connectors: &[RoutableConnectorChoice],
) -> Result<Vec<ConnectorName>, cost_aware_routing::ValidationError> {
    connectors
        .iter()
        .map(|choice| ConnectorName::new(&choice.connector.to_string()))
        .collect()
}

/// Returns `connectors` in cost-aware order.
///
/// - Disabled: returns `connectors` unchanged, without ranking or logging.
/// - `is_explicit_connector` (straight-through routing) or a non-card payment: keeps the order.
/// - Any error while preparing the inputs: logs it and keeps the order.
/// - `stats`: from [`stats_for_routing`]; `Unavailable` gives cost-only ranking.
pub fn rerank(
    config: &CostAwareRoutingConfig,
    connectors: Vec<RoutableConnectorChoice>,
    inputs: &RankingInputs,
    is_explicit_connector: bool,
    stats: &StatsSnapshot,
) -> Vec<RoutableConnectorChoice> {
    if !config.enabled {
        return connectors;
    }

    let prepared = match prepare(config, &connectors, inputs) {
        Ok(prepared) => prepared,
        Err(error) => {
            logger::error!(
                error = %error,
                "cost_aware_routing: could not prepare ranking inputs, keeping the original order"
            );
            return connectors;
        }
    };

    let candidates = prepared
        .names
        .into_iter()
        .zip(connectors)
        .map(|(connector, payload)| Candidate { connector, payload })
        .collect::<Vec<_>>();

    let decision = match (is_explicit_connector, prepared.txn) {
        (true, txn) => Decision::passthrough(
            candidates,
            txn.as_ref(),
            &prepared.policy,
            SkipReason::ExplicitConnector,
        ),
        (false, None) => {
            Decision::passthrough(candidates, None, &prepared.policy, SkipReason::MissingInput)
        }
        (false, Some(txn)) => {
            cost_aware_routing::rank(candidates, &txn, &prepared.fees, stats, &prepared.policy)
        }
    };

    log_decision(&decision);
    decision.ordered
}

struct Prepared {
    names: Vec<ConnectorName>,
    /// `None` when the payment is not a card payment.
    txn: Option<TxnInput>,
    fees: FeeTable,
    policy: Policy,
}

/// Every fallible step happens here, before `connectors` is consumed, so the caller can still
/// return the original list on error.
fn prepare(
    config: &CostAwareRoutingConfig,
    connectors: &[RoutableConnectorChoice],
    inputs: &RankingInputs,
) -> Result<Prepared, String> {
    let policy = Policy::new(config.min_success_rate, config.min_samples)
        .map_err(|error| format!("policy: {error}"))?;
    let fees = FeeTable::from_config(config.fees.clone())
        .map_err(|error| format!("fee table: {error}"))?;
    let names = connector_names(connectors).map_err(|error| format!("connector name: {error}"))?;
    let txn = match inputs.payment_method {
        Some(PaymentMethod::Card) => Some(txn_input(inputs)?),
        _ => None,
    };
    Ok(Prepared {
        names,
        txn,
        fees,
        policy,
    })
}

fn txn_input(inputs: &RankingInputs) -> Result<TxnInput, String> {
    let amount_minor = u64::try_from(inputs.amount.get_amount_as_i64())
        .map_err(|_| "amount: negative".to_string())?;
    let currency = CurrencyCode::new(&inputs.currency.to_string())
        .map_err(|error| format!("currency: {error}"))?;
    let card_bin = inputs
        .card_bin
        .as_deref()
        .map(CardBin::new)
        .transpose()
        .map_err(|error| format!("card bin: {error}"))?;
    let card_network = inputs
        .card_network
        .as_ref()
        .map(|network| cost_aware_routing::CardNetwork::new(&network.to_string()))
        .transpose()
        .map_err(|error| format!("card network: {error}"))?;
    Ok(TxnInput {
        amount_minor,
        currency,
        card_bin,
        card_network,
    })
}

/// One structured log line per decision. The trace holds the BIN (6 digits) and the card
/// network only, never the card number.
fn log_decision<C>(decision: &Decision<C>) {
    let trace = &decision.trace;
    // `trace.candidates` is already in the final order.
    let final_order = trace
        .candidates
        .iter()
        .map(|candidate| candidate.connector.as_str())
        .collect::<Vec<_>>()
        .join(" > ");
    let chosen_connector = trace
        .chosen_connector
        .as_ref()
        .map_or("none", |connector| connector.as_str());
    // The snake_case name used in the trace and in SPEC.md (for example `reranked`).
    let outcome = serde_json::to_value(trace.outcome)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{:?}", trace.outcome));
    let trace_json = serde_json::to_string(trace)
        .unwrap_or_else(|error| format!("<trace not serializable: {error}>"));
    logger::info!(
        outcome = %outcome,
        chosen_connector = %chosen_connector,
        final_order = %final_order,
        trace = %trace_json,
        "cost_aware_routing: decision"
    );
}

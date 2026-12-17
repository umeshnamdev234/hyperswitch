#!/usr/bin/env bash
# Cost-aware routing demo (SPEC.md). Sets up a fresh merchant with three dummy connectors, sends
# payments, and prints which connector each payment went to, the routing decision from the router
# log, and the success-rate counters in Redis.
#
# Needs: a running router with [cost_aware_routing] enabled (config/docker_compose.toml), curl, jq.
#
# Environment (defaults suit `make demo`):
#   HS_URL        router base URL                         (http://localhost:8080)
#   HS_ADMIN_KEY  admin API key from the config           (test_admin)
#   HS_LOG_CMD    command that prints the router log      (docker compose logs --no-log-prefix hyperswitch-server)
#   HS_REDIS_CMD  command that runs redis-cli             (docker compose exec -T redis-standalone redis-cli)

set -euo pipefail

HS_URL="${HS_URL:-http://localhost:8080}"
HS_ADMIN_KEY="${HS_ADMIN_KEY:-test_admin}"
HS_LOG_CMD="${HS_LOG_CMD:-docker compose logs --no-log-prefix hyperswitch-server}"
HS_REDIS_CMD="${HS_REDIS_CMD:-docker compose exec -T redis-standalone redis-cli}"

GOOD_CARD="4242424242424242"     # Visa, BIN 424242: no BIN rule, approved by the dummy connectors
BIN_RULE_CARD="4111111111111111" # Visa, BIN 411111: checkout_test has a 1.50% rule for it
DECLINE_CARD="4000000000000002"  # declined by the dummy connectors

for tool in curl jq; do
  command -v "$tool" >/dev/null || { echo "error: $tool is required" >&2; exit 1; }
done

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

# HTTP helper: prints the body, fails on a non-2xx status. `auth` is a full header: admin calls use
# "Authorization: admin-api-key=<key>", merchant calls use "api-key: <key>".
api() {
  local method="$1" path="$2" auth="$3" body="${4:-}"
  local response status
  response=$(curl -sS -w '\n%{http_code}' -X "$method" "${HS_URL}${path}" \
    -H 'Content-Type: application/json' -H "$auth" ${body:+-d "$body"})
  status="${response##*$'\n'}"
  response="${response%$'\n'*}"
  if [[ "$status" != 2* ]]; then
    echo "error: $method $path returned $status: $response" >&2
    exit 1
  fi
  printf '%s' "$response"
}

step "Waiting for the router at ${HS_URL}"
for _ in $(seq 1 120); do
  curl -sf "${HS_URL}/health" >/dev/null && break
  sleep 2
done
curl -sf "${HS_URL}/health" >/dev/null || { echo "error: router is not healthy" >&2; exit 1; }
echo "healthy"

# A new merchant per run: success-rate counters are per profile, so every run starts from zero.
MERCHANT_ID="merchant_cost_demo_$(date +%s)"
step "Creating merchant ${MERCHANT_ID}, API key and profile"
ADMIN_AUTH="Authorization: admin-api-key=${HS_ADMIN_KEY}"
PROFILE_ID=$(api POST /accounts "$ADMIN_AUTH" \
  "{\"merchant_id\": \"${MERCHANT_ID}\", \"merchant_name\": \"Cost demo\"}" | jq -r '.default_profile')
API_KEY=$(api POST "/api_keys/${MERCHANT_ID}" "$ADMIN_AUTH" \
  '{"name": "cost demo", "expiration": "never"}' | jq -r '.api_key')
MERCHANT_AUTH="api-key: ${API_KEY}"
echo "profile ${PROFILE_ID}"

# Creation order is the default fallback order: stripe_test, adyen_test, checkout_test.
step "Adding dummy connectors (routing order before cost-aware ranking)"
for connector in stripe_test adyen_test checkout_test; do
  api POST "/account/${MERCHANT_ID}/connectors" "$MERCHANT_AUTH" "{
    \"connector_type\": \"payment_processor\",
    \"connector_name\": \"${connector}\",
    \"profile_id\": \"${PROFILE_ID}\",
    \"connector_account_details\": {\"auth_type\": \"HeaderKey\", \"api_key\": \"dummy_${connector}\"},
    \"test_mode\": true,
    \"disabled\": false,
    \"payment_methods_enabled\": [{
      \"payment_method\": \"card\",
      \"payment_method_types\": [
        {\"payment_method_type\": \"credit\", \"card_networks\": [\"Visa\", \"Mastercard\"],
         \"minimum_amount\": 1, \"maximum_amount\": 99999999,
         \"recurring_enabled\": false, \"installment_payment_enabled\": false}
      ]
    }]
  }" >/dev/null
  echo "  ${connector}"
done

# Sends one card payment of 100.00 USD; prints "payment_id status connector".
pay() {
  local card="$1"
  api POST /payments "$MERCHANT_AUTH" "{
    \"amount\": 10000,
    \"currency\": \"USD\",
    \"confirm\": true,
    \"capture_method\": \"automatic\",
    \"profile_id\": \"${PROFILE_ID}\",
    \"payment_method\": \"card\",
    \"payment_method_type\": \"credit\",
    \"payment_method_data\": {\"card\": {
      \"card_number\": \"${card}\", \"card_exp_month\": \"03\", \"card_exp_year\": \"2030\",
      \"card_holder_name\": \"Demo\", \"card_cvc\": \"737\"
    }}
  }" | jq -r '"\(.payment_id) \(.status) \(.connector)"'
}

fail() {
  echo "DEMO FAILED: $*" >&2
  exit 1
}

# Prints the cost-aware decision the router logged for a payment (the log is one JSON object per line).
# Fails the demo if there is none: then the router is not running this branch's code, or
# [cost_aware_routing] is disabled. Retries briefly in case the log is read before it is flushed.
decision() {
  local payment_id="$1" line=""
  for _ in 1 2 3 4 5; do
    line=$($HS_LOG_CMD 2>/dev/null </dev/null \
      | grep 'cost_aware_routing: decision' \
      | grep -F "$payment_id" \
      | tail -1) || true
    [[ -n "$line" ]] && break
    sleep 1
  done
  [[ -n "$line" ]] || fail "no 'cost_aware_routing: decision' log line for ${payment_id}"
  jq -r '"    decision: \(.extra.outcome)  order: \(.extra.final_order)"' <<<"$line"
}

# Prints one payment and its decision. With `expected`, fails unless the payment went to that connector.
report() {
  local label="$1" line="$2" expected="${3:-}"
  read -r payment_id status connector <<<"$line"
  printf '%-44s %-24s %-10s -> %s\n' "$label" "$payment_id" "$status" "$connector"
  decision "$payment_id"
  if [[ -n "$expected" && "$connector" != "$expected" ]]; then
    fail "${label}: expected ${expected}, got ${connector}"
  fi
}

step "1. Good card: cheapest connector first (adyen_test 260 < stripe_test 320; checkout_test unpriced)"
report "good card (BIN 424242)" "$(pay "$GOOD_CARD")" adyen_test

step "2. Four declined payments: adyen_test now has 1 success in 5 attempts (20%, min_samples = 5)"
for i in 1 2 3 4; do
  report "decline card #$i" "$(pay "$DECLINE_CARD")" adyen_test
done

step "3. Good card again: adyen_test (20%) is below the 80% floor and moved last, not removed"
report "good card (BIN 424242)" "$(pay "$GOOD_CARD")" stripe_test

step "4. BIN 411111: checkout_test's BIN rule (1.50% = 150) makes it cheapest"
report "good card (BIN 411111)" "$(pay "$BIN_RULE_CARD")" checkout_test

step "Success-rate counters in Redis (profile ${PROFILE_ID})"
# `</dev/null`: the inner redis-cli calls must not read the loop's input (it holds the key list).
counters=$($HS_REDIS_CMD --scan --pattern "*cost_routing:sr:${PROFILE_ID}:*" </dev/null | sort \
  | while read -r key; do printf '%s %s\n' "$key" "$($HS_REDIS_CMD GET "$key" </dev/null)"; done)
[[ -n "$counters" ]] || fail "no success-rate counters in Redis for profile ${PROFILE_ID}"
awk '{ printf "  %-80s %s\n", $1, $2 }' <<<"$counters"

# Sums one connector's counter over all buckets (the run may cross a minute boundary).
counter_sum() {
  awk -v suffix=":$1:" -v kind=":$2" \
    'index($1, suffix) && substr($1, length($1) - length(kind) + 1) == kind { sum += $2 } END { print sum + 0 }' \
    <<<"$counters"
}
adyen_total=$(counter_sum adyen_test total)
adyen_success=$(counter_sum adyen_test success)
[[ "$adyen_total" == 5 && "$adyen_success" == 1 ]] \
  || fail "adyen_test counters: expected 1 success / 5 total, got ${adyen_success} / ${adyen_total}"

step "Demo passed: cheapest first, success-rate floor, BIN fee rule"

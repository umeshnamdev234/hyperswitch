#!/usr/bin/env bash
# Copies a Claude Code transcript (.jsonl) with personal details and secrets replaced by placeholders,
# then scans the copy and fails if anything sensitive is left.
#
# Usage:
#   REDACT_EMAILS="me@example.com,other@example.com" .claude/scripts/clean_transcript.sh IN.jsonl OUT.jsonl
#
# REDACT_EMAILS is passed at run time so that this script, which is committed, contains no personal data.
# Other personal details are matched by pattern:
#   - private (LAN) IPv4 addresses (10.x, 192.168.x, 172.16-31.x)  -> <lan-ip>
#   - Mac host names such as "Someones-MacBook-Air.local"           -> <hostname>
#   - masked AWS keys from `aws configure list` (****...ABCD)        -> <redacted-aws-key-fragment>
#   - registry tokens in JSON ("token":"...")                       -> <redacted-token>
#   - secrets, as a safety net: GitHub tokens, AWS key ids, Anthropic keys,
#     Hyperswitch merchant API keys (dev_/snd_/prd_ + 32 or more chars)  -> <redacted-secret>

set -euo pipefail

in="${1:?usage: clean_transcript.sh IN.jsonl OUT.jsonl}"
out="${2:?usage: clean_transcript.sh IN.jsonl OUT.jsonl}"
[[ -n "${REDACT_EMAILS:-}" ]] || { echo "error: set REDACT_EMAILS (comma-separated)" >&2; exit 1; }
[[ "$in" != "$out" ]] || { echo "error: IN and OUT must differ" >&2; exit 1; }

REDACT_EMAILS="$REDACT_EMAILS" perl -pe '
  BEGIN { @emails = map { quotemeta } grep { length } split /,/, $ENV{REDACT_EMAILS}; }
  for my $e (@emails) { s/$e/<redacted-email>/gi; }
  s/\b(?:10\.\d{1,3}|192\.168|172\.(?:1[6-9]|2\d|3[01]))\.\d{1,3}\.\d{1,3}\b/<lan-ip>/g;
  s/\b[A-Za-z0-9-]+-MacBook(?:-(?:Air|Pro))?(?:\.local)?\b/<hostname>/g;
  s/\*{8,}[A-Za-z0-9\/+]{4}/<redacted-aws-key-fragment>/g;
  s/(token\\{0,3}"\s*:\s*\\{0,3}")[A-Za-z0-9=._-]{20,}/$1<redacted-token>/g;
  s/\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|(?:AKIA|ASIA)[A-Z0-9]{16}|sk-ant-[A-Za-z0-9_-]{10,}|(?:dev|snd|prd)_[A-Za-z0-9]{32,})\b/<redacted-secret>/g;
' "$in" > "$out"

# Every line must still be valid JSON.
if ! jq -c . "$out" >/dev/null 2>&1; then
  echo "error: $out is not valid JSON lines after cleaning" >&2
  exit 1
fi

# Second scan: nothing sensitive may be left.
leaks=0
check() {
  local label="$1" pattern="$2" count
  # `|| true`: grep exits 1 when nothing matches, which is the result we want.
  count=$({ grep -oEi -- "$pattern" "$out" || true; } | wc -l | tr -d ' ')
  printf '  %-34s %s\n' "$label" "$count"
  [[ "$count" == 0 ]] || leaks=1
}
echo "Second scan of $out (all must be 0):"
# shellcheck disable=SC2016 # `$` is a literal character inside the sed bracket expression
email_pattern=$(printf '%s' "$REDACT_EMAILS" | sed 's/[.[\*^$()+?{}|]/\\&/g; s/,/|/g')
check "emails given in REDACT_EMAILS"   "$email_pattern"
check "private IPv4 addresses"          '\b(10\.[0-9]{1,3}|192\.168|172\.(1[6-9]|2[0-9]|3[01]))\.[0-9]{1,3}\.[0-9]{1,3}\b'
check "Mac host names"                  '[A-Za-z0-9-]+-MacBook(-(Air|Pro))?'
check "masked AWS key fragments"        '\*{8,}[A-Za-z0-9/+]{4}'
check "GitHub tokens"                   'gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}'
check "AWS access key ids"              '(AKIA|ASIA)[A-Z0-9]{16}'
check "Anthropic keys"                  'sk-ant-[A-Za-z0-9_-]{10,}'
check "merchant API keys"               '\b(dev|snd|prd)_[A-Za-z0-9]{32,}\b'
check "private key blocks"              'BEGIN [A-Z ]*PRIVATE KEY'
if [[ "$leaks" != 0 ]]; then
  echo "error: sensitive data left in $out" >&2
  exit 1
fi
echo "Clean: $out"

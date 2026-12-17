#!/usr/bin/env bash
# Copies a Claude Code transcript with personal details and secrets replaced by placeholders, then
# scans the copy with the same patterns and fails if anything is left.
#
# Usage:
#   REDACT_EMAILS="me@example.com" REDACT_STRINGS="abcd,wxyz" \
#     .claude/scripts/clean_transcript.sh IN OUT
#
# IN ending in .jsonl: each line is parsed as JSON and every string value is cleaned in its decoded
# form (so JSON escapes such as `\n` cannot hide or break a match); the line is written back as JSON.
# Any other file is cleaned as plain text.
#
# Values are passed at run time so that this script, which is committed, contains no personal data.
#   REDACT_EMAILS   comma-separated emails, also matched with escaped dots (`me@example\.com`). The
#                   user name part (5 or more characters) is redacted on its own too. -> <redacted-email>
#   REDACT_STRINGS  optional, comma-separated values, matched ignoring case and with escaped dots
#                   allowed. Use it for key fragments and for partial copies of personal details that
#                   appear in the session (for example the start of a user name).      -> <redacted>
# Matched by pattern, including regex-escaped (`10\.0\.0\.1`) and partial (`10.0.x`, `10.0.0.…`) forms:
#   - private (LAN) IPv4 addresses: 10.x, 192.168.x, 172.16-31.x              -> <lan-ip>
#   - Mac host names such as "Someones-MacBook-Air.local"                     -> <hostname>
#   - masked AWS keys from `aws configure list` (****ABCD, ****…ABCD)         -> <redacted-aws-key-fragment>
#   - registry tokens ("token":"...")                                         -> <redacted-token>
#   - secrets: GitHub tokens, AWS key ids, Anthropic keys, private key blocks, Hyperswitch merchant
#     API keys (dev_/snd_/prd_ + 32 or more characters)                       -> <redacted-secret>

set -euo pipefail

in="${1:?usage: clean_transcript.sh IN OUT}"
out="${2:?usage: clean_transcript.sh IN OUT}"
[[ -n "${REDACT_EMAILS:-}" ]] || { echo "error: set REDACT_EMAILS (comma-separated)" >&2; exit 1; }
[[ "$in" != "$out" ]] || { echo "error: IN and OUT must differ" >&2; exit 1; }
export REDACT_EMAILS REDACT_STRINGS="${REDACT_STRINGS:-}"
format=text
[[ "$in" == *.jsonl ]] && format=jsonl
export FORMAT="$format"

# One Perl program for both steps. MODE=clean writes the cleaned copy; MODE=scan counts what is left
# with the same rules and exits 1 if anything is found.
program="$(cat <<'PERL'
use strict;
use warnings;
use utf8;    # this program contains "…"
use B ();
use JSON::PP ();

my $dot   = qr/\\*\./;            # "." or an escaped "\."
my $octet = qr/(?:\d{1,3}|x)/;    # a number, or "x" in partial forms
my @rules = (
  [ "private IPv4 addresses",
    qr/\b(?:10(?:$dot$octet){2,3}|192${dot}168(?:$dot$octet){1,2}|172$dot(?:1[6-9]|2\d|3[01])(?:$dot$octet){1,2})(?:\.?…|\.\.\.)?/,
    "<lan-ip>" ],
  [ "Mac host names", qr/\b[A-Za-z0-9-]+-MacBook(?:-(?:Air|Pro))?(?:\.local)?\b/, "<hostname>" ],
  [ "masked AWS key fragments", qr/\*{4,}(?:…|\.\.\.)?[A-Za-z0-9\/+]{4}/, "<redacted-aws-key-fragment>" ],
  [ "registry tokens", qr/(?<=token)(\\{0,3}"\s*:\s*\\{0,3}")[A-Za-z0-9=._-]{20,}/, "<redacted-token>" ],
  [ "secrets",
    qr/\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|(?:AKIA|ASIA)[A-Z0-9]{16}|sk-ant-[A-Za-z0-9_-]{10,}|(?:dev|snd|prd)_[A-Za-z0-9]{32,})\b/,
    "<redacted-secret>" ],
  [ "private key blocks", qr/BEGIN [A-Z ]*PRIVATE KEY/, "<redacted-secret>" ],
);
for my $email (grep { length } split /,/, $ENV{REDACT_EMAILS}) {
  my ($user) = split /@/, $email;
  my $email_re = join $dot, map { quotemeta } split /\./, $email;
  push @rules, [ "email addresses", qr/$email_re/i, "<redacted-email>" ];
  push @rules, [ "email user names", qr/\Q$user\E/i, "<redacted-email>" ] if length($user) >= 5;
}
for my $value (grep { length } split /,/, $ENV{REDACT_STRINGS}) {
  my $value_re = join $dot, map { quotemeta } split /\./, $value, -1;
  push @rules, [ "REDACT_STRINGS values", qr/$value_re/i, "<redacted>" ];
}

my $scan = ($ENV{MODE} eq "scan");
my (%count, @labels);
for my $rule (@rules) {
  push @labels, $rule->[0] unless exists $count{ $rule->[0] };
  $count{ $rule->[0] } = 0;
}

sub clean_text {
  my ($text) = @_;
  for my $rule (@rules) {
    my ($label, $re, $placeholder) = @$rule;
    if ($scan) { $count{$label} += () = $text =~ /$re/g; next; }
    if ($label eq "registry tokens") { $text =~ s/$re/$1$placeholder/g } else { $text =~ s/$re/$placeholder/g }
  }
  return $text;
}

# Cleans every string in a decoded JSON value. Numbers and booleans are returned untouched, so they
# stay numbers and booleans when the line is encoded again.
sub clean_json {
  my ($value) = @_;
  my $type = ref $value;
  return { map { $_ => clean_json($value->{$_}) } keys %$value } if $type eq "HASH";
  return [ map { clean_json($_) } @$value ] if $type eq "ARRAY";
  return $value if $type || !defined $value;
  my $flags = B::svref_2object(\$value)->FLAGS;
  return $value if ($flags & (B::SVf_IOK | B::SVf_NOK)) && !($flags & B::SVf_POK);
  return clean_text($value);
}

my $json = JSON::PP->new;
while (my $line = <STDIN>) {
  if ($ENV{FORMAT} eq "jsonl" && $line =~ /\S/) {
    chomp $line;
    my $data = eval { $json->decode($line) };
    die "line $.: not valid JSON: $@" unless defined $data;
    my $cleaned = clean_json($data);
    print $json->encode($cleaned), "\n" unless $scan;
  } else {
    my $cleaned = clean_text($line);
    print $cleaned unless $scan;
  }
}

if ($scan) {
  my $left = 0;
  for my $label (@labels) {
    printf "  %-34s %d\n", $label, $count{$label};
    $left += $count{$label};
  }
  exit($left ? 1 : 0);
}
PERL
)"

MODE=clean perl -CSD -e "$program" < "$in" > "$out"

if [[ "$format" == jsonl ]] && ! jq -c . "$out" >/dev/null 2>&1; then
  echo "error: $out is not valid JSON lines after cleaning" >&2
  exit 1
fi

echo "Second scan of $out (all must be 0):"
MODE=scan perl -CSD -e "$program" < "$out" || { echo "error: sensitive data left in $out" >&2; exit 1; }
echo "Clean: $out"

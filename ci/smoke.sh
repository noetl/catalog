#!/usr/bin/env bash
# HTTP smoke test for a running catalog-server: it must actually SERVE /api/catalog/*.
#
# usage: ci/smoke.sh <base-url> <token>
#   e.g. ci/smoke.sh http://127.0.0.1:8091 ci-token
#
# Used by two callers, with the SAME assertions:
#   * the `smoke` job in .github/workflows/ci.yml, against the native debug binary;
#   * scripts/local-build.sh, against the freshly built release image on a policy host.
#
# A build-only check passes for an artifact that cannot start or serves nothing — the
# "exists but does not work" shape this repo keeps finding. So this is a real write +
# read, plus a refused unauthenticated write, not just a health 200.
set -euo pipefail

usage() {
  echo "usage: ci/smoke.sh <base-url> <token>" >&2
  exit 2
}

[ "$#" -eq 2 ] || usage
BASE="${1%/}"
TOKEN="$2"
[ -n "$BASE" ] || usage
[ -n "$TOKEN" ] || usage

# Poll, with a bounded wait and a loud failure.
ready=0
for _ in $(seq 1 30); do
  if curl -fsS --max-time 3 "$BASE/api/catalog/health" >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 2
done
if [ "$ready" -ne 1 ]; then
  echo "smoke: $BASE/api/catalog/health did not answer within ~60s" >&2
fi
# Run once more without suppression so a failure prints curl's own error and fails.
curl -fsS --max-time 10 "$BASE/api/catalog/health"
echo

# The token is never echoed; `set -x` is never enabled in this script.
AUTH="authorization: Bearer $TOKEN"

# A real write + read, not just a health 200: a token-guarded POST, then the reverse
# index that write should appear in.
curl -fsS -X POST "$BASE/api/catalog/types" \
  -H 'content-type: application/json' -H "$AUTH" \
  -d '{"name":"playbook"}' >/dev/null
curl -fsS -X POST "$BASE/api/catalog/objects" \
  -H 'content-type: application/json' -H "$AUTH" \
  -d '{"resource_type":"playbook","path":"ci/probe"}' >/dev/null
curl -fsS -X POST "$BASE/api/catalog/attributes" \
  -H 'content-type: application/json' -H "$AUTH" \
  -d '{"path":"ci/probe","name":"labels.ci","value":{"type":"flag"}}' >/dev/null
curl -fsS -X POST "$BASE/api/catalog/attributes" \
  -H 'content-type: application/json' -H "$AUTH" \
  -d '{"path":"ci/probe","name":"uses_credential.ci","value":{"type":"flag"}}' >/dev/null
GOT=$(curl -fsS "$BASE/api/catalog/by-attribute?name=labels.ci")
echo "reverse index: $GOT"
echo "$GOT" | grep -q 'ci/probe'

# PR 21: a sensitive reverse lookup (uses_credential.*) needs the read-sensitive
# token, which this smoke does not configure: refused (503 unset, 403 otherwise),
# and never answered.
CODE=$(curl -s -o /dev/null -w '%{http_code}' \
  "$BASE/api/catalog/by-attribute?name=uses_credential.ci")
echo "unauthenticated sensitive lookup: $CODE"
test "$CODE" = "403" || test "$CODE" = "503"

# And an unauthenticated write must be refused.
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST \
  "$BASE/api/catalog/types" \
  -H 'content-type: application/json' -d '{"name":"nope"}')
echo "unauthenticated write: $CODE"
test "$CODE" = "403" || test "$CODE" = "401" || test "$CODE" = "503"

echo "smoke: OK ($BASE)"

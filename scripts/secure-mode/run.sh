#!/usr/bin/env bash
# Secure-mode checks against a local TLS cluster (docs/architecture/09-testing.md,
# "Secure-mode tests"). CI runs only insecure nodes, so run this before a stable
# release and record the result in the release PR.
#
#   scripts/secure-mode/run.sh [image]      image defaults to cockroachdb/cockroach:latest
#
# Overrides: SECURE_PORT (26260), PLUGIN_BIN (target/debug/cockroachdb-plugin).
# Needs Docker, python3 and a built plugin (`cargo build`). Starts one container
# on port 26260, generates a CA, node and client certificates, runs the
# scenarios, and removes only the container started by this run and its temporary certificates.
set -euo pipefail
cd "$(dirname "$0")/../.."

IMAGE="${1:-cockroachdb/cockroach:latest}"
NAME="crdb-secure-check"
export CERTS_DIR="$(mktemp -d)"
export SECURE_PORT="${SECURE_PORT:-26260}"
export PLUGIN_BIN="${PLUGIN_BIN:-target/debug/cockroachdb-plugin}"

CONTAINER_ID=
cleanup() {
  if [ -n "$CONTAINER_ID" ]; then
    docker rm -f "$CONTAINER_ID" >/dev/null 2>&1 || true
  fi
  rm -rf "$CERTS_DIR"
}
trap cleanup EXIT
[ -x "$PLUGIN_BIN" ] || { echo "build the plugin first: cargo build" >&2; exit 2; }

echo "== certificates"
docker run --rm --entrypoint sh -v "$CERTS_DIR:/certs" "$IMAGE" -c '
  C=/cockroach/cockroach
  $C cert create-ca --certs-dir=/certs --ca-key=/certs/ca.key &&
  $C cert create-node localhost 127.0.0.1 --certs-dir=/certs --ca-key=/certs/ca.key &&
  $C cert create-client root --certs-dir=/certs --ca-key=/certs/ca.key &&
  $C cert create-client appuser --certs-dir=/certs --ca-key=/certs/ca.key &&
  chmod -R a+r /certs' >/dev/null

echo "== secure node ($IMAGE)"
# The keys are copied inside the container: CockroachDB rejects loose key permissions.
if ! started_id=$(docker run -d --name "$NAME" --entrypoint sh -p "$SECURE_PORT:26257" -v "$CERTS_DIR:/src:ro" "$IMAGE" -c '
  mkdir -p /c && cp /src/ca.crt /src/node.crt /src/node.key /src/client.root.crt /src/client.root.key /c/ &&
  chmod 600 /c/*.key &&
  exec /cockroach/cockroach start-single-node --certs-dir=/c --listen-addr=0.0.0.0:26257 --advertise-addr=localhost'); then
  exit 1
fi
CONTAINER_ID=$started_id
for _ in $(seq 1 30); do
  docker exec "$CONTAINER_ID" /cockroach/cockroach sql --certs-dir=/c -e "SELECT 1" >/dev/null 2>&1 && break
  sleep 1
done
docker exec "$CONTAINER_ID" /cockroach/cockroach sql --certs-dir=/c -e \
  "CREATE USER appuser; CREATE USER pwuser WITH PASSWORD 'secret123'; GRANT admin TO appuser; GRANT admin TO pwuser" >/dev/null

echo "== connection scenarios"
python3 scripts/secure-mode/scenarios.py
echo "== operations over TLS"
python3 scripts/secure-mode/operations.py
echo "secure-mode checks passed"

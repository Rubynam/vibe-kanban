#!/usr/bin/env bash
# Writes the SQLx query data (.sqlx) that builds use instead of a database, or
# with --check only checks it. Needs sqlx-cli with the postgres feature, and
# Docker for a throwaway database, unless DATABASE_URL names an empty one:
#
#   cargo install sqlx-cli --version 0.8.6 --locked --features postgres
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

CHECK=()
if [ "${1:-}" = "--check" ]; then
  CHECK=(--check)
fi

if [ -z "${DATABASE_URL:-}" ]; then
  CONTAINER="$(docker run -d --rm -e POSTGRES_PASSWORD=postgres -p 127.0.0.1::5432 postgres:16-alpine)"
  trap 'docker stop "$CONTAINER" > /dev/null' EXIT
  # Over TCP, since the image first starts a server on the socket only.
  TRIES=0
  until docker exec "$CONTAINER" pg_isready -q -h 127.0.0.1 -U postgres; do
    TRIES=$((TRIES + 1))
    if [ "$TRIES" -ge 60 ]; then
      echo "The throwaway database did not start." >&2
      exit 1
    fi
    sleep 1
  done
  ADDR="$(docker port "$CONTAINER" 5432/tcp)"
  export DATABASE_URL="postgres://postgres:postgres@$ADDR/postgres"
fi

sqlx migrate run
cargo sqlx prepare ${CHECK[@]+"${CHECK[@]}"}

#!/bin/bash
# Builds the session-store of this checkout and starts it on 127.0.0.1:8091.
set -euo pipefail
cd "$(dirname "$0")"
IT_JWT_SECRET="$(openssl rand -base64 32)"
export IT_JWT_SECRET
docker compose up -d --build --wait
echo "Store test: http://127.0.0.1:${IT_PORT:-8091}"

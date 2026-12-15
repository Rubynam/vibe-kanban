#!/bin/bash
# Stops the test store and deletes its data.
set -euo pipefail
cd "$(dirname "$0")"
docker compose down -v

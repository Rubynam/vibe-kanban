#!/bin/bash
# Chạy bộ Postman của session-store test (chuyển từ requests/*.json) và in raw
# request/response. Cần store test đang chạy: ../up.sh.
# Tham số thêm được chuyển thẳng cho run-collection.mjs, ví dụ:
#   ./run-session-store.sh -f 00-data -f 02-search    # chỉ vài folder
set -euo pipefail
cd "$(dirname "$0")"

exec node run-collection.mjs \
  -c session-store.postman_collection.json \
  -e session-store.postman_environment.json \
  "$@"

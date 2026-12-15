#!/bin/bash
# Chạy bộ Postman của remote server (folder 01 → 05, rồi dọn ở 99) và in raw
# request/response. Bỏ Logout (huỷ token) và hai request cần thành viên khác.
# Tham số thêm được chuyển thẳng cho run-collection.mjs, ví dụ:
#   ./run.sh -q          # chỉ ghi log, không in ra màn hình
#   ./run.sh --raw       # không định dạng lại JSON
set -euo pipefail
cd "$(dirname "$0")"

exec node run-collection.mjs \
  -f "01 Organizations & members" \
  -f "02 Projects, statuses, tags" \
  -f "03 Issues" \
  -f "04 Comments & reactions" \
  -f "05 Workspaces & pull requests" \
  -f "99 Cleanup" \
  -x "Logout" \
  -x "Update member role" \
  -x "Remove member" \
  "$@"

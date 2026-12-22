#!/bin/bash
# Kiểm tra server embedding: tiến trình, GPU, và tạo thử một vector.
#   ./status.sh
# Mã thoát: 0 chạy tốt, 1 có lỗi hoặc đang nạp model, 3 đang tắt.
set -uo pipefail
source "$(dirname "$0")/common.sh"

row() { echo "$1: $2"; }

echo "Model đã tải:"
for key in $(model_keys); do
  load_model "$key"
  if [ -f "$MODELS_DIR/$FILE" ]; then mark="[x]"; else mark="[ ]"; fi
  printf '  %s %-20s %5s MB  %s chiều\n' "$mark" "$KEY" "$SIZE_MB" "$DIM"
done
echo

if ! pid="$(server_pid)"; then
  row "Trạng thái" "TẮT"
  exit 3
fi
port="$(cat "$PORT_FILE")"
load_model "$(cat "$MODEL_FILE")"

case "$(health_code "$port")" in
  200) state="CHẠY" ;;
  503) state="ĐANG NẠP MODEL" ;;
  *) state="LỖI: tiến trình còn nhưng không trả lời" ;;
esac
row "Trạng thái" "$state"
row "Model" "$KEY"
row "Địa chỉ" "http://127.0.0.1:$port/v1/embeddings"
row "PID" "$pid"
row "Đã chạy" "$(ps -p "$pid" -o etime= | xargs)"
row "RAM" "$(ps -p "$pid" -o rss= | awk '{printf "%d MB", $1/1024}')"
case "$(ps -ww -p "$pid" -o command=)" in
  *"--device MTL0"*) row "GPU" "có (Metal)" ;;
  *) row "GPU" "không ghim vào GPU, chạy ./embed.sh restart để ghim" ;;
esac
# Của cả máy, không riêng server này.
row "GPU cả máy" "$(ioreg -r -c IOAccelerator -d 1 | sed -nE 's/.*"Device Utilization %"=([0-9]+).*/\1%/p' | head -1)"
[ "$state" = "CHẠY" ] || exit 1

reply="$(/usr/bin/curl -s -m 30 -w '\n%{time_total}' "http://127.0.0.1:$port/v1/embeddings" \
  -H 'Content-Type: application/json' -d "{\"model\":\"$KEY\",\"input\":\"xin chào\"}")"
seconds="$(tail -n 1 <<< "$reply")"
dim="$(sed '$d' <<< "$reply" | jq -r '.data[0].embedding | length' 2>/dev/null)"
if [ "$dim" = "$DIM" ]; then
  row "Tạo thử" "OK, $dim chiều, $seconds giây"
else
  row "Tạo thử" "LỖI: cần $DIM chiều, nhận được '${dim:-không có}'"
  exit 1
fi

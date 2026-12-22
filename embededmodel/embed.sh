#!/bin/bash
# Bật, tắt server embedding.
#   ./embed.sh on [model]      bật (mặc định qwen3-0.6b)
#   ./embed.sh off             tắt
#   ./embed.sh restart [model] tắt rồi bật lại, giữ model đang dùng nếu không ghi
# Đổi cổng: EMBED_PORT=9000 ./embed.sh on
set -uo pipefail
source "$(dirname "$0")/common.sh"

turn_on() {
  local pid code
  load_model "$1"
  if pid="$(server_pid)"; then
    echo "Đang bật sẵn: $(cat "$MODEL_FILE") (pid $pid). Đổi model thì dùng: ./embed.sh restart $KEY"
    [ "$(cat "$MODEL_FILE")" = "$KEY" ]
    return
  fi
  command -v "$LLAMA_SERVER" >/dev/null || die "chưa có llama-server. Cài bằng: brew install llama.cpp"
  [ -f "$MODELS_DIR/$FILE" ] || die "chưa có model $KEY. Tải bằng: ./download.sh $KEY"
  if lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null 2>&1; then
    die "cổng $PORT đang bị chương trình khác dùng. Đổi cổng: EMBED_PORT=<cổng> ./embed.sh on"
  fi

  mkdir -p "$RUN_DIR"
  # Two slots, each with TOKENS of context. An input must fit in one physical
  # batch (-ub), or the server rejects it. --device MTL0 is the Mac's GPU:
  # without it the server does not start, rather than run on the CPU. -lv 2
  # logs warnings only, or the log grows with every request.
  nohup "$LLAMA_SERVER" -m "$MODELS_DIR/$FILE" --alias "$KEY" \
    --embedding --pooling "$POOLING" --device MTL0 -ngl all -lv 2 \
    -np 2 -c "$((TOKENS * 2))" -b "$TOKENS" -ub "$TOKENS" \
    --host 127.0.0.1 --port "$PORT" --offline \
    > "$LOG_FILE" 2>&1 < /dev/null &
  pid=$!
  echo "$pid" > "$PID_FILE"
  echo "$KEY" > "$MODEL_FILE"
  echo "$PORT" > "$PORT_FILE"

  printf 'Đang bật %s ' "$KEY"
  for _ in $(seq 1 120); do
    if ! kill -0 "$pid" 2>/dev/null; then
      rm -f "$PID_FILE"
      echo; tail -n 15 "$LOG_FILE" >&2
      die "server dừng ngay khi bật, xem $LOG_FILE"
    fi
    code="$(health_code "$PORT")"
    if [ "$code" = 200 ]; then
      echo; echo "Đã bật: http://127.0.0.1:$PORT/v1/embeddings (pid $pid)"
      return 0
    fi
    printf '.'; sleep 1
  done
  echo; die "sau 2 phút vẫn chưa sẵn sàng (pid $pid còn chạy), xem $LOG_FILE"
}

turn_off() {
  local pid
  if ! pid="$(server_pid)"; then
    rm -f "$PID_FILE"
    echo "Đang tắt sẵn."
    return 0
  fi
  kill "$pid"
  for _ in $(seq 1 20); do
    server_pid >/dev/null || break
    sleep 0.5
  done
  if server_pid >/dev/null; then
    echo "Server không tự dừng sau 10 giây, buộc dừng."
    kill -9 "$pid"
  fi
  rm -f "$PID_FILE"
  echo "Đã tắt (pid $pid)."
}

case "${1:-}" in
  on) turn_on "${2:-$DEFAULT_MODEL}" ;;
  off) turn_off ;;
  restart)
    model="${2:-$(cat "$MODEL_FILE" 2>/dev/null || echo "$DEFAULT_MODEL")}"
    load_model "$model"
    turn_off && turn_on "$model"
    ;;
  *) sed -n '2,6s/^# \{0,1\}//p' "$0"; exit 2 ;;
esac

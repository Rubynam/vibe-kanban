# Shared by the scripts in this folder. Not meant to be run on its own.
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MODELS_DIR="$DIR/models"
RUN_DIR="$DIR/run"
PID_FILE="$RUN_DIR/server.pid"
MODEL_FILE="$RUN_DIR/model"
PORT_FILE="$RUN_DIR/port"
LOG_FILE="$RUN_DIR/server.log"
DEFAULT_MODEL="qwen3-0.6b"
PORT="${EMBED_PORT:-8088}"
LLAMA_SERVER="${LLAMA_SERVER:-llama-server}"

die() { echo "Lỗi: $*" >&2; exit 2; }

model_keys() { grep -v '^#' "$DIR/models.conf" | cut -d'|' -f1; }

# Sets KEY REPO REV FILE SIZE_MB SHA DIM POOLING TOKENS for a model key.
load_model() {
  local line
  line="$(grep -v '^#' "$DIR/models.conf" | awk -F'|' -v k="$1" '$1 == k')"
  [ -n "$line" ] || die "không có model '$1'. Chọn một trong: $(model_keys | xargs)"
  IFS='|' read -r KEY REPO REV FILE SIZE_MB SHA DIM POOLING TOKENS <<< "$line"
}

# Prints the pid if it is still our server. The pid could have been reused, so
# the command line must hold a model path from this folder.
server_pid() {
  local pid
  pid="$(cat "$PID_FILE" 2>/dev/null)" || return 1
  [ -n "$pid" ] || return 1
  case "$(ps -ww -p "$pid" -o command= 2>/dev/null)" in
    *"$MODELS_DIR/"*) echo "$pid" ;;
    *) return 1 ;;
  esac
}

health_code() {
  /usr/bin/curl -s -m 3 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$1/health"
}

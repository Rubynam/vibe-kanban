#!/bin/bash
# Thử model embedding đang bật.
#   ./test.sh                  hỏi text cần nhập, in nguyên văn JSON server trả về
#   ./test.sh --mau            chạy 3 câu hỏi mẫu, báo ĐẠT hoặc SAI
#   ./test.sh "câu hỏi" "đoạn 1" "đoạn 2" ...
#                              chấm điểm từng đoạn, gần nghĩa nhất đứng đầu
# Mã thoát: 0 đạt, 1 sai, 2 không chạy được.
set -uo pipefail
source "$(dirname "$0")/common.sh"

case "${1:-}" in -h|--help) sed -n '2,7s/^# \{0,1\}//p' "$0"; exit 0 ;; esac

server_pid >/dev/null || die "server đang tắt. Bật bằng: ./embed.sh on"
port="$(cat "$PORT_FILE")"
model="$(cat "$MODEL_FILE")"

# Some models want a prefix on questions, but not on stored text.
case "$model" in
  qwen3-*) prefix=$'Instruct: Given a question, retrieve coding sessions that answer it\nQuery: ' ;;
  embeddinggemma-*) prefix='task: search result | query: ' ;;
  *) prefix='' ;;
esac

# Sends each argument as one input and prints the JSON reply.
embed() {
  jq -nc '{input: $ARGS.positional}' --args -- "$@" |
    /usr/bin/curl -sS --fail-with-body -m 120 "http://127.0.0.1:$port/v1/embeddings" \
      -H 'Content-Type: application/json' -d @-
}

# Prints "score<TAB>text" for each text, best first.
rank() {
  local question="$1" reply
  shift
  reply="$(embed "$prefix$question" "$@")" || die "server trả lỗi: $reply"
  # The vectors have length 1, so the dot product is the cosine similarity.
  jq -r '
    (.data | sort_by(.index) | map(.embedding)) as $v
    | [range(1; $v | length) as $i
       | {text: $ARGS.positional[$i - 1],
          score: ([$v[0], $v[$i]] | transpose | map(.[0] * .[1]) | add)}]
    | sort_by(-.score)[]
    | "\(.score * 1000 | round / 1000)\t\(.text)"' --args -- "$@" <<< "$reply"
}

# Prints the server's reply exactly as it came. Everything else goes to stderr,
# so that stdout holds the raw data only.
if [ $# -eq 0 ]; then
  echo "Model: $model. Enter không nhập gì để thoát." >&2
  while printf 'Nhập text: ' >&2 && IFS= read -r text && [ -n "$text" ]; do
    embed "$text"
    echo
  done
  exit 0
fi

if [ "$1" != --mau ]; then
  [ $# -gt 1 ] || die "cần ít nhất một đoạn text để chấm điểm, xem ./test.sh --help"
  echo "Model: $model"
  echo "Câu hỏi: $1"
  rank "$@"
  exit
fi

docs=(
  "Fixed the OAuth callback redirect so users can log in again"
  "Added a dark mode toggle to the settings page"
  "Upgraded the database driver and rewrote the migration"
)
questions=("lỗi không đăng nhập được" "giao diện tối" "nâng cấp cơ sở dữ liệu")
failed=0
echo "Model: $model"
echo "Hỏi tiếng Việt, tìm trong ${#docs[@]} câu tiếng Anh:"
for i in 0 1 2; do
  ranked="$(rank "${questions[$i]}" "${docs[@]}")" || exit 2
  best="$(head -n 1 <<< "$ranked")"
  if [ "${best#*$'\t'}" = "${docs[$i]}" ]; then
    result="ĐẠT"
  else
    result="SAI"
    failed=1
  fi
  echo
  echo "[$result] ${questions[$i]}"
  sed 's/^/      /' <<< "$ranked"
done
exit "$failed"

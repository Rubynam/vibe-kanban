#!/bin/bash
# Tải một model về models/. Hỏi trước khi tải và kiểm tra SHA-256.
#   ./download.sh [model]
set -uo pipefail
source "$(dirname "$0")/common.sh"

load_model "${1:-$DEFAULT_MODEL}"
target="$MODELS_DIR/$FILE"
[ -f "$target" ] && { echo "$KEY đã có sẵn: $target"; exit 0; }

echo "Model : $KEY (~$SIZE_MB MB)"
echo "Nguồn : https://huggingface.co/$REPO"
read -r -p "Tải về? [y/N] " answer
[ "$answer" = y ] || [ "$answer" = Y ] || { echo "Đã hủy."; exit 1; }

mkdir -p "$MODELS_DIR"
/usr/bin/curl -fL -C - --progress-bar -o "$target.part" \
  "https://huggingface.co/$REPO/resolve/$REV/$FILE" || die "tải không xong, chạy lại để tải tiếp"
actual="$(shasum -a 256 "$target.part" | cut -d' ' -f1)"
if [ "$actual" != "$SHA" ]; then
  rm -f "$target.part"
  die "SHA-256 không khớp, đã xóa file tải về"
fi
mv "$target.part" "$target"
echo "Xong: $target"

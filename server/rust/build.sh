#!/bin/sh
# 交叉编译发布版到 x86_64-unknown-linux-gnu.2.17（与 push-gateway / llmgw 同一条 zigbuild 路线）。
# 产物：dist/mealtime-server{,.sha256,.commit}
set -eu
ROOT=$(cd "$(dirname "$0")" && pwd)
cd "$ROOT"
. ./env.sh

TARGET=x86_64-unknown-linux-gnu.2.17
TRACKED=$(git -C ../.. status --porcelain --untracked-files=no | tr -d '\n')
LOCAL=$(git -C ../.. status --porcelain --untracked-files=all -- server/rust | awk '$1=="??"' | tr -d '\n')
if [ -n "$TRACKED" ] || [ -n "$LOCAL" ]; then
  echo "工作区不干净，拒绝构建（先提交或清理）" >&2
  git -C ../.. status --short --untracked-files=no >&2
  exit 1
fi

COMMIT=$(git -C ../.. rev-parse --short=7 HEAD)
export MEALTIME_COMMIT="$COMMIT"

cargo zigbuild --release --locked --target "$TARGET"

mkdir -p dist
cp "target/x86_64-unknown-linux-gnu/release/mealtime-server" dist/mealtime-server
shasum -a 256 dist/mealtime-server | awk '{print $1}' > dist/mealtime-server.sha256
printf '%s\n' "$COMMIT" > dist/mealtime-server.commit
echo "dist/mealtime-server $(cat dist/mealtime-server.sha256) commit=$COMMIT"

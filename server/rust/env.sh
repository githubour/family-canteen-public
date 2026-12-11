#!/bin/sh
# 工具链复用工作区根的 .toolchain（与 llmgw/rust / push-gateway 同一份）。
PUSHGW_ROOT=${MEALTIME_RUST_ROOT:-$(cd "$(dirname "$0")" && pwd)}
WS=$PUSHGW_ROOT
while [ "$WS" != "/" ] && [ ! -d "$WS/.toolchain/cargo" ]; do
  WS=$(dirname "$WS")
done
if [ "$WS" = "/" ] || [ ! -d "$WS/.toolchain/cargo" ]; then
  echo "env.sh: 找不到工作区根的 .toolchain" >&2
  return 1 2>/dev/null || exit 1
fi
export RUSTUP_HOME="$WS/.toolchain/rustup"
export CARGO_HOME="$WS/.toolchain/cargo"
export CARGO_TARGET_DIR="$PUSHGW_ROOT/target"
export PATH="$WS/.toolchain/cargo/bin:$WS/.toolchain/zig:$PATH"

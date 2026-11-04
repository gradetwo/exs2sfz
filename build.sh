#!/usr/bin/env bash
# macOS / Linux 一键构建。用法：./build.sh
set -euo pipefail
cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
  echo "没有找到 cargo。先装 Rust：https://rustup.rs" >&2
  exit 1
fi

if ! command -v flac >/dev/null 2>&1; then
  echo "提示：没装 flac。装上编码会快 3 倍左右（体积也更小）："
  echo "  brew install flac          # macOS"
  echo "  sudo apt install flac      # Debian/Ubuntu"
  echo "继续用内置编码器构建……"
  echo
fi

echo "==> cargo build --release"
cargo build --release

cp target/release/exs2sfz ./exs2sfz
chmod +x ./exs2sfz

echo
echo "==> 编码后端"
./exs2sfz --backends
echo
echo "产物：$(pwd)/exs2sfz"
echo "试跑：./exs2sfz \"$(pwd)\" -o sfz_out --dry-run"

#!/usr/bin/env bash
# Build the gallery and the demos outside it with wasm-pack.
# `./build.sh gallery` builds the gallery alone.
set -euo pipefail

# VS Code's Run button (and other non-login shells) don't source the shell
# profile, so cargo and Homebrew binaries land off PATH. Add the usual spots.
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
command -v wasm-pack >/dev/null || {
  echo "wasm-pack not found. Install it: cargo install wasm-pack (or brew install wasm-pack)" >&2
  exit 1
}

cd "$(dirname "$0")"
echo "==> gallery"
wasm-pack build gallery --target web --out-dir www/pkg --no-typescript
# Each demo page shows the source of its module.
rm -rf gallery/www/src
cp -R gallery/src gallery/www/src

[ "${1:-}" = gallery ] && exit 0

# Demos not yet part of the gallery, one crate each.
for demo in grayscale-png png-chunks streaming-element \
            streaming-element-backpressure streaming-fetch-progress service-worker-stream; do
  echo "==> $demo"
  (cd "$demo" && wasm-pack build --target web)
done
echo "Done. Serve from here with: python3 -m http.server 8080"

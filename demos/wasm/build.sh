#!/usr/bin/env bash
# Build the gallery with wasm-pack.
set -euo pipefail

# VS Code's Run button (and other non-login shells) don't source the shell
# profile, so cargo and Homebrew binaries land off PATH. Add the usual spots.
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
command -v wasm-pack >/dev/null || {
  echo "wasm-pack not found. Install it: cargo install wasm-pack (or brew install wasm-pack)" >&2
  exit 1
}

cd "$(dirname "$0")"
wasm-pack build gallery --target web --out-dir www/pkg --no-typescript
# The service worker imports this. A browser installs a new worker when a script of its own has
# changed, and the wasm is not one.
build=$(cat gallery/www/pkg/gallery.js gallery/www/pkg/gallery_bg.wasm | shasum -a 256 | cut -c1-16)
echo "export const BUILD = '$build';" > gallery/www/pkg/build.js
# Each demo page shows the source of its module.
rm -rf gallery/www/src
cp -R gallery/src gallery/www/src

echo "Done. Serve with: ./serve.py"

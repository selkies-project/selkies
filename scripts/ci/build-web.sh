#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Bundle the web client into dist/web, the directory every build of the server
# compiles it in from (crates/selkies/build.rs). Run from the repository root;
# requires npm and cargo with the wasm32-unknown-unknown target.
#
# Every image and package builds the bundle through this script, so the browser
# payload is identical in every distribution channel.
set -eux

test -f Cargo.toml

npm_install() {
    # From the committed lockfile, so every channel installs one resolved tree.
    # The retry flags belong on the command because the callers that run on a
    # bare runner have no image to configure, and npm's own two retries do not
    # carry a dependency tree this size fetched three times over.
    npm ci --ignore-scripts --no-audit --no-fund --fetch-retries=5 --fetch-retry-maxtimeout=120000
}

# The core is built first: the dashboard takes it, and the gamepad DB and WASM
# codecs built alongside it, out of its dist through its own
# copy-core.ts/copy-assets.ts build steps.
(cd web/selkies-web-core && npm_install && npm run build)

(cd web/selkies-dashboard && npm_install && SELKIES_INJECT=1 npm run build)

# Build the opt-in pure-Rust WebAssembly UI module alongside the legacy dashboard.
# For its size: a page loads it, and it draws as fast as built for speed.
CARGO_PROFILE_RELEASE_OPT_LEVEL=s cargo build --release -p selkies-ui-wasm --target wasm32-unknown-unknown

# .gitignore keeps dist out of git; it is generated here
rm -rf dist/web
mkdir -p dist
cp -ar web/selkies-dashboard/dist dist/web

wasm_src="${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/selkies_ui_wasm.wasm"
if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Oz -o dist/web/selkies_ui_wasm.wasm "$wasm_src"
else
    cp "$wasm_src" dist/web/selkies_ui_wasm.wasm
fi

# start_url is relative so an installed client launches back into the subfolder
# it was served from, which an absolute "/" would discard.
printf '%s' '{"name":"Selkies","short_name":"Selkies","display":"fullscreen","background_color":"#000000","theme_color":"#000000","icons":[{"src":"icon-512.png","type":"image/png","sizes":"512x512"}],"start_url":"."}' > dist/web/manifest.json
# PWA icon/favicon are vendored in this repository, not downloaded. The plated
# icon belongs to the installed app alone; icon.png stays the bare mark the
# dashboard ships, because that is what the browser tab draws.
cp docs/assets/logo/icon-512x512.png dist/web/icon-512.png
cp docs/assets/logo/favicon.ico dist/web/favicon.ico

test -f dist/web/index.html
test -f dist/web/selkies_ui_wasm.wasm

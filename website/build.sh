#!/bin/sh
set -eu

CDPATH='' cd "$(dirname "$0")"
mkdir -p dist/assets
cp index.html style.css app.js dist/
# The four provider icons in assets/ come from @lobehub/icons-static-svg 1.107.0 (MIT).
cp assets/lakeside.webp \
    assets/github.svg \
    assets/claude-color.svg \
    assets/codex-color.svg \
    assets/antigravity-color.svg \
    assets/lobe-license.txt \
    ../document/assets/usagi-logo.svg \
    ../document/assets/usagi-icon.svg \
    ../document/assets/session-garden-night.png \
    ../document/assets/session-garden-small.png \
    ../document/assets/session-garden.png \
    ../document/assets/session-garden.gif \
    dist/assets/

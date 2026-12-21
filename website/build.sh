#!/bin/sh
set -eu

CDPATH='' cd "$(dirname "$0")"
mkdir -p dist/assets
cp index.html style.css app.js favicon.ico apple-touch-icon.png site.webmanifest dist/
# The four provider icons in assets/ come from @lobehub/icons-static-svg 1.107.0 (MIT).
cp assets/lakeside.webp \
    assets/icon-192.png \
    assets/icon-512.png \
    assets/github.svg \
    assets/claude-color.svg \
    assets/codex-color.svg \
    assets/antigravity-color.svg \
    assets/lobe-license.txt \
    ../document/assets/usagi-logo.svg \
    ../document/assets/usagi-icon.svg \
    assets/session-garden-dawn.png \
    assets/session-garden-day.png \
    assets/session-garden-dusk.png \
    assets/session-garden-night.png \
    assets/session-garden-dawn.webp \
    assets/session-garden-day.webp \
    assets/session-garden-dusk.webp \
    assets/session-garden-night.webp \
    dist/assets/

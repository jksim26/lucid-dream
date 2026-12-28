#!/bin/sh
# What the container runs: make the store on the first start, then serve it.
set -eu
[ -f "$LUCID_ROOT/MEMORY.md" ] || lucid-dream init "$LUCID_ROOT"

set -- serve --public --bind "0.0.0.0:${PORT:-7878}"
[ -z "${DREAM_AT:-}" ] || set -- "$@" --dream-at "$DREAM_AT"
# ChatGPT and Muse sign in at this address, once the server's name is known.
[ -z "${LUCID_DOMAIN:-}" ] || set -- "$@" --chatgpt-oauth "https://$LUCID_DOMAIN/oauth/mcp"
exec lucid-dream "$@"

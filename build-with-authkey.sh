#!/bin/sh
# Build tailscale-agent with an auth key embedded directly in the binary.
# Run this on your own Linux machine so the key never leaves it.
#
# Usage:
#   ./build-with-authkey.sh
# It prompts for the auth key (input hidden), then builds release binary
# at target/release/tailscale-agent.
#
# WARNING: anyone who has the resulting binary can extract the key from it
# (e.g. with `strings`). Treat the binary as a secret, give the key a
# short expiry in the Tailscale admin console, and revoke it there if the
# binary ever leaks.
set -e
cd "$(dirname "$0")"

printf "Paste Tailscale auth key (input hidden): "
# shellcheck disable=SC3045
read -rs TS_AUTHKEY_EMBEDDED
echo
if [ -z "$TS_AUTHKEY_EMBEDDED" ]; then
  echo "empty key, aborting" >&2
  exit 1
fi
printf "Device hostname (optional, Enter to skip): "
read -r TS_HOSTNAME_EMBEDDED

export TS_AUTHKEY_EMBEDDED TS_HOSTNAME_EMBEDDED
cargo build --release
echo
echo "Done: target/release/tailscale-agent (auth key embedded)"
echo "Run it with: ./target/release/tailscale-agent start"

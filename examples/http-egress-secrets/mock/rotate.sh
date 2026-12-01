#!/usr/bin/env bash
# Issues a new API token. The mock API accepts only the new one, and wash dev
# picks it up within a second.
set -euo pipefail
cd "$(dirname "$0")/.."
umask 077
random=$(openssl rand -hex 16)
next_token=$(mktemp .secrets/acme-token.XXXXXXXX)
trap 'rm -f -- "$next_token"' EXIT
printf 'acme_live_%s\n' "$random" > "$next_token"
mv -- "$next_token" .secrets/acme-token
echo "rotated .secrets/acme-token"

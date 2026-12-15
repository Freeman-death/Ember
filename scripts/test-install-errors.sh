#!/usr/bin/env bash
# Offline installer failure cases. No real tokens, requests or installations.
set -euo pipefail
cd "$(dirname "$0")/.."
sandbox="$(mktemp -d)"
trap 'rm -rf "$sandbox"' EXIT
export PATH="$sandbox:$PATH" GH_TOKEN="" GITHUB_TOKEN="" EMBER_INSTALL_DIR="$sandbox/bin"
printf '#!/bin/sh\nexit 1\n' > "$sandbox/gh"
cat > "$sandbox/curl" <<'MOCK'
#!/bin/sh
printf '%s' "$HTTP_STATUS"
exit "$CURL_STATUS"
MOCK
chmod +x "$sandbox/gh" "$sandbox/curl"
check_failure() {
  if HTTP_STATUS="$1" CURL_STATUS="$2" EMBER_VERSION="$3" bash scripts/install.sh > "$sandbox/log" 2>&1; then
    exit 1
  fi
  grep -F "$4" "$sandbox/log"
}
check_failure 000 6 "" "DNS"
check_failure 401 22 "" "credentials"
check_failure 404 22 v0.2.0 "asset"
check_failure 000 28 v0.2.0 "network"

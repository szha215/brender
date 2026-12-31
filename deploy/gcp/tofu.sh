#!/usr/bin/env bash
# Pinned OpenTofu wrapper. Usage: deploy/gcp/tofu.sh <tofu arguments>
# Downloads OpenTofu into gitignored local/ and verifies its SHA-256 checksum on first run.
set -euo pipefail
version=1.13.13
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) platform=darwin_arm64 sha256=d39cfabd01ff768439b70e4fe8b69f10ae4dd79f8ef97d4c05f0023a43e93588 ;;
  Linux-x86_64) platform=linux_amd64 sha256=fd5382d25a14f19fd03c6190407bd1e940492b81cbf72c00a6d0743a0eba7068 ;;
  *) echo "no pinned OpenTofu for $(uname -sm)" >&2; exit 2 ;;
esac

tofu="$root/local/tofu/$version/tofu"
if [ ! -x "$tofu" ]; then
  mkdir -p "$(dirname "$tofu")"
  download=$(mktemp -d "$(dirname "$tofu")/download.XXXXXX")
  trap 'rm -rf "$download"' EXIT
  curl -sSfL -o "$download/tofu.zip" \
    "https://github.com/opentofu/opentofu/releases/download/v$version/tofu_${version}_$platform.zip"
  case "$platform" in darwin*) check=(shasum -a 256) ;; *) check=(sha256sum) ;; esac
  echo "$sha256  $download/tofu.zip" | "${check[@]}" --check --quiet
  unzip -q "$download/tofu.zip" tofu -d "$download"
  # Atomic rename so concurrent invocations never execute a partially extracted binary.
  mv "$download/tofu" "$tofu"
  rm -rf "$download"
  trap - EXIT
fi

export TF_PLUGIN_CACHE_DIR="$root/local/tofu/plugins"
mkdir -p "$TF_PLUGIN_CACHE_DIR"
# Ensure OpenTofu picks up Application Default Credentials when CLOUDSDK_CONFIG is customized.
if [ -n "${CLOUDSDK_CONFIG:-}" ]; then
  export GOOGLE_APPLICATION_CREDENTIALS="${GOOGLE_APPLICATION_CREDENTIALS:-$CLOUDSDK_CONFIG/application_default_credentials.json}"
fi
exec "$tofu" "$@"

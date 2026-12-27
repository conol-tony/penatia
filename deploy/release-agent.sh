#!/usr/bin/env bash
# Offline publisher helper: download release assets for a verified tag,
# cross-check SHA-256 digests, sign each with the local Ed25519 seed, verify
# locally, and optionally upload as drafts to the local gateway.
#
# Never promotes releases automatically. Keep tokens out of argv and logs.
#
# Usage:
#   PENATIA_RELEASE_KEY=/data/services/penatia/release-key/agent-v1.seed \
#   PENATIA_RELEASE_PUBKEY=<64-hex> \
#   deploy/release-agent.sh v0.2.1 [--upload]
set -euo pipefail
umask 077

tag="${1:?usage: deploy/release-agent.sh vX.Y.Z [--upload]}"
upload=0
if [ "${2:-}" = "--upload" ]; then
  upload=1
elif [ -n "${2:-}" ]; then
  echo "Unknown option: $2" >&2
  exit 1
fi

if [[ ! "$tag" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
  echo "Invalid release tag syntax (expected vMAJOR.MINOR.PATCH): $tag" >&2
  exit 1
fi
version="${tag#v}"

repo="${PENATIA_GITHUB_REPO:-conol-tony/penatia}"
key_path="${PENATIA_RELEASE_KEY:?set PENATIA_RELEASE_KEY to the 0600 Ed25519 seed path}"
pub_hex="${PENATIA_RELEASE_PUBKEY:?set PENATIA_RELEASE_PUBKEY to the 64-hex public key}"
penatia_bin="${PENATIA_CLI:-penatia}"
http_url="${PENATIA_GATEWAY_URL:-http://127.0.0.1:${PENATIA_HTTP_PORT:-18080}}"

workdir="$(mktemp -d "${TMPDIR:-/tmp}/penatia-release-${version}.XXXXXX")"
echo "Working directory: ${workdir}"

targets=("linux-x86_64" "linux-aarch64" "macos-aarch64")

for target in "${targets[@]}"; do
  os="${target%-*}"
  arch="${target#*-}"
  asset="penatia-agent-${version}-${target}"
  gh release download "$tag" \
    --repo "$repo" \
    --dir "$workdir" \
    --pattern "$asset" \
    --pattern "${asset}.sha256"
  (cd "$workdir" && sha256sum -c "${asset}.sha256")
  "$penatia_bin" agent-release sign \
    --key "$key_path" \
    --version "$version" \
    --os "$os" \
    --arch "$arch" \
    "${workdir}/${asset}"
  "$penatia_bin" agent-release verify \
    --key "$pub_hex" \
    "${workdir}/${asset}" \
    "${workdir}/${asset}.release"
done

echo "Signed and verified all ${#targets[@]} assets in ${workdir}."
echo "Cross-check the printed SHA-256 digests against trusted CI build provenance before uploading."

if [ "$upload" -eq 1 ]; then
  curl_cfg="${PENATIA_CURL_CONFIG:?set PENATIA_CURL_CONFIG to a 0600 curl config file holding the Authorization header}"
  for target in "${targets[@]}"; do
    asset="penatia-agent-${version}-${target}"
    file="${workdir}/${asset}"
    manifest="$(sed -n '1p' "${file}.release")"
    signature="$(sed -n '2p' "${file}.release")"
    echo "Uploading ${asset} as draft to ${http_url}/api/v1/agent-releases ..."
    curl --fail-with-body --silent --show-error \
      --config "$curl_cfg" \
      -H 'Content-Type: application/octet-stream' \
      -H "X-Penatia-Manifest: ${manifest}" \
      -H "X-Penatia-Signature: ${signature}" \
      --data-binary "@${file}" \
      "${http_url}/api/v1/agent-releases"
    echo ""
  done
  echo "Draft uploads complete. Promote manually per target in the Updates UI."
fi

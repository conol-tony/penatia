#!/usr/bin/env bash
# Offline publisher helper: download release assets for a verified tag,
# authenticate build provenance BEFORE signing, sign each asset with the local
# Ed25519 seed, verify locally, and optionally upload as drafts to the local
# gateway.
#
# Never promotes releases automatically. Keep tokens out of argv and logs.
#
# Provenance is MANDATORY before `agent-release sign` runs:
#   - `--commit <40-hex>` must match the approved release tag commit.
#   - Either `--digests <file>` (independently obtained SHA-256 digests covering
#     all three exact basenames, e.g., copied from the verified GitHub Actions
#     workflow run log) OR `--attestation` (verifies GitHub artifact attestations
#     via `gh attestation verify` bound to repo, `.github/workflows/release.yml`,
#     and the exact approved commit) MUST be supplied.
#   - Checksums downloaded alongside the release assets are NEVER treated as
#     sufficient build provenance.
#
# Usage:
#   PENATIA_RELEASE_KEY=/data/services/penatia/release-key/agent-v1.seed \
#   PENATIA_RELEASE_PUBKEY=<64-hex> \
#   deploy/release-agent.sh v0.2.1 --commit <40-hex> --digests /path/to/trusted.sha256 [--upload]
#   deploy/release-agent.sh v0.2.1 --commit <40-hex> --attestation [--upload]
set -euo pipefail
umask 077

usage() {
  echo "usage: deploy/release-agent.sh vX.Y.Z --commit <40-hex> (--digests <file> | --attestation) [--repo owner/name] [--upload]" >&2
  exit 1
}

tag="${1:-}"
if [ -z "$tag" ]; then
  usage
fi
shift

commit=""
digests_file=""
use_attestation=0
upload=0
repo="${PENATIA_GITHUB_REPO:-conol-tony/penatia}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --commit)
      commit="${2:-}"
      shift 2
      ;;
    --digests)
      digests_file="${2:-}"
      shift 2
      ;;
    --attestation)
      use_attestation=1
      shift
      ;;
    --repo)
      repo="${2:-}"
      shift 2
      ;;
    --upload)
      upload=1
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage
      ;;
  esac
done

if [[ ! "$tag" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
  echo "Invalid release tag syntax (expected vMAJOR.MINOR.PATCH): $tag" >&2
  exit 1
fi
version="${tag#v}"

if [[ ! "$commit" =~ ^[0-9a-f]{40}$ ]]; then
  echo "Missing or invalid --commit (expected 40 lowercase hex characters)" >&2
  exit 1
fi

if [ -z "$digests_file" ] && [ "$use_attestation" -eq 0 ]; then
  echo "Refusing to sign without independent build provenance: supply --digests <file> or --attestation" >&2
  exit 1
fi

if [ -n "$digests_file" ] && [ ! -f "$digests_file" ]; then
  echo "Trusted digests file not found: $digests_file" >&2
  exit 1
fi

key_path="${PENATIA_RELEASE_KEY:?set PENATIA_RELEASE_KEY to the 0600 Ed25519 seed path}"
pub_hex="${PENATIA_RELEASE_PUBKEY:?set PENATIA_RELEASE_PUBKEY to the 64-hex public key}"
penatia_bin="${PENATIA_CLI:-penatia}"
http_url="${PENATIA_GATEWAY_URL:-http://127.0.0.1:${PENATIA_HTTP_PORT:-18080}}"
targets=("linux-x86_64" "linux-aarch64" "macos-aarch64")

# Verify the release tag resolves to the approved commit before downloading/signing.
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  if local_commit="$(git rev-parse --verify "${tag}^{commit}" 2>/dev/null)"; then
    if [ "$local_commit" != "$commit" ]; then
      echo "Local git tag ${tag} resolves to ${local_commit}, expected approved commit ${commit}" >&2
      exit 1
    fi
  fi
fi

# Verify GitHub tag reference resolves to the approved commit (dereferencing annotated tags).
ref_json="$(gh api "repos/${repo}/git/ref/tags/${tag}")"
remote_commit="$(printf '%s' "$ref_json" | python3 -c '
import json, subprocess, sys
data = json.load(sys.stdin)
obj = data["object"]
if obj["type"] == "commit":
    print(obj["sha"])
elif obj["type"] == "tag":
    tag_obj = json.loads(subprocess.check_output(["gh", "api", obj["url"]]))
    print(tag_obj["object"]["sha"])
else:
    sys.exit("unexpected tag object type")
')"
if [ "$remote_commit" != "$commit" ]; then
  echo "Remote tag ${tag} in ${repo} resolves to ${remote_commit}, expected approved commit ${commit}" >&2
  exit 1
fi

# Validate independently provided digests file (exact basenames, no extras/duplicates) BEFORE downloading.
declare -A expected_digests
if [ -n "$digests_file" ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    [ -z "$line" ] && continue
    [[ "$line" == \#* ]] && continue
    if [[ ! "$line" =~ ^([0-9a-f]{64})[[:space:]]+(\*?)(penatia-agent-[0-9]+\.[0-9]+\.[0-9]+-[a-z0-9_-]+)$ ]]; then
      echo "Unexpected or malformed line in trusted digests file: $line" >&2
      exit 1
    fi
    digest="${BASH_REMATCH[1]}"
    fname="${BASH_REMATCH[3]}"
    if [ -n "${expected_digests[$fname]:-}" ]; then
      echo "Duplicate entry in trusted digests file for ${fname}" >&2
      exit 1
    fi
    expected_digests["$fname"]="$digest"
  done < "$digests_file"

  if [ "${#expected_digests[@]}" -ne "${#targets[@]}" ]; then
    echo "Trusted digests file must contain exactly ${#targets[@]} entries for version ${version}" >&2
    exit 1
  fi
  for target in "${targets[@]}"; do
    asset="penatia-agent-${version}-${target}"
    if [ -z "${expected_digests[$asset]:-}" ]; then
      echo "Trusted digests file is missing required asset ${asset}" >&2
      exit 1
    fi
  done
fi

workdir="$(mktemp -d "${TMPDIR:-/tmp}/penatia-release-${version}.XXXXXX")"
echo "Working directory: ${workdir}"
echo "Approved release: ${repo}@${tag} (${commit})"

# 1. Download and verify provenance for EVERY target BEFORE signing anything.
for target in "${targets[@]}"; do
  asset="penatia-agent-${version}-${target}"
  gh release download "$tag" \
    --repo "$repo" \
    --dir "$workdir" \
    --pattern "$asset" \
    --pattern "${asset}.sha256"

  # Reject unexpected checksum filenames inside the downloaded .sha256 file.
  csum_line="$(cat "${workdir}/${asset}.sha256")"
  if [[ ! "$csum_line" =~ ^([0-9a-f]{64})[[:space:]]+\*?${asset}$ ]]; then
    echo "Unexpected filename or syntax in ${asset}.sha256: ${csum_line}" >&2
    exit 1
  fi
  (cd "$workdir" && sha256sum -c "${asset}.sha256")

  actual_sha="$(sha256sum "${workdir}/${asset}" | awk '{print $1}')"

  if [ -n "$digests_file" ]; then
    if [ "$actual_sha" != "${expected_digests[$asset]}" ]; then
      echo "PROVENANCE MISMATCH for ${asset}: downloaded ${actual_sha}, expected ${expected_digests[$asset]}" >&2
      exit 1
    fi
  fi

  if [ "$use_attestation" -eq 1 ]; then
    att_json="$(gh attestation verify "${workdir}/${asset}" \
      --repo "$repo" \
      --signer-workflow "${repo}/.github/workflows/release.yml" \
      --format json)"
    printf '%s' "$att_json" | python3 -c '
import json, sys
expected_commit = sys.argv[1]
expected_repo_uri = f"https://github.com/{sys.argv[2]}"
items = json.load(sys.stdin)
if not items:
    sys.exit("no matching attestation found")
matched = False
for item in items:
    pred = item.get("verificationResult", {}).get("statement", {}).get("predicate", {})
    resolved = pred.get("buildDefinition", {}).get("resolvedDependencies", [])
    for dep in resolved:
        if not isinstance(dep, dict):
            continue
        uri = dep.get("uri", "")
        git_commit = dep.get("digest", {}).get("gitCommit")
        if git_commit == expected_commit and (
            uri == expected_repo_uri
            or uri.startswith(expected_repo_uri + "@")
            or uri == f"git+{expected_repo_uri}"
            or uri.startswith(f"git+{expected_repo_uri}@")
        ):
            matched = True
            break
    if matched:
        break
if not matched:
    sys.exit(f"attestation source repo/commit does not match {expected_repo_uri}@{expected_commit}")
' "$commit" "$repo"
  fi
done

# 2. Sign and locally verify each proven asset.
for target in "${targets[@]}"; do
  os="${target%-*}"
  arch="${target#*-}"
  asset="penatia-agent-${version}-${target}"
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

echo "Provenance verified, signed, and locally checked all ${#targets[@]} assets in ${workdir}."

if [ "$upload" -eq 1 ]; then
  curl_cfg="${PENATIA_CURL_CONFIG:?set PENATIA_CURL_CONFIG to a 0600 curl config file holding the Authorization header}"
  for target in "${targets[@]}"; do
    asset="penatia-agent-${version}-${target}"
    file="${workdir}/${asset}"
    manifest="$(sed -n '1p' "${file}.release")"
    signature="$(sed -n '2p' "${file}.release")"
    echo "Uploading ${asset} as draft to ${http_url}/api/v1/agent-releases ..."
    resp_file="${workdir}/${asset}.upload.json"
    http_code="$(curl --silent --show-error \
      --output "$resp_file" \
      --write-out '%{http_code}' \
      --config "$curl_cfg" \
      -H 'Content-Type: application/octet-stream' \
      -H "X-Penatia-Manifest: ${manifest}" \
      -H "X-Penatia-Signature: ${signature}" \
      --data-binary "@${file}" \
      "${http_url}/api/v1/agent-releases")"
    cat "$resp_file"
    echo ""
    if [ "$http_code" = "201" ]; then
      continue
    elif [ "$http_code" = "409" ]; then
      echo "Conflict (409) uploading ${asset}. Inspect existing release via GET ${http_url}/api/v1/agent-releases and compare full manifest, signature, sha256, and stage before proceeding." >&2
      exit 1
    else
      echo "Upload failed for ${asset} with HTTP ${http_code}" >&2
      exit 1
    fi
  done
  echo "Draft uploads complete. Promote manually per target in the Updates UI."
fi

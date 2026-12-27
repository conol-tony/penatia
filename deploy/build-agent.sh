#!/usr/bin/env bash
# Build, verify, and package a native standalone `penatia-agent` release asset.
# Reused by `.github/workflows/ci.yml` and `.github/workflows/release.yml`.
#
# Usage: deploy/build-agent.sh [--release-strict] <target-triple> [out-dir]
#   target-triple: x86_64-unknown-linux-musl | aarch64-unknown-linux-musl | aarch64-apple-darwin
#
# `--release-strict` (or `PENATIA_RELEASE_STRICT=1`) fails closed unless:
#   - `TRUSTED_KEYS` in `penatia-wire` is non-empty (enforced at compile time
#     via `PENATIA_REQUIRE_TRUSTED_KEYS=1` and verified via `--update-status`)
#   - no `test-fixtures` feature or `PENATIA_FIXTURE_*` / `PENATIA_AGENT_RELEASE_KEYS`
#     overrides are present
#   - `PENATIA_AGENT_BUILD` is a 12-hex commit id (never `unknown`)
set -euo pipefail

release_strict="${PENATIA_RELEASE_STRICT:-0}"
if [ "${1:-}" = "--release-strict" ]; then
  release_strict=1
  shift
fi

triple="${1:?usage: deploy/build-agent.sh [--release-strict] <target-triple> [out-dir]}"
out_dir="${2:-dist/agents}"

case "$triple" in
  x86_64-unknown-linux-musl)
    platform="linux-x86_64"
    expected_machine="Advanced Micro Devices X86-64"
    is_linux=1
    ;;
  aarch64-unknown-linux-musl)
    platform="linux-aarch64"
    expected_machine="AArch64"
    is_linux=1
    ;;
  aarch64-apple-darwin)
    platform="macos-aarch64"
    is_linux=0
    ;;
  *)
    echo "Unsupported agent release target triple: $triple" >&2
    exit 1
    ;;
esac

if [ "$release_strict" = "1" ]; then
  if [ -n "${PENATIA_AGENT_RELEASE_KEYS:-}" ] \
    || [ -n "${PENATIA_FIXTURE_VERSION:-}" ] \
    || [ -n "${PENATIA_FIXTURE_TRUSTED_KEYS:-}" ] \
    || [ -n "${PENATIA_FIXTURE_CRASH_PROBATION:-}" ] \
    || [ -n "${PENATIA_FIXTURE_POLL_SECS:-}" ] \
    || [ -n "${PENATIA_FIXTURE_PROBATION_SECS:-}" ]; then
    echo "Strict release build forbids fixture or runtime key override environment variables" >&2
    exit 1
  fi
  export PENATIA_REQUIRE_TRUSTED_KEYS=1
fi

version="$(cargo metadata --locked --no-deps --format-version 1 \
  | python3 -c 'import json,sys; m=json.load(sys.stdin); print(next(p["version"] for p in m["packages"] if p["name"]=="penatia-agent"))')"

if [ -n "${GITHUB_REF_NAME:-}" ] && [[ "${GITHUB_REF_NAME}" == v* ]]; then
  if [ "${GITHUB_REF_NAME}" != "v${version}" ]; then
    echo "Tag ${GITHUB_REF_NAME} does not match penatia-agent version v${version}" >&2
    exit 1
  fi
fi

# Embed 12-hex build id from git commit unless caller set PENATIA_AGENT_BUILD.
if [ -z "${PENATIA_AGENT_BUILD:-}" ]; then
  if sha="$(git rev-parse --short=12 HEAD 2>/dev/null)" && [[ "$sha" =~ ^[0-9a-f]{12}$ ]]; then
    export PENATIA_AGENT_BUILD="$sha"
  fi
fi

if [ "$release_strict" = "1" ]; then
  if [[ ! "${PENATIA_AGENT_BUILD:-}" =~ ^[0-9a-f]{12}$ ]]; then
    echo "Strict release build requires a 12-hex PENATIA_AGENT_BUILD commit id" >&2
    exit 1
  fi
fi

if [ "$is_linux" -eq 1 ]; then
  export RUSTFLAGS="-C target-feature=+crt-static ${RUSTFLAGS:-}"
  case "$triple" in
    x86_64-unknown-linux-musl)
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-musl-gcc}"
      ;;
    aarch64-unknown-linux-musl)
      export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-musl-gcc}"
      ;;
  esac
fi

cargo build --locked --release -p penatia-agent --target "$triple"

target_dir="${CARGO_TARGET_DIR:-target}"
built="${target_dir}/${triple}/release/penatia-agent"
asset_name="penatia-agent-${version}-${platform}"
mkdir -p "$out_dir"
dest="${out_dir}/${asset_name}"
install -m 0755 "$built" "$dest"

size="$(wc -c < "$dest" | tr -d ' ')"
if [ "$size" -lt 1 ] || [ "$size" -gt 33554432 ]; then
  echo "Asset size out of bounds (1..=33554432): ${size}" >&2
  exit 1
fi

if [ "$is_linux" -eq 1 ]; then
  readelf -h -l -d "$dest" > "${dest}.readelf.tmp"
  if ! grep -Fq "$expected_machine" "${dest}.readelf.tmp"; then
    echo "Unexpected ELF machine in ${dest}" >&2
    cat "${dest}.readelf.tmp" >&2
    rm -f "${dest}.readelf.tmp"
    exit 1
  fi
  if grep -Eq '\bINTERP\b|\(NEEDED\)' "${dest}.readelf.tmp"; then
    echo "Dynamic linkage detected in static musl build ${dest}" >&2
    cat "${dest}.readelf.tmp" >&2
    rm -f "${dest}.readelf.tmp"
    exit 1
  fi
  rm -f "${dest}.readelf.tmp"
else
  codesign --verify --strict "$dest"
fi

# Smoke-test built binary natively on this runner.
ver_out="$("$dest" --version)"
echo "version: $ver_out"
expected_build="${PENATIA_AGENT_BUILD:-unknown}"
if [ "$ver_out" != "penatia-agent ${version} ${platform} ${expected_build}" ]; then
  echo "Unexpected --version output: ${ver_out} (expected penatia-agent ${version} ${platform} ${expected_build})" >&2
  exit 1
fi

self_out="$("$dest" --self-test)"
echo "self-test: $self_out"
if [ "$self_out" != "penatia-agent ${version} ${platform}" ]; then
  echo "Unexpected --self-test output: ${self_out}" >&2
  exit 1
fi

status_home="$(mktemp -d "${TMPDIR:-/tmp}/penatia-build-status.XXXXXX")"
trap 'rm -rf "$status_home"' EXIT
status_out="$(HOME="$status_home" "$dest" --update-status)"
echo "$status_out"
trusted_line="$(printf '%s\n' "$status_out" | awk '$1 == "trusted_keys" { print $2 }')"
if [ "$release_strict" = "1" ]; then
  if [ -z "$trusted_line" ] || [ "$trusted_line" = "-" ]; then
    echo "Strict release build refused: built agent has no embedded trusted keys" >&2
    exit 1
  fi
fi

"$dest" --sample > /dev/null

(
  cd "$out_dir"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$asset_name" > "${asset_name}.sha256"
  else
    shasum -a 256 "$asset_name" > "${asset_name}.sha256"
  fi
)

echo "Packaged ${dest} (${size} bytes)"

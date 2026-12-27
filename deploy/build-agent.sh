#!/usr/bin/env bash
# Build, verify, and package a native standalone `penatia-agent` release asset.
# Reused by `.github/workflows/ci.yml` and `.github/workflows/release.yml`.
#
# Usage: deploy/build-agent.sh <target-triple> [out-dir]
#   target-triple: x86_64-unknown-linux-musl | aarch64-unknown-linux-musl | aarch64-apple-darwin
set -euo pipefail

triple="${1:?usage: deploy/build-agent.sh <target-triple> [out-dir]}"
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

built="target/${triple}/release/penatia-agent"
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
case "$ver_out" in
  "penatia-agent ${version} ${platform} "*) ;;
  *)
    echo "Unexpected --version output: ${ver_out}" >&2
    exit 1
    ;;
esac

self_out="$("$dest" --self-test)"
echo "self-test: $self_out"
if [ "$self_out" != "penatia-agent ${version} ${platform}" ]; then
  echo "Unexpected --self-test output: ${self_out}" >&2
  exit 1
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

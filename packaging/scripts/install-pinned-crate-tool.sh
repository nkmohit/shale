#!/usr/bin/env bash
# Install a pinned Embark Studios supply-chain binary.
#
# Usage:
#   packaging/scripts/install-pinned-crate-tool.sh <cargo-deny|cargo-about> <dest-dir>
#
# The dest directory is created if needed. The binary is verified against a
# pinned SHA-256 digest before it is installed.

set -euo pipefail

TOOL="${1:?tool name (cargo-deny or cargo-about)}"
DEST="${2:?destination directory}"

case "${TOOL}" in
  cargo-deny)
    VERSION="0.22.3"
    SHA256="f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c"
    ;;
  cargo-about)
    VERSION="0.9.3"
    SHA256="3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4"
    ;;
  *)
    echo "error: unsupported tool '${TOOL}' (expected cargo-deny or cargo-about)" >&2
    exit 1
    ;;
esac

TARGET="x86_64-unknown-linux-musl"
ARCHIVE="${TOOL}-${VERSION}-${TARGET}.tar.gz"
URL="https://github.com/EmbarkStudios/${TOOL}/releases/download/${VERSION}/${ARCHIVE}"

WORKDIR="$(mktemp -d)"
cleanup() {
  rm -rf "${WORKDIR}"
}
trap cleanup EXIT

curl -fsSL --retry 3 "${URL}" -o "${WORKDIR}/${ARCHIVE}"
echo "${SHA256}  ${WORKDIR}/${ARCHIVE}" | sha256sum -c -
tar -xzf "${WORKDIR}/${ARCHIVE}" -C "${WORKDIR}"

mkdir -p "${DEST}"
install -m 0755 "${WORKDIR}/${TOOL}-${VERSION}-${TARGET}/${TOOL}" "${DEST}/${TOOL}"
echo "Installed ${TOOL} ${VERSION} to ${DEST}/${TOOL}"

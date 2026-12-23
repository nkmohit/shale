#!/usr/bin/env bash
# Install a pinned supply-chain or release-signing binary.
#
# Usage:
#   packaging/scripts/install-pinned-crate-tool.sh <tool> <dest-dir>
#
# <tool> is cargo-deny, cargo-about, cargo-cyclonedx, or minisign. The dest
# directory is created if needed. The archive is verified against a pinned
# SHA-256 digest before anything is extracted from it.

set -euo pipefail

TOOL="${1:?tool name (cargo-deny, cargo-about, cargo-cyclonedx, or minisign)}"
DEST="${2:?destination directory}"

TARGET="x86_64-unknown-linux-musl"

case "${TOOL}" in
  cargo-deny)
    VERSION="0.22.3"
    SHA256="f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c"
    ;;
  cargo-about)
    VERSION="0.9.3"
    SHA256="3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4"
    ;;
  cargo-cyclonedx)
    VERSION="0.5.10"
    SHA256="528be9dd99ae522c3ee14fb881fd0cbf51767e8f12b74248f437e6a66b1a3c1b"
    ;;
  minisign)
    VERSION="2.0.1"
    SHA256="a6e6f0eb5affcd13b730fcd04acc0537c9260ef03eee0b510af2c35255c4273d"
    ;;
  *)
    echo "error: unsupported tool '${TOOL}' (expected cargo-deny, cargo-about, cargo-cyclonedx, or minisign)" >&2
    exit 1
    ;;
esac

# Each project names its release tag, archive, and archive layout differently.
case "${TOOL}" in
  cargo-deny | cargo-about)
    ARCHIVE="${TOOL}-${VERSION}-${TARGET}.tar.gz"
    URL="https://github.com/EmbarkStudios/${TOOL}/releases/download/${VERSION}/${ARCHIVE}"
    BINARY="${TOOL}-${VERSION}-${TARGET}/${TOOL}"
    ;;
  cargo-cyclonedx)
    ARCHIVE="${TOOL}-${TARGET}.tar.xz"
    URL="https://github.com/CycloneDX/cyclonedx-rust-cargo/releases/download/${TOOL}-${VERSION}/${ARCHIVE}"
    BINARY="${TOOL}-${TARGET}/${TOOL}"
    ;;
  minisign)
    ARCHIVE="${TOOL}-${VERSION}-linux.tar.gz"
    URL="https://github.com/jedisct1/minisign/releases/download/${VERSION}/${ARCHIVE}"
    BINARY="${TOOL}-linux/x86_64/${TOOL}"
    ;;
esac

WORKDIR="$(mktemp -d)"
cleanup() {
  rm -rf "${WORKDIR}"
}
trap cleanup EXIT

curl -fsSL --retry 3 "${URL}" -o "${WORKDIR}/${ARCHIVE}"
echo "${SHA256}  ${WORKDIR}/${ARCHIVE}" | sha256sum -c -
tar -xf "${WORKDIR}/${ARCHIVE}" -C "${WORKDIR}"

mkdir -p "${DEST}"
install -m 0755 "${WORKDIR}/${BINARY}" "${DEST}/${TOOL}"
echo "Installed ${TOOL} ${VERSION} to ${DEST}/${TOOL}"

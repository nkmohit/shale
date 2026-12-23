#!/usr/bin/env bash
set -euo pipefail

# Build the .deb, .rpm and Flatpak packages from a finished Shale release binary.
#
# Usage:
#   packaging/linux/build-packages.sh <BINARY_PATH> <OUTPUT_DIR> <VERSION>
#
# Runs natively on x86_64 and aarch64 Linux and writes
#   shale-<VERSION>-<TARGET_TRIPLE>.{deb,rpm,flatpak}
#
# Environment variables:
#   PACKAGE_FORMATS      Space-separated subset of "deb rpm flatpak" (default: all).
#   THIRD_PARTY_LICENSES Path to the cargo-about notice file. Defaults to
#                        THIRD_PARTY_LICENSES at the repository root.
#   FLATPAK_BUILDER      Command that runs flatpak-builder (default: flatpak-builder).
#                        Ubuntu 22.04 and Debian 12 ship a version that is too old for
#                        the runtime. Use "flatpak run org.flatpak.Builder" there.
#   MAX_GLIBC            Newest glibc symbol version the binary may need
#                        (default: 2.35, from Ubuntu 22.04).
#
# Requires cargo-deb and cargo-generate-rpm, plus flatpak-builder with the
# org.freedesktop Platform and Sdk that the Flatpak manifest names.

usage="usage: build-packages.sh <BINARY_PATH> <OUTPUT_DIR> <VERSION>"
BINARY_PATH="${1:?${usage}}"
OUTPUT_DIR="${2:?${usage}}"
VERSION="${3:?${usage}}"
PACKAGE_FORMATS="${PACKAGE_FORMATS:-deb rpm flatpak}"
read -ra FLATPAK_BUILDER_COMMAND <<<"${FLATPAK_BUILDER:-flatpak-builder}"
MAX_GLIBC="${MAX_GLIBC:-2.35}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
NOTICES_FILE="${THIRD_PARTY_LICENSES:-${REPO_ROOT}/THIRD_PARTY_LICENSES}"
# The package metadata in crates/shale-app/Cargo.toml and the Flatpak manifest
# refer to this directory by its fixed path.
STAGE="${REPO_ROOT}/target/linux-package"

case "$(uname -m)" in
  x86_64) TARGET_TRIPLE="x86_64-unknown-linux-gnu" ;;
  aarch64 | arm64) TARGET_TRIPLE="aarch64-unknown-linux-gnu" ;;
  *)
    echo "error: unsupported architecture '$(uname -m)'" >&2
    exit 1
    ;;
esac

if [ ! -x "${BINARY_PATH}" ]; then
  echo "error: executable Shale binary not found at '${BINARY_PATH}'" >&2
  exit 1
fi
if [ ! -s "${NOTICES_FILE}" ]; then
  echo "error: THIRD_PARTY_LICENSES not found or empty at '${NOTICES_FILE}'" >&2
  exit 1
fi

# A newer build host would silently raise the oldest supported distribution, so
# check the symbol versions that the binary really needs.
NEEDED_GLIBC="$(objdump -T "${BINARY_PATH}" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/^GLIBC_//' | sort -Vu | tail -n 1)"
if [ -z "${NEEDED_GLIBC}" ]; then
  echo "error: could not read glibc symbol versions from '${BINARY_PATH}'" >&2
  exit 1
fi
if [ "$(printf '%s\n%s\n' "${NEEDED_GLIBC}" "${MAX_GLIBC}" | sort -V | tail -n 1)" != "${MAX_GLIBC}" ]; then
  echo "error: '${BINARY_PATH}' needs glibc ${NEEDED_GLIBC}, newer than the supported floor ${MAX_GLIBC}" >&2
  exit 1
fi
echo "glibc requirement: ${NEEDED_GLIBC} (floor ${MAX_GLIBC})"

rm -rf "${STAGE}"
install -Dm755 "${BINARY_PATH}" "${STAGE}/usr/bin/shale"
install -Dm644 "${SCRIPT_DIR}/dev.shale.app.desktop" "${STAGE}/usr/share/applications/dev.shale.app.desktop"
install -Dm644 "${REPO_ROOT}/packaging/assets/shale.svg" "${STAGE}/usr/share/icons/hicolor/scalable/apps/shale.svg"
install -Dm644 "${REPO_ROOT}/LICENSE" "${STAGE}/usr/share/licenses/shale/LICENSE"
install -Dm644 "${NOTICES_FILE}" "${STAGE}/usr/share/licenses/shale/THIRD_PARTY_LICENSES"
METAINFO="${STAGE}/usr/share/metainfo/dev.shale.app.metainfo.xml"
mkdir -p "$(dirname "${METAINFO}")" "${STAGE}/usr/share/shale"
sed \
  -e "s|@VERSION@|${VERSION}|g" \
  -e "s|@DATE@|$(date -u +%Y-%m-%d)|g" \
  "${SCRIPT_DIR}/dev.shale.app.metainfo.xml" > "${METAINFO}"
chmod 0644 "${METAINFO}"
desktop-file-validate "${STAGE}/usr/share/applications/dev.shale.app.desktop"
appstreamcli validate-tree --no-net "${STAGE}"

mkdir -p "${OUTPUT_DIR}"
OUTPUT_DIR="$(cd "${OUTPUT_DIR}" && pwd)"
cd "${REPO_ROOT}"

# Debian and RPM sort "~" before the final release. A "-" would start the package
# revision instead, so replace any further ones too.
PACKAGE_VERSION="${VERSION/-/\~}"
PACKAGE_VERSION="${PACKAGE_VERSION//-/.}"

for format in ${PACKAGE_FORMATS}; do
  output="${OUTPUT_DIR}/shale-${VERSION}-${TARGET_TRIPLE}.${format}"
  rm -f "${output}"
  # The update checker reads this marker to offer the same package format.
  printf '%s\n' "${format}" > "${STAGE}/usr/share/shale/package-format"
  chmod 0644 "${STAGE}/usr/share/shale/package-format"
  case "${format}" in
    deb)
      cargo deb --locked --no-build --no-strip -p shale-app \
        --target "${TARGET_TRIPLE}" --deb-version "${PACKAGE_VERSION}" --output "${output}"
      ;;
    rpm)
      cargo generate-rpm -p crates/shale-app \
        --target "${TARGET_TRIPLE}" --auto-req builtin \
        --set-metadata "version = \"${PACKAGE_VERSION}\"" --output "${output}"
      ;;
    flatpak)
      "${FLATPAK_BUILDER_COMMAND[@]}" --force-clean --disable-rofiles-fuse \
        --state-dir=target/flatpak/state --repo=target/flatpak/repo \
        target/flatpak/build packaging/linux/flatpak/dev.shale.app.yml
      flatpak build-bundle \
        --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
        target/flatpak/repo "${output}" dev.shale.app
      ;;
    *)
      echo "error: unknown package format '${format}' (expected deb, rpm or flatpak)" >&2
      exit 1
      ;;
  esac
  test -s "${output}"
  echo "Built ${output}"
done

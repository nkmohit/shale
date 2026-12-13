#!/usr/bin/env bash
set -euo pipefail

# Build a Linux x86_64 AppImage for Shale.
#
# Usage:
#   packaging/linux/build-appimage.sh [BINARY_PATH] [OUTPUT_PATH] [VERSION]
#
# Environment variables:
#   APPIMAGETOOL         Path to an existing appimagetool binary.
#   FETCH_APPIMAGETOOL   Set to 1 to download a pinned appimagetool-x86_64.AppImage when not on PATH.
#   APPIMAGETOOL_VERSION Pinned AppImage/appimagetool release tag (default: 1.9.1).
#   APPIMAGETOOL_URL     Optional override download URL (requires explicit APPIMAGETOOL_SHA256).
#   APPIMAGETOOL_SHA256  SHA-256 digest to verify the downloaded appimagetool binary
#                        (defaults to the verified 1.9.1 release digest).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

DEFAULT_APPIMAGETOOL_VERSION="1.9.1"
DEFAULT_APPIMAGETOOL_URL="https://github.com/AppImage/appimagetool/releases/download/${DEFAULT_APPIMAGETOOL_VERSION}/appimagetool-x86_64.AppImage"
DEFAULT_APPIMAGETOOL_SHA256="ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"

BINARY_PATH="${1:-${REPO_ROOT}/target/release/shale}"
VERSION="${3:-0.1.0}"
OUTPUT_PATH="${2:-${REPO_ROOT}/dist/shale-${VERSION}-x86_64.AppImage}"
DESKTOP_FILE="${SCRIPT_DIR}/shale.desktop"
METAINFO_TEMPLATE="${SCRIPT_DIR}/dev.shale.app.metainfo.xml"
ICON_SOURCE="${REPO_ROOT}/packaging/assets/shale.svg"

if [ ! -x "${BINARY_PATH}" ]; then
  echo "error: executable Shale binary not found at '${BINARY_PATH}'" >&2
  echo "hint: build it first with 'cargo build --release -p shale-app'" >&2
  exit 1
fi

if [ ! -f "${DESKTOP_FILE}" ]; then
  echo "error: desktop entry not found at '${DESKTOP_FILE}'" >&2
  exit 1
fi

if [ ! -f "${ICON_SOURCE}" ]; then
  echo "error: canonical icon asset not found at '${ICON_SOURCE}'" >&2
  exit 1
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/shale-appimage.XXXXXX")"
cleanup() {
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

APPDIR="${WORK_DIR}/Shale.AppDir"
mkdir -p \
  "${APPDIR}/usr/bin" \
  "${APPDIR}/usr/lib" \
  "${APPDIR}/usr/share/applications" \
  "${APPDIR}/usr/share/icons/hicolor/scalable/apps" \
  "${APPDIR}/usr/share/metainfo"

install -m 0755 "${BINARY_PATH}" "${APPDIR}/usr/bin/shale"
install -m 0644 "${DESKTOP_FILE}" "${APPDIR}/usr/share/applications/shale.desktop"
install -m 0644 "${DESKTOP_FILE}" "${APPDIR}/shale.desktop"

if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "${APPDIR}/shale.desktop"
fi

# Populate AppStream metainfo with the current version and UTC release date.
if [ -f "${METAINFO_TEMPLATE}" ]; then
  RELEASE_DATE="$(date -u +%Y-%m-%d)"
  METAINFO_DEST="${APPDIR}/usr/share/metainfo/dev.shale.app.metainfo.xml"
  sed \
    -e "s|@VERSION@|${VERSION}|g" \
    -e "s|@DATE@|${RELEASE_DATE}|g" \
    "${METAINFO_TEMPLATE}" > "${METAINFO_DEST}"
  chmod 0644 "${METAINFO_DEST}"
  if command -v appstreamcli >/dev/null 2>&1; then
    appstreamcli validate --no-net "${METAINFO_DEST}"
  fi
fi

# Bundle non-core XKB/XCB/BSD shared libraries dynamically linked by Shale that
# are not guaranteed to be present on every target Linux distribution.
# Core system / GPU libraries (libc, libm, libgcc_s, libxcb, Vulkan/Mesa) stay
# on the host per the AppImage excludelist.
BUNDLE_LIB_PATTERNS=(
  "libxkbcommon.so.*"
  "libxkbcommon-x11.so.*"
  "libxcb-xkb.so.*"
  "libbsd.so.*"
  "libmd.so.*"
)

if command -v ldd >/dev/null 2>&1; then
  LDD_OUT="$(ldd "${BINARY_PATH}")"
  if printf '%s\n' "${LDD_OUT}" | grep -q "=> not found"; then
    echo "error: unresolved shared library dependencies in '${BINARY_PATH}':" >&2
    printf '%s\n' "${LDD_OUT}" | grep "=> not found" >&2
    exit 1
  fi

  BUNDLED_COUNT=0
  while IFS= read -r line; do
    soname="$(awk '{print $1}' <<<"${line}")"
    libpath="$(awk '{print $3}' <<<"${line}")"
    if [ -z "${libpath}" ] || [ ! -r "${libpath}" ]; then
      continue
    fi
    for pattern in "${BUNDLE_LIB_PATTERNS[@]}"; do
      # shellcheck disable=SC2053
      if [[ "${soname}" == ${pattern} ]]; then
        cp -L "${libpath}" "${APPDIR}/usr/lib/${soname}"
        chmod 0644 "${APPDIR}/usr/lib/${soname}"
        BUNDLED_COUNT=$((BUNDLED_COUNT + 1))
        echo "Bundled shared library: ${soname} (${libpath})"
        break
      fi
    done
  done <<<"${LDD_OUT}"
  echo "Bundled ${BUNDLED_COUNT} non-core runtime shared libraries into AppDir/usr/lib."
fi

ICON_PATH="${APPDIR}/usr/share/icons/hicolor/scalable/apps/shale.svg"
install -m 0644 "${ICON_SOURCE}" "${ICON_PATH}"
cp "${ICON_PATH}" "${APPDIR}/shale.svg"
ln -sf "shale.svg" "${APPDIR}/.DirIcon"

cat > "${APPDIR}/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
APPDIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="${APPDIR}/usr/bin:${PATH}"
export LD_LIBRARY_PATH="${APPDIR}/usr/lib${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}}"
exec "${APPDIR}/usr/bin/shale" "$@"
EOF
chmod 0755 "${APPDIR}/AppRun"

TOOL="${APPIMAGETOOL:-}"
if [ -z "${TOOL}" ]; then
  if command -v appimagetool >/dev/null 2>&1; then
    TOOL="$(command -v appimagetool)"
  elif [ "${FETCH_APPIMAGETOOL:-0}" = "1" ]; then
    TOOL_VERSION="${APPIMAGETOOL_VERSION:-${DEFAULT_APPIMAGETOOL_VERSION}}"
    if [ -n "${APPIMAGETOOL_URL:-}" ]; then
      DOWNLOAD_URL="${APPIMAGETOOL_URL}"
      EXPECTED_SHA256="${APPIMAGETOOL_SHA256:-}"
    elif [ "${TOOL_VERSION}" = "${DEFAULT_APPIMAGETOOL_VERSION}" ]; then
      DOWNLOAD_URL="${DEFAULT_APPIMAGETOOL_URL}"
      EXPECTED_SHA256="${APPIMAGETOOL_SHA256:-${DEFAULT_APPIMAGETOOL_SHA256}}"
    else
      DOWNLOAD_URL="https://github.com/AppImage/appimagetool/releases/download/${TOOL_VERSION}/appimagetool-x86_64.AppImage"
      EXPECTED_SHA256="${APPIMAGETOOL_SHA256:-}"
    fi

    if [ -z "${EXPECTED_SHA256}" ]; then
      echo "error: APPIMAGETOOL_SHA256 must be set when downloading custom appimagetool (${DOWNLOAD_URL})" >&2
      exit 1
    fi

    TOOL="${WORK_DIR}/appimagetool-x86_64.AppImage"
    curl -fsSL --retry 3 "${DOWNLOAD_URL}" -o "${TOOL}"
    echo "${EXPECTED_SHA256}  ${TOOL}" | sha256sum -c -
    chmod 0755 "${TOOL}"
  else
    echo "error: appimagetool not found on PATH" >&2
    echo "hint: install appimagetool, set APPIMAGETOOL=/path/to/appimagetool, or re-run with FETCH_APPIMAGETOOL=1" >&2
    exit 1
  fi
fi

mkdir -p "$(dirname "${OUTPUT_PATH}")"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "${TOOL}" --no-appstream "${APPDIR}" "${OUTPUT_PATH}"
chmod 0755 "${OUTPUT_PATH}"
echo "Built AppImage: ${OUTPUT_PATH}"

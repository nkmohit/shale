#!/usr/bin/env bash
set -euo pipefail

# Build a Linux x86_64 AppImage for Shale.
#
# Usage:
#   packaging/linux/build-appimage.sh [BINARY_PATH] [OUTPUT_PATH] [VERSION]
#
# Environment variables:
#   APPIMAGETOOL        Path to an existing appimagetool binary.
#   FETCH_APPIMAGETOOL  Set to 1 to download appimagetool-x86_64.AppImage when not on PATH.
#   APPIMAGETOOL_SHA256 Optional SHA-256 digest to verify a downloaded appimagetool binary.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

BINARY_PATH="${1:-${REPO_ROOT}/target/release/shale}"
VERSION="${3:-0.1.0}"
OUTPUT_PATH="${2:-${REPO_ROOT}/dist/shale-${VERSION}-x86_64.AppImage}"
DESKTOP_FILE="${SCRIPT_DIR}/shale.desktop"

if [ ! -x "${BINARY_PATH}" ]; then
  echo "error: executable Shale binary not found at '${BINARY_PATH}'" >&2
  echo "hint: build it first with 'cargo build --release -p shale-app'" >&2
  exit 1
fi

if [ ! -f "${DESKTOP_FILE}" ]; then
  echo "error: desktop entry not found at '${DESKTOP_FILE}'" >&2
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
  "${APPDIR}/usr/share/applications" \
  "${APPDIR}/usr/share/icons/hicolor/scalable/apps" \
  "${APPDIR}/usr/share/metainfo"

install -m 0755 "${BINARY_PATH}" "${APPDIR}/usr/bin/shale"
install -m 0644 "${DESKTOP_FILE}" "${APPDIR}/usr/share/applications/shale.desktop"
install -m 0644 "${DESKTOP_FILE}" "${APPDIR}/shale.desktop"

if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "${APPDIR}/shale.desktop"
fi

# Minimal geometric vector icon used unless a custom icon asset is supplied.
ICON_PATH="${APPDIR}/usr/share/icons/hicolor/scalable/apps/shale.svg"
cat > "${ICON_PATH}" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" width="128" height="128">
  <rect width="128" height="128" rx="28" fill="#121417"/>
  <path d="M28 46L64 26L100 46L64 66Z" fill="#5CA8F6"/>
  <path d="M28 66L64 86L100 66L64 46Z" fill="#3B82F6" opacity="0.85"/>
  <path d="M28 84L64 104L100 84L64 64Z" fill="#1D4ED8" opacity="0.75"/>
</svg>
EOF
cp "${ICON_PATH}" "${APPDIR}/shale.svg"
ln -sf "shale.svg" "${APPDIR}/.DirIcon"

cat > "${APPDIR}/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
APPDIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="${APPDIR}/usr/bin:${PATH}"
exec "${APPDIR}/usr/bin/shale" "$@"
EOF
chmod 0755 "${APPDIR}/AppRun"

TOOL="${APPIMAGETOOL:-}"
if [ -z "${TOOL}" ]; then
  if command -v appimagetool >/dev/null 2>&1; then
    TOOL="$(command -v appimagetool)"
  elif [ "${FETCH_APPIMAGETOOL:-0}" = "1" ]; then
    TOOL="${WORK_DIR}/appimagetool-x86_64.AppImage"
    curl -fsSL \
      "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage" \
      -o "${TOOL}"
    if [ -n "${APPIMAGETOOL_SHA256:-}" ]; then
      echo "${APPIMAGETOOL_SHA256}  ${TOOL}" | sha256sum -c -
    fi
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

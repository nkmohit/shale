#!/usr/bin/env bash
set -euo pipefail

# Build a Linux AppImage for Shale on an x86_64 or aarch64 host.
#
# Usage:
#   packaging/linux/build-appimage.sh [BINARY_PATH] [OUTPUT_PATH] [VERSION]
#
# Environment variables:
#   APPIMAGETOOL         Path to an existing appimagetool binary.
#   FETCH_APPIMAGETOOL   Set to 1 to download a pinned appimagetool for the host when not on PATH.
#   APPIMAGETOOL_VERSION Pinned AppImage/appimagetool release tag (default: 1.9.1).
#   APPIMAGETOOL_URL     Optional override download URL (requires explicit APPIMAGETOOL_SHA256).
#   APPIMAGETOOL_SHA256  SHA-256 digest to verify the downloaded appimagetool binary
#                        (defaults to the verified 1.9.1 release digest for the host).
#   APPIMAGE_UPDATE_INFO Override AppImageUpdate update information string
#                        (default: gh-releases-zsync|nkmohit|shale|latest|shale-*-<target triple>.AppImage.zsync).
#   THIRD_PARTY_LICENSES Path to the cargo-about notice file. Defaults to
#                        THIRD_PARTY_LICENSES at the repository root.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

# The AppImage bundles libraries from the host, so it is always built for the
# host architecture.
DEFAULT_APPIMAGETOOL_VERSION="1.9.1"
case "$(uname -m)" in
  x86_64)
    APPIMAGE_ARCH="x86_64"
    DEFAULT_APPIMAGETOOL_SHA256="ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"
    ;;
  aarch64 | arm64)
    APPIMAGE_ARCH="aarch64"
    DEFAULT_APPIMAGETOOL_SHA256="f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158"
    ;;
  *)
    echo "error: unsupported architecture '$(uname -m)'" >&2
    exit 1
    ;;
esac
DEFAULT_APPIMAGETOOL_URL="https://github.com/AppImage/appimagetool/releases/download/${DEFAULT_APPIMAGETOOL_VERSION}/appimagetool-${APPIMAGE_ARCH}.AppImage"
TARGET_TRIPLE="${APPIMAGE_ARCH}-unknown-linux-gnu"
DEFAULT_UPDATE_INFO="gh-releases-zsync|nkmohit|shale|latest|shale-*-${TARGET_TRIPLE}.AppImage.zsync"

BINARY_PATH="${1:-${REPO_ROOT}/target/release/shale}"
VERSION="${3:-0.1.0}"
OUTPUT_PATH="${2:-${REPO_ROOT}/dist/shale-${VERSION}-${TARGET_TRIPLE}.AppImage}"
UPDATE_INFO="${APPIMAGE_UPDATE_INFO:-${DEFAULT_UPDATE_INFO}}"
DESKTOP_FILE="${SCRIPT_DIR}/dev.shale.app.desktop"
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
  "${APPDIR}/usr/share/licenses/bundled" \
  "${APPDIR}/usr/share/metainfo"

NOTICES_FILE="${THIRD_PARTY_LICENSES:-${REPO_ROOT}/THIRD_PARTY_LICENSES}"
if [ ! -s "${NOTICES_FILE}" ]; then
  echo "error: THIRD_PARTY_LICENSES not found or empty at '${NOTICES_FILE}'" >&2
  echo "hint: cargo about generate --locked --workspace --fail -o THIRD_PARTY_LICENSES packaging/licenses/about.hbs" >&2
  exit 1
fi
if [ ! -s "${REPO_ROOT}/LICENSE" ]; then
  echo "error: LICENSE not found at '${REPO_ROOT}/LICENSE'" >&2
  exit 1
fi
install -m 0644 "${NOTICES_FILE}" "${APPDIR}/usr/share/licenses/THIRD_PARTY_LICENSES"
install -m 0644 "${REPO_ROOT}/LICENSE" "${APPDIR}/usr/share/licenses/LICENSE"

# Copy the Debian/Ubuntu copyright file for a bundled shared library into
# AppDir/usr/share/licenses/bundled. Fails the build when the notice is missing
# so an AppImage cannot ship libxkbcommon (and the other bundled libs) without
# their license text.
copy_bundled_library_notice() {
  local soname="$1"
  local libpath="$2"
  local dest_dir="$3"
  local notice=""
  local candidate real pkg

  if ! command -v dpkg >/dev/null 2>&1; then
    echo "error: bundled ${soname} requires dpkg to locate its copyright file" >&2
    exit 1
  fi

  real="$(readlink -f "${libpath}" 2>/dev/null || true)"
  for candidate in "${libpath}" "${real}"; do
    if [ -z "${candidate}" ]; then
      continue
    fi
    pkg="$(dpkg -S "${candidate}" 2>/dev/null | head -n 1 | cut -d: -f1 || true)"
    pkg="${pkg%%:*}"
    if [ -n "${pkg}" ] && [ -s "/usr/share/doc/${pkg}/copyright" ]; then
      notice="/usr/share/doc/${pkg}/copyright"
      break
    fi
  done

  if [ -z "${notice}" ]; then
    echo "error: no license notice found for bundled library ${soname} (${libpath})" >&2
    exit 1
  fi

  install -m 0644 "${notice}" "${dest_dir}/${soname}.copyright"
  echo "Bundled license notice: ${soname} (${notice})"
}

install -m 0755 "${BINARY_PATH}" "${APPDIR}/usr/bin/shale"
install -m 0644 "${DESKTOP_FILE}" "${APPDIR}/usr/share/applications/dev.shale.app.desktop"
install -m 0644 "${DESKTOP_FILE}" "${APPDIR}/dev.shale.app.desktop"

if ! command -v desktop-file-validate >/dev/null 2>&1; then
  echo "error: desktop-file-validate not found on PATH (install desktop-file-utils)" >&2
  exit 1
fi
desktop-file-validate "${APPDIR}/dev.shale.app.desktop"

if [ ! -f "${METAINFO_TEMPLATE}" ]; then
  echo "error: AppStream metainfo template not found at '${METAINFO_TEMPLATE}'" >&2
  exit 1
fi
if ! command -v appstreamcli >/dev/null 2>&1; then
  echo "error: appstreamcli not found on PATH (install appstream)" >&2
  exit 1
fi

# Populate AppStream metainfo with the current version and UTC release date.
RELEASE_DATE="$(date -u +%Y-%m-%d)"
METAINFO_DEST="${APPDIR}/usr/share/metainfo/dev.shale.app.metainfo.xml"
sed \
  -e "s|@VERSION@|${VERSION}|g" \
  -e "s|@DATE@|${RELEASE_DATE}|g" \
  "${METAINFO_TEMPLATE}" > "${METAINFO_DEST}"
chmod 0644 "${METAINFO_DEST}"
appstreamcli validate --no-net "${METAINFO_DEST}"

# Bundle non-core XKB/XCB shared libraries dynamically linked by Shale that are
# not guaranteed to be present on every target Linux distribution.
# Core system / GPU libraries (libc, libm, libgcc_s, libxcb, Vulkan/Mesa) stay
# on the host per the AppImage excludelist. So do libbsd and libmd: only the
# host's libxcb needs them (through libXdmcp), and it must get the host's copies.
BUNDLE_LIB_PATTERNS=(
  "libxkbcommon.so.*"
  "libxkbcommon-x11.so.*"
  "libxcb-xkb.so.*"
)

if command -v ldd >/dev/null 2>&1; then
  LDD_OUT="$(ldd "${BINARY_PATH}")"
  if printf '%s\n' "${LDD_OUT}" | grep -q "=> not found"; then
    echo "error: unresolved shared library dependencies in '${BINARY_PATH}':" >&2
    printf '%s\n' "${LDD_OUT}" | grep "=> not found" >&2
    exit 1
  fi

  if ! command -v patchelf >/dev/null 2>&1; then
    echo "error: patchelf not found on PATH (install patchelf)" >&2
    exit 1
  fi
  # Shale finds its bundled libraries through an rpath, not LD_LIBRARY_PATH, which
  # every program it starts would inherit. patchelf writes DT_RUNPATH, which covers
  # only the direct dependencies of a file. Each bundled library therefore needs
  # its own entry, and host libraries keep loading host libraries.
  # shellcheck disable=SC2016 # the dynamic loader expands $ORIGIN
  patchelf --set-rpath '$ORIGIN/../lib' "${APPDIR}/usr/bin/shale"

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
        # shellcheck disable=SC2016
        patchelf --set-rpath '$ORIGIN' "${APPDIR}/usr/lib/${soname}"
        copy_bundled_library_notice "${soname}" "${libpath}" "${APPDIR}/usr/share/licenses/bundled"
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

# Validate the assembled AppDir tree so metainfo/desktop/icon mismatches fail early.
appstreamcli validate-tree --no-net "${APPDIR}"

install -m 0755 "${SCRIPT_DIR}/AppRun" "${APPDIR}/AppRun"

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
      DOWNLOAD_URL="https://github.com/AppImage/appimagetool/releases/download/${TOOL_VERSION}/appimagetool-${APPIMAGE_ARCH}.AppImage"
      EXPECTED_SHA256="${APPIMAGETOOL_SHA256:-}"
    fi

    if [ -z "${EXPECTED_SHA256}" ]; then
      echo "error: APPIMAGETOOL_SHA256 must be set when downloading custom appimagetool (${DOWNLOAD_URL})" >&2
      exit 1
    fi

    TOOL="${WORK_DIR}/appimagetool-${APPIMAGE_ARCH}.AppImage"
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
OUTPUT_ABS_DIR="$(cd "$(dirname "${OUTPUT_PATH}")" && pwd)"
OUTPUT_ABS="${OUTPUT_ABS_DIR}/$(basename "${OUTPUT_PATH}")"
ZSYNC_PATH="${OUTPUT_ABS}.zsync"
rm -f "${ZSYNC_PATH}"

# Run from OUTPUT_ABS_DIR so appimagetool's zsyncmake invocation writes
# ${OUTPUT_ABS}.zsync alongside the AppImage.
(
  cd "${OUTPUT_ABS_DIR}"
  ARCH="${APPIMAGE_ARCH}" APPIMAGE_EXTRACT_AND_RUN=1 "${TOOL}" \
    -u "${UPDATE_INFO}" \
    "${APPDIR}" \
    "${OUTPUT_ABS}"
)
chmod 0755 "${OUTPUT_ABS}"

if [ ! -s "${ZSYNC_PATH}" ]; then
  echo "error: expected AppImage update zsync file at '${ZSYNC_PATH}'" >&2
  exit 1
fi

echo "Built AppImage: ${OUTPUT_PATH}"
echo "Built AppImage zsync: ${OUTPUT_PATH}.zsync"

#!/usr/bin/env bash
set -euo pipefail

# Add the desktop integration files and installer to the staged Linux release
# archive, then check them with a trial installation into a temporary home.
#
# Usage:
#   packaging/linux/stage-tarball.sh <STAGE_DIR> <VERSION>
#
# STAGE_DIR must already hold the shale binary and dev.shale.app.desktop.
# Requires desktop-file-validate (desktop-file-utils) and appstreamcli (appstream).

usage="usage: stage-tarball.sh <STAGE_DIR> <VERSION>"
STAGE="$(cd "${1:?${usage}}" && pwd)"
VERSION="${2:?${usage}}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

ICON_DIR="${STAGE}/icons/hicolor/scalable/apps"
METAINFO="${STAGE}/dev.shale.app.metainfo.xml"
mkdir -p "${ICON_DIR}"
install -m 0644 "${REPO_ROOT}/packaging/assets/shale.svg" "${ICON_DIR}/shale.svg"
install -m 0755 "${SCRIPT_DIR}/install.sh" "${STAGE}/install.sh"
sed \
  -e "s|@VERSION@|${VERSION}|g" \
  -e "s|@DATE@|$(date -u +%Y-%m-%d)|g" \
  "${SCRIPT_DIR}/dev.shale.app.metainfo.xml" > "${METAINFO}"
chmod 0644 "${METAINFO}"

desktop-file-validate "${STAGE}/dev.shale.app.desktop"
appstreamcli validate --no-net "${METAINFO}"
ICON_NAME="$(sed -n 's/^Icon=//p' "${STAGE}/dev.shale.app.desktop")"
if [ ! -s "${ICON_DIR}/${ICON_NAME}.svg" ]; then
  echo "error: desktop entry icon '${ICON_NAME}' is not in the staged archive" >&2
  exit 1
fi

# The space checks that the installer quotes the path in the Exec key.
CHECK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/shale-tarball-check.XXXXXX")"
trap 'rm -rf "${CHECK_DIR}"' EXIT
CHECK_HOME="${CHECK_DIR}/home directory"
mkdir "${CHECK_HOME}"
env -i PATH=/usr/bin:/bin HOME="${CHECK_HOME}" "${STAGE}/install.sh"
desktop-file-validate "${CHECK_HOME}/.local/share/applications/dev.shale.app.desktop"
test -s "${CHECK_HOME}/.local/share/icons/hicolor/scalable/apps/${ICON_NAME}.svg"
env -i "${CHECK_HOME}/.local/bin/shale" --version

#!/usr/bin/env bash
set -euo pipefail

# Install Shale from the extracted Linux release archive for the current user.
#
# Usage:
#   ./install.sh
#
# Copies the binary to ~/.local/bin, and the desktop entry, icon and AppStream
# metadata to ${XDG_DATA_HOME:-~/.local/share}. Run it again to update.

SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
: "${HOME:?HOME must be set}"
BIN_DIR="${HOME}/.local/bin"
# The XDG specification says that a relative path must be ignored.
case "${XDG_DATA_HOME:-}" in
  /*) DATA_DIR="${XDG_DATA_HOME}" ;;
  *) DATA_DIR="${HOME}/.local/share" ;;
esac

# Quote a path for the Exec key. The value is unescaped twice, first as a desktop
# entry string and then as a quoted argument, so each backslash is doubled again.
quote_exec_path() {
  local path="$1" quoted="" char i
  for ((i = 0; i < ${#path}; i++)); do
    char="${path:i:1}"
    case "${char}" in
      \\) quoted+='\\\\' ;;
      '"' | '`' | '$') quoted+="\\\\${char}" ;;
      %) quoted+='%%' ;;
      *) quoted+="${char}" ;;
    esac
  done
  printf '"%s"' "${quoted}"
}

mkdir -p \
  "${BIN_DIR}" \
  "${DATA_DIR}/applications" \
  "${DATA_DIR}/icons/hicolor/scalable/apps" \
  "${DATA_DIR}/metainfo"

install -m 0755 "${SOURCE_DIR}/shale" "${BIN_DIR}/shale"
install -m 0644 "${SOURCE_DIR}/icons/hicolor/scalable/apps/shale.svg" \
  "${DATA_DIR}/icons/hicolor/scalable/apps/shale.svg"
install -m 0644 "${SOURCE_DIR}/dev.shale.app.metainfo.xml" \
  "${DATA_DIR}/metainfo/dev.shale.app.metainfo.xml"

# The PATH of a desktop session often lacks ~/.local/bin, so the installed entry
# names the binary by its absolute path.
EXEC_PATH="$(quote_exec_path "${BIN_DIR}/shale")"
DESKTOP_ENTRY="${DATA_DIR}/applications/dev.shale.app.desktop"
while IFS= read -r line || [ -n "${line}" ]; do
  case "${line}" in
    "Exec=shale" | "Exec=shale "*) line="Exec=${EXEC_PATH}${line#Exec=shale}" ;;
  esac
  printf '%s\n' "${line}"
done < "${SOURCE_DIR}/dev.shale.app.desktop" > "${DESKTOP_ENTRY}"
chmod 0644 "${DESKTOP_ENTRY}"

# A newer directory time makes toolkits ignore an outdated icon cache.
touch "${DATA_DIR}/icons/hicolor"

echo "Installed Shale to ${BIN_DIR}/shale"
case ":${PATH}:" in
  *":${BIN_DIR}:"*) ;;
  *) echo "Add ${BIN_DIR} to your PATH to start it from a terminal with 'shale'." ;;
esac

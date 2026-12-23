#!/usr/bin/env bash
set -euo pipefail

# Install Shale from the extracted Linux release archive for the current user.
#
# Usage:
#   ./install.sh [--replace]
#
# Copies the binary to ~/.local/bin, and the desktop entry, icon and AppStream
# metadata to ${XDG_DATA_HOME:-~/.local/share}. Run it again to update.
# It stops when a file in the way was not installed by this script, or was changed
# since. --replace replaces such files.
# There is no system-wide installation, so the script refuses to run as root.

REPLACE=""
case "$#:${1:-}" in
  0:) ;;
  1:--replace) REPLACE=1 ;;
  *)
    echo "usage: ./install.sh [--replace]" >&2
    exit 2
    ;;
esac

if [ "$(id -u)" -eq 0 ]; then
  echo "error: install.sh installs Shale for one user and must not run as root." >&2
  echo "Run it again as your normal user, without sudo." >&2
  exit 1
fi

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

APPLICATIONS_DIR="${DATA_DIR}/applications"
ICON_DIR="${DATA_DIR}/icons/hicolor/scalable/apps"
METAINFO_DIR="${DATA_DIR}/metainfo"
# Lists the checksum and path of each file that this script installed.
RECORD="${DATA_DIR}/dev.shale.app.installed-files"

# Every file is first written in full under a temporary name in its target folder,
# and only then renamed into place. A rename replaces a symbolic link instead of
# writing through it, and a failed write leaves the installed files as they were.
TEMPORARY_FILE=""
TEMPORARY_FILES=()
TARGETS=()
finish() {
  local status=$?
  # A second Ctrl-C must not stop the cleanup.
  trap '' INT TERM HUP
  if [ "${status}" -ne 0 ]; then
    # Files that were already renamed are gone from these paths, so -f is needed.
    # A signal can arrive before the newest file is in the list.
    [ -z "${TEMPORARY_FILE}" ] || rm -f "${TEMPORARY_FILE}"
    [ "${#TEMPORARY_FILES[@]}" -eq 0 ] || rm -f "${TEMPORARY_FILES[@]}"
    echo "error: the installation of Shale did not finish" >&2
  fi
  exit "${status}"
}
trap finish EXIT
# Without these, bash 5 runs the EXIT trap with status 0 after a signal.
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Reserve a temporary file for the target path $1, and return it in TEMPORARY_FILE.
reserve() {
  # Renaming a file onto a directory, or a link to one, would put it inside.
  if [ -d "$1" ]; then
    echo "error: $1 is a directory. Move it away and run this script again." >&2
    exit 1
  fi
  TEMPORARY_FILE="$(mktemp "${1%/*}/.shale-install.XXXXXX")"
  TEMPORARY_FILES+=("${TEMPORARY_FILE}")
  TARGETS+=("$1")
}

# Prepare a copy of the archive file $1 for the target path $2 with mode $3.
prepare_copy() {
  if [ ! -s "${SOURCE_DIR}/$1" ]; then
    echo "error: $1 is missing from the extracted archive, or is empty" >&2
    exit 1
  fi
  reserve "$2"
  cp "${SOURCE_DIR}/$1" "${TEMPORARY_FILE}"
  chmod "$3" "${TEMPORARY_FILE}"
}

# Print the line for RECORD that describes the content $1 at the target path $2.
record_line() {
  local checksum
  checksum="$(cksum < "$1")" || return 1
  printf '%s %s\n' "${checksum}" "$2"
}

mkdir -p "${BIN_DIR}" "${APPLICATIONS_DIR}" "${ICON_DIR}" "${METAINFO_DIR}"

# The record is reserved first, so that it is also the first file to be replaced.
reserve "${RECORD}"
RECORD_TEMPORARY="${TEMPORARY_FILE}"

# The PATH of a desktop session often lacks ~/.local/bin, so the installed entry
# names the binary by its absolute path.
EXEC_PATH="$(quote_exec_path "${BIN_DIR}/shale")"
reserve "${APPLICATIONS_DIR}/dev.shale.app.desktop"
EXEC_WRITTEN=""
while IFS= read -r line || [ -n "${line}" ]; do
  case "${line}" in
    "Exec=shale" | "Exec=shale "*)
      line="Exec=${EXEC_PATH}${line#Exec=shale}"
      EXEC_WRITTEN=1
      ;;
  esac
  printf '%s\n' "${line}"
done < "${SOURCE_DIR}/dev.shale.app.desktop" > "${TEMPORARY_FILE}"
if [ -z "${EXEC_WRITTEN}" ]; then
  echo "error: dev.shale.app.desktop in the extracted archive has no 'Exec=shale' line" >&2
  exit 1
fi
chmod 0644 "${TEMPORARY_FILE}"

prepare_copy shale "${BIN_DIR}/shale" 0755
prepare_copy icons/hicolor/scalable/apps/shale.svg "${ICON_DIR}/shale.svg" 0644
prepare_copy dev.shale.app.metainfo.xml "${METAINFO_DIR}/dev.shale.app.metainfo.xml" 0644

# The new record also keeps the lines of the installed files that are about to be
# replaced. If the renames are interrupted, the next run knows old and new files.
FOREIGN=()
for i in "${!TARGETS[@]}"; do
  target="${TARGETS[i]}"
  [ "${target}" != "${RECORD}" ] || continue
  record_line "${TEMPORARY_FILES[i]}" "${target}" >> "${RECORD_TEMPORARY}"
  if [ -e "${target}" ] || [ -L "${target}" ]; then
    # Only a regular file is read, because reading a pipe would wait forever.
    if [ -f "${target}" ] && [ -f "${RECORD}" ] \
      && line="$(record_line "${target}" "${target}")" \
      && grep -Fxq -e "${line}" "${RECORD}"; then
      printf '%s\n' "${line}" >> "${RECORD_TEMPORARY}"
    else
      FOREIGN+=("${target}")
    fi
  fi
done
chmod 0644 "${RECORD_TEMPORARY}"
if [ "${#FOREIGN[@]}" -ne 0 ] && [ -z "${REPLACE}" ]; then
  echo "error: this script did not install these files, or they were changed since:" >&2
  printf '  %s\n' "${FOREIGN[@]}" >&2
  echo "Move them away and run this script again, or run it with --replace to replace them." >&2
  exit 1
fi

for i in "${!TARGETS[@]}"; do
  mv -f "${TEMPORARY_FILES[i]}" "${TARGETS[i]}"
done

# A newer directory time makes toolkits ignore an outdated icon cache.
touch "${DATA_DIR}/icons/hicolor"

echo "Installed Shale to ${BIN_DIR}/shale"
case ":${PATH}:" in
  *":${BIN_DIR}:"*) ;;
  *) echo "Add ${BIN_DIR} to your PATH to start it from a terminal with 'shale'." ;;
esac

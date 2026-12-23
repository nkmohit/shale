#!/usr/bin/env bash
set -euo pipefail

# Check that a finished AppImage starts, uses the libraries it bundles, and does
# not leak its library or program search paths into the programs that it starts.
#
# Usage:
#   packaging/linux/smoke-appimage.sh <APPIMAGE>
#
# Requires a Linux host with the architecture of the AppImage. Needs no display.

APPIMAGE_FILE="$(readlink -f "${1:?usage: smoke-appimage.sh <APPIMAGE>}")"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/shale-appimage-smoke.XXXXXX")"
trap 'rm -rf "${WORK_DIR}"' EXIT
cd "${WORK_DIR}"

# APPIMAGE_EXTRACT_AND_RUN avoids the need for FUSE on CI runners.
REPORTED="$(env -i APPIMAGE_EXTRACT_AND_RUN=1 "${APPIMAGE_FILE}" --version)"
if [[ "${REPORTED}" != "shale "* ]]; then
  echo "error: the AppImage reported '${REPORTED}' instead of its version" >&2
  exit 1
fi

"${APPIMAGE_FILE}" --appimage-extract >/dev/null
APPDIR="$(readlink -f squashfs-root)"

# Without a working rpath the loader silently falls back to the host libraries,
# which this build host has but a user's machine may not.
LDD_OUT="$(env -i PATH=/usr/bin:/bin ldd "${APPDIR}/usr/bin/shale")"
BUNDLED_COUNT=0
for bundled in "${APPDIR}"/usr/lib/*.so*; do
  [ -e "${bundled}" ] || continue
  soname="$(basename "${bundled}")"
  loaded="$(awk -v soname="${soname}" '$1 == soname { print $3 }' <<<"${LDD_OUT}")"
  if [ -z "${loaded}" ] || [ "$(readlink -f "${loaded}")" != "${bundled}" ]; then
    echo "error: Shale loads ${soname} from '${loaded:-nowhere}' instead of the AppImage" >&2
    exit 1
  fi
  BUNDLED_COUNT=$((BUNDLED_COUNT + 1))
done
if [ "${BUNDLED_COUNT}" -eq 0 ]; then
  echo "error: the AppImage bundles no libraries" >&2
  exit 1
fi

# Put a probe in place of Shale to see the environment that its children inherit.
printf '#!/bin/sh\nexec /usr/bin/env\n' > "${APPDIR}/usr/bin/shale"
CHILD_ENV="$(env -i PATH=/usr/bin:/bin "${APPDIR}/AppRun")"
if grep -q '^LD_LIBRARY_PATH=' <<<"${CHILD_ENV}"; then
  echo "error: AppRun leaks LD_LIBRARY_PATH into child processes" >&2
  exit 1
fi
if ! grep -qx 'PATH=/usr/bin:/bin' <<<"${CHILD_ENV}"; then
  echo "error: AppRun changes the PATH of child processes" >&2
  exit 1
fi

echo "AppImage check passed: ${REPORTED}, ${BUNDLED_COUNT} bundled libraries."

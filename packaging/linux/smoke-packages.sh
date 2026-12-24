#!/usr/bin/env bash
set -euo pipefail

# Install each Linux package in a clean container and run `shale --version`.
#
# Usage:
#   packaging/linux/smoke-packages.sh <ARTIFACT_DIR> <VERSION> <BINARY_VERSION>
#
# VERSION is the label in the file names. BINARY_VERSION is the version that the
# binary must print: the workspace version, which differs on dry runs.
#
# Requires docker on a host with the architecture of the packages.

usage="usage: smoke-packages.sh <ARTIFACT_DIR> <VERSION> <BINARY_VERSION>"
ARTIFACT_DIR="$(cd "${1:?${usage}}" && pwd)"
VERSION="${2:?${usage}}"
BINARY_VERSION="${3:?${usage}}"

# The oldest supported Debian and Ubuntu, and a current Fedora. The digests are
# multi-architecture indexes.
DEBIAN_IMAGE="debian:12@sha256:b67460dbc208490b4a9bc304fbf64bdbba683ac535343686e2fe5639eeffd9e6"
UBUNTU_IMAGE="ubuntu:22.04@sha256:f8094bc50f643efc04935a4bc01e4050c7e117cfaefc6653c8215aa876f7762f"
FEDORA_IMAGE="fedora:43@sha256:f01112b9a1f1d0504ad962d9adfa401425033f8ab067e0a821904ebdde5b8ca5"

case "$(uname -m)" in
  x86_64) TARGET_TRIPLE="x86_64-unknown-linux-gnu" ;;
  aarch64 | arm64) TARGET_TRIPLE="aarch64-unknown-linux-gnu" ;;
  *)
    echo "error: unsupported architecture '$(uname -m)'" >&2
    exit 1
    ;;
esac

# smoke <image> <extension> <expected package-format path> <install and run script> [docker args...]
# The script gets the package path as $1 and must print the version last.
smoke() {
  local image="$1" extension="$2" marker_path="$3" script="$4"
  shift 4
  local package="shale-${VERSION}-${TARGET_TRIPLE}.${extension}"
  if [ ! -s "${ARTIFACT_DIR}/${package}" ]; then
    echo "error: package '${ARTIFACT_DIR}/${package}' not found" >&2
    exit 1
  fi
  echo "== ${package} in ${image%%@*}"
  local output
  output="$(docker run --rm "$@" -v "${ARTIFACT_DIR}:/packages:ro" "${image}" \
    bash -euc "${script}" smoke "/packages/${package}" "${marker_path}")"
  printf '%s\n' "${output}"
  if [ "$(printf '%s\n' "${output}" | tail -n 1)" != "shale ${BINARY_VERSION}" ]; then
    echo "error: ${package} did not report 'shale ${BINARY_VERSION}' in ${image%%@*}" >&2
    exit 1
  fi
}

# Package manager logs go to stderr so that stdout holds only the results.
# ldd catches a library that the package forgot to depend on.
# shellcheck disable=SC2016 # expanded inside the container
CHECK_INSTALLED='
grep -qx "${1##*.}" "$2"
if ldd /usr/bin/shale | grep "not found"; then exit 1; fi
shale --version'
# shellcheck disable=SC2016
INSTALL_DEB='
export DEBIAN_FRONTEND=noninteractive
apt-get update >&2
apt-get install -y --no-install-recommends "$1" >&2'
# shellcheck disable=SC2016
INSTALL_RPM='dnf install -y --setopt=install_weak_deps=False "$1" >&2'

smoke "${DEBIAN_IMAGE}" deb /usr/share/shale/package-format "${INSTALL_DEB}${CHECK_INSTALLED}"
smoke "${UBUNTU_IMAGE}" deb /usr/share/shale/package-format "${INSTALL_DEB}${CHECK_INSTALLED}"
smoke "${FEDORA_IMAGE}" rpm /usr/share/shale/package-format "${INSTALL_RPM}${CHECK_INSTALLED}"

# Flatpak starts its own sandbox inside the container, which needs --privileged.
# The bundle names Flathub as the source of its runtime.
# shellcheck disable=SC2016
smoke "${FEDORA_IMAGE}" flatpak /app/share/shale/package-format '
dnf install -y --setopt=install_weak_deps=False flatpak dbus-daemon >&2
mkdir -p /run/dbus
dbus-daemon --system --fork
dbus-run-session -- flatpak install --system -y --noninteractive "$1" >&2
dbus-run-session -- flatpak run --command=grep dev.shale.app -qx flatpak "$2"
dbus-run-session -- flatpak info --show-permissions dev.shale.app | grep -x "org.freedesktop.secrets=talk" >&2
dbus-run-session -- flatpak run dev.shale.app --version' --privileged

echo "All Linux packages installed and reported shale ${BINARY_VERSION}."

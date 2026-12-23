#!/usr/bin/env bash
# Sign the release checksum manifest with minisign.
#
# Usage:
#   packaging/scripts/sign_checksums.sh <SHA256SUMS.txt> <release-tag>
#
# Requires minisign on PATH, plus:
#   MINISIGN_SECRET_KEY  contents of the password-protected secret key file
#   MINISIGN_PASSWORD    password of that key
# Both come from the protected `release` environment of the repository.
#
# Writes <SHA256SUMS.txt>.minisig. Signing fails unless the secret key matches
# the public key compiled into Shale, so a release can never carry a signature
# that its own update checker would reject.
set -euo pipefail

MANIFEST="${1:?checksum manifest path}"
TAG="${2:?release tag}"
: "${MINISIGN_SECRET_KEY:?not set, add it to the release environment}"
: "${MINISIGN_PASSWORD:?not set, add it to the release environment}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PUBLIC_KEY="${REPO_ROOT}/crates/shale-providers/release-signing.pub"
SIGNATURE="${MANIFEST}.minisig"
# Must match release_trusted_comment() in crates/shale-providers.
TRUSTED_COMMENT="shale release ${TAG}"

umask 077
SECRET_KEY_FILE="$(mktemp)"
cleanup() {
  rm -f "${SECRET_KEY_FILE}"
}
trap cleanup EXIT
printf '%s\n' "${MINISIGN_SECRET_KEY}" > "${SECRET_KEY_FILE}"

# minisign reads the password from stdin when stdin is not a terminal.
printf '%s\n' "${MINISIGN_PASSWORD}" | minisign -S \
  -s "${SECRET_KEY_FILE}" \
  -p "${PUBLIC_KEY}" \
  -m "${MANIFEST}" \
  -x "${SIGNATURE}" \
  -t "${TRUSTED_COMMENT}"

# -H rejects the legacy format, which the update checker does not accept.
VERIFIED_COMMENT="$(minisign -V -H -Q -p "${PUBLIC_KEY}" -m "${MANIFEST}" -x "${SIGNATURE}")"
if [[ "${VERIFIED_COMMENT}" != "${TRUSTED_COMMENT}" ]]; then
  echo "::error::Signed manifest carries an unexpected trusted comment." >&2
  exit 1
fi
chmod 0644 "${SIGNATURE}"

#!/usr/bin/env bash
# Release guards for tag pushes.
#
# Tag pushes (any event other than workflow_dispatch) fail closed when Apple
# signing/notarization secrets or Windows Authenticode secrets are missing.
# workflow_dispatch keeps the unsigned dry-run path.
#
# stdout is a machine-readable plan or a version string. Secret values are
# never written to stdout or stderr.
#
#   macos-plan
#     signing=yes|no
#     notary=yes|no
#   windows-plan
#     signing=yes|no
#   print-workspace-version
#   compare-versions <ref-name> <workspace-version>
#   assert-tag-version
#     Compares ${GITHUB_REF_NAME#v} to the cargo metadata workspace version.
#   msi-version <semver>
#     Prints the 4-part Windows Installer (MSI) version for <semver>.
#   verify-artifacts <version> <directory>
#     Fails unless <directory> holds a non-empty file for every release artifact.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

usage() {
  echo "usage: release_guards.sh <macos-plan|windows-plan|print-workspace-version|compare-versions|assert-tag-version|msi-version|verify-artifacts>" >&2
  exit 2
}

is_set() {
  local name="$1"
  local value="${!name-}"
  [[ "${value}" =~ [^[:space:]] ]]
}

signing_mode() {
  if [[ "${GITHUB_EVENT_NAME:-}" == "workflow_dispatch" ]]; then
    printf 'optional\n'
  else
    printf 'required\n'
  fi
}

join_by() {
  local delimiter="$1"
  shift
  local first="$1"
  shift
  printf '%s' "${first}"
  local item
  for item in "$@"; do
    printf '%s%s' "${delimiter}" "${item}"
  done
}

collect_missing() {
  local name
  for name in "$@"; do
    if ! is_set "${name}"; then
      printf '%s\n' "${name}"
    fi
  done
}

macos_plan() {
  local missing_sign=()
  local missing_notary=()
  local name
  while IFS= read -r name; do
    [[ -n "${name}" ]] && missing_sign+=("${name}")
  done < <(collect_missing APPLE_CERTIFICATE_P12 APPLE_CERTIFICATE_PASSWORD APPLE_SIGNING_IDENTITY)
  while IFS= read -r name; do
    [[ -n "${name}" ]] && missing_notary+=("${name}")
  done < <(collect_missing APPLE_ID APPLE_APP_SPECIFIC_PASSWORD APPLE_TEAM_ID)

  if [[ "$(signing_mode)" == "required" ]]; then
    if (( ${#missing_sign[@]} > 0 || ${#missing_notary[@]} > 0 )); then
      echo "::error::Tag release requires Apple signing and notarization secrets." >&2
      if (( ${#missing_sign[@]} > 0 )); then
        echo "::error::Missing signing secrets: $(join_by ', ' "${missing_sign[@]}")" >&2
      fi
      if (( ${#missing_notary[@]} > 0 )); then
        echo "::error::Missing notarization secrets: $(join_by ', ' "${missing_notary[@]}")" >&2
      fi
      exit 1
    fi
    printf 'signing=yes\nnotary=yes\n'
    return 0
  fi

  if (( ${#missing_sign[@]} > 0 )); then
    printf 'signing=no\nnotary=no\n'
    return 0
  fi
  if (( ${#missing_notary[@]} > 0 )); then
    printf 'signing=yes\nnotary=no\n'
    return 0
  fi
  printf 'signing=yes\nnotary=yes\n'
}

windows_plan() {
  local missing=()
  local name
  while IFS= read -r name; do
    [[ -n "${name}" ]] && missing+=("${name}")
  done < <(collect_missing WINDOWS_CERTIFICATE_PFX WINDOWS_CERTIFICATE_PASSWORD)

  if (( ${#missing[@]} > 0 )); then
    if [[ "$(signing_mode)" == "required" ]]; then
      echo "::error::Tag release requires Windows Authenticode signing secrets: $(join_by ', ' "${missing[@]}")" >&2
      exit 1
    fi
    printf 'signing=no\n'
    return 0
  fi
  printf 'signing=yes\n'
}

find_python() {
  local candidate
  for candidate in python3 python; do
    if command -v "${candidate}" >/dev/null 2>&1 \
      && "${candidate}" -c 'import sys; sys.exit(0)' >/dev/null 2>&1; then
      printf '%s\n' "${candidate}"
      return 0
    fi
  done
  echo "error: python3/python not found in PATH" >&2
  return 1
}

workspace_version_from_metadata() {
  local py
  py="$(find_python)"
  (
    cd "${REPO_ROOT}"
    cargo metadata --format-version 1 --no-deps --locked
  ) | "${py}" -c '
import json
import sys

try:
    meta = json.load(sys.stdin)
except json.JSONDecodeError:
    sys.stderr.write("error: cargo metadata did not return JSON\n")
    sys.exit(1)

members = set(meta.get("workspace_members") or [])
chosen = [pkg for pkg in meta.get("packages") or [] if pkg.get("id") in members]
if not chosen:
    sys.stderr.write("error: cargo metadata returned no workspace members\n")
    sys.exit(1)

versions = sorted({pkg.get("version", "") for pkg in chosen})
if len(versions) != 1:
    described = ", ".join(
        "{} {}".format(pkg.get("name", "?"), pkg.get("version", "?"))
        for pkg in sorted(chosen, key=lambda pkg: pkg.get("name", ""))
    )
    sys.stderr.write(
        f"error: workspace members do not share one version: {described}\n"
    )
    sys.exit(1)

app = [pkg for pkg in chosen if pkg.get("name") == "shale-app"]
if len(app) != 1 or app[0].get("version") != versions[0]:
    sys.stderr.write(
        "error: shale-app version does not match the workspace version\n"
    )
    sys.exit(1)

sys.stdout.write(versions[0] + "\n")
' | tr -d '\r'
}

semver_ok() {
  [[ "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]
}

compare_versions() {
  local ref_name="$1"
  local workspace_version="$2"
  local tag_version="${ref_name#v}"
  if [[ -z "${tag_version}" || -z "${workspace_version}" || "${tag_version}" != "${workspace_version}" ]]; then
    echo "::error::Release tag ${ref_name} (${tag_version}) does not match cargo metadata workspace version ${workspace_version}." >&2
    exit 1
  fi
  echo "Release tag ${ref_name} matches cargo metadata workspace version ${workspace_version}."
}

assert_tag_version() {
  local ref_name="${GITHUB_REF_NAME:-}"
  if [[ -z "${ref_name}" ]]; then
    echo "::error::GITHUB_REF_NAME is empty; cannot compare the release tag to the workspace version." >&2
    exit 1
  fi
  local workspace_version
  workspace_version="$(workspace_version_from_metadata)"
  workspace_version="${workspace_version//$'\r'/}"
  workspace_version="${workspace_version//$'\n'/}"
  if ! semver_ok "${workspace_version}"; then
    if [[ "${workspace_version}" =~ ^[0-9A-Za-z.+-]+$ ]]; then
      echo "::error::cargo metadata workspace version '${workspace_version}' is not a semantic version." >&2
    else
      echo "::error::cargo metadata returned a workspace version that is not a semantic version." >&2
    fi
    exit 1
  fi
  compare_versions "${ref_name}" "${workspace_version}"
}

msi_version() {
  local version="$1"
  local py
  py="$(find_python)"
  (
    cd "${REPO_ROOT}"
    "${py}" packaging/scripts/render_manifests.py --print-msi-version "${version}"
  ) | tr -d '\r'
}

# Every file that a release must publish, one per line. SHA256SUMS.txt covers
# whatever the build jobs uploaded, so a missing file would otherwise go unnoticed.
expected_artifacts() {
  local version="$1"
  local arch extension
  for arch in aarch64 x86_64; do
    for extension in app.tar.gz dmg; do
      printf 'shale-%s-%s-apple-darwin.%s\n' "${version}" "${arch}" "${extension}"
    done
    for extension in tar.gz AppImage AppImage.zsync deb rpm flatpak; do
      printf 'shale-%s-%s-unknown-linux-gnu.%s\n' "${version}" "${arch}" "${extension}"
    done
    printf 'shale-%s-%s-pc-windows-msvc.zip\n' "${version}" "${arch}"
    printf 'shale-%s-%s.msi\n' "${version}" "${arch}"
  done
}

verify_artifacts() {
  local version="$1"
  local directory="$2"
  local incomplete=0
  local name
  while IFS= read -r name; do
    if [[ ! -s "${directory}/${name}" ]]; then
      echo "::error::Release artifact ${name} is missing or empty." >&2
      incomplete=1
    fi
  done < <(expected_artifacts "${version}")
  if (( incomplete )); then
    exit 1
  fi
  echo "Every release artifact for ${version} is present."
}

main() {
  local cmd="${1:-}"
  case "${cmd}" in
    macos-plan)
      macos_plan
      ;;
    windows-plan)
      windows_plan
      ;;
    print-workspace-version)
      workspace_version_from_metadata
      ;;
    compare-versions)
      if [[ $# -ne 3 ]]; then
        echo "usage: release_guards.sh compare-versions <ref-name> <workspace-version>" >&2
        exit 2
      fi
      compare_versions "$2" "$3"
      ;;
    assert-tag-version)
      assert_tag_version
      ;;
    msi-version)
      if [[ $# -ne 2 ]]; then
        echo "usage: release_guards.sh msi-version <semver>" >&2
        exit 2
      fi
      msi_version "$2"
      ;;
    verify-artifacts)
      if [[ $# -ne 3 ]]; then
        echo "usage: release_guards.sh verify-artifacts <version> <directory>" >&2
        exit 2
      fi
      verify_artifacts "$2" "$3"
      ;;
    *)
      usage
      ;;
  esac
}

main "$@"

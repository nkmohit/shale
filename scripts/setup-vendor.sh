#!/usr/bin/env bash
# Reproducibly populate git-ignored vendor/gpui-kit and vendor/gpui reference
# sources matching the exact revisions pinned in Cargo.toml and Cargo.lock.
#
# Usage:
#   ./scripts/setup-vendor.sh           # Verify pins and populate vendor/
#   ./scripts/setup-vendor.sh --check   # Verify pins against Cargo.toml/Cargo.lock only
#   ./scripts/setup-vendor.sh --force   # Re-fetch vendor/ even if already present

set -euo pipefail

EXPECTED_GPUI_KIT_REPO="https://github.com/longbridge/gpui-kit"
EXPECTED_GPUI_KIT_REV="5b27044858b2c29dfc3dfaccd119e474b8625738"
EXPECTED_GPUI_VERSION="0.3.0"
EXPECTED_GPUI_CHECKSUM="92c8921628e3982138048a3f759d156040a440ca299c99977a8472e4c311035c"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CARGO_TOML="$REPO_ROOT/Cargo.toml"
CARGO_LOCK="$REPO_ROOT/Cargo.lock"
VENDOR_DIR="$REPO_ROOT/vendor"
GPUI_KIT_DIR="$VENDOR_DIR/gpui-kit"
GPUI_DIR="$VENDOR_DIR/gpui"

CHECK_ONLY=0
FORCE=0
TMP_CRATE=""

cleanup() {
  if [[ -n "$TMP_CRATE" ]]; then
    rm -f "$TMP_CRATE"
  fi
}
trap cleanup EXIT

usage() {
  cat <<'EOF'
Usage: scripts/setup-vendor.sh [--check] [--force] [-h|--help]

Populate git-ignored vendor/gpui-kit and vendor/gpui reference sources at the
exact revisions pinned in Cargo.toml and Cargo.lock.

Options:
  --check    Validate pinned revisions against Cargo.toml and Cargo.lock without
             modifying vendor/ or performing network requests.
  --force    Remove and re-populate vendor/gpui-kit and vendor/gpui even if the
             pinned revisions are already present.
  -h, --help Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check)
      CHECK_ONLY=1
      shift
      ;;
    --force)
      FORCE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

die() {
  echo "error: $*" >&2
  exit 1
}

parse_cargo_toml_gpui_kit_rev() {
  awk '
    { sub(/\r$/, "") }
    /^gpui-kit[[:space:]]*=/ {
      if (match($0, /rev[[:space:]]*=[[:space:]]*"[^"]+"/)) {
        val = substr($0, RSTART, RLENGTH)
        sub(/^rev[[:space:]]*=[[:space:]]*"/, "", val)
        sub(/"$/, "", val)
        print val
        exit 0
      }
    }
  ' "$CARGO_TOML"
}

parse_cargo_lock_gpui_kit_rev() {
  awk '
    { sub(/\r$/, "") }
    /^\[\[package\]\]$/ { in_pkg = 0; next }
    /^name = "gpui-kit"$/ { in_pkg = 1; next }
    in_pkg && /^source = / {
      if (match($0, /#[0-9a-f]+/)) {
        print substr($0, RSTART + 1, RLENGTH - 1)
        exit 0
      }
    }
  ' "$CARGO_LOCK"
}

parse_cargo_lock_gpui_entries() {
  awk '
    { sub(/\r$/, "") }
    /^\[\[package\]\]$/ {
      if (in_gpui) {
        print ver " " chk
      }
      in_gpui = 0
      ver = ""
      chk = ""
      next
    }
    /^name = "gpui"$/ { in_gpui = 1; next }
    in_gpui && /^version = "/ {
      ver = $0
      sub(/^version = "/, "", ver)
      sub(/"$/, "", ver)
      next
    }
    in_gpui && /^checksum = "/ {
      chk = $0
      sub(/^checksum = "/, "", chk)
      sub(/"$/, "", chk)
      next
    }
    END {
      if (in_gpui) {
        print ver " " chk
      }
    }
  ' "$CARGO_LOCK"
}

verify_pins() {
  [[ -f "$CARGO_TOML" ]] || die "Cargo.toml not found at $CARGO_TOML"
  [[ -f "$CARGO_LOCK" ]] || die "Cargo.lock not found at $CARGO_LOCK"

  local toml_rev lock_rev gpui_lines gpui_count lock_gpui_ver lock_gpui_chk

  toml_rev="$(parse_cargo_toml_gpui_kit_rev)"
  [[ -n "$toml_rev" ]] || die "could not find pinned gpui-kit rev in $CARGO_TOML"

  if [[ "$toml_rev" != "$EXPECTED_GPUI_KIT_REV" ]]; then
    die "gpui-kit rev in Cargo.toml ($toml_rev) does not match scripts/setup-vendor.sh ($EXPECTED_GPUI_KIT_REV); update scripts/setup-vendor.sh to match"
  fi

  lock_rev="$(parse_cargo_lock_gpui_kit_rev)"
  [[ -n "$lock_rev" ]] || die "could not find pinned gpui-kit rev in $CARGO_LOCK"

  if [[ "$lock_rev" != "$toml_rev" ]]; then
    die "gpui-kit rev in Cargo.lock ($lock_rev) does not match Cargo.toml ($toml_rev)"
  fi

  gpui_lines="$(parse_cargo_lock_gpui_entries)"
  gpui_count="$(printf '%s\n' "$gpui_lines" | awk 'NF > 0 { n++ } END { print n + 0 }')"
  if [[ "$gpui_count" -ne 1 ]]; then
    die "expected exactly 1 gpui package in Cargo.lock, found $gpui_count"
  fi

  read -r lock_gpui_ver lock_gpui_chk <<< "$gpui_lines"
  if [[ "$lock_gpui_ver" != "$EXPECTED_GPUI_VERSION" ]]; then
    die "gpui version in Cargo.lock ($lock_gpui_ver) does not match scripts/setup-vendor.sh ($EXPECTED_GPUI_VERSION); update scripts/setup-vendor.sh to match"
  fi
  if [[ "$lock_gpui_chk" != "$EXPECTED_GPUI_CHECKSUM" ]]; then
    die "gpui checksum in Cargo.lock ($lock_gpui_chk) does not match scripts/setup-vendor.sh ($EXPECTED_GPUI_CHECKSUM); update scripts/setup-vendor.sh to match"
  fi
}

compute_sha256() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    die "neither sha256sum nor shasum is installed; cannot verify crate checksum"
  fi
}

setup_gpui_kit() {
  if [[ "$FORCE" -eq 0 && -d "$GPUI_KIT_DIR/.git" ]]; then
    local current_rev
    current_rev="$(git -C "$GPUI_KIT_DIR" rev-parse HEAD 2>/dev/null || true)"
    if [[ "$current_rev" == "$EXPECTED_GPUI_KIT_REV" ]]; then
      echo "vendor/gpui-kit already at pinned rev $EXPECTED_GPUI_KIT_REV"
      return 0
    fi
  fi

  command -v git >/dev/null 2>&1 || die "git is required to fetch vendor/gpui-kit"

  echo "Fetching gpui-kit @ $EXPECTED_GPUI_KIT_REV into vendor/gpui-kit..."
  rm -rf "$GPUI_KIT_DIR"
  mkdir -p "$GPUI_KIT_DIR"

  git init -q "$GPUI_KIT_DIR"
  git -C "$GPUI_KIT_DIR" remote add origin "$EXPECTED_GPUI_KIT_REPO"
  if ! git -C "$GPUI_KIT_DIR" fetch --depth 1 origin "$EXPECTED_GPUI_KIT_REV"; then
    git -C "$GPUI_KIT_DIR" fetch origin "$EXPECTED_GPUI_KIT_REV"
  fi
  git -C "$GPUI_KIT_DIR" checkout --detach -q FETCH_HEAD

  local actual_rev
  actual_rev="$(git -C "$GPUI_KIT_DIR" rev-parse HEAD)"
  if [[ "$actual_rev" != "$EXPECTED_GPUI_KIT_REV" ]]; then
    die "checked out gpui-kit rev ($actual_rev) does not match expected ($EXPECTED_GPUI_KIT_REV)"
  fi
  echo "Populated vendor/gpui-kit @ $actual_rev"
}

find_local_cargo_gpui_src() {
  local cargo_home="${CARGO_HOME:-$HOME/.cargo}"
  local candidate
  for candidate in "$cargo_home"/registry/src/*/gpui-"$EXPECTED_GPUI_VERSION"; do
    if [[ -d "$candidate" && -f "$candidate/Cargo.toml" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

setup_gpui() {
  local stamp_file="$GPUI_DIR/.shale-vendor-version"
  local expected_stamp="$EXPECTED_GPUI_VERSION $EXPECTED_GPUI_CHECKSUM"

  if [[ "$FORCE" -eq 0 && -f "$stamp_file" ]]; then
    local current_stamp
    current_stamp="$(tr -d '\r' < "$stamp_file")"
    if [[ "$current_stamp" == "$expected_stamp" ]]; then
      echo "vendor/gpui already at pinned version $EXPECTED_GPUI_VERSION"
      return 0
    fi
  fi

  rm -rf "$GPUI_DIR"
  mkdir -p "$GPUI_DIR"

  local cached_src=""
  if cached_src="$(find_local_cargo_gpui_src 2>/dev/null)"; then
    echo "Copying gpui $EXPECTED_GPUI_VERSION from Cargo registry cache into vendor/gpui..."
    cp -R "$cached_src"/. "$GPUI_DIR"/
    printf '%s\n' "$expected_stamp" > "$stamp_file"
    echo "Populated vendor/gpui @ $EXPECTED_GPUI_VERSION (from Cargo cache)"
    return 0
  fi

  command -v curl >/dev/null 2>&1 || die "curl is required to download gpui $EXPECTED_GPUI_VERSION"
  command -v tar >/dev/null 2>&1 || die "tar is required to extract gpui $EXPECTED_GPUI_VERSION"

  local tmp_dir="${TMPDIR:-/tmp}"
  tmp_dir="${tmp_dir%/}"
  TMP_CRATE="$(mktemp "${tmp_dir}/gpui-${EXPECTED_GPUI_VERSION}.XXXXXX")"

  local crate_url="https://static.crates.io/crates/gpui/gpui-${EXPECTED_GPUI_VERSION}.crate"
  echo "Downloading gpui $EXPECTED_GPUI_VERSION from crates.io..."
  curl -fsSL "$crate_url" -o "$TMP_CRATE"

  local actual_chk
  actual_chk="$(compute_sha256 "$TMP_CRATE")"
  if [[ "$actual_chk" != "$EXPECTED_GPUI_CHECKSUM" ]]; then
    die "downloaded gpui-${EXPECTED_GPUI_VERSION}.crate checksum ($actual_chk) does not match Cargo.lock ($EXPECTED_GPUI_CHECKSUM)"
  fi

  tar -xzf "$TMP_CRATE" -C "$GPUI_DIR" --strip-components=1
  rm -f "$TMP_CRATE"
  TMP_CRATE=""
  printf '%s\n' "$expected_stamp" > "$stamp_file"
  echo "Populated vendor/gpui @ $EXPECTED_GPUI_VERSION (verified sha256)"
}

verify_pins

if [[ "$CHECK_ONLY" -eq 1 ]]; then
  echo "OK: scripts/setup-vendor.sh matches Cargo.toml and Cargo.lock (gpui-kit=$EXPECTED_GPUI_KIT_REV, gpui=$EXPECTED_GPUI_VERSION)"
  exit 0
fi

mkdir -p "$VENDOR_DIR"
setup_gpui_kit
setup_gpui

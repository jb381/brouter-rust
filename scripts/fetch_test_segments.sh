#!/usr/bin/env bash
# Downloads the four map files (about 760 MB) the route corpus needs, unless they are there
# and intact already.
set -euo pipefail

required_tiles=(E5_N45.rd5 E5_N50.rd5 E10_N45.rd5 E10_N50.rd5)

usage() {
  cat <<'TXT'
Usage: scripts/fetch_test_segments.sh [--force] [<dir>]

Downloads the four map files (about 760 MB) the route corpus needs, unless they
are already present and intact.

Target directory precedence:
  1. <dir> positional argument
  2. $BROUTER_SEGMENTS_DIR
  3. <repo-root>/segments-full

Options:
  --force   download into this worktree even if the main checkout already has
            intact tiles (CI also disables the linked-worktree skip)
  -h, --help
            show this help message
TXT
}

has_required_tiles() {
  local dir="$1"
  local tile
  for tile in "${required_tiles[@]}"; do
    [[ -f "${dir}/${tile}" ]] || return 1
  done
  return 0
}

force=
dir=
dir_explicit=
while [[ $# -gt 0 ]]; do
  case "$1" in
    --force) force=1; shift ;;
    -h | --help) usage; exit 0 ;;
    -*) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    *)
      if [[ -n "$dir_explicit" ]]; then
        echo "Unexpected extra argument: $1" >&2
        usage >&2
        exit 2
      fi
      dir="$1"
      dir_explicit=1
      shift
      ;;
  esac
done

orig_pwd="$(pwd -P)"
resolve_path() {
  local p="$1"
  if [[ "$p" = /* ]]; then
    printf '%s\n' "$p"
  else
    printf '%s/%s\n' "$orig_pwd" "$p"
  fi
}

if [[ -n "$dir_explicit" ]]; then
  dir="$(resolve_path "$dir")"
elif [[ -n "${BROUTER_SEGMENTS_DIR:-}" ]]; then
  dir="$(resolve_path "$BROUTER_SEGMENTS_DIR")"
fi

repo_root="$(cd "$(git rev-parse --show-toplevel)" && pwd -P)"
common_dir="$(cd "$(git rev-parse --git-common-dir)" && pwd -P)"
common_root="$(dirname "$common_dir")"

cd "$repo_root"
dir="${dir:-${repo_root}/segments-full}"

cargo build --release --locked -p brouter-server --bin brouter
brouter="${CARGO_TARGET_DIR:-target}/release/brouter"

if has_required_tiles "$dir"; then
  "$brouter" check "$dir" && exit 0
  echo "Some map files in ${dir} are damaged. Delete them and run this again." >&2
  [[ -n "${CI:-}" ]] || exit 1
  rm -rf "$dir"
fi

if [[ -z "$force" && -z "${CI:-}" && -z "$dir_explicit" && -z "${BROUTER_SEGMENTS_DIR:-}" && "$common_root" != "$repo_root" ]]; then
  common_segments="${common_root}/segments-full"
  if has_required_tiles "$common_segments" && "$brouter" check "$common_segments"; then
    echo "Main checkout already has intact map files in ${common_segments} (compare_routes.sh auto-discovers them)."
    echo "For route_suite/run_route_suite.py/bench_vs_java.py, pass --segments ${common_segments} or run with --force."
    exit 0
  fi
fi
for attempt in 1 2 3 4; do
  if "$brouter" download --output "$dir" E5_N45 E5_N50 E10_N45 E10_N50; then
    exec "$brouter" check "$dir"
  fi
  sleep $((attempt * 5))
done
echo "Could not download the map files." >&2
exit 1

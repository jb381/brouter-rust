#!/usr/bin/env bash
set -euo pipefail

required_tiles=(E5_N45.rd5 E5_N50.rd5 E10_N45.rd5 E10_N50.rd5)

usage() {
  cat <<'TXT'
Usage: scripts/compare_routes.sh [options] [<git ref>]

Did a change alter any route, and with --speed, did it make anything slower?

Calculates the same real-world routes with <git ref> and with the working tree,
and fails if any answer differs in a single byte. Without a ref it compares with
the commit where this branch left origin/main.

Both versions use the same map files, but each uses its own profiles, so a
changed profile shows up as changed routes.

Options:
  --speed             also compare instructions, time, and memory, and fail if
                      they grow (see scripts/compare_speed.py)
  --rounds <n>        timed runs per version with --speed (default: 6)
  --preset <name>     smoke, quick (default), medium, or full
  --segments <dir>    map files directory (overrides BROUTER_SEGMENTS_DIR and
                      auto-discovery)
  --threads <n>       routes calculated at the same time (default: 4)
  --out <dir>         reports (default: target/compare-routes)

Map file discovery (when --segments is not given):
  1. $BROUTER_SEGMENTS_DIR
  2. <repo-root>/segments-full
  3. <main-worktree>/segments-full (for linked git worktrees)
  4. ${XDG_CACHE_HOME:-$HOME/.cache}/brouter-rust/segments-full

Exit status: 0 no difference, 10 routes differ, 20 more expensive, 30 both,
anything else: the comparison did not work.

Get the map files with: scripts/fetch_test_segments.sh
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

missing_tiles() {
  local dir="$1"
  local tile
  local missing=()
  for tile in "${required_tiles[@]}"; do
    [[ -f "${dir}/${tile}" ]] || missing+=("$tile")
  done
  if ((${#missing[@]} > 0)); then
    echo "${missing[*]}"
    return 1
  fi
  return 0
}

preset=quick
segments=
segments_explicit=
threads=4
out="target/compare-routes"
out_explicit=
speed=
rounds=6
ref=
ref_set=
while [[ $# -gt 0 ]]; do
  case "$1" in
    --preset)
      [[ $# -ge 2 ]] || { usage >&2; exit 2; }
      preset="$2"
      shift 2
      ;;
    --segments)
      [[ $# -ge 2 ]] || { usage >&2; exit 2; }
      segments="$2"
      segments_explicit=1
      shift 2
      ;;
    --threads)
      [[ $# -ge 2 ]] || { usage >&2; exit 2; }
      threads="$2"
      shift 2
      ;;
    --out)
      [[ $# -ge 2 ]] || { usage >&2; exit 2; }
      out="$2"
      out_explicit=1
      shift 2
      ;;
    --rounds)
      [[ $# -ge 2 ]] || { usage >&2; exit 2; }
      rounds="$2"
      shift 2
      ;;
    --speed) speed=1; shift ;;
    -h | --help) usage; exit 0 ;;
    -*) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    *)
      if [[ -n "$ref_set" ]]; then
        echo "Unexpected extra argument: $1" >&2
        usage >&2
        exit 2
      fi
      ref="$1"
      ref_set=1
      shift
      ;;
  esac
done

orig_pwd="$(pwd)"
resolve_path() {
  local p="$1"
  if [[ "$p" = /* ]]; then
    realpath -m "$p"
  else
    realpath -m "${orig_pwd}/${p}"
  fi
}

if [[ -n "$segments_explicit" ]]; then
  segments="$(resolve_path "$segments")"
elif [[ -n "${BROUTER_SEGMENTS_DIR:-}" ]]; then
  segments="$(resolve_path "$BROUTER_SEGMENTS_DIR")"
fi

if [[ -n "$out_explicit" ]]; then
  out="$(resolve_path "$out")"
fi

repo_root="$(realpath -m "$(git rev-parse --show-toplevel)")"
common_dir="$(git rev-parse --path-format=absolute --git-common-dir)"
common_root="$(realpath -m "$(dirname "$common_dir")")"

cd "$repo_root"

if [[ -z "$segments" ]]; then
  cache_base="${XDG_CACHE_HOME:-}"
  if [[ -z "$cache_base" && -n "${HOME:-}" ]]; then
    cache_base="${HOME}/.cache"
  fi
  if has_required_tiles "${repo_root}/segments-full"; then
    segments="${repo_root}/segments-full"
  elif [[ "$common_root" != "$repo_root" ]] && has_required_tiles "${common_root}/segments-full"; then
    segments="${common_root}/segments-full"
  elif [[ -n "$cache_base" ]] && has_required_tiles "${cache_base}/brouter-rust/segments-full"; then
    segments="$(realpath -m "${cache_base}/brouter-rust/segments-full")"
  else
    segments="${repo_root}/segments-full"
  fi
fi

echo "Using map files from: ${segments}"
if ! missing_list="$(missing_tiles "$segments")"; then
  echo "Missing required map files in ${segments}: ${missing_list}" >&2
  echo "Run scripts/fetch_test_segments.sh or set BROUTER_SEGMENTS_DIR to a directory with all 4 tiles." >&2
  exit 2
fi

if [[ -z "$ref_set" ]]; then
  if ! ref="$(git merge-base origin/main HEAD 2>/dev/null)"; then
    echo "Could not determine base commit from 'git merge-base origin/main HEAD'." >&2
    echo "Fetch origin/main or pass an explicit <git ref>." >&2
    exit 2
  fi
fi
base="$(git rev-parse --verify --quiet "${ref}^{commit}")" || {
  echo "Unknown git ref: ${ref}" >&2
  exit 2
}

mkdir -p "$out"
out="$(realpath "$out")"
segments="$(realpath "$segments")"
target="$(realpath -m "${CARGO_TARGET_DIR:-target}")"
source_dir="${out}/source-${base:0:12}"
remove_source() {
  git worktree remove --force "$source_dir" 2>/dev/null || true
}
trap remove_source EXIT
remove_source
git worktree add --quiet --detach "$source_dir" "$base"

# Each version needs its own target directory. In a shared one, cargo takes the older files of
# one version for already built by the other, and the script compares a program with itself.
build() {
  (cd "$1" && CARGO_TARGET_DIR="$2" cargo build --release --locked \
    -p brouter-server --example route_suite)
  cp "$2/release/examples/route_suite" "$3"
}
echo "Building ${base:0:12} ..."
build "$source_dir" "${out}/build" "${out}/route_suite-before"
echo "Building the working tree ..."
build . "$target" "${out}/route_suite-after"

if cmp --silent "${out}/route_suite-before" "${out}/route_suite-after"; then
  echo "Both versions compile to the same program, so their routes cannot differ."
fi

common=(--suite "${PWD}/fixtures/route-suite/routes.json" --segments "$segments"
  --preset "$preset" --threads "$threads" --quiet)
echo "Calculating routes with ${base:0:12} ..."
"${out}/route_suite-before" "${common[@]}" --profiles "${source_dir}/fixtures/profiles2" \
  --json-out "${out}/before.json" >"${out}/before.log"
echo "Calculating routes with the working tree ..."
result=0
if "${out}/route_suite-after" "${common[@]}" --profiles fixtures/profiles2 \
  --compare-baseline "${out}/before.json" --strict-parity \
  --json-out "${out}/after.json" --markdown-out "${out}/report.md" >"${out}/after.log" 2>&1; then
  grep "Functional parity" "${out}/after.log" || true
  echo "All routes of the preset '${preset}' are identical to ${base:0:12}."
else
  cat "${out}/after.log"
  grep --quiet "Functional parity" "${out}/after.log" || exit 1 # not even compared
  echo "Routes differ from ${base:0:12}. Details: ${out}/report.md" >&2
  result=10
fi

if [[ -n "$speed" ]]; then
  echo "Comparing speed ..."
  speed_result=0
  python3 scripts/compare_speed.py --suite fixtures/route-suite/routes.json \
    --segments "$segments" --out "$out" --rounds "$rounds" \
    --before "${out}/route_suite-before" --before-profiles "${source_dir}/fixtures/profiles2" \
    --after "${out}/route_suite-after" --after-profiles fixtures/profiles2 || speed_result=$?
  case "$speed_result" in
    0) ;;
    20) result=$((result + 20)) ;;
    *) exit "$speed_result" ;;
  esac
fi
exit "$result"

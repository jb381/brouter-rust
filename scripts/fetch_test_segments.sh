#!/usr/bin/env bash
# Downloads the four map files (about 760 MB) the route corpus needs, unless they are there
# and intact already.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
dir="${1:-segments-full}"
cargo build --release --locked -p brouter-server --bin brouter
brouter="${CARGO_TARGET_DIR:-target}/release/brouter"

if compgen -G "${dir}/*.rd5" >/dev/null; then
  "$brouter" check "$dir" && exit 0
  echo "Some map files in ${dir} are damaged. Delete them and run this again." >&2
  [[ -n "${CI:-}" ]] || exit 1
  rm -rf "$dir"
fi
for attempt in 1 2 3 4; do
  if "$brouter" download --output "$dir" E5_N45 E5_N50 E10_N45 E10_N50; then
    exec "$brouter" check "$dir"
  fi
  sleep $((attempt * 5))
done
echo "Could not download the map files." >&2
exit 1

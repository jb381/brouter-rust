#!/usr/bin/env bash
# Fetch Geofabrik OSM .pbf + .poly extracts, build a verified immutable .bpoi v1 POI release,
# and atomically publish v1/current.json into POIS_DIR (e.g. a GCS FUSE mount).
#
# Environment variables:
#   POIS_DIR           Target POI dataset root (default: /data/segments/pois)
#   POI_REGION_PRESET  pilot | dach | central-europe | europe (default: pilot)
#   POI_EXTRACTS       Optional space-separated Geofabrik paths (overrides POI_REGION_PRESET)
#   POI_BASE_URL       Geofabrik base URL (default: https://download.geofabrik.de)
#   POI_MAX_AGE_DAYS   Refresh cached PBFs older than N days (default: 7)
#   POI_MAX_PBF_MB     Per-extract PBF size cap in MiB (default: 2048 for 8 GiB Cloud Run Jobs)
#   POI_WORK_DIR       Scratch directory for PBF staging & Pass-1 way spools (default: /tmp/brouter-poi-work)
#   POI_RELEASE_ID     Optional explicit immutable release ID (default: r<unix_timestamp>)
#   POI_FORCE          Set to 1 to force re-download of all extracts (default: 0)
#   BROUTER_BIN        Path to brouter binary (default: /usr/local/bin/brouter)

set -euo pipefail

POIS_DIR="${POIS_DIR:-/data/segments/pois}"
POI_REGION_PRESET="${POI_REGION_PRESET:-pilot}"
POI_BASE_URL="${POI_BASE_URL:-https://download.geofabrik.de}"
POI_MAX_AGE_DAYS="${POI_MAX_AGE_DAYS:-7}"
POI_MAX_PBF_MB="${POI_MAX_PBF_MB:-2048}"
POI_WORK_DIR="${POI_WORK_DIR:-/tmp/brouter-poi-work}"
POI_FORCE="${POI_FORCE:-0}"
BROUTER_BIN="${BROUTER_BIN:-/usr/local/bin/brouter}"

mkdir -p "$POIS_DIR" "$POI_WORK_DIR"
RUN_WORK_DIR="$(mktemp -d "${POI_WORK_DIR%/}/run.XXXXXX")"

cleanup() {
  rm -rf "$RUN_WORK_DIR"
}
trap cleanup EXIT

args=(
  pois sync
  --base-url "$POI_BASE_URL"
  --work-dir "$RUN_WORK_DIR"
  --output "$POIS_DIR"
  --max-age-days "$POI_MAX_AGE_DAYS"
  --max-pbf-mb "$POI_MAX_PBF_MB"
)

if [[ -n "${POI_EXTRACTS:-}" ]]; then
  read -r -a extra_extracts <<< "$POI_EXTRACTS"
  for ext in "${extra_extracts[@]}"; do
    args+=(--extract "$ext")
  done
else
  args+=(--region "$POI_REGION_PRESET")
fi

if [[ -n "${POI_RELEASE_ID:-}" ]]; then
  args+=(--release-id "$POI_RELEASE_ID")
fi

if [[ "$POI_FORCE" == "1" ]]; then
  args+=(--force)
fi

echo "Running POI sync: target=${POIS_DIR} preset=${POI_REGION_PRESET} max_pbf_mb=${POI_MAX_PBF_MB}"
"$BROUTER_BIN" "${args[@]}"

echo "Verifying published POI release..."
"$BROUTER_BIN" pois check "$POIS_DIR"
"$BROUTER_BIN" pois status "$POIS_DIR"

#!/usr/bin/env bash
# Sync CRC32-verified 5°x5° .rd5 tiles into SEGMENTS_DIR (e.g. a GCS FUSE mount).
#
# Each tile is downloaded and CRC32-verified in local /tmp first so GCS FUSE does
# not incur double-read verification overhead, then written once to SEGMENTS_DIR.
#
# Environment variables:
#   SEGMENTS_DIR      Target directory (default: /data/segments)
#   REGION_PRESET     dach | central-europe | europe (default: europe)
#   TILES             Optional explicit space-separated tile list (overrides REGION_PRESET)
#   SEGMENTS_BASE_URL Upstream mirror (default: https://brouter.de/brouter/segments4)
#   FORCE_REFRESH     Set to 1 to re-download all tiles (default: 0)
#   MAX_AGE_DAYS      If > 0, refresh tiles older than N days (default: 0 = never refresh existing)
#   BROUTER_BIN       Path to brouter binary (default: /usr/local/bin/brouter)

set -euo pipefail

SEGMENTS_DIR="${SEGMENTS_DIR:-/data/segments}"
REGION_PRESET="${REGION_PRESET:-europe}"
SEGMENTS_BASE_URL="${SEGMENTS_BASE_URL:-https://brouter.de/brouter/segments4}"
FORCE_REFRESH="${FORCE_REFRESH:-0}"
MAX_AGE_DAYS="${MAX_AGE_DAYS:-0}"
BROUTER_BIN="${BROUTER_BIN:-/usr/local/bin/brouter}"
STAGE_DIR="$(mktemp -d /tmp/brouter-rd5-stage.XXXXXX)"

cleanup() {
  rm -rf "$STAGE_DIR"
}
trap cleanup EXIT

mkdir -p "$SEGMENTS_DIR"

if [[ -n "${TILES:-}" ]]; then
  TILE_LIST="$TILES"
else
  case "$REGION_PRESET" in
    dach)
      TILE_LIST="E5_N45 E10_N45 E5_N50 E10_N50"
      ;;
    central-europe)
      TILE_LIST="
        E0_N45 E5_N45 E10_N45 E15_N45
        W5_N50 E0_N50 E5_N50 E10_N50 E15_N50
        E5_N40 E10_N40 E15_N40
        E5_N55 E10_N55
      "
      ;;
    europe)
      TILE_LIST="
        W10_N35 W5_N35 E0_N35 E5_N35 E10_N35 E15_N35 E20_N35 E25_N35
        W10_N40 W5_N40 E0_N40 E5_N40 E10_N40 E15_N40 E20_N40 E25_N40
        W5_N45 E0_N45 E5_N45 E10_N45 E15_N45 E20_N45 E25_N45
        W10_N50 W5_N50 E0_N50 E5_N50 E10_N50 E15_N50 E20_N50 E25_N50
        W10_N55 W5_N55 E5_N55 E10_N55 E15_N55 E20_N55 E25_N55
        W25_N60 W20_N60 W5_N60 E0_N60 E5_N60 E10_N60 E15_N60 E20_N60 E25_N60 E30_N60
        W25_N65 W20_N65 W15_N65 E10_N65 E15_N65 E20_N65 E25_N65 E30_N65
        E15_N70 E20_N70 E25_N70 E30_N70
      "
      ;;
    *)
      echo "Unknown REGION_PRESET='$REGION_PRESET' (expected: dach, central-europe, europe)" >&2
      exit 1
      ;;
  esac
fi

downloaded=0
skipped=0
not_found=0
failed=0

fs_type="$(stat -f -c %T "$SEGMENTS_DIR" 2>/dev/null || echo "")"
is_fuse=false
if [[ "$fs_type" == fuse* ]]; then
  is_fuse=true
fi

echo "Syncing segments (preset=${REGION_PRESET}, target=${SEGMENTS_DIR}, fs=${fs_type:-unknown}, force=${FORCE_REFRESH}, max_age_days=${MAX_AGE_DAYS})"

for tile in $TILE_LIST; do
  dest="${SEGMENTS_DIR}/${tile}.rd5"

  if [[ "$FORCE_REFRESH" != "1" && -s "$dest" ]]; then
    if [[ "$MAX_AGE_DAYS" -gt 0 ]]; then
      if [[ -z "$(find "$dest" -mmin +"$((MAX_AGE_DAYS * 1440))" 2>/dev/null || true)" ]]; then
        echo "FRESH: ${tile}.rd5"
        skipped=$((skipped + 1))
        continue
      fi
    else
      echo "EXISTS: ${tile}.rd5"
      skipped=$((skipped + 1))
      continue
    fi
  fi

  rm -f "${STAGE_DIR}/${tile}.rd5"
  set +e
  output="$("$BROUTER_BIN" download --output "$STAGE_DIR" --base-url "$SEGMENTS_BASE_URL" --force "$tile" 2>&1)"
  status=$?
  set -e

  if [[ $status -eq 0 && -s "${STAGE_DIR}/${tile}.rd5" ]]; then
    if [[ "$is_fuse" == "true" ]]; then
      if cp "${STAGE_DIR}/${tile}.rd5" "$dest"; then
        :
      else
        echo "ERROR (${tile}): failed to write ${dest}" >&2
        rm -f "${STAGE_DIR}/${tile}.rd5"
        failed=$((failed + 1))
        continue
      fi
    else
      tmp_dest="${dest}.tmp.$$"
      if cp "${STAGE_DIR}/${tile}.rd5" "$tmp_dest" && mv -f "$tmp_dest" "$dest"; then
        :
      else
        rm -f "$tmp_dest"
        echo "ERROR (${tile}): failed to write ${dest}" >&2
        rm -f "${STAGE_DIR}/${tile}.rd5"
        failed=$((failed + 1))
        continue
      fi
    fi
    rm -f "${STAGE_DIR}/${tile}.rd5"
    echo "SYNCED: ${tile}.rd5"
    downloaded=$((downloaded + 1))
  elif [[ "$output" == *"HTTP 404"* ]]; then
    echo "SKIP (404): ${tile}.rd5"
    not_found=$((not_found + 1))
  else
    echo "ERROR (${tile}): ${output}" >&2
    rm -f "${STAGE_DIR}/${tile}.rd5"
    failed=$((failed + 1))
  fi
done

echo "Summary: synced=${downloaded}, skipped=${skipped}, not_found=${not_found}, failed=${failed}"

if [[ $failed -gt 0 ]]; then
  exit 1
fi

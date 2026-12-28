# Local POI Index Framework (`.bpoi` v1)

`brouter-rust` includes a hybrid local-first OpenStreetMap POI indexing framework built around a
shared, `wasm32`-compatible crate (`brouter-pois`), a two-pass PBF extractor (`brouter-map-creator`),
a server tile store and CLI (`brouter-server`), and provenance-aware hybrid queries in `brouter-ui`.

## Core Invariant: Coverage Correctness

A verified empty area (`0` matching POIs in a mountain range or rural valley) is **never**
indistinguishable from unindexed or missing data:

- Every 1°×1° tile (`E8_N50.bpoi`, southwest-corner floor semantics) carries a **128-byte (32×32)
  sub-cell coverage bitmask** (`31,250` microdegrees per cell — matching BRouter's 1/32° routing
  micro-tiles).
- Coverage masks are rasterized **conservatively** from the union of source Geofabrik `.poly`
  extraction polygons (accounting for holes and shared borders). Cells straddling an exterior
  extraction boundary remain unverified rather than falsely claiming zero POIs.
- In `manifest.json`, tiles have three explicit states:
  - `present`: verified `.bpoi` file with records + coverage mask.
  - `empty`: covered cells verified to contain zero matching POIs (no `.bpoi` file needed).
  - *absent*: unindexed geography.
- If a `present` tile is missing or fails CRC32/schema validation at query time, coverage is
  explicitly **downgraded** — it is never treated as `empty`.

An incomplete way or relation can make the extent of missing data unknowable. The extractor
then withholds completeness for that source. Searches still return matching records from
validated tiles as partial results and request live data. With no matches and no verified
cells, the result stays uncovered. The same rules apply to a build without coverage polygons.

Bounding box and corridor queries share a budget of 16 million route segment comparisons
per query. The server returns HTTP 422 when the budget is exceeded, allowing live fallback.

## Immutable Release Layout

```text
<pois-dir>/
  v1/
    current.json
    releases/
      <release-id>/
        manifest.json
        tiles/
          E8_N50.bpoi
          ...
```

- Readers hold an `Arc<PoiManifestSnapshot>` of a single immutable release and periodically refresh
  `v1/current.json` (validating the new manifest before swapping; keeping the previous valid release
  on error).
- `.bpoi` v1 uses a fixed 80-byte little-endian header, zlib-compressed payload (level 6),
  per-tile interned UTF-8 string table, deterministic record ordering `(cell, category, osm_type,
  osm_id)`, a stable 64-bit FNV-1a schema fingerprint, and BRouter CRC32 over header bytes `0..76`
  plus the stored payload.

## CLI Workflows

### 1. Pilot or regional sync from Geofabrik

```bash
# Fetch + 2-pass PBF extract (nodes, ways & multipolygon relations) + verify + atomic publish
brouter pois sync \
  --region pilot \
  --work-dir /tmp/poi-work \
  --output ./data/pois \
  --max-age-days 7

# Verify container + deep record/spatial ordering & manifest consistency
brouter pois check ./data/pois --deep

# Inspect release status
brouter pois status ./data/pois --json
```

Built-in presets:
- `pilot`: Luxembourg, Saarland, Hessen (fast boundary-crossing validation, <500 MiB PBFs)
- `dach`: Germany, Austria, Switzerland, Liechtenstein
- `central-europe`: DACH + Benelux + Czech Republic + Denmark + Alsace/Lorraine
- `europe`: ~45 regional European Geofabrik extracts (each ≤ ~4.5 GiB)

You can also pass arbitrary Geofabrik paths via `--extract europe/luxembourg`.

### 2. Local PBF build (offline / custom extracts)

```bash
brouter pois fetch --region pilot --output ./extracts

brouter pois build \
  --pbf ./extracts/europe-luxembourg.osm.pbf \
  --coverage ./extracts/europe-luxembourg.poly \
  --output ./data/pois
```

### 3. Download pre-built `.bpoi` tiles from a mirror

```bash
brouter pois download \
  --base-url https://example.org/pois/v1 \
  --bbox 7,47,11,51 \
  --output ./data/pois
```

### 4. Serve with hybrid fallback

```bash
brouter serve \
  --segments ./data/segments \
  --pois ./data/pois \
  --poi-cache-mb 64 \
  --profiles ./fixtures/profiles2
```

When `--pois` is omitted or has no active release yet, `/api/pois/status` reports `available: false`,
`/api/pois/query` returns `coverage: "uncovered"`, and the Web UI transparently falls back to live
Postpass / Overpass queries.

## Hybrid Frontend Behavior

1. **Complete local coverage**: returned immediately from `/api/pois/query` with zero third-party
   API hits (`● Local index · Updated <age>`).
2. **Partial local coverage** (e.g. a route crossing the edge of indexed regions): queries live
   OpenStreetMap for the full scope, deduplicates and merges by typed OSM ID (`node/…`, `way/…`,
   `relation/…`) preferring fresher live records, and displays `◐ Local + live OSM · Partial local coverage`.
   If live APIs are unreachable, verified local hits are still shown with a prominent warning.
3. **Uncovered / disabled / offline server**: falls back seamlessly to Postpass → continental
   Overpass → global Overpass (`○ Live OpenStreetMap`).

## GCP Sizing Notes

- **Cloud Run Job (`brouter-sync-pois`, 2 vCPU / 8 GiB RAM)**: suitable for `pilot` and extracts
  up to `--max-pbf-mb 2048` (Cloud Run gen2 `/tmp` is backed by RAM; `brouter pois sync` deletes
  each PBF immediately after extracting its shard).
- **Full Europe builds**: for regions with >2 GiB extracts (Germany ~4.2 GiB, France ~4.5 GiB),
  run `deploy/sync-pois.sh` with `POI_MAX_PBF_MB=6144` on a disk-backed worker (such as Google
  Cloud Batch with a 4 vCPU / 16 GiB / 100 GiB scratch disk) writing directly to `gs://<bucket>/pois`.

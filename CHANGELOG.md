# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.6.0] - 2027-01-02

**Surface & road coloring in the planner, richer MCP summaries, resilient downloads, and engine-wide speedups**

### Added
- **Surface and road-type route coloring**: The elevation bar can color the route line by **Slope**, **Surface**, **Road** or **Blue**, matching the sidebar breakdown colors in light and dark mode (`brouter-ui`).
- **Interactive breakdown highlights**: Selecting a segment or legend entry under **Road types** or **Surfaces** highlights every matching stretch on the map and along the elevation profile (`brouter-ui`).
- **Two-way map and elevation hover sync**: Hovering the route on the map highlights the matching point on the open elevation profile, and the tooltip shows road type and surface tags when available (`brouter-ui`).
- **Filtered elevation and grade stats for selected sections**: Dragging a range on the elevation profile displays filtered elevation gain and loss, average grade and max grade alongside the distance and Zoom/Clear buttons (`brouter-ui`).
- **Incremental tile updates**: `brouter download --update` sends `If-Modified-Since` for existing `.rd5` files (preserving upstream `Last-Modified` as the local mtime), skips unchanged tiles on `304 Not Modified`, and atomically replaces updated ones after CRC32 verification. `--ignore-missing` skips HTTP `404`/`410` responses for explicit tile names (`brouter-server`).
- **Richer MCP route and point summaries**: `plan_route` and `plan_roundtrip` now report classified climbs (`climb_count`, `climbs`), optional `tracktype`, `smoothness` and `sac_scale` distance breakdowns (omitted when 100% `"unspecified"`), and `max_waypoint_snap_m`. `get_point_info` now reports `snap_distance_m` (`brouter-mcp`).
- **MCP geocoding disambiguation and coverage hints**: `geocode` now extracts `district`, `locality`, `county` and `postcode` from Photon for clearer labels and structured fields, attaches `in_installed_segments` from the cached segment listing and `distance_from_bias_km` when location bias is provided (`brouter-mcp`).
- **MCP error hints and profile resource template**: Actionable routing and missing-profile errors (including `get_profile_source`) now append a short self-correction hint, and the server exposes `brouter://profiles/{name}` to read raw `.brf` profile sources (`brouter-mcp`).

### Changed
- **Faster routing, decoding, tile caching, and map builds (exact same routes)**:
  - Upgraded the shared tile cache to shared-lock (`RwLock`) hits with scan-resistant SIEVE eviction and added adaptive 1D sweep-and-prune waypoint snapping (`brouter-mapaccess`).
  - Added static VM superinstructions, direction-invariant inverse-pass bytecode slicing, and read-mostly shared way-cache lookup (`brouter-expressions`).
  - Upgraded `BitReader` to 8-byte Variant-4 refill with fused small noisy-diff decoding and flattened `DecodedTile` node tags into a contiguous slab (`brouter-util`, `brouter-codec`).
  - Compacted `OpenQueue` entries (24 → 16 B) with a 2-level bitset summary, `O(occupied)` clear, lazy bucket allocation, and deferred A* hot-loop checks (`brouter-core`).
  - Coalesced identical concurrent in-flight routes across HTTP and MCP with refcounted cancellation, hardened profile/route cache accounting and canonical override keys, and fast-failed zero-wait queue misses (`brouter-service`, `brouter-server`, `brouter-mcp`).
  - Replaced map-creator node/linker hash maps with compact SoA/CSR stores and monotonic Pass-2 filtering, cutting synthetic 4-tile build times in half with bit-identical `.rd5` output (`brouter-map-creator`).

### Fixed
- **Graceful server shutdown & HTTP limits**: `brouter serve` now closes the worker pool on shutdown so queued routing requests return `503` immediately (profile uploads use a separate semaphore) while already-admitted routes that yielded their permit finish draining (`brouter-service`), enforces a 65 s HTTP header read timeout and an 8 s drain timeout, includes `Retry-After` (`2` s when busy, `5` s when shutting down) on `503` responses, and caps `POST`/`PUT /brouter` form bodies at 256 parameters with 256-byte decoded keys (`brouter-server`).
- **Resilient tile downloads**: `brouter download --bbox` now skips missing ocean/empty `404`/`410` tiles instead of aborting the batch (still failing if every tile is missing without `--ignore-missing`), replaces the 300 s total download timeout with a 30 s read timeout for large `.rd5` files on slower connections, and retries transient HTTP (`429`, `500`, `502`, `503`, `504`) and transport errors up to 3 times with exponential backoff and `Retry-After` support. On-demand `--auto-download` keeps 0 retries and a 300 s total cap so unreachable mirrors negative-cache promptly (`brouter-server`).
- **MCP Nominatim fallback on empty Photon responses**: With `--allow-nominatim-fallback`, `geocode` now also falls back to rate-limited Nominatim when Photon returns `200 OK` with no hits (including malformed JSON bodies like `{"error":"unavailable"}`), without caching empty results (`brouter-mcp`).

## [1.5.0] - 2027-01-01

**Dark mode, and routes closer to the original BRouter**

### Added
- **Safety net for routing changes**: Tests now compare more than 400 routes with stored answers, check the cheapest route with a second search algorithm, and limit memory use. `scripts/compare_routes.sh` and a new workflow compare real routes between two versions (`brouter-server`).
- **Tests for everything a change can break**: Stored answers of the original BRouter 1.7.10, a second evaluator for profiles, damaged map files, a full or slow server, and memory leaks (`brouter-server`).
- **Speed check for pull requests**: `scripts/compare_routes.sh --speed` counts the instructions and memory that real routes need, and pull requests fail if they grow. The web app has a limit for its download size.
- **Dark mode**: A button at the top of the planner switches between light and dark, including the map. The planner follows the system until you choose (`brouter-ui`).

### Changed
- **Benchmarks measure routing**: The route benchmarks no longer measure cached answers, need a baseline to pass, and judge a change by its total time.
- **Time for straight sections**: A section drawn as a straight line now counts with the profile's normal speed on flat ground. Before, 23 km took one second, so time and energy of such routes were too low (`brouter-core`).

### Fixed
- **Stops that no road leads to**: If a stop is cut off and the nearby roads are as well, the server says so within a fraction of a second. Before, it searched the whole map until the time limit, 60 seconds by default, and kept a worker busy (`brouter-core`).
- **Places without a map**: The server names the missing map file instead of answering "internal map access error", so the web page can offer to show the installed maps (`brouter-server`).
- **Round trips from other BRouter clients**: `roundTripDistance`, `roundTripPoints`, `direction` and `allowSamewayback`, as the original BRouter spells them, are no longer ignored (`brouter-server`).
- **Areas to avoid from other BRouter clients**: Areas sent as `nogoLons`, `nogoLats` and `nogoRadi`, the older spelling of the original BRouter, are no longer ignored (`brouter-server`).
- **Total cost of expensive routes**: With extreme settings in a profile, the total cost of a route with several stops no longer turns negative (`brouter-core`).
- **Damaged map files**: Reading, comparing or updating a damaged map file no longer reserves gigabytes of memory, and impossible coordinates in it no longer cause wrong results (`brouter-codec`, `brouter-mapaccess`).
- **Memory for uploaded profiles**: A single uploaded profile made for it could take many gigabytes of memory while routing. Now the memory for profiles and their road ratings is limited (`brouter-expressions`, `brouter-service`).
- **Busy MCP server**: If all workers stay busy, MCP tools answer after 15 seconds, like the HTTP API, instead of waiting for the whole time limit (`brouter-mcp`).
- **Turn instructions as in the original BRouter**: About one in ten differed. Among others, there were unneeded ones at junctions where the other road is blocked, and a route that passes a junction twice mixed up its roads (`brouter-core`).
- **Via points beside the route**: The profile setting `correctMisplacedViaPoints` had no effect. Now the route no longer turns back at a via point that is a little beside it, up to `correctMisplacedViaPointsDistance` (`brouter-core`).
- **Settings for every profile**: Requests can set everything the engine knows, such as `profile:totalMass`, also for profiles that do not mention it. Before, such settings were ignored (`brouter-service`).
- **Turn instructions for OruxMaps**: Most turns had the wrong symbol, for example "left" for a right turn (`brouter-core`).
- **White text on a light button**: **+ Via-point** in the map popup, **Add** in the search results and the buttons for imported tracks became unreadable under the mouse (`brouter-ui`).

## [1.4.0] - 2026-12-31

**Fewer slips and saved clicks in the planner**

### Added
- **Search near the map**: Results close to the visible map come first. For this a rough map position (about 10 km) is sent to the public Photon and Nominatim services, never your GPS location (`brouter-ui`).
- **Search with the keyboard**: Enter takes the first result, the arrow keys move through the list, and an empty planner starts in the first field (`brouter-ui`).
- **Paste a position or map link**: The search and stop fields accept coordinates in all common notations, `geo:` links, and links from Google Maps, OpenStreetMap and Apple Maps. Short links do not work (`brouter-ui`).
- **Last map area**: The planner opens at the last map area with the last chosen profile when the address contains neither (`brouter-ui`).
- **Android Back button**: Back closes the planner panel instead of leaving the planner (`brouter-ui`).
- **Tab names**: Tabs, bookmarks and history entries show the destination and length of the route (`brouter-ui`).

### Changed
- **All stops in view**: After choosing start and destination by search, the map shows all stops instead of only the last one (`brouter-ui`).
- **Round trip length**: Typing replaces the old length, Enter generates, and comma and point both work. A length outside 2 to 300 km is explained instead of being changed silently (`brouter-ui`).
- **Old numbers are dimmed**: While a new route is calculated, the numbers of the old one are dimmed (`brouter-ui`).

### Fixed
- **Accidental stops**: Clicking the map to close the layers menu, a popup or the search results no longer adds a stop, and a double-click only zooms (`brouter-ui`).
- **Map holds still**: The map no longer moves when a route or the elevation profile opens, and no longer jumps to a late location. A view around your own position stays out of links after the dot is gone (`brouter-ui`).
- **Half-typed stops**: Text typed for the next stop, and its results, stay when the plan changes (`brouter-ui`).
- **Scrolling the stop list**: Swiping over the stop list on a phone scrolls it. Drag a stop by its circle to reorder (`brouter-ui`).
- **Reloading**: Names of stops and pinned places stay after a reload. With imported GPX tracks, the browser asks before you leave the page; iPhones and iPads do not support this question (`brouter-ui`).
- **Undo**: Ctrl+Z and Ctrl+Y work right after adding a place by search, and while a menu, checkbox or slider is focused (`brouter-ui`).
- **Opened links**: Links pasted into the planner are no longer lost while the map zooms, and a link made on a big screen shows the whole route on a phone (`brouter-ui`).
- **Lost connection**: A route that got lost with the connection is calculated again when the connection returns (`brouter-ui`).
- **Start in Safari**: Safari downloads the app only once, which shortens the start on a slow line from 6.7 to 4.0 seconds. The map no longer stays empty when the stylesheet arrives late (`brouter-ui`).
- **Covered controls on phones**: The zoom and location buttons no longer cover the list of map layers, and the departure time in the weather panel is shown in full, including AM/PM (`brouter-ui`).

## [1.3.1] - 2026-12-31

**Faster routing with the same routes**

### How much faster

Measured against 1.3.0 with 2 CPU cores and without the finished-route cache. All 1,528 compared routes were identical.

| Situation | Change |
|---|---:|
| Route with several stops, one user | about 24% faster |
| Three users at once | 10–16% faster |
| Processor time, long routes | 10% less |
| Processor time, mixed routes | 16% less |

The server needs more memory at its peak: 159 instead of 98 MiB with one user, 277 instead of 253 MiB with three.

### Changed
- **Two parts of a route at once**: If a worker is free, a second thread helps with the later parts of a route with several stops. It takes a normal worker slot for each part and lets waiting requests go first, so `--threads` stays the limit. Alternatives and two-point routes work as before (`brouter-core`, `brouter-service`, `brouter-mapaccess`).
- **Faster memory allocator**: The `brouter` program uses mimalloc, which takes about 6% less processor time on every route and 15–20% more memory at the peak. Building the server now needs a C compiler (`brouter-server`).
- **Faster map loading**: Nodes are found inside their map tile instead of in one big table, which takes 3–4% less processor time and less memory. Tiles near several stops are no longer read repeatedly, so very short routes are 16–19% faster (`brouter-mapaccess`, `brouter-codec`).
- **Faster search**: The search keeps its data closer together in memory, finds the next road through cost buckets, and no longer follows roads that lead nowhere. Each of the three saves about 1–2% processor time (`brouter-core`).
- **Shared road ratings**: Requests with the same profile and settings share their road ratings, which makes short routes 6–15% faster (`brouter-expressions`).

## [1.3.0] - 2026-12-30

**A planner that works on phones, place names, and clearer menus**

### Added
- **Names for stops**: Stops show the name of the place instead of coordinates, for searched places, places from Explore and points set on the map. Points you set on the map yourself are sent to the public Photon service to find their name; opened links, GPX imports, round trips and offline mode never are (`brouter-ui`).
- **Add a stop**: The stop list keeps an "Add a stop" field, so a third or later address no longer needs the map search (`brouter-ui`).
- **Remove a stop on the map**: Tap a stop to remove it. Right-click still works, and stops can be opened with the keyboard (`brouter-ui`).
- **Export tab**: Export has its own tab with "Download GPX" first, a labelled "Copy route link", and a GPX button in the bottom bar on wide screens. Failed downloads now say why (`brouter-ui`).
- **Kilometres per surface and road type**: The planner shows how many kilometres of each a route has, not only the percentage (`brouter-ui`).
- **Undo in the race planner**: Clearing the plan, removing a segment and resetting a free leg can be undone, and all buttons are large enough for phones (`brouter-ui`).
- **Elevation profile on phones**: Tap it to read distance, height and grade at that point. The arrow keys work too (`brouter-ui`).

### Changed
- **Round trips by length**: The form asks for the length of the ride and a compass direction instead of a radius and a bearing (`brouter-ui`).
- **Avoid areas**: "Avoid areas" in the planner has a "Draw area" button, and wrong corners can be undone while drawing (`brouter-ui`).
- **Profile settings**: Advanced settings show a readable name and explanation, mark changed values with their default, and can be reset one at a time (`brouter-ui`).
- **Offline routing**: "Offline maps & data" is now "Offline routing". It says what works without a connection, confirms loaded files, and names the file a route is missing (`brouter-ui`).
- **Places and weather stay**: Places found in Explore and the forecast stay when the route changes. Distances update by themselves, and an old forecast is clearly marked until you refresh it (`brouter-ui`).
- **Squadrats look like on Squadrats**: Collected tiles are flat orange with one line around the whole area, the Yard is a stronger orange, new route tiles are green and the Übersquadrat has a thin frame. The overlay buttons show their map color (`brouter-ui`).

### Fixed
- **Clicks beside the route**: Clicks and taps just beside the route add a stop in between instead of moving the destination, and the new stop lands between the right stops on loops and out-and-back routes (`brouter-ui`).
- **Error messages**: They show once, never cover the round trip form, and can be closed and retried in the planner on phones (`brouter-ui`).

## [1.2.0] - 2026-12-30

**No repeated route calculations, route preview, and faster start**

### How much faster

Measured against 1.1.0 with 2 CPU cores, as in production. All compared routes were identical.

| Situation | 1.1.0 | 1.2.0 |
|---|---:|---:|
| Planning session: open a route, try 3 alternatives, edit, export (median of 42 sessions) | 1x | 2.1x faster |
| Same route again, or export as GPX | 0.2–12.9 s | 1–2 ms |
| Add a point | 0.30–0.45 s | 0.11–0.21 s |
| Short route while two long ones run | up to 15 s, then an error | about 0.1 s |
| Something to look at for a 200 km route | 6–7 s | 2 s (preview) |
| First screen on slow 3G | 22 s | 0.5 s |
| Back to an earlier route of over 200 km | 4.1 s | 0.04 s |
| Load a 183 MB map file for offline use | 10.4 s | 0.9 s |
| Draw 50,000 Squadrats tiles | 0.66 s | 0.04 s |

Calculating a new route for the first time takes about as long as before.

### Added
- **Finished-route cache**: `/brouter` and MCP reuse the finished track for identical requests, so repeated downloads and GPX/KML/GeoJSON/CSV exports of the same route no longer recompute the search, and higher alternatives reuse earlier alternatives' reference node sets. Bounded by bytes (`--route-cache-mb`, default 64 MiB, `0` disables), LRU, keyed by the parsed request, profile source snapshot and segment revision, and invalidated when either changes (segment listings are cached for 30 s so new tiles appear within 30 s, and file stamps are checked at most once per second; listing refresh runs in the background) (`brouter-service`, `brouter-core`, `brouter-mapaccess`, `brouter-server`, `brouter-mcp`).
- **Faster edits of routes with several points**: After an edit, the server reuses the finished sections between unchanged points and calculates only the first section and the changed ones. Shares the memory limit of the finished-route cache (`--route-cache-mb`). Routes with straight-line sections and alternatives are always calculated in full (`brouter-service`, `brouter-core`, `brouter-mapaccess`).
- **Instant app shell and startup recovery (`brouter-ui`)**: The page now paints a plain loading shell from HTML before the WASM bundle arrives, retries interrupted bundle downloads with backoff and a Try again button, and requests `/api/profiles` and `/api/segments` with the page load so server cold starts overlap the download (retrying once through the normal client when that early request failed offline).
- **Preview for long routes**: While a route with a section over 50 km is calculated, the map shows a dashed preview after about 2 seconds and the status says "Preview". It comes from the engine's quick first pass, so it can differ a little from the final route, which replaces it. Previews never wait for a free worker (`preview=1`), so they do not hold up other requests. Works with the server and offline (`brouter-ui`).

### Changed
- **Faster `brouter check`**: The default `brouter check` now streams `.rd5` files in large chunks and verifies top-level/trailer metadata, sub-index CRCs and offset bounds, and every micro-tile CRC32 without decoding payloads, so checking the six Central Europe tiles takes under a second instead of ~29 s. It still accepts trailerless legacy containers and reports the same checksum/structure errors. `brouter check --deep` keeps the previous full decode for detecting micro-tiles whose CRC32 is valid but whose encoded contents are malformed (`brouter-mapaccess`, `brouter-server`).
- **Faster offline tile uploads in the browser**: Loading local `.rd5` tiles into the WebAssembly worker now uses the same checksum-only verification instead of decoding every micro-tile and discarding it, so two large tiles load in about a second instead of ~24 s. Damaged files are still rejected at load time with the same CRC/index errors (micro-tile payloads are also verified again on first decode during routing), and peak WASM memory is slightly lower. As with `brouter check`, a micro-tile whose CRC32 is valid but whose encoded contents are malformed is only detected when routed rather than at upload (`brouter-ui`).
- **Cached server routes in the web UI (`brouter-ui`)**: Switching back to an earlier alternative, profile or undo/redo state now shows the already loaded route without another server request. The bounded in-memory cache keeps up to 32 routes or 100,000 route points for 10 minutes, excludes custom profiles, and is cleared by profile uploads; clicking the active alternative is now a no-op.
- **gzip for MCP JSON answers**: `/mcp` now compresses JSON responses when the client accepts gzip, while SSE streams and plain-text access errors stay uncompressed (`brouter-server`).
- **Production tile cache**: Cloud Run now runs with `--tile-cache-mb=512`, so more decoded map data stays in memory. Routes in an area an instance has already loaded take about 20% less time; the first route in an area is unchanged. The CLI default stays 128 MiB (`deploy.yml`).
- **Short routes bypass long-route queues (`brouter-service`, `brouter-server`, `brouter-mcp`)**: Requests classified cheap from their parameters (under 5 km beeline, at most 8 waypoints, small point queries or roundtrips) may use one spare express permit while all normal workers are busy, so a 2 km route no longer waits behind two 20 s routes and fails with 503. Long routes keep all normal workers, `--express-permits` defaults to 1 (0 disables), and profile uploads run on their own serialized permit so a slow profile bucket cannot occupy routing or express permits.
- **Faster elevation selection on the map**: Dragging a range on the elevation chart now passes Leaflet only the visible selection vertices, pre-projected once per route and thinned to current-zoom pixels, updating at most once per animation frame and recomputing on zoom or view changes (`brouter-ui`).
- **Longer offline routes**: Calculating a route in the browser may now take up to 60 seconds per search pass instead of 15, so long routes no longer fail on slow phones (`brouter-ui`).

### Fixed
- **More custom profiles**: The server now keeps up to 20,000 uploaded profiles instead of 1,024. After that, every new upload failed for everyone until old profiles expired. Uploads also no longer count all stored profiles each time (`brouter-service`).
- **Squadrats overlay freeze when zooming out**: Dense visited grids no longer build one huge canvas path per tile; tiny cells are averaged into pixel coverage and larger cells are merged into runs or bounded rect batches, keeping zooming and panning responsive with hundreds of thousands of tiles (`brouter-ui`).

## [1.1.0] - 2026-12-29

**Faster routing, shared service layer, persistent profile storage, and Cloud Run sizing**

### Added
- **Live share links**: Pasting a link into an open planner now opens it, with undo. Links without a map view show their stops (`brouter-ui`).
- **Retry for failed requests**: Connection errors are explained in plain language and offer a Retry button (`brouter-ui`).
- **Remembered base map**: The chosen map style is kept between visits (`brouter-ui`).

### Changed
- **Shared application layer (`brouter-service`)**: The profile store, worker admission, cancellation and route execution moved out of `brouter-server` and `brouter-mcp` into one crate that both use. `/brouter`, `/brouter/profile` and the MCP tools no longer carry separate copies of this logic.
- **Cache of decoded map tiles**: The tile cache now keeps tiles decoded instead of compressed, so repeated and nearby requests skip most of the loading work. A request also reuses the tiles around its waypoints. The default for `--tile-cache-mb` is now 128, which holds about as many tiles as 64 did before (`brouter-mapaccess`, `brouter-codec`).
- **Faster search with unchanged routes**: A 4-ary open queue, cheaper turn angles and rounding, and elevation factors computed once per way type (`brouter-core`).
- **Cloud Run sizing**: `brouter-api` now has 6 GiB of memory instead of 4, and takes 3 requests per instance instead of 4: two routing threads plus room for light API calls. It adds instances earlier, so fewer routes queue (`deploy.yml`).

### Fixed
- **Weekly map refresh**: The segment sync job refreshes tiles older than 6 days instead of 7, so a weekly schedule no longer skips tiles that are a few minutes short of a week old (`deploy.yml`).
- **Custom profiles in production**: Uploaded profiles can be kept in a storage bucket shared by all Cloud Run instances (`GCS_PROFILES_BUCKET`). They were previously found only on the instance that received them. IDs now come from the profile's content, so uploading the same profile again returns the same ID (`brouter-service`).
- **Request timeout covers queueing**: `--timeout-secs` now limits the wait for a worker plus the routing time. `/brouter` could previously take up to 15 s longer than configured and outlive the 60 s Cloud Run request limit (`brouter-server`).
- **Wrong routes in race exports**: Leaving a free leg while it was still routing could save another route's geometry for that leg and export it in the stitched GPX. The main route could also come back outdated (`brouter-ui`).
- **File drops outside the map**: Dropping a file on the planner or elevation panel no longer navigates away from the page, and the drop hint no longer flickers (`brouter-ui`).
- **Stops across the antimeridian**: Longitudes beyond ±180° are wrapped before routing and sharing (`brouter-ui`).
- **Departure times across clock changes**: Forecast and daylight times use the UTC offset of the chosen day (`brouter-ui`).
- **Profile editor**: An empty or unloaded profile can no longer be applied, and keyboard focus moves into the editor and back (`brouter-ui`).

## [1.0.1] - 2026-12-29

**Full-stack benchmark suite upgrade, interleaved A/B runners, and opt-in Server-Timing**

### Added
- **Opt-in `Server-Timing` response headers (`brouter-server`)**: Added `brouter serve --timing-headers` and `RouterOptions` / `build_router_with_options` to emit per-stage `parse`, `queue`, `profile`, `route`, and `total` timing metrics with zero overhead when disabled (#57).
- **Shared statistical & parity benchmark libraries (`brouter-server`, `scripts/`)**: Added zero-unsafe `brouter_server::bench_stats` and stdlib-only `scripts/bench_common.py` (with unit tests) providing FIPS 180-4 SHA-256 parity checks, R-7 quantiles, median/IQR/MAD/CV, seeded paired bootstrap 95% CIs, significance classification, deterministic stratified sampling, and Linux `/proc` background RSS/HWM tracking (#57).
- **Interleaved A/B binary comparison & stratified presets**: Added `--baseline-bin` vs `--candidate-bin` randomized AB/BA benchmarking to `scripts/run_route_suite.py`, deterministic stratified `smoke` / `quick` (`fast`) / `medium` / `full` presets across runners, and `docs/benchmarking.md` (#57).
- **Workspace Criterion microbenchmarks**: Added `codec_bench` (`brouter-codec`), `util_bench` (`brouter-util`), `core_hot_bench` (`brouter-core`), and `mcp_bench` (`brouter-mcp`), plus `BuildStats::stage_timings` in `brouter-map-creator` (#57).
- **Frontend performance comparator (`brouter-ui/e2e`)**: Added `perf_helpers.mjs` browser instrumentation (FCP/LCP, rAF pacing, Long Tasks, Web Worker boot) and `perf-compare.mjs` (`npm run perf:compare`) for structured JSON baseline comparisons (#57).

### Changed
- **Route suite corpus (`fixtures/route-suite/routes.json`)**: Expanded from 1,305 to 1,528 calibrated European routes adding `tretvieh` and `vibepacking` profiles, full 12×15 `profile_matrix` coverage, 60 `nogo_stress` cases, 10–32 waypoint chains, additive `schema_revision: 2` metadata, and `--check` drift detection (#57).
- **Upgraded existing benchmarks & CI**: Upgraded `nogo_bench`, `expr_bench`, `mapaccess_bench`, `routing_bench`, `bench_pipeline.rs`, `bench_vs_java.py`, `07_frontend_performance.spec.mjs` (covering offline WASM worker, `.rd5` transfer, Canvas/Squadrats, and POI projection), and `.github/workflows/route-suite-bench.yml` (#57).

## [1.0.0] - 2026-12-29

**Full-stack performance architecture, non-blocking offline WASM worker, and Squadrats onboarding**

### Added
- **Non-blocking offline WASM routing worker (`brouter-ui`)**: Moved offline routing, profile parsing, and `.rd5` segment handling into a dedicated Trunk Web Worker with zero-copy transferable `.rd5` uploads (`Arc<Vec<u8>>`), direct `OsmTrack` conversion (skipping GeoJSON round-trips), compiled profile LRU caching, per-tile memory breakdown and removal controls, and crash-recovery handling (#53).
- **Guided Squadrats setup**: Added step-by-step link/UID onboarding and simplified Squadrats overlay controls in the planner (#43).
- **Built-in container healthcheck (`brouter healthcheck`)**: Added a native CLI healthcheck subcommand so the slim Docker runtime no longer needs `curl` (#49).

### Changed
- **Core A* engine & search memory (`brouter-core`)**:
  - Shrank standard `PathState` by 37.5% (96 → 60 B), compacted `GraphArena::by_pos` 4.25× per slot, introduced typed `SearchModel` dispatch (`StdSearchModel` / `KinematicSearchModel`), and replaced hot SipHash maps with fast hashers (#40).
  - Cut alternative-route latency by skipping intermediate detailed replay and redundant cache resets while preserving cancellation, timeout, and inverse-validation invariants (#41).
  - Accelerated A* inner loops with early `cost_factor` rejection, reusable `SearchScratch` lanes, `PreparedLink` multi-holder evaluation, and exact-bit physics invalidation for braking-speed caches (#52).
  - Accelerated hard/soft no-go checks (circles, polygons, polylines) with AABB prefilters, a spatial grid index, and `i64` fast-path geometry, encapsulating mutation via `all_nogos()` and `replace_nogos()` (#56).
  - Eliminated per-trackpoint allocations across GPX/GeoJSON/KML/CSV formatters, voice hints, and track indices using shared `Arc<str>` tags (#39).
- **Expression VM & node evaluation (`brouter-expressions`, `brouter-core`)**:
  - Replaced AST tree-walking with `u64` bitmask tag lookups, a flat bytecode VM, unified expression cache, and zero-clone parser (#51).
  - Added content-ID `NodeEvaluator` caching with foreign `way:*` dependency tracking, stateful-profile guards, arena-generation invalidation, and zero-allocation crossing lookups (#45).
- **Codec & low-level primitives (`brouter-util`, `brouter-codec`)**:
  - Widened `BitReader` to `u64` with branchless varints, SWAR Morton coding, Slicing-by-8 CRC-32, and fast hashers (#44).
  - Added a flat-arena Huffman decoder, prefix lookup table, and zero-allocation `MicroCache` / encoder paths with strict truncated-stream validation before visitor callbacks (#48).
- **Map access & tile caching (`brouter-mapaccess`)**:
  - Replaced single-lock tile caching with a sharded CLOCK cache, waypoint AABB filtering, reusable `WeaveScratch`, and faster RD5 delta decoding with file-replacement owner invalidation (#46).
- **Map creator pipeline (`brouter-map-creator`)**:
  - Upgraded PBF-to-`.rd5` generation to two-pass PBF ingest, borrowed tags, parallel segment builds, and a byte-budgeted elevation LRU with capped DEM workers and exact elevation rounding (#54).
- **Server & MCP concurrency (`brouter-server`, `brouter-mcp`)**:
  - Eliminated routing/metadata permit starvation, added `ProfileStore` singleflight compilation, cached profile/segment listings with 30-second periodic and symlink-aware rescans, buffered `.rd5` verification/download I/O, and added auto-download cancellation (#55).
  - Added MCP format opt-out for faster route summaries, isolated metadata/Nominatim concurrency permits, and added bounded geocoding response caching (#47).
- **Web UI rendering & reactivity (`brouter-ui`)**:
  - Adopted `Arc<ComputedRoute>` shared ownership, keyed paginated lists, and fine-grained signal updates to cut reactive cloning and DOM churn (#50).
  - Switched map overlays to Leaflet Canvas / TypedArray binary route syncing, spatial POI projection, and incremental Squadrats delta updates (#42).
- **Build, packaging & hosting (`Cargo.toml`, `Dockerfile`, `firebase.json`)**:
  - Tuned release profiles, trimmed Cargo feature flags, slimmed the Docker runtime image, and added immutable `Cache-Control` headers for content-hashed UI assets with `no-cache` on unhashed entry/worker files (#49, #53).

### Fixed
- **Docker dependency cache build (`Dockerfile`)**: Auto-generated stub files in Stage 0 for all workspace `[[bench]]` targets (`nogo_bench`, `expr_bench`, `mapaccess_bench`, `routing_bench`) so `docker build --target server-runtime` succeeds cleanly on release builds.

## [0.12.0] - 2026-12-27

**Squadrats map overlay and live tile-hunting feedback**

### Added
- Connect your Squadrats UID or map link (or import a `.geojson` / `.kml` export) in **Explore → Squadrats** or the new **Tools → Squadrats** popover to render visited Squadrats (z14) and Squadratinhos (z17) on a 60 fps high-DPI Leaflet canvas with unvisited grid lines, dissolved Yard boundaries, Übersquadrat/Übersquadratinho frames, 1-tile Yard targets, and emerald highlights on unvisited tiles crossed by your route (#38).
- Live route tile-hunting stats (`+N · +M` plus Yard and Übersquadrat upgrade projections) update automatically in the bottom route bar and Explore panel as you edit waypoints, with IndexedDB caching for instant reloads and offline WASM routing (#38).
- Added the builder credit to **More → About** (#36).

### Changed
- Optimized GitHub Actions CI and Docker deployments, fixed cache quota exhaustion, and expanded static checks (#35).
- Removed dead code, unused fixtures, and superseded brand drafts (#34).

## [0.11.0] - 2026-12-20

**Elevation zoom, keyboard shortcuts, resizable sidebar, and routing engine fixes**

### Added
- Drag a range on the elevation graph or select a climb, then choose **Zoom** to fit that section while keeping the original distance labels. Choose **Full route** to restore the overview (#32).
- Press `/` to focus search, `F` to fit the route when the map has focus, and `Esc` to cancel an unfinished avoid-area polygon. Route undo and redo respect native text editing and focused controls (#29).
- Resize the desktop planner sidebar between 352 and 480 px by dragging its divider or using the arrow keys, `Home`, or `End`. The map updates to match and the width persists when reopening during the same session (#30).

### Changed
- Sized the floating map search toolbar to its visible controls, leaving room for **Clear** and **Search** when they appear (#31).
- Replaced the third A* detail-reconstruction pass with deterministic linear replay backed by reset-proof guide edges and exact trace nodes, enforcing turn restrictions and forbidden ways while eliminating recursive chain drops on WASM (#33).

### Fixed
- Fixed core routing engine, map access, and expression parser correctness bugs: same-segment loop and oneway re-entry, inverse routing parity and forward fallback, safe cost-cutting splices, final track indices and island retries, start snapping and parallel start edge ties, nogo accuracy and exact rational polygon symmetry, curved-link `point_info` and endpoint metadata, anchor-to-anchor elevation interpolation (`incline=%` and `incline=°`), final voice-hint distance and explicit `AutoChoose` precedence, reverse-link matching and direct-only routes, and dead-branch constant folding with `incline`/`no_start_ways` lookup retention (#33).

## [0.10.0] - 2026-12-20

**Classified climbs in the elevation profile**

### Added
- Open **Elevation** to see classified climbs in route order, from Cat 4 through HC. Each card shows the start distance, length, net rise and average grade. Select a card or use the arrows to highlight the climb on the graph and map. The same classification works online and offline (#27).

### Changed
- Long elevation profiles retain local peaks and valleys when the chart reduces the number of points it draws. Reopening the graph reuses the climb analysis (#27).

## [0.9.4] - 2026-12-20

**BRouter.courses branding and Explore updates**

### Changed
- The planner, API explorer and README now share the BRouter.courses Alpine logo. The README logo links to the route planner (#28).
- Choose stop categories in Explore with an icon-based picker (#26).

### Removed
- Removed the circle drawing tool from the map. You can still draw polygons to avoid areas (#26).

## [0.9.3] - 2026-12-20

**Consistent export filenames**

### Changed
- Online and offline route downloads now share a filename based on the routing profile and distance. Alternatives, turn cues, on-route pins and app-specific GPX exports have distinct suffixes. Race legs include their number and endpoints (#25).

### Removed
- Removed the directions panel and ride mode from the web planner. GPX downloads still support optional turn instructions (#23).

## [0.9.2] - 2026-12-20

**Remove photos and street preview**

### Removed
- Removed the Panoramax and Wikimedia Commons photos & street preview feature from **More**, the photo gallery/lightbox, map pick mode, and the **Route Photos** Leaflet overlay (#24).

## [0.9.1] - 2026-12-20

**Project-wide hardening, bug fixes, and UI polish**

### Fixed
- **Core routing, codec & map-creator**: Hardened `.rd5` micro-cache and tag-value decoding against corrupt bitstreams (division-by-zero, OOM, stack overflow, and depth ≥ 32 Huffman overflow), fixed multi-link reverse weaving, concave soft-nogo polygon sorting, island-check nogo cleanup, interpolated endpoint elevation, zero-length segment `NaN`s, `format_iso_time` for routes ≥ 31 days, `incline=` parsing, merged left-turn voice hints, `Expr::simplify` boolean normalization and dead-branch division-by-zero, `key=|val` lookup parsing, `wasm32` lookup decode overflow, `skating.brf` / `vm-forum-*.brf` profile controls, `ByteArrayUnifier` eviction leak, iterative Douglas-Peucker pruning, `RelationMerger`, `.bef` validation/cache capping, and PBF validation (#22).
- **Server & MCP**: Rejected non-finite nogo weights (`weight=inf`), added HTTP DoS parameter bounds, wired `--timeout-secs > 60` and semaphore queue timeouts, added shutdown-aware 1 MiB `/mcp` body cap, replaced full-wipe profile caches with LRU + disk profile cap, moved tile download I/O to `tokio::fs` with panic-safe cleanup, made MCP `validate_profile(save=true)` single-compile and cancel-safe, added pre-route checks to `export_route_gpx`, improved geocoding bias/fallback/parsing, fixed IPv6 UI URLs, and synced OpenAPI/MCP/README docs (#22).
- **Web UI, JS & CSS**: Resolved tab-unmount disposed-signal panics, UTF-8 filename and waypoint-index panics, drag signal leak, single-leg vs. batch routing races, free-leg editing wiping normal routes, `Escape`/`Ctrl+Z` modal conflicts, fetch body timeouts, `map.js` null/re-init/selection guards, WCAG AA contrast (`#c93528` destination pin/badge and Explore category colors), aligned `+2%`/`+5%` slope legend chips, `viewport-fit=cover`, z-index overlaps, and E2E test hygiene (#22).

### Changed
- **Deployment, Docker & Scripts**: Cleaned unused Cargo dependencies, raised Cloud Run `brouter-sync-segments` memory to 2 GiB, added GCSFuse file-cache headroom, added `www.` and `.firebaseapp.com` to `--mcp-allowed-origin`, switched Docker healthcheck to `/api/version`, hardened Firebase Hosting headers and caching, and hardened `sync-europe-segments.sh` and `release.sh` (#22).

## [0.9.0] - 2026-12-18

**GPX exports and waypoint reordering**

### Added
- Reorder waypoints in the planner and free-leg editor by dragging or using the move buttons (#19).
- Download **GPX with pins on route** to place reminders on the track without opening another app.
- Download a GPX and open the route import page for Garmin Connect, komoot or Strava from **More → Export to another app**.

### Fixed
- The Garmin shortcut places pinned stops on the track so off-route shops can appear as course points. GPX descriptions retain the original locations.
- Web GPX downloads now keep pinned places and omit the generated turn waypoints that Garmin Connect showed as generic course points. Turn instructions remain available under **More → Export route** (#20).

## [0.8.0] - 2026-12-17

**Vibepacking and Explore improvements**

### Added
- Add the Vibepacking profile for gravel rides and loaded bikepacking (#18).

### Fixed
- Improve Explore Places searches along routes and in map areas with Postpass, regional fallback and caching (#17).

## [0.7.0] - 2026-12-17

**Elevation profile selection**

### Added
- Drag across the elevation graph with a mouse or finger to highlight the corresponding stretch on the map and see its length. The map brings the selection into view when you release. Choose **Clear** or press **Esc** to remove the highlight (#16).

## [0.6.2] - 2026-12-17

**Route planner cleanup**

### Changed
- The planner groups start and destination fields at the top. Reverse and route alternatives appear when applicable, and the round-trip action fits on small screens without scrolling.
- Explore marks selected place categories with checkmarks and offers an area search before a route is set.
- Undo and redo sit beside the map tools. Road and surface summaries use readable labels and show small shares as less than 1% (#15).

## [0.6.1] - 2026-12-17

**Codebase Deduplication & Micro-Performance Cleanup**

### Changed
- **Codebase Cleanup & Deduplication** (`brouter-util`, `brouter-codec`, `brouter-expressions`, `brouter-mapaccess`, `brouter-core`, `brouter-map-creator`, `brouter-mcp`, `brouter-server`, `brouter-ui`, `docs/openapi.yaml`, `scripts/`): removed 3,743 net lines of dead code and structural duplication across 68 files with zero loss of functionality or test coverage — including unified monomorphized `MicroCacheVisitor` decoding, shared `SegmentGeo::project_point` and `FastBuildHasher`, grouped `Expr::Binary` AST ops, shared server/MCP types and CLI flags, deduplicated Leptos UI/SVG/Leaflet/CSS helpers, and path-level `/brouter` OpenAPI parameters (#14).
- **Micro-Performance & Memory Improvements**:
  - Upgraded `.rd5` download verification in `brouter-server` to lock-free `FileSegmentReader` (`pread` on Unix).
  - Eliminated throwaway `MicroCache` allocations on waypoint rematching via `MatchOnlyVisitor`.
  - Removed discarded `RawRestriction::check_geometry()` computation during PBF segment builds.
  - Eliminated double GeoJSON parsing in Web UI roundtrip responses.

## [0.6.0] - 2026-12-17

**Ride Guidance & Mobile Route Planning**

### Added
- **Ride mode** provides turn guidance and the elevation profile for the active route, with controls to follow your location on the map.

### Changed
- **Route planning** has its own mode, with easier access to route tools on phones.
- **POI search** offers a 100 m route corridor and puts the distance choices in one row on mobile.
- **CI** runs builds in parallel, improves Web UI caching, and hardens the GitHub Actions workflows.

## [0.5.0] - 2026-12-17

**Explore Data Enrichment, 50% Lower Routing Peak RAM & Cloud Run GCSFuse Cache**

### Added
- **Explore Sidebar Tab & Data Enrichment** (`brouter-ui`):
  - **OpenStreetMap POIs (Overpass API)**: 7 cycling/touring categories (*Bike & repair*, *Drinking water*, *Shops & bakeries*, *Hotels & camp*, *Cafés & food*, *Train stations*, *Toilets & shelter*) with **Along route** corridor (`250 m`–`2 km`) and **This area** viewport searches, regional Overpass fallback, one-click **+ Via-point** insertion, and **Pin to GPX** export in both server and offline WASM modes.
  - **Street-Level & Scenic Photos**: **Panoramax** street-level surface previews (including **Pick on map** mode) and **Wikimedia Commons** geotagged photo galleries with map markers and a keyboard-navigable lightbox modal.
  - **Route Weather, Wind & Offline Daylight**: pure-Rust offline NOAA sunrise/sunset calculation with ETA vs. sunset margin and pre-sunrise warnings, plus batched **Open-Meteo** hourly route forecasts with headwind/tailwind/crosswind analysis, map wind arrows, and an elevation-header weather badge.
  - **Satellite Basemap & Trail Overlays**: Esri World Imagery satellite layer and toggleable Waymarked Trails (*Cycling*, *Hiking*, *MTB*), POI, photo, and weather layers in Leaflet's layer control.
- **Configurable Micro-Tile Cache & Memory Benchmarking** (`brouter-server`, `scripts/run_route_suite.py`): added `--tile-cache-mb` to `brouter serve` and `brouter mcp`, and added `/proc/<pid>/status` `VmRSS`/`VmHWM` peak memory sampling and detailed parity diff reporting to the route benchmark runner.

### Changed
- **Halved Routing Peak RAM & Faster Profile Evaluation** (`brouter-core`, `brouter-mapaccess`, `brouter-expressions`): reduced server peak RSS by ~50.8% under 4-worker load with byte-for-byte route parity across the 1,305-route DACH suite via recycled A\* open-frontier slots, compact 12-byte closed `TraceNode` backtracking, packed 4-byte `BlobRef` / smaller `OsmNode` (`20 B`) and `OsmLink` (`24 B`) arena layouts, global way-description interning with `O(1)` flat-array `WayEvaluator::evaluate_by_id`, and arena buffer release after large routes.
- **Cloud Run Capacity & GCSFuse In-Memory Cache** (`.github/workflows/deploy.yml`): upgraded Cloud Run `brouter-api` to `4Gi` RAM (`--concurrency=4`, `--threads=2`) with a `1536Mi` mounted `gcs-cache` in-memory volume for GCSFuse parallel range-read caching.

## [0.4.0] - 2026-12-17

**Ultra-Cycling Planner, Tretvieh Profile, Full-Screen Map & Tag-Driven Deploys**

### Added
- **Calibrated `tretvieh` Three Peaks Ultra-Cycling Profile** (`fixtures/profiles2/tretvieh.brf`, `brouter-expressions`, `brouter-ui`): added the calibrated ultra-cycling routing profile with required expression evaluator support and embedded it in the offline WASM engine.
- **Multi-GPX Mandatory Parcours & Free-Leg Planner** (`brouter-ui`): import multiple mandatory GPX parcours segments and automatically route free-leg connections between them for ultra-cycling race planning.
- **Tag-Driven Releases & Version Metadata** (`.github/workflows/deploy.yml`, `scripts/release.sh`, `brouter-server`, `brouter-ui`):
  - Exposed compile-time version metadata at `GET /api/version` and `brouter --version`.
  - Added the Web UI sidebar version footer (`version_footer.rs`) with UI/API version mismatch detection.
  - Added `scripts/release.sh` and `AGENTS.md` release documentation; switched production deploys to `v*` release tags.
- **GCP Cloud Run + Firebase Hosting Deployment** (`.github/workflows/deploy.yml`, `docs/deploy-gcp.md`): added keyless Workload Identity Federation deployment for `brouter-api`, stateless `/mcp` (`--mcp-stateless`), GCS-backed `.rd5` segment sync job, and Firebase Hosting frontend rewrites.
- **1,305-Route Benchmark Suite & Playwright E2E Tests** (`.github/workflows/ci.yml`, `crates/brouter-ui/e2e`, `scripts/`): integrated route suite validation, Playwright browser E2E/offline WASM/performance tests, and property/stress/benchmark suites into CI.

### Changed
- **Full-Screen Map & Mobile UX** (`brouter-ui`): redesigned the planner and API explorer (cycling Ferris branding), opened directly onto a full-screen map, tucked mobile tools behind a single toggle button, and streamlined the Web UI profile picker to `tretvieh`, `fastbike`, and `gravel`.
- **Routing Core Performance & Java Parity** (`brouter-core`): improved Java parity and compacted `GraphArena` layout.

## [0.3.0] - 2026-12-03

**Offline WASM Routing, Streamable HTTP MCP, Tile Downloader & Performance**

### Added
- **64 MiB Verified Micro-Tile LRU Cache** (`brouter-mapaccess`): caches CRC32-verified 1/32° micro-tile payloads across routing requests (configurable via `with_tile_cache_bytes(0)` to disable), with Unix `(dev, ino)` file identity checks and owner-checked insertion to prevent stale reads on same-size/same-mtime atomic swaps.
- **Batched Multi-Point `GetElev` / `GetInfo`** (`brouter-core`, `brouter-mcp`): reuses a single `NodesCache` and `WayEvaluator` across multi-waypoint point queries, skips tag extraction on `GetElev`, and short-circuits immediately on cancellation.
- **Criterion Benchmark Suite & 6-Profile Parity Regression** (`crates/brouter-server/benches/routing_bench.rs`, `tests/multi_profile_parity.rs`): cold vs. warm LRU benchmarks and deterministic parity tests across `trekking`, `fastbike`, `gravel`, `mtb`, `car-vario`, and `shortest`.
- **Streamable HTTP `/mcp` on `brouter serve`** (`brouter-mcp`, `brouter-server`): shares the segment cache, `ProfileStore`, and concurrency semaphore with `/brouter`, protected by DNS-rebinding `Host` allowlist, strict browser `Origin` allowlist, scoped CORS, optional constant-time Bearer token auth (`--mcp-bearer-token` / `BROUTER_MCP_TOKEN`), uncompressed SSE streaming, and shutdown-aware middleware.
- **New MCP Tools & Capabilities**:
  - `geocode` (OSM Photon with bounded response body, cancellation, `--offline` enforcement, and opt-in 1 req/s rate-limited Nominatim fallback).
  - `export_route_gpx` (atomic GPX export scoped to `--export-dir` with strict filename allowlist, pinned directory verification, symlink rejection, atomic no-clobber default, and serialized cancellation/commit handling).
  - `nogo_polylines` and `nogo_polygons` on `plan_route`, `plan_roundtrip`, and `export_route_gpx`.
- **Segment Downloader & On-Demand Auto-Download** (`brouter download`, `--auto-download`): downloads 5°×5° `.rd5` tiles by name or `--bbox min_lon,min_lat,max_lon,max_lat`, verifies container boundaries and all sub-tile CRC32 checksums via a streaming 64 KiB verifier on a dedicated thread, publishes atomically without overwriting concurrent installs, and deduplicates concurrent on-demand fetches with per-tile singleflight + bounded wait timeouts.
- **Interactive Offline-Capable API Explorer (`GET /api/docs`)**: self-contained OpenAPI 3.1 explorer with same-origin request runner and automatic MCP session negotiation.
- **Web UI Upgrades & In-Browser Offline WASM Routing (`brouter-ui`)**:
  - **Offline WASM Engine**: embeds `brouter-core`, `lookups.dat`, and 5 built-in profiles into the browser WASM bundle; drop `.rd5` files in the `Data` tab (or onto the map) to route 100% locally with wall-clock timeout enforcement, CRC32 upload validation, and lazy offline Blob downloads (GPX/GeoJSON/KML/CSV).
  - **Surface & Highway Breakdown Charts**: color-coded stacked horizontal bars and legends for OSM `highway` and `surface` tags.
  - **No-Go Polygon Drawing & Roundtrip Loop Generator**: interactive map tools plus server-side `roundtripDistance`, `roundtripDirection`, `roundtripPoints`, and `allowSameway` query parameter parsing.
  - **Full URL Hash Permalink Parity**: encodes `,d` direct beeline legs, `polygons=...`, `profile:<k>=<v>` overrides, and active custom profile IDs in both `brouter-ui` and `brouter-mcp`.
- **Docker, Docker Compose & Release Workflow**: multi-stage `Dockerfile` (non-root runtime + healthcheck), `docker-compose.yml`, `.dockerignore`, and `.github/workflows/release.yml` publishing Linux (`x86_64`, `aarch64`), macOS (`aarch64`), Web UI dist tarballs, and `SHA256SUMS.txt` on `v*` tags.

### Fixed
- **Antimeridian & polar roundtrip shaping** (`brouter-util`, `brouter-mapaccess`): wrap longitudes via `rem_euclid(360_000_000)` and clamp latitudes to `[0, 179_999_999]`, plus bounds-check `OsmFile::read_raw_sub_tile` and unsigned segment-name parsing against `i32::MIN` negation overflow.
- **Batch snapping consistency & missing-segment error flags** (`brouter-codec`, `brouter-mapaccess`): align `MicroCache::decode` reverse-edge matching with `direct_weave` and set first-file missing flags on both cache hits and misses.
- **Order-independent overlapping soft no-go penalties** (`brouter-core`): combine overlapping soft no-go weights additively instead of letting later zero-weight shapes overwrite earlier penalties.
- **Route reversal with direct legs** (`brouter-ui`): preserve outgoing `direct` flags on their corresponding reversed legs.

## [0.2.0] - 2026-12-02

**OpenAPI 3.1 & MCP Server**

### Added
- **OpenAPI 3.1 Specification** (`docs/openapi.yaml`, also served live at `GET /api/openapi.yaml`): full contract for `/brouter` (`GET`/`POST`/`PUT`), `/brouter/profile{,/{id}}`, `/api/profiles{,/{name}}`, `/api/segments`, `/api/openapi.yaml`, and `/robots.txt`, including separate `RouteFeature` / `PointFeature` GeoJSON schemas.
- **Model Context Protocol (MCP) Server (`crates/brouter-mcp`, `brouter mcp`)** built on `rmcp 3.12` (zero `unsafe`, `chrono`-free):
  - 7 structured tools with JSON input/output schemas & MCP annotations: `list_profiles`, `get_profile_source`, `list_segments`, `plan_route`, `plan_roundtrip`, `get_point_info`, and `validate_profile`.
  - 3 MCP resources: `brouter://profiles`, `brouter://segments`, and `brouter://openapi`.
  - Bounded worker concurrency (`--threads`), unified queue + execution deadlines (`--timeout-secs`), full `notifications/cancelled` propagation, and clickable `--ui-url` permalinks for routes and roundtrips.
- **MCP Guide (`docs/mcp.md`)**: copy-paste setup snippets for Codex CLI, `pi`, Claude Desktop, Cursor, and VS Code, plus operational best practices.
- **Typed `RoutingEngine::point_info`**: returns the exact matched `(node1, node2)` edge tags and crosspoint-interpolated elevation (preserving missing elevation as `None` instead of `0.0`).
- **End-to-End MCP Tests** (`crates/brouter-server/tests/mcp_e2e.rs`): duplex client↔server protocol test plus real `brouter mcp` stdio subprocess handshake and EOF shutdown test.

### Fixed
- **RFC 8259 JSON escaping** in `brouter-util::escape_json`: stopped emitting invalid `\'` escapes for apostrophes (e.g. POI names like `O'Brien`) and properly escape control characters `< 0x20`.
- **Profile store concurrency & ID validation** (`brouter-server::ProfileStore`): validate final prefixed custom profile IDs before writing, track in-memory source generations to prevent stale cache writes, use exclusive cross-process sibling temp files (`create_new`), and return committed metadata without post-write re-reads.
- **Point-query HTTP response consistency**: align `Content-Type` and attachment filename with the emitted GeoJSON/GPX payload on `GetElev` / `GetInfo`, and return `application/json` on profile upload `503`.
- **CLI stdout hygiene**: route `tracing` logs strictly to `stderr` so `brouter mcp` (JSON-RPC) and `brouter route` (GPX/GeoJSON) never corrupt `stdout`.

### Changed
- Bumped workspace MSRV to **Rust 1.89** to match the locked `rmcp 3.12` / `uuid 1.29` dependency tree.

## [0.1.0] - 2026-12-02

**Initial release**

### Added
- **Zero-`unsafe` 8-crate Rust port** of `abrensch/brouter` (`brouter-util`, `brouter-codec`, `brouter-expressions`, `brouter-mapaccess`, `brouter-core`, `brouter-map-creator`, `brouter-server`, `brouter-ui`).
- **Binary format & profile parity**:
  - `.rd5` 5°×5° segment reader/writer, `MicroCache2` 3-pass codec, CRC32 integrity verification, and `.df5` delta diff/patch.
  - `lookups.dat` v11 parser, `.brf` expression compiler, constant optimizer, and `%param%` metadata extraction.
  - 2-pass guided A\* routing with `StdModel`, `KinematicModel` / `KinematicNoCostModel`, turn restrictions, no-go circles/polylines/polygons, voice hints, roundtrips, and GPX/GeoJSON/KML/CSV export.
- **Pure-Rust OSM segment compiler (`brouter-map-creator`)**: compiles `.pbf` + DEM (`.bef`/`.hgt`) directly into `.rd5` segments.
- **Axum HTTP server & unified `brouter` CLI (`brouter-server`)**:
  - Upstream-compatible `/brouter`, `/brouter/profile`, plus `/api/profiles`, `/api/segments`, and static UI serving.
  - Metadata-validated cross-request `.rd5` header and 1°×1° sub-index caching with automatic hot-reload of newly added segments.
  - Bounded concurrency (`--threads`), request timeouts (`--timeout-secs`), and immediate worker cancellation on client disconnect.
  - Subcommands: `serve`, `route`, `check`, `build-segments`, `diff`, `patch`.
- **Leptos CSR WASM + Leaflet Web UI (`brouter-ui`)**:
  - Dark BRouter-web-inspired layout with slope-colored routes, interactive elevation chart, paginated turn instructions & data tables, live `.brf` profile editor, and no-go circle placement.
  - Address & coordinate search (OSM Photon with Nominatim fallback + offline `lat, lon`).
  - Shareable URL hash permalinks, `AbortController` request cancellation, 50-step Undo/Redo, click-on-route via-point insertion, and drag-and-drop GPX reference overlay.
  - Self-hosted Leaflet 1.9.4 assets and pure inline SVG icons with zero external icon fonts or CDNs.

[Unreleased]: https://github.com/jb381/brouter-rust/compare/v1.6.0...HEAD
[1.6.0]: https://github.com/jb381/brouter-rust/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/jb381/brouter-rust/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/jb381/brouter-rust/compare/v1.3.1...v1.4.0
[1.3.1]: https://github.com/jb381/brouter-rust/compare/v1.3.0...v1.3.1
[1.3.0]: https://github.com/jb381/brouter-rust/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/jb381/brouter-rust/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/jb381/brouter-rust/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/jb381/brouter-rust/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/jb381/brouter-rust/compare/v0.12.0...v1.0.0
[0.12.0]: https://github.com/jb381/brouter-rust/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/jb381/brouter-rust/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/jb381/brouter-rust/compare/v0.9.4...v0.10.0
[0.9.4]: https://github.com/jb381/brouter-rust/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/jb381/brouter-rust/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/jb381/brouter-rust/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/jb381/brouter-rust/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/jb381/brouter-rust/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/jb381/brouter-rust/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/jb381/brouter-rust/compare/v0.6.2...v0.7.0
[0.6.2]: https://github.com/jb381/brouter-rust/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/jb381/brouter-rust/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/jb381/brouter-rust/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/jb381/brouter-rust/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/jb381/brouter-rust/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/jb381/brouter-rust/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/jb381/brouter-rust/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jb381/brouter-rust/releases/tag/v0.1.0

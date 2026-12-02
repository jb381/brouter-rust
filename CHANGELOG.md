# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - Initial Release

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

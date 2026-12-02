# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - OpenAPI 3.1 & MCP Server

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

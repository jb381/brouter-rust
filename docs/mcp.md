# BRouter MCP Server Guide

BRouter Rust exposes an [`rmcp 3.12`](https://github.com/modelcontextprotocol/rust-sdk)-based Model Context Protocol (MCP) server over **both** standard input/output (`brouter mcp`) and embedded **Streamable HTTP** (`http://127.0.0.1:17777/mcp` on `brouter serve`), turning any MCP-compatible AI assistant into a deterministic OpenStreetMap outdoor & road route planner.

---

## Tools & Resources

### Tools

| Tool | Read-Only | Purpose |
|---|:-:|---|
| `list_segments` | Yes | List installed 5°×5° `.rd5` tiles and bounding boxes so the assistant knows routable coverage |
| `list_profiles` | Yes | List built-in `.brf` profiles (optional `mode`: `bike` \| `car` \| `foot`) with `%param%` metadata |
| `get_profile_source` | Yes | Read raw `.brf` profile source code |
| `geocode` | Yes (network) | Resolve place names, addresses, or landmarks to WGS84 coordinates via OSM Photon (with opt-in rate-limited Nominatim fallback via `--allow-nominatim-fallback`; bounded concurrency & `--timeout-secs` deadline; disabled under `--offline`) |
| `plan_route` | Yes | Compute a 2..=50 waypoint route supporting direct legs (`direct: true`), circular/polyline/polygon no-gos, `%param%` overrides, highway/surface breakdown, turns, optional GPX/GeoJSON, and clickable `ui_permalink` |
| `plan_roundtrip` | Yes | Generate a circular loop from one start coordinate (`radius_km`, `direction_deg`, `loop_points`, circular/polyline/polygon no-gos) with a multi-waypoint `ui_permalink` |
| `get_point_info` | Yes | Snap 1..=50 coordinates in a single shared-cache batch and return interpolated elevation (`null` when absent) + matched road tags |
| `export_route_gpx` | No (writes GPX) | Compute a route and write its GPX atomically into `--export-dir` without dumping large XML into LLM context (`overwrite` defaults to `false`; strict filename & symlink checks) |
| `validate_profile` | No (`save: true` writes) | Compile-check a custom `.brf` script against `lookups.dat`; optionally persist as `custom_<id>` for immediate routing |

### Resources

| URI | MIME Type | Content |
|---|---|---|
| `brouter://profiles` | `application/json` | Full catalog of installed `.brf` profiles and tunable `%param%` options |
| `brouter://segments` | `application/json` | Installed `.rd5` tiles with bounding boxes and file sizes |
| `brouter://openapi` | `application/yaml` | Embedded OpenAPI 3.1 specification (`docs/openapi.yaml`) |

---

## Transport 1: Streamable HTTP (`/mcp` on `brouter serve`)

`brouter serve` mounts `/mcp` automatically (pass `--no-mcp` to disable it), sharing the same decoded micro-tile cache (`--tile-cache-mb`, default `128` MiB; `0` disables), finished-route cache (`--route-cache-mb` / `BROUTER_ROUTE_CACHE_MB`, default `64` MiB; `0` disables; segment listings are cached for 30 s and stamps checked at most once per second, so new tiles appear within 30 s and replaced files invalidate within 1 s), `ProfileStore`, and worker concurrency semaphore as `/brouter`:

```bash
mkdir -p ./segments ./custom-profiles ./exports
./target/release/brouter serve \
  --segments ./segments \
  --profiles ./fixtures/profiles2 \
  --custom-profiles ./custom-profiles \
  --export-dir ./exports \
  --ui-dir ./crates/brouter-ui/dist \
  --bind 127.0.0.1:17777
```

Any Streamable HTTP MCP client can connect directly to:

```json
{
  "mcpServers": {
    "brouter": {
      "url": "http://127.0.0.1:17777/mcp"
    }
  }
}
```

### Streamable HTTP Security Defaults

- **DNS-rebinding protection (`Host` allowlist)**: defaults to `localhost`, `127.0.0.1`, and `::1`.
- **Cross-origin CSRF protection (`Origin` allowlist + scoped CORS)**: `/mcp` rejects untrusted browser `Origin` headers with `403 Forbidden` (defaults to `http://localhost:*`, `http://127.0.0.1:*`, `http://[::1]:*`). Add trusted origins via `--mcp-allowed-origin`.
- **Bearer token authentication & `--bind 0.0.0.0` guidance**: non-loopback `--mcp-allowed-host` deployments require `--mcp-bearer-token` (or `BROUTER_MCP_TOKEN`), verified in constant time against `Authorization: Bearer <token>` (case-insensitive scheme per RFC 6750). When binding on a non-loopback address (e.g. `0.0.0.0:17777`) without a Bearer token, the server logs a warning and keeps the `Host` allowlist loopback-only; configure `--mcp-bearer-token` (plus `--mcp-allowed-host`) or `--no-mcp` for remote exposure.
- **Stateless mode (`--mcp-stateless`)**: disables in-memory legacy sessions and serves single-shot JSON responses (returning `405 Method Not Allowed` for `GET`/`DELETE`), recommended for Cloud Run and multi-instance deployments.
- **Request size cap, uncompressed SSE & clean shutdown**: `/mcp` enforces a 1 MB request body limit (`413 Payload Too Large`), bypasses gzip buffering so SSE streams flush immediately, and aborts active/pre-session requests promptly on `SIGINT`/`SIGTERM`.

---

## Transport 2: Stdio (`brouter mcp`)

Build the release binary first:

```bash
cargo build --release -p brouter-server --bin brouter
```

Replace `/path/to/brouter-rust` below with your checkout path (and omit `--ui-url` or `--export-dir` if unused; create the `--export-dir` directory beforehand so `export_route_gpx` can write into it).

### Codex CLI

```bash
codex mcp add brouter -- \
  /path/to/brouter-rust/target/release/brouter mcp \
  --segments /path/to/brouter-rust/segments \
  --profiles /path/to/brouter-rust/fixtures/profiles2 \
  --custom-profiles /path/to/brouter-rust/custom-profiles \
  --export-dir /path/to/brouter-rust/exports \
  --ui-url http://127.0.0.1:17777
```

### `pi` Coding Agent

```bash
pi mcp add brouter -l --exposure direct \
  --description "BRouter Rust outdoor & road routing engine over OpenStreetMap .rd5 tiles" \
  -- /path/to/brouter-rust/target/release/brouter mcp \
     --segments /path/to/brouter-rust/segments \
     --profiles /path/to/brouter-rust/fixtures/profiles2 \
     --custom-profiles /path/to/brouter-rust/custom-profiles \
     --export-dir /path/to/brouter-rust/exports \
     --ui-url http://127.0.0.1:17777
```

### Claude Desktop / Cursor / VS Code (`mcp.json`)

```json
{
  "mcpServers": {
    "brouter": {
      "command": "/path/to/brouter-rust/target/release/brouter",
      "args": [
        "mcp",
        "--segments", "/path/to/brouter-rust/segments",
        "--profiles", "/path/to/brouter-rust/fixtures/profiles2",
        "--custom-profiles", "/path/to/brouter-rust/custom-profiles",
        "--export-dir", "/path/to/brouter-rust/exports",
        "--ui-url", "http://127.0.0.1:17777",
        "--threads", "4",
        "--timeout-secs", "60"
      ]
    }
  }
}
```

---

## MCP Service Best Practices

1. **Keep `stdout` strictly JSON-RPC**: On stdio transports, `brouter` routes all `tracing` logs and CLI errors to `stderr`. Control verbosity via `RUST_LOG=warn` without touching `stdout`.
2. **Bound CPU work and honor cancellation**: Every tool and resource worker runs on `tokio::task::spawn_blocking` behind a shared `Semaphore` (`--threads`) and a unified queue + execution deadline (`--timeout-secs`). Short request-classified routes may use one spare express permit (`--express-permits`, default `1`; `0` disables) while all normal workers are busy, so with `--threads 1` a 2 km route still runs alongside one long route. Profile saves use a separate serialized permit and never occupy routing or express permits. Client `notifications/cancelled` signals cancel queued and in-flight searches cooperatively, and permits stay held until workers exit.
3. **Keep tool responses compact for LLM context windows**:
   - Leave `include_gpx` and `include_geojson` as `false` in `plan_route` / `plan_roundtrip`. When you want a `.gpx` file on disk, prefer `export_route_gpx` (with `--export-dir`) so large XML tracks never burn chat tokens.
   - Use `max_turns` (default `30`, or `0` when comparing alternatives) and rely on `ui_permalink` (which now encodes `,d` direct legs, `profile:<k>=<v>` overrides, and hard no-go polygons!) for visual inspection.
4. **Isolate network & write boundaries**:
   - Use `--offline` in air-gapped environments to disable `geocode` (and reject `--auto-download`).
   - Nominatim fallback is opt-in (`--allow-nominatim-fallback`), runs only on retryable Photon failures (network errors, timeouts, 5xx, 429 — not HTTP 4xx such as 400), passes `viewbox` bias when bias coordinates are supplied, and enforces an application-wide 1 request/second rate limit with OpenStreetMap attribution.
   - All `geocode` calls share the server's `--timeout-secs` overall deadline and are capped at 4 concurrent Photon requests.
   - Point `--custom-profiles` and `--export-dir` at dedicated writable directories (never `--profiles`).
5. **Use `brouter download` or `--auto-download` for safe tile updates**: Downloaded `.rd5` tiles are verified via strict streaming CRC32 checks and published atomically so live servers hot-reload cleanly without partial reads.
6. **Pin absolute paths in stdio configs**: MCP hosts frequently spawn stdio commands from `/` or `$HOME`; always pass absolute paths for `brouter`, `--segments`, `--profiles`, `--custom-profiles`, and `--export-dir`.

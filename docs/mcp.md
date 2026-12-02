# BRouter MCP Server Guide

`brouter mcp` runs an [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk)-based Model Context Protocol (MCP) server over stdio, turning any MCP-compatible AI assistant into a deterministic OpenStreetMap outdoor & road route planner backed by local `.rd5` segment files.

---

## Tools & Resources

### Tools

| Tool | Read-Only | Purpose |
|---|:-:|---|
| `list_segments` | Yes | List installed 5°×5° `.rd5` tiles and bounding boxes so the assistant knows routable coverage |
| `list_profiles` | Yes | List built-in `.brf` profiles (optional `mode`: `bike` \| `car` \| `foot`) with `%param%` metadata |
| `get_profile_source` | Yes | Read raw `.brf` profile source code |
| `plan_route` | Yes | Compute a 2..=50 waypoint route with distance, elevation gain, highway/surface breakdown, turns, optional GPX/GeoJSON, and clickable `ui_permalink` |
| `plan_roundtrip` | Yes | Generate a circular loop from one start coordinate (`radius_km`, `direction_deg`, `loop_points`) with a multi-waypoint `ui_permalink` |
| `get_point_info` | Yes | Snap 1..=50 coordinates to the nearest routable OSM way and return interpolated elevation (`null` when absent) + matched road tags |
| `validate_profile` | No (`save: true` writes) | Compile-check a custom `.brf` script against `lookups.dat`; optionally persist as `custom_<id>` for immediate routing |

### Resources

| URI | MIME Type | Content |
|---|---|---|
| `brouter://profiles` | `application/json` | Full catalog of installed `.brf` profiles and tunable `%param%` options |
| `brouter://segments` | `application/json` | Installed `.rd5` tiles with bounding boxes and file sizes |
| `brouter://openapi` | `application/yaml` | Embedded OpenAPI 3.1 specification (`docs/openapi.yaml`) |

---

## Client Configuration

Build the release binary first:

```bash
cargo build --release -p brouter-server --bin brouter
```

Replace `/path/to/brouter-rust` below with your checkout path (and omit `--ui-url` if you are not running `brouter serve`).

### Codex CLI

```bash
codex mcp add brouter -- \
  /path/to/brouter-rust/target/release/brouter mcp \
  --segments /path/to/brouter-rust/segments \
  --profiles /path/to/brouter-rust/fixtures/profiles2 \
  --custom-profiles /path/to/brouter-rust/custom-profiles \
  --ui-url http://127.0.0.1:17777
```

Or run ephemerally without editing `~/.codex/config.toml`:

```bash
codex exec --ephemeral \
  -c 'mcp_servers.brouter.command="/path/to/brouter-rust/target/release/brouter"' \
  -c 'mcp_servers.brouter.args=["mcp","--segments","/path/to/brouter-rust/segments","--profiles","/path/to/brouter-rust/fixtures/profiles2","--ui-url","http://127.0.0.1:17777"]' \
  "Compare trekking vs fastbike from Frankfurt Hbf to Mainz Hbf"
```

### `pi` Coding Agent

Project-local (`.pi/mcp.json`):

```bash
pi mcp add brouter -l --exposure direct \
  --description "BRouter Rust outdoor & road routing engine over OpenStreetMap .rd5 tiles" \
  -- /path/to/brouter-rust/target/release/brouter mcp \
     --segments /path/to/brouter-rust/segments \
     --profiles /path/to/brouter-rust/fixtures/profiles2 \
     --custom-profiles /path/to/brouter-rust/custom-profiles \
     --ui-url http://127.0.0.1:17777
```

Drop `-l` to register globally in `~/.pi/agent/mcp.json`.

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
        "--ui-url", "http://127.0.0.1:17777",
        "--threads", "4",
        "--timeout-secs", "60"
      ]
    }
  }
}
```

---

## Pairing MCP with the Live Web UI

For the best interactive workflow, run `brouter serve` and `brouter mcp` pointing at the **same `--segments` and `--custom-profiles` directories**:

1. Start `brouter serve --segments ./segments --profiles ./fixtures/profiles2 --custom-profiles ./custom-profiles --ui-dir ./crates/brouter-ui/dist --bind 0.0.0.0:17777`.
2. Pass `--ui-url http://127.0.0.1:17777` (or your LAN IP) to `brouter mcp`.
3. Every `plan_route` and `plan_roundtrip` call returns a `ui_permalink` (`#map=...&lonlats=...&profile=...`) that opens the computed route directly in the interactive map, including newly uploaded `custom_*` profiles and newly added `.rd5` tiles.

---

## MCP Service Best Practices

`brouter-mcp` is designed around practical production MCP patterns—keep these in mind when operating or extending it:

1. **Keep `stdout` strictly JSON-RPC**: On stdio transports, any stray `println!` or log line corrupts the protocol stream. `brouter` routes all `tracing` output and CLI errors to `stderr`. Control verbosity via `RUST_LOG=warn` (or `RUST_LOG=brouter_mcp=debug`) without touching `stdout`.
2. **Bound CPU work and honor cancellation**: Routing is CPU-intensive. Every tool and resource worker runs on `tokio::task::spawn_blocking` behind a shared `Semaphore` (`--threads`) and a single deadline (`--timeout-secs`) covering both queue wait and execution. Client `notifications/cancelled` signals cancel queued and in-flight A\* searches cooperatively, and permits stay held until workers actually exit.
3. **Keep tool responses compact for LLM context windows**:
   - Leave `include_gpx` and `include_geojson` as `false` unless the user explicitly asks for raw track files—a 100 km route can easily exceed tens of thousands of tokens in GPX/GeoJSON.
   - Use `max_turns` (default `30`, or `0` when comparing routes) to avoid flooding context with hundreds of minor turns.
   - Return structured summaries (`structuredContent` backed by `outputSchema`) plus clickable `ui_permalink` URLs so users inspect geometry visually instead of in raw coordinates.
4. **Return domain errors as tool errors, not protocol crashes**: Missing `.rd5` tiles, unmapped coordinates, invalid `.brf` syntax, and timeouts return MCP tool results with `isError: true` so the assistant can read the explanation and recover (e.g., check `list_segments` or fix a `.brf` expression).
5. **Respect tool annotations & isolate writes**:
   - All inspection and routing tools are annotated `read_only_hint = true`, `idempotent_hint = true`, `open_world_hint = false`.
   - `validate_profile` is annotated `read_only_hint = false`, `destructive_hint = true` because `save: true` with `existing_id` can overwrite a stored custom profile.
   - Point `--custom-profiles` at a dedicated writable directory (never `--profiles`), or omit `--custom-profiles` to keep custom profiles ephemeral in memory.
6. **Hot-reload segments safely**: Download `.rd5` files to a temporary `.tmp` file first and atomically `mv` into `--segments`. Both `brouter serve` and `brouter mcp` detect new or replaced tiles via `(path, len, mtime)` without a restart.
7. **Pin absolute paths in client configs**: MCP hosts frequently launch stdio servers with unpredictable working directories (`/` or `$HOME`). Always pass absolute paths for the `brouter` binary, `--segments`, `--profiles`, and `--custom-profiles`.

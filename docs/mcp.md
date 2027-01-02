# MCP server

BRouter has a [Model Context Protocol](https://modelcontextprotocol.io/) server, so that AI assistants can plan routes. You can connect in two ways:

- **HTTP**: `brouter serve` offers it at `http://127.0.0.1:17777/mcp`.
- **stdio**: the assistant starts `brouter mcp` itself.

Both need map files and profiles. The [quick start](../README.md#quick-start) shows how to get them.

## Connect over HTTP

Start `brouter serve` as in the quick start, then add this to your MCP client:

```json
{
  "mcpServers": {
    "brouter": {
      "url": "http://127.0.0.1:17777/mcp"
    }
  }
}
```

`/mcp` uses the same caches, profiles and workers as the rest of the server. `--no-mcp` turns it off.

## Connect over stdio

Use absolute paths, because many clients start the program in another folder. Replace `/path/to/brouter-rust` with your checkout.

**Claude Desktop, Cursor and other clients with a JSON configuration:**

```json
{
  "mcpServers": {
    "brouter": {
      "command": "/path/to/brouter-rust/target/release/brouter",
      "args": [
        "mcp",
        "--segments", "/path/to/brouter-rust/segments-full",
        "--profiles", "/path/to/brouter-rust/fixtures/profiles2",
        "--custom-profiles", "/path/to/brouter-rust/custom-profiles",
        "--export-dir", "/path/to/brouter-rust/exports",
        "--ui-url", "http://127.0.0.1:17777"
      ]
    }
  }
}
```

**Codex CLI:**

```bash
codex mcp add brouter -- \
  /path/to/brouter-rust/target/release/brouter mcp \
  --segments /path/to/brouter-rust/segments-full \
  --profiles /path/to/brouter-rust/fixtures/profiles2 \
  --custom-profiles /path/to/brouter-rust/custom-profiles \
  --export-dir /path/to/brouter-rust/exports \
  --ui-url http://127.0.0.1:17777
```

For `pi`, replace the first line with `pi mcp add brouter -l --exposure direct -- \`.

Three options are optional:

- `--custom-profiles`: where `validate_profile` saves profiles. Without it, they are lost when the program stops. Do not point it at the `--profiles` folder.
- `--export-dir`: an existing folder where `export_route_gpx` may write.
- `--ui-url`: address of a running web planner. Answers then contain a link that shows the route on the map.

## Tools

| Tool | Purpose |
|---|---|
| `list_segments` | Installed map tiles, so the assistant knows which areas it can route in |
| `list_profiles` | Routing profiles and their settings, optionally only for `bike`, `car` or `foot` |
| `get_profile_source` | Script of a profile |
| `geocode` | Coordinates of a place or address, with `district`/`postcode` disambiguation, distance from optional bias point, and installed-tile coverage status |
| `plan_route` | Route through 2 to 50 stops, with straight sections, areas to avoid and changed profile settings. Returns distance, ascent, classified climbs, time, road/surface/quality breakdowns, waypoint snap distance and turns. |
| `plan_roundtrip` | Loop from one point, by radius and direction |
| `get_point_info` | Elevation, snap distance and road tags for up to 50 points |
| `export_route_gpx` | Calculates a route and writes it as a GPX file to `--export-dir`. Replaces files only with `overwrite`. |
| `validate_profile` | Checks a `.brf` script; with `save` it can be used for routing afterwards |

Only the last two write files. Only `geocode` contacts another service, unless you start the server with `--auto-download`, which fetches missing map tiles.

The resources `brouter://profiles`, `brouter://segments` and `brouter://openapi` offer the profiles, the map tiles and the HTTP API specification. The resource template `brouter://profiles/{name}` serves the raw `.brf` source of a named profile (`text/plain`).

Routing errors for unmapped waypoints, waypoints inside no-go areas, disconnected routes, and unknown profiles include a short hint suggesting the next tool call.

### Keep answers short

GPX and GeoJSON are left out of answers by default. To get a file, use `export_route_gpx` instead of `include_gpx`. Set `max_turns` to `0` when turns do not matter, for example to compare alternatives; the default is `30`.

## Limits

- `--threads` sets how many routes are calculated at once (default 4). One more short route can run while all are busy (`--express-permits`).
- `--timeout-secs` limits waiting and calculating together (default 60). If no worker gets free within 15 seconds, the call fails. Cancelled requests stop early.
- `geocode` asks [Photon](https://photon.komoot.io/), with up to 4 requests at once. With `--allow-nominatim-fallback`, it asks Nominatim if Photon is unavailable or returns no results (including malformed `200 OK` responses), at most once per second. Empty results are never cached.
- `--offline` turns `geocode` off. It cannot be combined with `--auto-download`.
- `--tile-cache-mb` (default 128) and `--route-cache-mb` or `BROUTER_ROUTE_CACHE_MB` (default 64) limit the memory for map data and finished routes. `0` turns a cache off.

`brouter mcp --help` lists all options. The program logs to stderr, so stdout only has MCP messages. Set `RUST_LOG=warn` for fewer messages.

## Security over HTTP

By default, `brouter serve` listens on `127.0.0.1`, so only programs on the same computer can connect. `/mcp` also checks each request:

- **Host names**: Requests must be addressed to `localhost`, `127.0.0.1` or `::1`. Add others with `--mcp-allowed-host`; they require a token.
- **Web pages**: Pages from `http://localhost`, `http://127.0.0.1` and `http://[::1]` may connect, on any port. Pages from other origins get `403`; allow one with `--mcp-allowed-origin`.
- **Token**: `--mcp-bearer-token` or, better, the `BROUTER_MCP_TOKEN` environment variable. Clients send it as `Authorization: Bearer <token>`.

To offer `/mcp` to other computers, change `--bind`, set a token, allow the host name they use, and put HTTPS in front. Always set a token when you change `--bind`: the host name check does not stop programs, because they can send any name. The token protects only `/mcp`, not `/brouter` or `/api`.

With several server instances, use `--mcp-stateless`. The server then keeps no sessions, answers each request on its own, and rejects `GET` and `DELETE` with `405`. [brouter.courses](deploy-gcp.md#6-connect-an-mcp-client) runs this way.

A request can be up to 1 MB.

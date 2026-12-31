# [![BRouter.courses](crates/brouter-ui/assets/brouter-courses.svg)](https://brouter.courses/)

A Rust port of the [BRouter](https://github.com/abrensch/brouter) routing engine for cycling, hiking and driving on OpenStreetMap data. It reads the same `.rd5` map files and `.brf` profiles as the original. Try it at **[brouter.courses](https://brouter.courses/)**.

The `brouter` program contains:

- an **HTTP server** with BRouter's `/brouter` API, interactive API docs and an optional web route planner
- an **MCP server**, so AI assistants can plan routes
- **command-line tools** to calculate routes, download map files, and build them from OpenStreetMap extracts

The [web planner](docs/web-ui.md) can also calculate routes in the browser without a server. No crate in this repository contains `unsafe` code.

## Quick start

Routing needs map files. The world is split into tiles of 5° × 5°, named after their south-west corner: `E5_N50` covers 5° to 10° east and 50° to 55° north. They come from [brouter.de](https://brouter.de/brouter/segments4/) and can be over 200 MB each.

### Docker

```bash
docker compose up -d --build
docker compose exec brouter brouter download --output /data/segments E5_N50
```

### Release archive

[Releases](https://github.com/jb381/brouter-rust/releases) have archives for Linux (`x86_64`, `aarch64`) and macOS (`aarch64`). They contain the `brouter` program and the routing profiles in `profiles2/`. In the unpacked folder, run:

```bash
mkdir -p segments
./brouter download --output segments E5_N50
./brouter serve --segments segments --profiles profiles2
```

The web planner is a separate archive, `brouter-ui-dist-*.tar.gz`. Unpack it in the same folder and add `--ui-dir dist`.

### From source

You need Rust 1.89 or newer and a C compiler. The web planner also needs `rustup target add wasm32-unknown-unknown` and [Trunk](https://github.com/trunk-rs/trunk) (`cargo install trunk`).

```bash
cargo build --release -p brouter-server --bin brouter
(cd crates/brouter-ui && trunk build --release)          # optional: web planner

mkdir -p segments-full custom-profiles exports
./target/release/brouter download --output segments-full E5_N50
# or every tile in an area: --bbox min_lon,min_lat,max_lon,max_lat

./target/release/brouter serve \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --custom-profiles custom-profiles \
  --export-dir exports \
  --ui-dir crates/brouter-ui/dist                        # leave out without the web planner
```

### Check that it works

Open <http://127.0.0.1:17777/> for the planner and <http://127.0.0.1:17777/api/docs> for the API docs, or request a route:

```bash
curl 'http://127.0.0.1:17777/brouter?lonlats=8.6821,50.1109|8.6980,50.1160&profile=trekking&format=geojson'
```

The server notices new and replaced map files without a restart, within 30 seconds. With `--auto-download` it fetches missing tiles on demand.

## Command line

`brouter <command> --help` lists all options.

| Command | Purpose |
|---|---|
| `serve` | HTTP server with API, API docs, MCP endpoint and optional web planner |
| `mcp` | MCP server over stdio |
| `route` | Calculate one route and write it as GPX, GeoJSON, KML or CSV |
| `download` | Download and verify map tiles by name or area |
| `check` | Verify map files; `--deep` also decodes their contents |
| `build-segments` | Build map files from an OpenStreetMap `.pbf` extract and optional elevation data |
| `diff`, `patch` | Create and apply updates (`.df5`) between two versions of a map file |
| `healthcheck` | Exit with an error if a running server does not respond |

To build the small test tiles from the extract in this repository, which the browser tests use:

```bash
./target/release/brouter build-segments \
  --pbf fixtures/map-creator/dreieich.pbf \
  --lookups fixtures/profiles2/lookups.dat \
  --filter-profile fixtures/profiles2/all.brf \
  --report-profile fixtures/profiles2/trekking.brf \
  --check-profile fixtures/profiles2/softaccess.brf \
  --elevation-dir fixtures/map-creator \
  --output segments
```

This replaces files with the same name, so do not use a folder with downloaded tiles.

## HTTP API

| Path | Purpose |
|---|---|
| `/brouter` | Routes, round trips, and elevation or road data for points, with BRouter's parameters |
| `/brouter/profile`, `/brouter/profile/{id}` | Upload or replace a custom profile |
| `/api/profiles`, `/api/profiles/{name}` | List profiles and their settings, read a profile |
| `/api/segments` | List installed map tiles |
| `/api/version` | Version and commit of the server |
| `/api/docs`, `/api/openapi.yaml` | Interactive docs and OpenAPI 3.1 specification |
| `/mcp` | MCP over Streamable HTTP |

All parameters, limits and responses are in [`docs/openapi.yaml`](docs/openapi.yaml).

The server listens on `127.0.0.1:17777` by default. Only `/mcp` supports authentication, so put a reverse proxy in front of the rest before you expose it to a network you do not trust.

## Repository

| Crate | Responsibility |
|---|---|
| [`brouter-util`](crates/brouter-util) | Bit and byte coding, checksums, geometry |
| [`brouter-codec`](crates/brouter-codec) | Compression format of the map tiles |
| [`brouter-expressions`](crates/brouter-expressions) | Parser and evaluator for `.brf` profiles and `lookups.dat` |
| [`brouter-mapaccess`](crates/brouter-mapaccess) | Reading and writing `.rd5` files, tile cache, road graph |
| [`brouter-core`](crates/brouter-core) | Route search, cost models, turn instructions, output formats |
| [`brouter-map-creator`](crates/brouter-map-creator) | OpenStreetMap and elevation data to `.rd5` files |
| [`brouter-service`](crates/brouter-service) | Profile store, worker pool, route cache; shared by HTTP and MCP |
| [`brouter-mcp`](crates/brouter-mcp) | MCP tools and resources |
| [`brouter-server`](crates/brouter-server) | HTTP server and the `brouter` command line |
| [`brouter-ui`](crates/brouter-ui) | Web planner (Leptos, WebAssembly, Leaflet); not part of the Cargo workspace |

[`brouter-fast`](https://github.com/jb381/brouter-fast) is a separate, experimental engine that aims for more speed.

## Documentation

| Document | Read it to |
|---|---|
| [Web planner](docs/web-ui.md) | Plan, export and share routes |
| [MCP server](docs/mcp.md) | Connect an AI assistant |
| [Contributing](CONTRIBUTING.md) | Change the code and run the checks |
| [Benchmarking](docs/benchmarking.md) | Measure speed and compare versions |
| [Releasing](docs/releasing.md) | Publish a version |
| [Deploying](docs/deploy-gcp.md) | Run it on Google Cloud, as brouter.courses does |
| [Changelog](CHANGELOG.md) | See what changed |

## License and credits

[MIT](LICENSE), like the original [BRouter](https://github.com/abrensch/brouter) by Arndt Brenschede and its contributors, from which the data formats, algorithms and most profiles come. The web planner bundles [Leaflet](crates/brouter-ui/vendor/leaflet/LICENSE) (BSD-2-Clause) and the [Inter](crates/brouter-ui/assets/inter-LICENSE.txt) font (SIL Open Font License). The [web planner guide](docs/web-ui.md#online-services) lists the online services it uses.

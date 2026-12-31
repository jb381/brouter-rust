# Contributing

Bug reports, ideas and pull requests are welcome. To build and run the project, see the [quick start](README.md#quick-start).

## Code standards

- **No `unsafe` code**: Every crate sets `unsafe_code = "forbid"`.
- **Clippy without warnings**: Applies to the workspace and to the web UI.
- **WASM compatibility**: `brouter-util`, `brouter-codec`, `brouter-expressions`, `brouter-mapaccess` and `brouter-core` must compile for `wasm32-unknown-unknown`, because the web UI runs them in the browser.
- **No mass formatting**: The code does not follow `rustfmt` everywhere, and CI does not check it. Do not reformat lines you did not change.
- **Parity & tests**: Add unit or integration tests for new routing behaviors, parser edge cases, or HTTP parameters.
- **Routes must stay the same**: `cargo test` compares routes and memory use with `fixtures/golden/`. Only accept new values if your change is meant to change routes, and say so in the PR. If real routes change, add the label `routes-change`.
- **Performance-sensitive changes**: If you touch routing hot paths, profiles/expressions, codecs/map access, server cache/IO, the map creator, MCP, or the Web UI/WASM bundle, run `scripts/compare_routes.sh --speed` and include its result in your PR. [`docs/benchmarking.md`](docs/benchmarking.md#did-my-change-break-slow-down-or-bloat-anything) lists all checks and further benchmarks. If a change is slower on purpose, add the label `slower-ok`.

## Checks

Run these before you open a pull request. They need no map downloads.

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check --target wasm32-unknown-unknown -p brouter-core
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

cargo test --manifest-path crates/brouter-ui/Cargo.toml
cargo clippy --manifest-path crates/brouter-ui/Cargo.toml --all-targets -- -D warnings
cargo clippy --manifest-path crates/brouter-ui/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --manifest-path crates/brouter-ui/Cargo.toml --no-deps
```

If you changed `crates/brouter-ui`, also build it and run the [browser tests](crates/brouter-ui/e2e/README.md):

```bash
(cd crates/brouter-ui && trunk build --release)
```

[CI](.github/workflows/ci.yml) runs these and a few more, such as script and workflow linting.

## Keep documents in step

| If you change | Update |
|---|---|
| HTTP parameters or responses | [`docs/openapi.yaml`](docs/openapi.yaml) |
| MCP tools or options | [`docs/mcp.md`](docs/mcp.md) |
| What users see in the planner | [`docs/web-ui.md`](docs/web-ui.md) |
| Cloud Run settings or GitHub variables | [`docs/deploy-gcp.md`](docs/deploy-gcp.md) |
| Anything a user notices | [`CHANGELOG.md`](CHANGELOG.md), under `[Unreleased]` |

## Pull requests

Pull requests that change the UI must show screenshots of it in the description. Include desktop and mobile if both are affected, and replace them if the UI changes during review.

Merging to `main` does not deploy anything. See [Releasing](docs/releasing.md).

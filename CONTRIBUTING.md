# Contributing

Contributions, bug reports, and ideas are welcome!

## Code Standards

- **No `unsafe` code**: Every crate enforces `unsafe_code = "forbid"`.
- **Strict Clippy**: All native and `wasm32` targets must pass `clippy` with `-D warnings`.
- **WASM compatibility**: `brouter-util`, `brouter-codec`, `brouter-expressions`, `brouter-mapaccess`, and `brouter-core` must continue to compile cleanly for `wasm32-unknown-unknown`.
- **Parity & tests**: Add unit or integration tests for new routing behaviors, parser edge cases, or HTTP parameters.
- **Performance-sensitive changes**: If you touch routing hot paths, profiles/expressions, codecs/map access, server cache/IO, the map creator, MCP, or the Web UI/WASM bundle, run the relevant benchmark from [`docs/benchmarking.md`](docs/benchmarking.md) and include before/after numbers or a benchmark report in your PR.

## Local Verification Checklist

Before opening a pull request, run:

```bash
cargo test --workspace
cargo test --manifest-path crates/brouter-ui/Cargo.toml
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path crates/brouter-ui/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
cargo check --target wasm32-unknown-unknown -p brouter-core
```

If you modified `crates/brouter-ui`, also verify the release WASM bundle:

```bash
cd crates/brouter-ui
trunk build --release
```

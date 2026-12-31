# AGENTS.md

Instructions for AI agents working on `brouter-rust`. The [README](README.md) explains what the project is and lists the crates and documents.

## Before you finish a change

1. Follow the code standards in [CONTRIBUTING.md](CONTRIBUTING.md).
2. Run the commands under [Checks](CONTRIBUTING.md#checks). CI runs them too and fails on warnings.
3. Update the documents that describe what you changed ([which ones](CONTRIBUTING.md#keep-documents-in-step)).

## Things that are easy to get wrong

- **The web UI is a separate project.** `crates/brouter-ui` is excluded from the root workspace and has its own `Cargo.lock`. `cargo test --workspace` does not cover it.
- **Shared behavior belongs in `brouter-service`.** It owns the profile store, worker admission, deadlines, route cache and route execution. `brouter-server` (HTTP, command line) and `brouter-mcp` are adapters on top of it. `brouter-server` depends on `brouter-mcp` only to mount or start the MCP server.
- **Do not run `cargo fmt` on whole files.** The code is not formatted with it, so it would bury your change.
- **Two folders for map files, neither in git.** `segments/` is for the tiny test tiles that the [browser tests](crates/brouter-ui/e2e/README.md) need. `segments-full/` is for real, downloaded tiles, which the benchmarks need. The file names are the same, so do not mix them.
- **Versions are changed by `scripts/release.sh` only.** CI fails if `Cargo.toml`, `crates/brouter-ui/Cargo.toml`, `docs/openapi.yaml` and `docker-compose.yml` disagree.

## Pull requests

A pull request that changes the UI must have screenshots in its description, from the running app. Include desktop and mobile if both are affected, and refresh them if the UI changes during review.

## Releases

Production (`brouter.courses`) is deployed by pushing a `v*` tag. Merging to `main` only runs CI.

- Never create or push a release tag, and never run `scripts/release.sh` without `--dry-run`, unless the user explicitly asks for a release or deployment.
- When user-facing changes are merged or the user asks to ship them, remind them that a release is needed.
- The steps are in [docs/releasing.md](docs/releasing.md).

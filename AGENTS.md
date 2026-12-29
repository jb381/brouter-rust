# AGENTS.md

Guidelines for contributors and AI agents working on `brouter-rust`.

## Repository Layout

- Root Cargo workspace (`Cargo.toml`): `brouter-util`, `brouter-codec`, `brouter-expressions`, `brouter-mapaccess`, `brouter-core`, `brouter-map-creator`, `brouter-service`, `brouter-mcp`, and `brouter-server` (CLI binary `brouter`).
- Layering: `brouter-service` owns the profile store, worker admission/deadlines, and route execution. `brouter-server` (HTTP/CLI) and `brouter-mcp` are adapters on top of it. Shared behavior belongs in `brouter-service`; `brouter-server` depends on `brouter-mcp` only to mount or start the MCP server.
- Web UI (`crates/brouter-ui`): Leptos CSR WASM app, intentionally **excluded** from the root workspace with its own `Cargo.toml` and `Cargo.lock`, built with `trunk`.
- Deployment config: `Dockerfile`, `docker-compose.yml`, `firebase.json`, `docs/deploy-gcp.md`, and `.github/workflows/`.

## Code Standards & Verification

- Zero `unsafe` code (`unsafe_code = "forbid"` in all crates).
- Strict Clippy (`-D warnings`) on both native workspace and `wasm32-unknown-unknown` UI targets.
- Core routing crates (`brouter-util`, `brouter-codec`, `brouter-expressions`, `brouter-mapaccess`, `brouter-core`) must stay `wasm32-unknown-unknown` compatible.
- Local verification checklist before finishing changes:

```bash
cargo test --workspace
cargo test --manifest-path crates/brouter-ui/Cargo.toml
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path crates/brouter-ui/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
cargo check --target wasm32-unknown-unknown -p brouter-core
```

If you modified `crates/brouter-ui`, also run `cd crates/brouter-ui && trunk build --release`.

## UI Screenshots in Pull Requests

Every pull request that changes the UI must include screenshots of the updated interface embedded in the pull request description. Capture the affected views in the running app, include desktop and mobile screenshots when both layouts are affected, and refresh the screenshots if the UI changes during review.

## Releasing & Deploying a New Version

**Tag to deploy:** Production deployments (`brouter.courses`) and GitHub Releases are strictly **tag-driven** — merging or pushing to `main` runs CI only and **never** deploys to production. To ship changes to the live website, you must cut and push a `v*` release tag (or trigger the deploy workflow manually).

- Pushing or merging to `main` runs **CI only** (`.github/workflows/ci.yml`) — it does **not** deploy to production.
- Pushing a version tag matching `v*` (e.g. `v0.4.0`) automatically triggers both:
  1. **Release** (`.github/workflows/release.yml`) — builds Linux (`x86_64`, `aarch64`), macOS (`aarch64`), and Web UI release archives + `SHA256SUMS.txt` and publishes a GitHub Release with auto-generated notes.
  2. **Deploy** (`.github/workflows/deploy.yml`) — builds and deploys the Cloud Run backend (`brouter-api` + `brouter-sync-segments`) and Firebase Hosting frontend (`brouter.courses`), injecting `BROUTER_VERSION`, `BROUTER_GIT_SHA`, and `BROUTER_RELEASE_TAG` into both builds.
- Manual redeploys or `.rd5` segment syncs can also be started via **GitHub Actions → Deploy (GCP Cloud Run + Firebase Hosting) → Run workflow** (`workflow_dispatch`).

### Release Checklist

1. Ensure all changes are merged into `main`, local `main` is up to date (`git pull`), and CI is green.
2. Add a `## [X.Y.Z] - ...` section to `CHANGELOG.md` and commit it on `main`.
3. Bump version manifests, refresh both lockfiles, commit, and create an annotated tag using the helper script:

```bash
./scripts/release.sh X.Y.Z
```

   This updates `Cargo.toml`, `crates/brouter-ui/Cargo.toml`, `docs/openapi.yaml`, `docker-compose.yml`, `Cargo.lock`, and `crates/brouter-ui/Cargo.lock`, commits `chore(release): vX.Y.Z`, and creates annotated tag `vX.Y.Z`.
4. Push `main` and the new tag together to trigger the GitHub Release and production deployment:

```bash
git push origin main --follow-tags
```

5. After GitHub Actions completes, verify the live rollout:
   - Check the version shown in the Web UI sidebar footer (`vX.Y.Z` + short commit SHA).
   - Check `GET https://brouter.courses/api/version` returns `"version": "X.Y.Z"`.

> **Note for AI agents:** Remember that merging to `main` does **not** deploy — if the user merges user-facing changes or asks to ship/deploy, proactively remind them that a `v*` tag is required to deploy (`./scripts/release.sh X.Y.Z && git push origin main --follow-tags`). Still, never create or push release tags (`git tag` / `git push --tags` / `./scripts/release.sh --push`) unless the user explicitly asks to cut a release or tag/deploy.

### Version Metadata & Single Source of Truth

- `crates/brouter-server/build.rs` and `crates/brouter-ui/build.rs` resolve version metadata at compile time from `BROUTER_VERSION`, `BROUTER_GIT_SHA`, and `BROUTER_RELEASE_TAG` (falling back to `CARGO_PKG_VERSION` and local `git` metadata).
- The backend exposes this at `GET /api/version` and `brouter --version`.
- The Web UI renders the compiled version (and flags any UI/API version mismatch) in `crates/brouter-ui/src/components/version_footer.rs`.

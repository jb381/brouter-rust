# Releasing

Pushing a tag that starts with `v` publishes a version. Merging to `main` only runs CI.

| Workflow | What the tag starts |
|---|---|
| [Release](../.github/workflows/release.yml) | GitHub Release with archives for Linux (`x86_64`, `aarch64`) and macOS (`aarch64`), the web planner, and `SHA256SUMS.txt` |
| [Deploy](../.github/workflows/deploy.yml) | Server on Cloud Run and web planner on Firebase Hosting, live at [brouter.courses](https://brouter.courses/) |

## Steps

1. Check that everything is merged, CI on `main` is green, and your local `main` is up to date and clean.
2. In `CHANGELOG.md`, move the entries from `[Unreleased]` to a new section `## [X.Y.Z] - YYYY-MM-DD`, with a short summary below it. Add the version's link at the end of the file and update the one for `[Unreleased]`. Commit this on `main`.
3. Create the release commit and tag. Add `--dry-run` to see what would happen first.

   ```bash
   ./scripts/release.sh X.Y.Z
   ```

   The script sets the version in `Cargo.toml`, `crates/brouter-ui/Cargo.toml`, `docs/openapi.yaml`, `docker-compose.yml` and both lockfiles. It then commits `chore(release): vX.Y.Z` and creates the tag `vX.Y.Z`.
4. Push both. This starts the release and the production deployment.

   ```bash
   git push origin main --follow-tags
   ```

5. When both workflows are done, check that <https://brouter.courses/api/version> and **More → About** in the planner show the new version.

To deploy again without a new version, run the Deploy workflow by hand under **Actions → Deploy (GCP Cloud Run + Firebase Hosting) → Run workflow**. Check **Kick off the Cloud Run segment sync job after deploy** there to refresh the map files as well.

## Where the version comes from

The `build.rs` files of `brouter-server` and `brouter-ui` read `BROUTER_VERSION`, `BROUTER_GIT_SHA` and `BROUTER_RELEASE_TAG`, which the workflows set. Local builds use the version in `Cargo.toml` and the state of the git repository.

The server reports the result at `/api/version` and with `brouter --version`. The planner shows its own version under **More → About**, with a warning if the server has a different one.

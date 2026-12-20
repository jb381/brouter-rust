#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: ./scripts/release.sh <version> [--dry-run] [--push]

Bumps version manifests across the repository, refreshes Cargo lockfiles,
creates a release commit ("chore(release): v<version>"), and creates an
annotated git tag ("v<version>").

Examples:
  ./scripts/release.sh 0.4.0 --dry-run
  ./scripts/release.sh 0.4.0
  ./scripts/release.sh v0.4.0 --push
EOF
}

if [[ $# -lt 1 ]]; then
  usage >&2
  exit 1
fi

RAW_VERSION=""
DRY_RUN=false
DO_PUSH=false

for arg in "$@"; do
  case "$arg" in
    -h|--help)
      usage
      exit 0
      ;;
    --dry-run)
      DRY_RUN=true
      ;;
    --push)
      DO_PUSH=true
      ;;
    -*)
      echo "Error: unknown flag '$arg'" >&2
      usage >&2
      exit 1
      ;;
    *)
      if [[ -n "$RAW_VERSION" ]]; then
        echo "Error: unexpected extra argument '$arg'" >&2
        usage >&2
        exit 1
      fi
      RAW_VERSION="$arg"
      ;;
  esac
done

VERSION="${RAW_VERSION#v}"
TAG="v${VERSION}"

if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "Error: version '$RAW_VERSION' must follow SemVer (e.g. 0.4.0 or v0.4.0)" >&2
  exit 1
fi

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

BRANCH="$(git rev-parse --abbrev-ref HEAD)"
if [[ "$BRANCH" != "main" && "$DRY_RUN" != "true" ]]; then
  echo "Error: releases must be cut from 'main' (currently on '${BRANCH}')." >&2
  exit 1
fi

if [[ "$DRY_RUN" != "true" && -n "$(git status --porcelain)" ]]; then
  echo "Error: working tree is not clean. Commit or stash changes first." >&2
  exit 1
fi

if git rev-parse -q --verify "refs/tags/${TAG}" >/dev/null; then
  echo "Error: tag '${TAG}' already exists locally." >&2
  exit 1
fi

if [[ ! -f CHANGELOG.md ]] || ! grep -Fq "## [${VERSION}]" CHANGELOG.md; then
  if [[ "$DRY_RUN" == "true" ]]; then
    echo "[dry-run] Warning: CHANGELOG.md is missing section '## [${VERSION}]'." >&2
  else
    echo "Error: CHANGELOG.md must contain a '## [${VERSION}]' section before releasing." >&2
    exit 1
  fi
fi

if git remote get-url origin >/dev/null 2>&1; then
  remote_tag="$(git ls-remote --tags origin "refs/tags/${TAG}" 2>/dev/null || true)"
  if [[ -n "$remote_tag" ]]; then
    echo "Error: tag '${TAG}' already exists on remote 'origin'." >&2
    exit 1
  fi
fi

if [[ "$DRY_RUN" == "true" ]]; then
  echo "[dry-run] Would bump manifests to ${VERSION} and tag ${TAG} on branch '${BRANCH}':"
  echo "  - Cargo.toml ([workspace.package] version)"
  echo "  - crates/brouter-ui/Cargo.toml ([package] version)"
  echo "  - docs/openapi.yaml (info.version)"
  echo "  - docker-compose.yml (image: brouter-rust:${VERSION})"
  echo "  - Cargo.lock & crates/brouter-ui/Cargo.lock"
  echo "[dry-run] Would commit 'chore(release): ${TAG}' and create annotated tag '${TAG}'."
  exit 0
fi

RELEASE_FILES=(Cargo.toml Cargo.lock crates/brouter-ui/Cargo.toml crates/brouter-ui/Cargo.lock docs/openapi.yaml docker-compose.yml)
COMMIT_DONE=false
rollback_on_error() {
  local exit_code=$?
  if [[ $exit_code -ne 0 && "$COMMIT_DONE" != "true" ]]; then
    echo "Error: release failed before commit; restoring modified manifests..." >&2
    git reset -q HEAD -- "${RELEASE_FILES[@]}" 2>/dev/null || true
    git checkout -- "${RELEASE_FILES[@]}" 2>/dev/null || true
  fi
}
trap rollback_on_error EXIT

python3 - "$VERSION" <<'PY'
import pathlib
import re
import sys

version = sys.argv[1]

def replace_once(path_str: str, pattern: str, repl: str) -> None:
    p = pathlib.Path(path_str)
    text = p.read_text(encoding="utf-8")
    new_text, count = re.subn(pattern, repl, text, count=1, flags=re.MULTILINE)
    if count != 1:
        raise SystemExit(f"Error: expected 1 match in {path_str}, found {count}")
    p.write_text(new_text, encoding="utf-8")

replace_once(
    "Cargo.toml",
    r'(\[workspace\.package\]\n[^\[]*?^version\s*=\s*")[^"]+(")',
    rf'\g<1>{version}\g<2>',
)
replace_once(
    "crates/brouter-ui/Cargo.toml",
    r'(\[package\]\n[^\[]*?^version\s*=\s*")[^"]+(")',
    rf'\g<1>{version}\g<2>',
)
replace_once(
    "docs/openapi.yaml",
    r'(^info:\n(?:  .*\n)*?  version:\s*)\S+',
    rf'\g<1>{version}',
)
replace_once(
    "docker-compose.yml",
    r'(^\s*image:\s*brouter-rust:)\S+',
    rf'\g<1>{version}',
)
PY

# Refresh workspace and UI lockfiles so `--locked` CI builds succeed
cargo metadata --format-version 1 >/dev/null
cargo metadata --manifest-path crates/brouter-ui/Cargo.toml --format-version 1 >/dev/null

git add "${RELEASE_FILES[@]}"
if git diff --cached --quiet; then
  echo "Error: manifests are already at version ${VERSION}." >&2
  exit 1
fi
git commit -m "chore(release): ${TAG}"
COMMIT_DONE=true
git tag -a "${TAG}" -m "Release ${TAG}"

echo ""
echo "Created release commit and annotated tag ${TAG}."
git show --stat HEAD
echo ""

if [[ "$DO_PUSH" == "true" ]]; then
  echo "Pushing main and tag ${TAG} to origin..."
  git push origin main --follow-tags
  echo "Done! Watch GitHub Actions for the Release and Deploy workflows."
else
  echo "Next step — push the commit and tag to trigger GitHub Release + GCP/Firebase Deploy:"
  echo "  git push origin main --follow-tags"
fi

#!/usr/bin/env python3
"""Unit tests for worktree segment discovery and path handling in bench scripts."""

from __future__ import annotations

import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
COMPARE_SCRIPT = SCRIPTS_DIR / "compare_routes.sh"
FETCH_SCRIPT = SCRIPTS_DIR / "fetch_test_segments.sh"
REQUIRED_TILES = ("E5_N45.rd5", "E5_N50.rd5", "E10_N45.rd5", "E10_N50.rd5")


def _write_tiles(directory: Path, tiles: tuple[str, ...] = REQUIRED_TILES) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    for tile in tiles:
        (directory / tile).write_bytes(b"tile")


def _init_repo_with_worktree(tmp: Path) -> tuple[Path, Path]:
    main_repo = tmp / "main-repo"
    worktree = tmp / "linked-wt"
    (main_repo / "scripts").mkdir(parents=True)
    (main_repo / "subdir").mkdir(parents=True)
    shutil.copy2(COMPARE_SCRIPT, main_repo / "scripts" / "compare_routes.sh")
    shutil.copy2(FETCH_SCRIPT, main_repo / "scripts" / "fetch_test_segments.sh")

    git_env = {
        **_base_env(),
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
    }

    def git(cwd: Path, *args: str) -> None:
        subprocess.run(
            ["git", *args],
            cwd=cwd,
            env=git_env,
            check=True,
            capture_output=True,
            text=True,
        )

    git(main_repo, "init", "-b", "main")
    git(main_repo, "config", "user.email", "test@example.com")
    git(main_repo, "config", "user.name", "Test User")
    git(main_repo, "add", ".")
    git(main_repo, "commit", "-m", "initial")
    git(main_repo, "worktree", "add", "-b", "feature", str(worktree))
    (worktree / "subdir").mkdir(exist_ok=True)
    return main_repo, worktree


def _base_env(xdg_cache: Path | None = None, home: Path | None = None) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home or "/nonexistent-home"),
    }
    if xdg_cache is not None:
        env["XDG_CACHE_HOME"] = str(xdg_cache)
    return env


def _install_stub_cargo(bin_dir: Path, log_path: Path, check_fails_for: str = "") -> None:
    bin_dir.mkdir(parents=True, exist_ok=True)
    cargo = bin_dir / "cargo"
    cargo.write_text(
        f"""#!/usr/bin/env bash
set -euo pipefail
mkdir -p target/release
cat > target/release/brouter <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$*" >> {str(log_path)!r}
if [[ "$1" == "check" ]]; then
  if [[ -n {check_fails_for!r} && "$2" == {check_fails_for!r} ]]; then
    exit 1
  fi
  exit 0
fi
if [[ "$1" == "download" ]]; then
  exit 0
fi
exit 1
EOF
chmod +x target/release/brouter
""",
        encoding="utf-8",
    )
    cargo.chmod(cargo.stat().st_mode | stat.S_IXUSR)


class TestCompareRoutesDiscovery(unittest.TestCase):
    def test_extra_positional_argument_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            _, worktree = _init_repo_with_worktree(Path(td))
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "ref1", "ref2"],
                cwd=worktree,
                env=_base_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("Unexpected extra argument: ref2", proc.stderr)
            self.assertIn("Usage:", proc.stderr)

    def test_missing_required_tiles_lists_specific_names(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            _, worktree = _init_repo_with_worktree(tmp)
            partial = tmp / "partial-segments"
            _write_tiles(partial, ("E5_N45.rd5", "E10_N50.rd5"))

            proc = subprocess.run(
                [
                    "bash",
                    str(worktree / "scripts" / "compare_routes.sh"),
                    "--segments",
                    str(partial),
                    "HEAD",
                ],
                cwd=worktree,
                env=_base_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {partial.resolve()}", proc.stdout)
            self.assertIn("E5_N50.rd5", proc.stderr)
            self.assertIn("E10_N45.rd5", proc.stderr)
            self.assertNotIn("E5_N45.rd5", proc.stderr)
            self.assertNotIn("E10_N50.rd5", proc.stderr)

    def test_missing_origin_main_error_when_ref_omitted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            _, worktree = _init_repo_with_worktree(tmp)
            _write_tiles(worktree / "segments-full")

            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh")],
                cwd=worktree,
                env=_base_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("origin/main", proc.stderr)
            self.assertIn("explicit <git ref>", proc.stderr)

    def test_discovery_precedence(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            main_repo, worktree = _init_repo_with_worktree(tmp)
            xdg_cache = tmp / "xdg-cache"
            cache_segs = xdg_cache / "brouter-rust" / "segments-full"
            common_segs = main_repo / "segments-full"
            local_segs = worktree / "segments-full"
            env_segs = tmp / "env-segments"

            # 5. Fallback to <repo-root>/segments-full when nothing exists.
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "nonexistent-ref"],
                cwd=worktree,
                env=_base_env(xdg_cache=xdg_cache),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {local_segs.resolve()}", proc.stdout)
            self.assertIn("BROUTER_SEGMENTS_DIR", proc.stderr)

            # 4. XDG_CACHE_HOME/brouter-rust/segments-full
            _write_tiles(cache_segs)
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "nonexistent-ref"],
                cwd=worktree,
                env=_base_env(xdg_cache=xdg_cache),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {cache_segs.resolve()}", proc.stdout)
            self.assertIn("Unknown git ref: nonexistent-ref", proc.stderr)

            # 3. Common git repo segments-full beats XDG cache.
            _write_tiles(common_segs)
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "nonexistent-ref"],
                cwd=worktree,
                env=_base_env(xdg_cache=xdg_cache),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {common_segs.resolve()}", proc.stdout)
            self.assertIn("Unknown git ref: nonexistent-ref", proc.stderr)

            # Partial local segments-full must NOT shadow valid common repo tiles.
            _write_tiles(local_segs, ("E5_N45.rd5",))
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "nonexistent-ref"],
                cwd=worktree,
                env=_base_env(xdg_cache=xdg_cache),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {common_segs.resolve()}", proc.stdout)

            # 2. Complete local segments-full beats common git repo.
            _write_tiles(local_segs)
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "nonexistent-ref"],
                cwd=worktree,
                env=_base_env(xdg_cache=xdg_cache),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {local_segs.resolve()}", proc.stdout)

            # 1. BROUTER_SEGMENTS_DIR beats local segments-full (including relative path).
            _write_tiles(env_segs)
            env = _base_env(xdg_cache=xdg_cache)
            env["BROUTER_SEGMENTS_DIR"] = "../../env-segments"
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "nonexistent-ref"],
                cwd=worktree / "subdir",
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {env_segs.resolve()}", proc.stdout)

            # Invalid BROUTER_SEGMENTS_DIR is NOT silently ignored in favor of local.
            env["BROUTER_SEGMENTS_DIR"] = str(tmp / "missing-env-segs")
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "compare_routes.sh"), "nonexistent-ref"],
                cwd=worktree,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {(tmp / 'missing-env-segs').resolve()}", proc.stdout)
            self.assertIn("Missing required map files", proc.stderr)

    def test_relative_segments_flag_resolved_from_subdir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            _, worktree = _init_repo_with_worktree(tmp)
            rel_segs = worktree / "subdir" / "local-tiles"
            _write_tiles(rel_segs)

            proc = subprocess.run(
                [
                    "bash",
                    str(worktree / "scripts" / "compare_routes.sh"),
                    "--segments",
                    "local-tiles",
                    "--out",
                    "my-out",
                    "nonexistent-ref",
                ],
                cwd=worktree / "subdir",
                env=_base_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn(f"Using map files from: {rel_segs.resolve()}", proc.stdout)
            self.assertIn("Unknown git ref: nonexistent-ref", proc.stderr)
            self.assertFalse((worktree / "subdir" / "my-out").exists())


class TestFetchTestSegments(unittest.TestCase):
    def test_syntax_and_help(self) -> None:
        proc = subprocess.run(
            ["bash", "-n", str(FETCH_SCRIPT)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)

        help_proc = subprocess.run(
            ["bash", str(FETCH_SCRIPT), "--help"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(help_proc.returncode, 0)
        self.assertIn("BROUTER_SEGMENTS_DIR", help_proc.stdout)
        self.assertIn("--force", help_proc.stdout)

    def test_partial_tiles_trigger_download_and_complete_skips(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            main_repo, _ = _init_repo_with_worktree(tmp)
            log_path = tmp / "brouter.log"
            stub_bin = tmp / "stub-bin"
            _install_stub_cargo(stub_bin, log_path)

            env = _base_env()
            env["PATH"] = f"{stub_bin}:{env['PATH']}"

            # Partial tiles in subdir-relative target -> must NOT skip download.
            partial = main_repo / "subdir" / "tiles"
            _write_tiles(partial, ("E5_N45.rd5", "E5_N50.rd5"))
            proc = subprocess.run(
                ["bash", str(main_repo / "scripts" / "fetch_test_segments.sh"), "tiles"],
                cwd=main_repo / "subdir",
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            calls = log_path.read_text(encoding="utf-8").splitlines()
            self.assertTrue(
                any(c.startswith(f"download --output {partial.resolve()} ") for c in calls),
                f"Expected download for {partial.resolve()}, got: {calls}",
            )

            # Complete tiles via BROUTER_SEGMENTS_DIR -> check only, no download.
            log_path.write_text("", encoding="utf-8")
            _write_tiles(partial)
            env_dir = dict(env)
            env_dir["BROUTER_SEGMENTS_DIR"] = "tiles"
            proc = subprocess.run(
                ["bash", str(main_repo / "scripts" / "fetch_test_segments.sh")],
                cwd=main_repo / "subdir",
                env=env_dir,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            calls = log_path.read_text(encoding="utf-8").splitlines()
            self.assertEqual(calls, [f"check {partial.resolve()}"])

    def test_linked_worktree_shortcut_and_overrides(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            main_repo, worktree = _init_repo_with_worktree(tmp)
            _write_tiles(main_repo / "segments-full")
            log_path = tmp / "brouter.log"
            stub_bin = tmp / "stub-bin"
            _install_stub_cargo(stub_bin, log_path)

            env = _base_env()
            env["PATH"] = f"{stub_bin}:{env['PATH']}"

            # Default linked worktree call reuses main checkout's intact tiles.
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "fetch_test_segments.sh")],
                cwd=worktree,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("auto-discovers", proc.stdout)
            calls = log_path.read_text(encoding="utf-8").splitlines()
            self.assertEqual(calls, [f"check {(main_repo / 'segments-full').resolve()}"])

            # --force downloads into the worktree instead of exiting early.
            log_path.write_text("", encoding="utf-8")
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "fetch_test_segments.sh"), "--force"],
                cwd=worktree,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            calls = log_path.read_text(encoding="utf-8").splitlines()
            self.assertTrue(
                any(c.startswith(f"download --output {(worktree / 'segments-full').resolve()} ") for c in calls),
                f"Expected download with --force, got: {calls}",
            )

            # CI=1 downloads into the worktree instead of exiting early.
            log_path.write_text("", encoding="utf-8")
            ci_env = dict(env)
            ci_env["CI"] = "true"
            proc = subprocess.run(
                ["bash", str(worktree / "scripts" / "fetch_test_segments.sh")],
                cwd=worktree,
                env=ci_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            calls = log_path.read_text(encoding="utf-8").splitlines()
            self.assertTrue(
                any(c.startswith(f"download --output {(worktree / 'segments-full').resolve()} ") for c in calls),
                f"Expected download with CI=true, got: {calls}",
            )


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Says whether one `route_suite` program is faster, slower, or hungrier than another.

Called by `scripts/compare_routes.sh --speed`, which builds both programs. Measurements:

* Instructions, counted by valgrind (Cachegrind) for each kind of route. Running both
  `--trials 1` and `--trials 2` separates cold+1st work from steady-state warm per-pass
  routing (`Ir(2) - Ir(1)`). These barely depend on the machine, so they decide, also in CI.
* Cache simulation (informational): L1/LL misses and estimated cycles on a pinned cache
  geometry (`--I1=32768,8,64 --D1=32768,8,64 --LL=8388608,16,64`) using the
  `gungraun` / `iai-callgrind` / Pythonspeed cost model.
* Time, with alternating runs of both programs. Everything else running on the machine counts
  as well, so this decides only if valgrind is not installed.
* The lowest peak memory (`VmHWM`) observed per program across the timed rounds.
"""

import argparse
import collections
import concurrent.futures
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys

from bench_common import compare_latencies

# Routes of all kinds and with all profiles, chosen so that each takes a few 100 ms at most.
ROUTES = """
alternatives_0063_heidelberg_mannheim_shortest_alt3
alternatives_0079_alt_gpx_rhine_main_tretvieh_a1
formats_and_hints_0021_csv_str_city
formats_and_hints_0038_kml_ffm_vlt
long_0008_andermatt_lugano_fastbike
long_0110_lienz_klagenfurt_car_vario_nocost
medium_0015_darmstadt_offenbach_trekking
medium_0116_rosenheim_kitzbuehel_hiking_mountain
micro_0030_milan_duomo_hop0_vibepacking
micro_0045_prague_smichov_hop4_vibepacking
multi_step_0041_rhine_main_5pt
multi_step_0132_urban_6pt_heidelberg
nogos_0059_stress_polygon_32v_frankfurt_hanau
nogos_0075_stress_polygon_64v_heidelberg_mannheim
point_query_0021_get_elev_batch5_italy
point_query_0032_get_info_batch15_europe
profile_matrix_0004_frankfurt_hanau_gravel
profile_matrix_0013_frankfurt_hanau_vm_forum_velomobil_schnell
profile_overrides_0030_velo_avoid_main_frankfurt
profile_overrides_0044_fastbike_power_bolzano
roundtrip_0008_rt_hamburg_car_vario_nocost_r7500_d30
roundtrip_0009_rt_cologne_moped_r4500_d60
short_0132_munich_sendling_bogenhausen_vm_forum_liegerad_schnell
short_0140_berlin_kreuzberg_prenzlauer_berg_mtb
ultra_0002_hamburg_berlin_car_vario
""".split()

# Canonical 5-route subset for `--cache-sim sample`, covering distinct hot paths without `ultra`.
CACHE_SIM_ROUTES = (
    "short_0140_berlin_kreuzberg_prenzlauer_berg_mtb",
    "medium_0015_darmstadt_offenbach_trekking",
    "long_0008_andermatt_lugano_fastbike",
    "nogos_0059_stress_polygon_32v_frankfurt_hanau",
    "profile_matrix_0004_frankfurt_hanau_gravel",
)

# Pinned cache geometry for cross-runner reproducibility on GitHub Actions.
CACHE_GEOMETRY = (
    "--I1=32768,8,64",
    "--D1=32768,8,64",
    "--LL=8388608,16,64",
)

# Growth in percent that fails the comparison. The same program varies by about 0.02 % in total,
# 0.1 % for one kind of route, and a few percent of memory.
MAX_INSTRUCTIONS = 0.5
MAX_INSTRUCTIONS_OF_ONE_KIND = 2.0
MAX_WARM_INSTRUCTIONS = 0.5
MAX_WARM_INSTRUCTIONS_OF_ONE_KIND = 2.0
MAX_MEMORY = 10.0
SIDES = ("before", "after")

_CG_PATTERNS = {
    "ir": re.compile(r"I\s+refs:\s+([\d,]+)"),
    "i1_misses": re.compile(r"I1\s+misses:\s+([\d,]+)"),
    "lli_misses": re.compile(r"LLi\s+misses:\s+([\d,]+)"),
    "d_refs": re.compile(r"D\s+refs:\s+([\d,]+)"),
    "d1_misses": re.compile(r"D1\s+misses:\s+([\d,]+)"),
    "lld_misses": re.compile(r"LLd\s+misses:\s+([\d,]+)"),
}


def safe_percent(before, after):
    """Return `(after / before - 1) * 100`, or `None` when the baseline is missing or <= 0."""
    if before is None or after is None or before <= 0:
        return None
    return (after / before - 1.0) * 100.0


def format_pct(change, digits=2):
    if change is None:
        return "n/a"
    return f"{change:+.{digits}f} %"


def format_ir(value):
    """Format an instruction/event count with 1 decimal M, or `k` below 1 M."""
    if value is None:
        return "n/a"
    if abs(value) < 1_000_000:
        return f"{value / 1e3:,.1f} k"
    return f"{value / 1e6:,.1f} M"


def supports_no_hash_output(binary):
    """Return True if `binary --help` advertises `--no-hash-output`."""
    try:
        result = subprocess.run(
            [str(binary), "--help"],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return "--no-hash-output" in (result.stdout + "\n" + result.stderr)


def parse_cachegrind_stats(stderr):
    """Parse Cachegrind counters from Valgrind stderr output."""
    stats = {}
    for key, pattern in _CG_PATTERNS.items():
        match = pattern.search(stderr)
        if match:
            stats[key] = int(match.group(1).replace(",", ""))
    if "ir" not in stats:
        raise ValueError("missing `I refs` in valgrind cachegrind stderr")
    return stats


def estimated_cycles(stats):
    """Estimated cycles via the gungraun / iai-callgrind / Pythonspeed model.

    Equivalently: `L1_hits + 5 * LL_hits + 35 * RAM_hits`
    == `(Ir + D_refs) + 4 * (I1_misses + D1_misses) + 30 * (LLi_misses + LLd_misses)`.
    """
    l1_misses = stats["i1_misses"] + stats["d1_misses"]
    ll_misses = stats["lli_misses"] + stats["lld_misses"]
    return (stats["ir"] + stats["d_refs"]) + 4 * l1_misses + 30 * ll_misses


def compute_warm_split(total_1, total_2):
    """Separate cold+1st, steady-state warm (`Ir(2) - Ir(1)`), and cold overhead."""
    warm = total_2 - total_1
    if warm <= 0:
        return {
            "cold_plus_first": total_1,
            "total_2": total_2,
            "warm": None,
            "cold_overhead": None,
        }
    return {
        "cold_plus_first": total_1,
        "total_2": total_2,
        "warm": warm,
        "cold_overhead": total_1 - warm,
    }


def run_cachegrind(command, *, cache_sim=False):
    """Runs a program in valgrind Cachegrind and returns parsed counters."""
    valgrind = ["valgrind", "--tool=cachegrind"]
    if cache_sim:
        valgrind += ["--cache-sim=yes", *CACHE_GEOMETRY]
    else:
        valgrind += ["--cache-sim=no"]
    valgrind += ["--cachegrind-out-file=/dev/null"]
    result = subprocess.run([*valgrind, *command], capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise SystemExit(f"valgrind failed:\n{result.stdout[-2000:]}{result.stderr[-2000:]}")
    try:
        stats = parse_cachegrind_stats(result.stderr)
    except ValueError as exc:
        raise SystemExit(f"valgrind failed ({exc}):\n{result.stdout[-2000:]}{result.stderr[-2000:]}")
    if cache_sim:
        required = ("i1_misses", "lli_misses", "d_refs", "d1_misses", "lld_misses")
        missing = [k for k in required if k not in stats]
        if missing:
            raise SystemExit(
                f"valgrind cache-sim output missing {', '.join(missing)}:\n{result.stderr[-2000:]}"
            )
    return stats


def count_instructions(command):
    """Runs a program in valgrind (`--cache-sim=no`) and returns executed instructions (`Ir`)."""
    return run_cachegrind(command, cache_sim=False)["ir"]


def select_routes(suite, wanted_ids, suite_path):
    """Filter `suite["routes"]` to `wanted_ids`, reporting exact missing or duplicate IDs."""
    wanted = set(wanted_ids)
    selected = [route for route in suite["routes"] if route["id"] in wanted]
    counts = collections.Counter(route["id"] for route in selected)
    missing = sorted(wanted - counts.keys())
    duplicates = sorted(rid for rid, count in counts.items() if count > 1)
    if missing or duplicates:
        details = []
        if missing:
            details.append(f"missing: {', '.join(missing)}")
        if duplicates:
            details.append(f"duplicates: {', '.join(duplicates)}")
        raise SystemExit(f"{suite_path} route mismatch ({'; '.join(details)})")
    return selected


def compare_instructions(commands, kinds, jobs, *, warm_split=True):
    """Compare executed instructions per category (and overall), optionally splitting warm vs cold."""
    trials_to_run = (1, 2) if warm_split else (1,)
    with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        runs = {
            (side, kind, trials): pool.submit(
                count_instructions, [*commands[side], "--category", kind, "--trials", str(trials)]
            )
            for kind in kinds
            for side in SIDES
            for trials in trials_to_run
        }
        counts = {key: run.result() for key, run in runs.items()}

    total_table = {kind: [counts[side, kind, 1] for side in SIDES] for kind in kinds}
    total_table["all"] = [sum(row[i] for row in total_table.values()) for i in range(2)]

    if not warm_split:
        return {"total": total_table, "warm": None, "cold_overhead": None}

    warm_table = {}
    cold_table = {}
    for kind in kinds:
        splits = [compute_warm_split(counts[side, kind, 1], counts[side, kind, 2]) for side in SIDES]
        warm_table[kind] = [s["warm"] for s in splits]
        cold_table[kind] = [s["cold_overhead"] for s in splits]

    if all(row[0] is not None and row[1] is not None for row in warm_table.values()):
        warm_table["all"] = [sum(row[i] for row in warm_table.values()) for i in range(2)]
        cold_table["all"] = [total_table["all"][i] - warm_table["all"][i] for i in range(2)]
    else:
        warm_table["all"] = [None, None]
        cold_table["all"] = [None, None]

    return {"total": total_table, "warm": warm_table, "cold_overhead": cold_table}


def compare_cache_sim(commands, suite_path, jobs):
    """Run Cachegrind `--cache-sim=yes` once per side in parallel (informational only)."""
    with concurrent.futures.ThreadPoolExecutor(min(2, max(1, jobs))) as pool:
        runs = {
            side: pool.submit(
                run_cachegrind,
                [*_replace_arg(commands[side], "--suite", str(suite_path)), "--warmup", "all", "--trials", "1"],
                cache_sim=True,
            )
            for side in SIDES
        }
        raw = {side: run.result() for side, run in runs.items()}
    out = {}
    for side in SIDES:
        stats = dict(raw[side])
        stats["ll_misses"] = stats["lli_misses"] + stats["lld_misses"]
        stats["est_cycles"] = estimated_cycles(stats)
        out[side] = stats
    return out


def compare_times(commands, rounds, out):
    """Returns the latency comparison and the lowest observed `VmHWM` per program."""
    times = {side: {} for side in SIDES}
    memory = {side: [] for side in SIDES}
    # before, after, after, before, ...: a machine that gets slower over time affects both.
    for turn in range(rounds):
        for side in SIDES if turn % 2 == 0 else SIDES[::-1]:
            report = out / f"speed-{side}.json"
            command = [*commands[side], "--warmup", "all", "--json-out", str(report)]
            subprocess.run(command, stdout=subprocess.DEVNULL, check=True)
            data = json.loads(report.read_text(encoding="utf-8"))
            memory[side].append(data["memory"]["hwm_mb"])
            for route in data["results"]:
                times[side].setdefault(route["id"], []).append(route["route_ms"])
    # The fastest run is the one that was disturbed least.
    best = [{route: min(runs) for route, runs in times[side].items()} for side in SIDES]
    result = compare_latencies([(best[0][route], best[1][route]) for route in best[0]])
    # Take the lowest HWM across rounds: the same program needs up to 15 % more in some runs,
    # depending on how its threads meet.
    return result, [min(memory[side]) for side in SIDES]


def _render_instruction_report(instr_data, warm_split):
    """Build Markdown lines, summary lines, and gate problems for instruction counts."""
    report = []
    problems = []
    total_table = instr_data["total"]
    warm_table = instr_data["warm"]
    cold_table = instr_data["cold_overhead"]

    if warm_split and warm_table is not None:
        report += [
            "| Kind of route | Cold+1st Before | Cold+1st After | Change | Warm Before | Warm After | Change |",
            "|---|---:|---:|---:|---:|---:|---:|",
        ]
        for kind, (t_before, t_after) in total_table.items():
            t_change = safe_percent(t_before, t_after)
            w_before, w_after = warm_table[kind]
            w_change = safe_percent(w_before, w_after)
            label = f"**{kind}**" if kind == "all" else kind
            report.append(
                f"| {label} | {format_ir(t_before)} | {format_ir(t_after)} | {format_pct(t_change)} "
                f"| {format_ir(w_before)} | {format_ir(w_after)} | {format_pct(w_change)} |"
            )
            t_limit = MAX_INSTRUCTIONS if kind == "all" else MAX_INSTRUCTIONS_OF_ONE_KIND
            if t_change is not None and t_change > t_limit:
                problems.append(f"{kind}: {t_change:+.2f} % cold+1st instructions (limit {t_limit:g} %)")
            w_limit = MAX_WARM_INSTRUCTIONS if kind == "all" else MAX_WARM_INSTRUCTIONS_OF_ONE_KIND
            if w_change is not None and w_change > w_limit:
                problems.append(f"{kind}: {w_change:+.2f} % warm instructions (limit {w_limit:g} %)")
        summary_lines = [
            f"Instructions (cold+1st): {format_pct(safe_percent(*total_table['all']))}",
            f"Instructions (warm): {format_pct(safe_percent(*warm_table['all']))}",
        ]
        c_before, c_after = cold_table["all"]
        if c_before is not None and c_after is not None:
            summary_lines.append(
                f"Cold overhead: {format_ir(c_before)} -> {format_ir(c_after)} "
                f"({format_pct(safe_percent(c_before, c_after))})"
            )
    else:
        report += ["| Kind of route | Before | After | Change |", "|---|---:|---:|---:|"]
        for kind, (before, after) in total_table.items():
            change = safe_percent(before, after)
            limit = MAX_INSTRUCTIONS if kind == "all" else MAX_INSTRUCTIONS_OF_ONE_KIND
            report.append(f"| {kind} | {format_ir(before)} | {format_ir(after)} | {format_pct(change)} |")
            if change is not None and change > limit:
                problems.append(f"{kind}: {change:+.2f} % instructions (limit {limit:g} %)")
        summary_lines = [f"Instructions: {format_pct(safe_percent(*total_table['all']))}"]

    return report, summary_lines, problems


def _render_cache_sim_report(cache_data, mode, route_count):
    """Build informational Markdown lines for Cachegrind `--cache-sim=yes` output."""
    rows = [
        ("I refs (`Ir`)", "ir"),
        ("D refs (`Dr+Dw`)", "d_refs"),
        ("I1 misses (`I1mr`)", "i1_misses"),
        ("D1 misses (`D1mr+D1mw`)", "d1_misses"),
        ("LL misses (`LLi+LLd`)", "ll_misses"),
        ("Est. cycles", "est_cycles"),
    ]
    lines = [
        "",
        f"### Cache simulation ({mode}, {route_count} routes, warm, informational)",
        "",
        "Pinned geometry: `I1=32KiB/8w/64B`, `D1=32KiB/8w/64B`, `LL=8MiB/16w/64B`. "
        "Est. cycles = `(Ir + D_refs) + 4*(I1m + D1m) + 30*(LLim + LLdm)`.",
        "",
        "| Metric | Before | After | Change |",
        "|---|---:|---:|---:|",
    ]
    for label, key in rows:
        before = cache_data["before"][key]
        after = cache_data["after"][key]
        lines.append(
            f"| {label} | {format_ir(before)} | {format_ir(after)} | {format_pct(safe_percent(before, after))} |"
        )
    return lines


def _format_time_summary(result, counted):
    total_change = result.get("total_change_pct")
    ci_low = result.get("total_ci_low_pct")
    ci_high = result.get("total_ci_high_pct")
    verdict = result.get("verdict", "inconclusive")
    suffix = ", but only a hint" if counted else ""
    if total_change is None or ci_low is None or ci_high is None:
        return f"Time: n/a ({verdict}{suffix})"
    return (
        f"Time: {total_change:+.1f} % (95 % interval "
        f"{ci_low:+.1f} to {ci_high:+.1f} %), {verdict}{suffix}"
    )


def _replace_arg(command, flag, value):
    """Return a copy of `command` with `flag value` replaced (or appended)."""
    out = list(command)
    for i, item in enumerate(out):
        if item == flag and i + 1 < len(out):
            out[i + 1] = value
            return out
    out.extend([flag, value])
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    for side in SIDES:
        parser.add_argument(f"--{side}", required=True, help="route_suite program")
        parser.add_argument(f"--{side}-profiles", required=True)
    parser.add_argument("--segments", required=True)
    parser.add_argument("--suite", required=True, type=pathlib.Path)
    parser.add_argument("--out", required=True, type=pathlib.Path)
    parser.add_argument("--rounds", type=int, default=6, help="timed runs of each program")
    parser.add_argument("--jobs", type=int, default=min(4, os.cpu_count() or 1))
    parser.add_argument(
        "--warm-split",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="run --trials 1 and --trials 2 under valgrind to isolate warm instructions",
    )
    parser.add_argument(
        "--cache-sim",
        choices=("off", "sample", "full"),
        default="sample",
        help="informational Cachegrind L1/LL miss simulation scope",
    )
    args = parser.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    suite = json.loads(args.suite.read_text(encoding="utf-8"))
    selected_routes = select_routes(suite, ROUTES, args.suite)
    suite["routes"] = selected_routes
    suite["presets"] = {}
    small_suite = args.out / "speed-routes.json"
    small_suite.write_text(json.dumps(suite), encoding="utf-8")

    no_hash = all(supports_no_hash_output(getattr(args, side)) for side in SIDES)
    commands = {}
    for side in SIDES:
        command = [getattr(args, side), "--suite", str(small_suite), "--segments", args.segments]
        command += ["--profiles", getattr(args, f"{side}_profiles"), "--threads", "1", "--quiet"]
        if no_hash:
            command.append("--no-hash-output")
        commands[side] = command

    problems, report, summary_lines = [], [], []
    json_report = {
        "schema_version": 2,
        "no_hash_output": no_hash,
        "warm_split": args.warm_split,
        "cache_sim_mode": args.cache_sim,
        "valgrind": False,
        "instructions": None,
        "cache_sim": None,
        "time": None,
        "memory_hwm_mb": None,
        "problems": problems,
    }

    counted = shutil.which("valgrind") is not None
    json_report["valgrind"] = counted
    if counted:
        kinds = sorted({route["category"] for route in selected_routes})
        instr_data = compare_instructions(commands, kinds, args.jobs, warm_split=args.warm_split)
        instr_lines, instr_summary, instr_problems = _render_instruction_report(
            instr_data, args.warm_split
        )
        report += instr_lines
        summary_lines += instr_summary
        problems += instr_problems
        json_report["instructions"] = instr_data

        if args.cache_sim != "off":
            if args.cache_sim == "sample":
                cache_routes = select_routes(suite, CACHE_SIM_ROUTES, args.suite)
                cache_suite_path = args.out / "speed-cache-sim-routes.json"
                cache_suite_obj = {**suite, "routes": cache_routes, "presets": {}}
                cache_suite_path.write_text(json.dumps(cache_suite_obj), encoding="utf-8")
            else:
                cache_routes = selected_routes
                cache_suite_path = small_suite
            cache_commands = {
                side: _replace_arg(commands[side], "--suite", str(cache_suite_path))
                for side in SIDES
            }
            cache_data = compare_cache_sim(cache_commands, cache_suite_path, args.jobs)
            report += _render_cache_sim_report(cache_data, args.cache_sim, len(cache_routes))
            json_report["cache_sim"] = {
                "mode": args.cache_sim,
                "route_ids": [r["id"] for r in cache_routes],
                "geometry": list(CACHE_GEOMETRY),
                "results": cache_data,
            }
    else:
        summary_lines.append("Instructions: not counted, install valgrind for a reliable answer")

    if args.rounds > 0:
        result, memory = compare_times(commands, args.rounds, args.out)
        mem_pct = safe_percent(*memory)
        summary_lines.append(_format_time_summary(result, counted))
        summary_lines.append(
            f"Peak memory: {memory[0]:.0f} -> {memory[1]:.0f} MiB ({format_pct(mem_pct, digits=1)})"
        )
        json_report["time"] = result
        json_report["memory_hwm_mb"] = {
            "before": memory[0],
            "after": memory[1],
            "change_pct": mem_pct,
        }
        if mem_pct is not None and mem_pct > MAX_MEMORY:
            problems.append(f"peak memory {mem_pct:+.1f} % (limit {MAX_MEMORY:g} %)")
        if result.get("verdict") == "slower" and not counted:
            problems.append("slower")

    summary = "\n".join(summary_lines)
    if problems:
        summary += "\n\nMore expensive than before:\n" + "\n".join(f"* {p}" for p in problems)
    output_parts = [*report, "", summary] if report else [summary]
    print("\n".join(output_parts))
    (args.out / "speed.md").write_text(
        "\n".join(["## Speed and memory", "", *output_parts, ""]), encoding="utf-8"
    )
    (args.out / "speed.json").write_text(json.dumps(json_report, indent=2) + "\n", encoding="utf-8")
    return 20 if problems else 0


if __name__ == "__main__":
    sys.exit(main())

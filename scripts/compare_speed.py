#!/usr/bin/env python3
"""Says whether one `route_suite` program is faster, slower, or hungrier than another.

Called by `scripts/compare_routes.sh --speed`, which builds both programs. Three numbers:

* Instructions, counted by valgrind for each kind of route. They barely depend on the machine
  or on what else runs on it, so this is what decides, also in CI.
* Time, with alternating runs of both programs. Everything else running on the machine counts
  as well, so this decides only if valgrind is not installed.
* The largest amount of memory a program used in these runs.
"""

import argparse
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

# Growth in percent that fails the comparison. The same program varies by about 0.02 % in total,
# 0.1 % for one kind of route, and a few percent of memory.
MAX_INSTRUCTIONS = 0.5
MAX_INSTRUCTIONS_OF_ONE_KIND = 2.0
MAX_MEMORY = 10.0
SIDES = ("before", "after")


def percent(before, after):
    return (after / before - 1.0) * 100.0


def count_instructions(command):
    """Runs a program in valgrind and returns the number of executed instructions."""
    valgrind = ["valgrind", "--tool=cachegrind", "--cache-sim=no", "--cachegrind-out-file=/dev/null"]
    result = subprocess.run([*valgrind, *command], capture_output=True, text=True, check=False)
    found = re.search(r"I\s+refs:\s+([\d,]+)", result.stderr)
    if result.returncode != 0 or not found:
        raise SystemExit(f"valgrind failed:\n{result.stdout[-2000:]}{result.stderr[-2000:]}")
    return int(found[1].replace(",", ""))


def compare_instructions(commands, kinds, jobs):
    with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        runs = {
            (side, kind): pool.submit(count_instructions, [*commands[side], "--category", kind])
            for kind in kinds
            for side in SIDES
        }
        counts = {key: run.result() for key, run in runs.items()}
    table = {kind: [counts[side, kind] for side in SIDES] for kind in kinds}
    table["all"] = [sum(row[i] for row in table.values()) for i in range(2)]
    return table


def compare_times(commands, rounds, out):
    """Returns the comparison of the times and the largest memory use of both programs."""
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
    # The same program needs up to 15 % more in some runs, depending on how its threads meet.
    return result, [min(memory[side]) for side in SIDES]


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
    args = parser.parse_args()

    suite = json.loads(args.suite.read_text(encoding="utf-8"))
    suite["routes"] = [route for route in suite["routes"] if route["id"] in ROUTES]
    if len(suite["routes"]) != len(ROUTES):
        raise SystemExit(f"{args.suite} lacks some of the routes listed in {__file__}")
    suite["presets"] = {}
    small_suite = args.out / "speed-routes.json"
    small_suite.write_text(json.dumps(suite), encoding="utf-8")
    commands = {}
    for side in SIDES:
        command = [getattr(args, side), "--suite", str(small_suite), "--segments", args.segments]
        command += ["--profiles", getattr(args, f"{side}_profiles"), "--threads", "1", "--quiet"]
        commands[side] = command

    problems, report = [], []
    counted = shutil.which("valgrind") is not None
    if counted:
        kinds = sorted({route["category"] for route in suite["routes"]})
        table = compare_instructions(commands, kinds, args.jobs)
        report += ["| Kind of route | Before | After | Change |", "|---|---:|---:|---:|"]
        for kind, (before, after) in table.items():
            change = percent(before, after)
            limit = MAX_INSTRUCTIONS if kind == "all" else MAX_INSTRUCTIONS_OF_ONE_KIND
            report.append(f"| {kind} | {before / 1e6:,.0f} M | {after / 1e6:,.0f} M | {change:+.2f} % |")
            if change > limit:
                problems.append(f"{kind}: {change:+.2f} % instructions (limit {limit:g} %)")
        summary = f"Instructions: {percent(*table['all']):+.2f} %"
    else:
        summary = "Instructions: not counted, install valgrind for a reliable answer"

    if args.rounds > 0:
        result, memory = compare_times(commands, args.rounds, args.out)
        summary += (
            f"\nTime: {result['total_change_pct']:+.1f} % (95 % interval "
            f"{result['total_ci_low_pct']:+.1f} to {result['total_ci_high_pct']:+.1f} %), "
            f"{result['verdict']}{', but only a hint' if counted else ''}"
            f"\nPeak memory: {memory[0]:.0f} -> {memory[1]:.0f} MiB ({percent(*memory):+.1f} %)"
        )
        if percent(*memory) > MAX_MEMORY:
            problems.append(f"peak memory {percent(*memory):+.1f} % (limit {MAX_MEMORY:g} %)")
        if result["verdict"] == "slower" and not counted:
            problems.append("slower")

    if problems:
        summary += "\n\nMore expensive than before:\n" + "\n".join(f"* {p}" for p in problems)
    print("\n".join([*report, "", summary]))
    (args.out / "speed.md").write_text(
        "\n".join(["## Speed and memory", "", *report, "", summary, ""]), encoding="utf-8"
    )
    return 20 if problems else 0


if __name__ == "__main__":
    sys.exit(main())

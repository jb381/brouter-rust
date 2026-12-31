#!/usr/bin/env python3
"""Asks the original Java BRouter for every request of the routing harness.

Writes fixtures/golden/java.json, which `cargo test` compares with this engine. Run it after
adding requests or changing the test maps or profiles. Needs Docker, but no map files.
"""

import concurrent.futures
import hashlib
import io
import json
import math
import pathlib
import struct
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile

VERSION = "1.7.10"
URL = f"https://github.com/abrensch/brouter/releases/download/v{VERSION}/brouter-{VERSION}.zip"
SHA256 = "023fec3ba997758e8cd7ab9e1bae52e962af3f00b57683e3de86b84ffad01532"
IMAGE = "eclipse-temurin:25-jdk"
JAR = f"brouter-{VERSION}-all.jar"
ROOT = pathlib.Path(__file__).resolve().parent.parent
WORK = ROOT / "target/java-answers"
OUT = ROOT / "fixtures/golden/java.json"
PORTS = {
    "region": 17786,
    "dreieich": 17787,
    "fine_heights": 17788,
    "motorway": 17789,
    "roundabout": 17790,
}


def get_jar():
    if (WORK / JAR).exists():
        return
    print(f"Downloading BRouter {VERSION} ...")
    data = urllib.request.urlopen(URL, timeout=60).read()
    if hashlib.sha256(data).hexdigest() != SHA256:
        raise SystemExit(f"{URL} has an unexpected checksum")
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        name = next(n for n in archive.namelist() if n.endswith("/" + JAR))
        (WORK / JAR).write_bytes(archive.read(name))


def start(name):
    container = f"brouter-java-answers-{name}"
    subprocess.run(["docker", "rm", "-f", container], capture_output=True, check=False)
    java = ["java", "-Xmx512m", "-DmaxRunningTime=300", "-cp", f"/work/{JAR}"]
    java += ["btools.server.RouteServer", f"/work/{name}", "/profiles", "/tmp", "8080", "2"]
    ports = ["-p", f"127.0.0.1:{PORTS[name]}:8080"]
    mounts = ["-v", f"{WORK}:/work:ro", "-v", f"{ROOT}/fixtures/profiles2:/profiles:ro"]
    subprocess.run(
        ["docker", "run", "-d", "--name", container, *ports, *mounts, IMAGE, *java],
        stdout=subprocess.DEVNULL,
        check=True,
    )
    return container


def get(port, path):
    """Returns the status and the text, and waits while the server starts."""
    for _ in range(60):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}{path}", timeout=330) as r:
                return r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode()
        except (OSError, urllib.error.URLError):
            time.sleep(0.5)
    raise SystemExit("The Java server does not answer")


def nearest(points, stop):
    """The point of the route closest to a stop: shows where the server put the stop."""
    lon_scale = math.cos(math.radians(stop[1]))
    return min(points, key=lambda p: math.hypot((p[0] - stop[0]) * lon_scale, p[1] - stop[1]))


def answer(status, text, stops):
    if status != 200:
        return {"error": text.strip()}
    try:
        track = json.loads(text)["features"][0]
    except ValueError:  # Java writes invalid JSON if there are points of interest.
        return None
    points = track["geometry"]["coordinates"]
    if track["geometry"]["type"] != "LineString":
        return None
    raw = [(round((p[0] + 180) * 1e6), round((p[1] + 90) * 1e6)) for p in points]
    info = track["properties"]
    return {
        "distance": int(info["track-length"]),
        "cost": int(info["cost"]),
        "seconds": int(info["total-time"]),
        "energy": int(info["total-energy"]),
        "points": len(points),
        "path": hashlib.sha256(b"".join(struct.pack(">II", *p) for p in raw)).hexdigest()[:16],
        "stops": [raw[points.index(nearest(points, stop))] for stop in stops],
        "hints": " ".join(f"{h[0]}:{h[1]}:{h[2]}" for h in info.get("voicehints", [])),
    }


def ask(line):
    name, case, path = line.split("\t")
    url = urllib.parse.urlsplit(path)
    params = dict(urllib.parse.parse_qsl(url.query, keep_blank_values=True))
    params["format"] = "geojson"
    params.setdefault("timode", "2")  # Without it, Java leaves out turn instructions.
    stops = [tuple(map(float, s.split(",")[:2])) for s in params["lonlats"].split("|")]
    status, text = get(PORTS[name], f"{url.path}?{urllib.parse.urlencode(params)}")
    return case, answer(status, text, stops)


def main():
    WORK.mkdir(parents=True, exist_ok=True)
    test = ["cargo", "test", "-q", "-p", "brouter-server", "--test", "routing_harness"]
    subprocess.run([*test, "--", "--ignored", "write_requests_for_java"], cwd=ROOT, check=True)
    get_jar()
    containers = [start(name) for name in PORTS]
    try:
        lines = (WORK / "requests.tsv").read_text(encoding="utf-8").splitlines()
        # Java rolls dice for round trips, so its answers change every time.
        lines = [line for line in lines if "\tround_trip/" not in line]
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            answers = dict(pool.map(ask, lines))
    finally:
        subprocess.run(["docker", "rm", "-f", *containers], capture_output=True, check=False)
    entries = [
        f"  {json.dumps(case)}: {json.dumps(a, separators=(',', ':'))}"
        for case, a in sorted(answers.items())
        if a is not None
    ]
    OUT.write_text("{\n" + ",\n".join(entries) + "\n}\n", encoding="utf-8")
    print(f"Wrote {len(entries)} answers to {OUT.relative_to(ROOT)}")


if __name__ == "__main__":
    main()

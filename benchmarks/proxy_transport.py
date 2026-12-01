"""Compare encrypted Protocol 769 transport on an isolated Windows Purpur fixture."""

import argparse
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import itertools
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import threading
import time
from urllib.parse import parse_qs, urlsplit
import zipfile

from chunk_tracking_shadow import (
    Console, PacketSampler, REPO, cpu_counters, copy_fixture, free_port, pin, stable_fixture, stop,
)
from windows_jvm_cpu import JvmCpuSampler


MODES = ("direct", "proxy", "coalesced")
LOAD_KEYS = ("server_background", "bot_background")
LOAD_LIMIT_PP = 5
WINDOWS = 3
FIXTURE_SECRET = "spica-isolated-purpur-fixture-secret"
PLAYER_NAMES = {f"ProxyBot{index:03d}": f"3737373737374737a7373737373737{index:02x}" for index in range(1, 21)}


class ProfileService(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        url = urlsplit(self.path)
        query = parse_qs(url.query)
        name = query.get("username", [""])[0]
        if url.path == "/session/minecraft/hasJoined" and name in PLAYER_NAMES and query.get("serverId"):
            value = {"name": name, "id": PLAYER_NAMES[name], "properties": [], "profileActions": []}
        elif url.path == "/publickeys":
            value = {"profilePropertyKeys": [], "playerCertificateKeys": []}
        else:
            self.send_error(404)
            return
        raw = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def make_probe(output):
    entry = "net/spicanetwork/rustnative/benchmark/ProxyBenchProbe.class"
    classes = REPO / "spica-rust-native-plugin/target/test-classes"
    with zipfile.ZipFile(output, "w", zipfile.ZIP_DEFLATED) as jar:
        jar.write(classes / entry, entry)
        jar.writestr("plugin.yml", "name: SpicaProxyBench\nversion: '1'\n"
                     "main: net.spicanetwork.rustnative.benchmark.ProxyBenchProbe\napi-version: '1.21'\n"
                     "commands:\n  proxybench:\n    usage: /proxybench <begin|end>\n")


def setup(seed, work, probe, port, proxied):
    copy_fixture(seed, work, probe, port)
    props = work / "server.properties"
    overrides = {"online-mode": str(not proxied).lower(), "enforce-secure-profile": "false",
                 "network-compression-threshold": "-1" if proxied else "256"}
    lines = [line for line in props.read_text(encoding="utf-8").splitlines() if line.partition("=")[0] not in overrides]
    lines.extend(f"{key}={value}" for key, value in overrides.items())
    props.write_text("\n".join(lines) + "\n", encoding="utf-8")
    paper = work / "config/paper-global.yml"
    content, count = re.subn(r"(?m)^(  velocity:\n    enabled:) (?:false|true)$",
                             rf"\1 {str(proxied).lower()}", paper.read_text(encoding="utf-8"))
    if count != 1:
        raise RuntimeError("Expected the stock Paper modern forwarding configuration in the fixture")
    paper.write_text(content, encoding="utf-8")


def start_process(stack, command, work, name, mask, env=None):
    path = work / f"{name}.log"
    output = stack.enter_context(path.open("w", encoding="utf-8"))
    process = subprocess.Popen(command, cwd=work, env=env, stdin=subprocess.PIPE, stdout=output,
                               stderr=subprocess.STDOUT, text=True, encoding="utf-8",
                               creationflags=subprocess.CREATE_NO_WINDOW | subprocess.ABOVE_NORMAL_PRIORITY_CLASS)
    stack.callback(kill_if_running, process)
    pin(process, mask)
    return process, path


def kill_if_running(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=10)


def check_exit(process, stdin_line, log):
    if process.poll() is None:
        process.stdin.write(stdin_line + "\n")
        process.stdin.flush()
    if process.wait(timeout=25):
        raise RuntimeError(f"Process failed, inspect {log}")


def play_trace(log):
    counts = {}
    for line in log.read_text(encoding="utf-8").splitlines():
        if line.startswith("PROXY_BENCH_PLAY "):
            for row in line.split()[1:]:
                packet_id, outside, inside = row.split(":")
                bucket = counts.setdefault(f"0x{packet_id}", {"outside_bundle": 0, "inside_bundle": 0})
                bucket["outside_bundle"] += int(outside)
                bucket["inside_bundle"] += int(inside)
    if not counts:
        raise RuntimeError(f"Missing backend Play packet counts in {log}")
    return counts


def bound(sampler, packets, server_mask, server, proxy, proxy_console):
    merges = 0
    if proxy_console:
        proxy_console.send("snapshot")
        merges = int(proxy_console.wait(r"PROXY_BENCH_MERGED (\d+)")[1])
    logged = time.perf_counter_ns()
    wall_ms = time.time_ns() // 1_000_000
    jvm = sampler.process_cpu_s(server)
    rust = sampler.process_cpu_s(proxy) if proxy else 0.0
    bot = packets.snapshot()
    return {"ns": logged, "wall_ms": wall_ms, "jvm": jvm, "rust": rust, "bot": bot,
            "lane": cpu_counters(server_mask), "merges": merges}


def background(start, finish, busy_process):
    elapsed, busy = (finish[i] - start[i] for i in range(2))
    return 100 * max(0.0, busy - busy_process) / elapsed


def measure(console, proxy_console, sampler, packets, server, proxy, args):
    console.send("proxybench begin")
    console.wait("PROXY_TICKS_BEGIN")
    start = bound(sampler, packets, args.server_mask, server, proxy, proxy_console)
    time.sleep(args.seconds)
    finish = bound(sampler, packets, args.server_mask, server, proxy, proxy_console)
    console.send("proxybench end")
    count, missed = map(int, console.wait(r"PROXY_TICKS_END (\d+) (\d+)").groups())
    samples = console.wait(r"PROXY_TICKS_DATA ([^\r\n]+)")[1].split()
    ticks = [record.split(",", 1) for record in samples]
    values = [float(value) for stamp, value in ticks if start["wall_ms"] < int(stamp) <= finish["wall_ms"]]
    if missed or len(samples) != count or len(values) < 5 * args.seconds:
        raise RuntimeError(f"Invalid tick window: {count} ticks, {missed} mismatched population")
    jvm = finish["jvm"] - start["jvm"]
    rust = finish["rust"] - start["rust"]
    before, after = start["bot"], finish["bot"]
    return {"ticks": values, "seconds": (finish["ns"] - start["ns"]) / 1e9,
            "traffic_seconds": (after["ns"] - before["ns"]) / 1e9, "collected_ticks": count,
            "jvm_cpu": jvm, "rust_cpu": rust, "merged": finish["merges"] - start["merges"],
            **{key: after[key] - before[key] for key in ("packets", "wire_bytes", "entity_packets")},
            "server_background": background(start["lane"], finish["lane"], jvm + rust),
            "bot_background": background(before["lane"], after["lane"], after["cpu"] - before["cpu"]),
            "boundary_ms": max((abs(point["ns"] - point["bot"]["ns"]) / 1e6 + point["bot"]["read_ms"] / 2)
                               for point in (start, finish))}


def run_arm(args, probe, work, mode, authority):
    proxied = mode != "direct"
    port, front = free_port(), free_port()
    while front == port:
        front = free_port()
    setup(args.seed, work, probe, port, proxied)
    env = os.environ | {"PAPER_VELOCITY_SECRET": FIXTURE_SECRET}
    java = [str(args.java), "-Xms2048M", "-Xmx2048M", "-XX:+UseG1GC", "-Dterminal.jline=false",
            f"-XX:ActiveProcessorCount={args.server_mask.bit_count()}", "-Dterminal.ansi=false",
            "-Dpaper.playerconnection.keepalive=120", f"-Dminecraft.api.session.host={authority}",
            f"-Dminecraft.api.services.host={authority}", "-jar", "purpur-1.21.4.jar", "nogui"]
    with ExitStack() as stack:
        server, server_log = start_process(stack, java, work, "purpur", args.server_mask, env)
        console = Console(server, stack.enter_context(server_log.open(encoding="utf-8", errors="replace")), False)
        stack.callback(stop, server, console)
        console.wait(r"Done \(", 120)
        proxy = proxy_console = None
        if proxied:
            env |= {"SPICA_BENCH_BACKEND_PORT": str(port), "SPICA_BENCH_PROXY_PORT": str(front),
                    "SPICA_BENCH_COALESCE_MS": "100" if mode == "coalesced" else "0"}
            if args.trace_play:
                env["SPICA_BENCH_TRACE_PLAY"] = "1"
            command = [str(args.proxy_test), "--exact", "minecraft_proxy::tests::benchmark_proxy", "--ignored", "--nocapture"]
            proxy, proxy_log = start_process(stack, command, work, "proxy", args.server_mask, env)
            proxy_console = Console(proxy, stack.enter_context(proxy_log.open(encoding="utf-8", errors="replace")), False)
            proxy_console.wait("PROXY_BENCH_READY", 20)
        bot_args = [str(args.bots), "--host", "127.0.0.1", "--port", str(front if proxied else port),
                    "--bots", "20", "--prefix", "ProxyBot", "--stagger-ms", "170", "--min-ready-pct", "100",
                    "--warmup", "2", "--duration", "180", "--fixture-encryption", "--snapshot-stdin", "--json"]
        out_path = work / "bots.json"
        out = stack.enter_context(out_path.open("w", encoding="utf-8"))
        err_path = work / "bots.log"
        err = stack.enter_context(err_path.open("w", encoding="utf-8"))
        bots = subprocess.Popen(bot_args, cwd=work, stdin=subprocess.PIPE, stdout=out, stderr=err,
                                creationflags=subprocess.CREATE_NO_WINDOW | subprocess.ABOVE_NORMAL_PRIORITY_CLASS)
        stack.callback(kill_if_running, bots)
        pin(bots, args.bot_mask)
        outstanding = set(PLAYER_NAMES)
        deadline = time.monotonic() + 45
        while outstanding:
            joined = console.wait(r"(ProxyBot\d{3}) joined the game", deadline - time.monotonic())
            outstanding.discard(joined[1])
        console.send("minecraft:gamemode spectator @a")
        console.wait(r"Set ProxyBot\d{3}'s game mode to Spectator Mode")
        console.send("minecraft:tp @a 0 -54 0")
        console.wait(r"Teleported 20 entities to")
        time.sleep(args.warmup)
        sampler = JvmCpuSampler(server, args.java)
        stack.callback(sampler.close)
        stream = stack.enter_context(err_path.open(encoding="utf-8", errors="replace"))
        packets = PacketSampler(bots, stream, args.bot_mask, sampler)
        windows = [measure(console, proxy_console, sampler, packets, server, proxy, args) for _ in range(WINDOWS)]
        bots.stdin.write(b"finish\n")
        bots.stdin.close()
        if bots.wait(timeout=20):
            raise RuntimeError(f"Bot run failed in {work}")
        stats = json.loads(out_path.read_text(encoding="utf-8"))
        if stats["readyPlay"] != 20 or stats["disconnectedEarly"] != 0:
            raise RuntimeError(f"Incomplete 20-bot workload in {work}")
        if proxy:
            check_exit(proxy, "stop", proxy_log)
        stop(server, console)
        if server.returncode != 0:
            raise RuntimeError(f"Purpur shutdown failed in {work}")
    result = {"mode": mode, "windows": windows, "bots": stats}
    if proxied and args.trace_play:
        result["backend_play"] = play_trace(proxy_log)
    return result


def matched_windows(rounds):
    windows = {mode: [] for mode in MODES}
    for round_id, arms in enumerate(rounds, 1):
        for arm in arms:
            windows[arm["mode"]].extend(((round_id, index), row)
                                       for index, row in enumerate(arm["windows"], 1)
                                       if row["boundary_ms"] <= 100)
    candidates = []
    for triplet in itertools.product(*(windows[mode] for mode in MODES)):
        ids, rows = zip(*triplet)
        gaps = [max(row[key] for row in rows) - min(row[key] for row in rows) for key in LOAD_KEYS]
        if max(gaps) <= LOAD_LIMIT_PP:
            round_span = max(group for group, _ in ids) - min(group for group, _ in ids)
            candidates.append((round_span, max(gaps), ids, gaps, rows))
    matches = []
    used = [set() for _ in MODES]
    for _, _, ids, gaps, rows in sorted(candidates, key=lambda candidate: candidate[:3]):
        if any(identifier in seen for identifier, seen in zip(ids, used)):
            continue
        for identifier, seen in zip(ids, used):
            seen.add(identifier)
        matches.append({"rounds": [group for group, _ in ids], "windows": [index for _, index in ids],
                        "gaps_pp": gaps, "rows": dict(zip(MODES, rows))})
    return matches


def summarize(windows):
    elapsed = sum(w["seconds"] for w in windows)
    traffic = sum(w["traffic_seconds"] for w in windows)
    ticks = sorted(tick for w in windows for tick in w["ticks"])
    return {"windows": len(windows), "ticks": len(ticks), "mspt": statistics.mean(ticks),
            "p99_ms": ticks[math.ceil(.99 * len(ticks)) - 1],
            "jvm_cpu_per_20s": 20 * sum(w["jvm_cpu"] for w in windows) / elapsed,
            "rust_cpu_per_20s": 20 * sum(w["rust_cpu"] for w in windows) / elapsed,
            "packets_per_s": sum(w["packets"] for w in windows) / traffic,
            "entity_packets_per_s": sum(w["entity_packets"] for w in windows) / traffic,
            "wire_kib_per_s": sum(w["wire_bytes"] for w in windows) / traffic / 1024,
            "merged": sum(w["merged"] for w in windows)}


def compare(rounds):
    matches = matched_windows(rounds)
    return {"matches": matches,
            "matched": {mode: summarize([group["rows"][mode] for group in matches]) for mode in MODES} if matches else {},
            "all": {mode: summarize([window for arms in rounds for arm in arms if arm["mode"] == mode
                                      for window in arm["windows"]]) for mode in MODES}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("seed", "output", "java", "bots", "proxy-test"):
        parser.add_argument(f"--{name}", type=lambda s: Path(s).resolve(), required=True)
    parser.add_argument("--server-mask", type=lambda s: int(s, 0), required=True)
    parser.add_argument("--bot-mask", type=lambda s: int(s, 0), required=True)
    parser.add_argument("--rounds", type=int, choices=range(1, 7), default=3)
    parser.add_argument("--seconds", type=int, choices=range(5, 21), default=8)
    parser.add_argument("--warmup", type=int, default=10)
    parser.add_argument("--trace-play", action="store_true", help="Count backend Play packet IDs for diagnostics")
    parser.add_argument("--coalescing-only", action="store_true", help="Run one 20-bot coalescing arm before the A/B")
    parser.add_argument("--require-merges", action="store_true", help="Require real merges in every coalescing arm")
    args = parser.parse_args()
    if os.name != "nt" or not args.server_mask or not args.bot_mask or args.server_mask & args.bot_mask:
        parser.error("Requires Windows and disjoint nonempty CPU masks")
    args.output.mkdir(parents=True)
    probe = args.output / "ProxyBenchProbe.jar"
    make_probe(probe)
    fixture = stable_fixture(args.seed)
    rounds = []
    with ThreadingHTTPServer(("127.0.0.1", 0), ProfileService) as authority:
        thread = threading.Thread(target=authority.serve_forever, daemon=True)
        thread.start()
        try:
            for index in range(1 if args.coalescing_only else args.rounds):
                shift = index % len(MODES)
                arms = []
                for mode in ("coalesced",) if args.coalescing_only else MODES[shift:] + MODES[:shift]:
                    print(f"round {index + 1} {mode}", flush=True)
                    work = args.output / f"{index + 1}-{mode}"
                    arm = run_arm(args, probe, work, mode, f"http://127.0.0.1:{authority.server_port}")
                    (work / "result.json").write_text(json.dumps(arm, indent=2), encoding="utf-8")
                    if args.require_merges and mode == "coalesced" and not any(w["merged"] for w in arm["windows"]):
                        raise RuntimeError(f"No movement packets were merged in {work}")
                    arms.append(arm)
                rounds.append(arms)
        finally:
            authority.shutdown()
            thread.join()
    if fixture != stable_fixture(args.seed):
        raise RuntimeError("Source world fixture changed")
    if args.coalescing_only:
        arm = rounds[0][0]
        print(json.dumps({"merged": sum(w["merged"] for w in arm["windows"]),
                          "backend_play": arm.get("backend_play", {})}, indent=2), flush=True)
        return
    result = {"rounds": rounds, "fixture": fixture, "server_mask": args.server_mask, "bot_mask": args.bot_mask,
              **compare(rounds)}
    (args.output / "results.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    print(json.dumps({"triplets": len(result["matches"]), "matched": result["matched"], "all": result["all"]},
                     indent=2), flush=True)


if __name__ == "__main__":
    main()

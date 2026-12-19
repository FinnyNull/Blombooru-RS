#!/usr/bin/env python3
"""Latency and resource benchmark harness for Blombooru instances.

Measures request latency percentiles (p50/p95/p99) plus throughput and, when a
container name is given, samples CPU% and memory usage with `podman stats`.

Stdlib only, so it runs anywhere Python 3 is available. Each endpoint is tested
sequentially with a fixed number of keep-alive worker threads; warmup requests
are discarded.
"""

import argparse
import http.client
import json
import math
import subprocess
import sys
import threading
import time
from urllib.parse import urlparse

ENDPOINTS = [
    ("html_gallery", "/"),
    ("api_media_list", "/api/media?limit=50&page=1"),
    ("api_search_filter", "/api/search?q=tag_0007&limit=50&page=1"),
    ("api_media_detail", "/api/media/42"),
    ("api_autocomplete", "/api/tags/autocomplete?q=tag_000"),
]


def percentile(sorted_values, p):
    if not sorted_values:
        return None
    k = (len(sorted_values) - 1) * (p / 100.0)
    lo, hi = math.floor(k), math.ceil(k)
    if lo == hi:
        return sorted_values[int(k)]
    return sorted_values[lo] + (sorted_values[hi] - sorted_values[lo]) * (k - lo)


class Sampler(threading.Thread):
    """Sample `podman stats` for one container while the load runs."""

    def __init__(self, container, interval=2.0):
        super().__init__(daemon=True)
        self.container = container
        self.interval = interval
        self.samples = []
        self.stop_event = threading.Event()

    def run(self):
        while not self.stop_event.is_set():
            try:
                out = subprocess.run(
                    ["podman", "stats", "--no-stream", "--format",
                     "{{.CPUPerc}}|{{.MemUsage}}", self.container],
                    capture_output=True, text=True, timeout=15,
                )
                if out.returncode == 0 and "|" in out.stdout:
                    cpu, mem = out.stdout.strip().split("|", 1)
                    self.samples.append({
                        "cpu_pct": float(cpu.strip().rstrip("%")),
                        "mem_usage": mem.strip(),
                    })
            except Exception:
                pass
            self.stop_event.wait(self.interval)

    def stop(self):
        self.stop_event.set()
        self.join(timeout=5)


def make_connection(base_url):
    parsed = urlparse(base_url)
    return http.client.HTTPConnection(parsed.hostname, parsed.port or 80,
                                      timeout=15)


def worker(base_url, path, cookie, deadline, latencies, errors, lock):
    conn = make_connection(base_url)
    headers = {"Cookie": cookie, "Connection": "keep-alive",
               "Accept": "application/json, text/html;q=0.9"}
    while time.perf_counter() < deadline:
        start = time.perf_counter()
        try:
            conn.request("GET", path, headers=headers)
            resp = conn.getresponse()
            resp.read()
            ok = resp.status < 400
        except Exception:
            ok = False
            try:
                conn.close()
            except Exception:
                pass
            conn = make_connection(base_url)
        elapsed = (time.perf_counter() - start) * 1000.0
        with lock:
            latencies.append(elapsed)
            if not ok:
                errors[0] += 1
    try:
        conn.close()
    except Exception:
        pass


def run_endpoint(base_url, name, path, cookie, concurrency, duration, warmup):
    lock = threading.Lock()

    def phase(seconds, record):
        lat = []
        errs = [0]
        deadline = time.perf_counter() + seconds
        threads = [
            threading.Thread(target=worker,
                             args=(base_url, path, cookie, deadline, lat, errs, lock))
            for _ in range(concurrency)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        return lat, errs[0]

    phase(warmup, record=False)
    start = time.perf_counter()
    latencies, errors = phase(duration, record=True)
    elapsed = time.perf_counter() - start

    latencies.sort()
    return {
        "endpoint": name,
        "path": path,
        "requests": len(latencies),
        "errors": errors,
        "rps": round(len(latencies) / elapsed, 1) if elapsed else 0,
        "p50_ms": round(percentile(latencies, 50), 2) if latencies else None,
        "p95_ms": round(percentile(latencies, 95), 2) if latencies else None,
        "p99_ms": round(percentile(latencies, 99), 2) if latencies else None,
        "max_ms": round(max(latencies), 2) if latencies else None,
        "mean_ms": round(sum(latencies) / len(latencies), 2) if latencies else None,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True, help="base URL, e.g. http://127.0.0.1:8101")
    ap.add_argument("--cookie", required=True, help="Cookie header value")
    ap.add_argument("--label", required=True, help="label for the output")
    ap.add_argument("--container", default=None, help="container name for podman stats")
    ap.add_argument("--concurrency", type=int, default=8)
    ap.add_argument("--duration", type=float, default=20.0)
    ap.add_argument("--warmup", type=float, default=4.0)
    ap.add_argument("--out", default=None)
    ap.add_argument("--endpoints", default=None,
                    help="comma-separated subset of endpoint names")
    args = ap.parse_args()

    endpoints = ENDPOINTS
    if args.endpoints:
        wanted = set(args.endpoints.split(","))
        endpoints = [e for e in ENDPOINTS if e[0] in wanted]

    results = []
    for name, path in endpoints:
        sampler = Sampler(args.container) if args.container else None
        if sampler:
            sampler.start()
        row = run_endpoint(args.url, name, path, args.cookie,
                           args.concurrency, args.duration, args.warmup)
        if sampler:
            sampler.stop()
            cpus = [s["cpu_pct"] for s in sampler.samples]
            row["cpu_avg_pct"] = round(sum(cpus) / len(cpus), 1) if cpus else None
            row["cpu_max_pct"] = round(max(cpus), 1) if cpus else None
            row["mem_last"] = sampler.samples[-1]["mem_usage"] if sampler.samples else None
        row["label"] = args.label
        results.append(row)
        print(json.dumps(row), flush=True)

    payload = {"label": args.label, "url": args.url,
               "concurrency": args.concurrency, "duration_s": args.duration,
               "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
               "results": results}
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2)
    print(json.dumps({"summary": True, "out": args.out}), flush=True)


if __name__ == "__main__":
    sys.exit(main())

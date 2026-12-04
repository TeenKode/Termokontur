"""Compare the equivalent GET /health endpoints on the same test host."""
import argparse
import concurrent.futures
import http.client
import json
import math
import statistics
import time
from urllib.parse import urlsplit


def measure(url, requests, workers):
    parts = urlsplit(url)
    if parts.scheme != "http" or parts.hostname not in ("localhost", "127.0.0.1"):
        raise ValueError("Use local HTTP test endpoints only")

    def batch(count):
        conn = http.client.HTTPConnection(parts.hostname, parts.port or 80, timeout=5)
        values = []
        try:
            for _ in range(count):
                start = time.perf_counter()
                conn.request("GET", parts.path or "/health")
                response = conn.getresponse()
                body = response.read()
                elapsed = (time.perf_counter() - start) * 1000
                if response.status != 200 or json.loads(body) != {"ok": True, "service": "termokontur"}:
                    raise RuntimeError("Health contract mismatch")
                values.append(elapsed)
        finally:
            conn.close()
        return values

    batch(20)
    counts = [requests // workers + (i < requests % workers) for i in range(workers)]
    start = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        samples = sorted(v for result in pool.map(batch, counts) for v in result)
    elapsed = time.perf_counter() - start
    return {"requests": len(samples), "workers": workers,
            "median_ms": round(statistics.median(samples), 3),
            "p95_ms": round(samples[math.ceil(.95 * len(samples)) - 1], 3),
            "requests_per_second": round(len(samples) / elapsed, 1)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python", default="http://127.0.0.1:8092/health")
    parser.add_argument("--rust", default="http://127.0.0.1:18092/health")
    parser.add_argument("--requests", type=int, default=1000)
    parser.add_argument("--workers", type=int, default=4)
    args = parser.parse_args()
    if not 1 <= args.workers <= args.requests <= 100000:
        parser.error("Require 1 <= workers <= requests <= 100000")
    for name in ("python", "rust"):
        print(name, json.dumps(measure(getattr(args, name), args.requests, args.workers)))

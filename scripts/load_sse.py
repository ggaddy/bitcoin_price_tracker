"""Repeat the audit's local, warm SSE workloads. No remote targets or real providers."""
import asyncio
from collections import Counter
import json
import os
from pathlib import Path
import subprocess
import tempfile
from time import monotonic

from load_test import (BODIES, Mocks, build_fixture, check_source, exchange,
                       percentiles, process_sample, source_address)


async def measure(port, source, process, log_path, viewers, ramp, hold):
    counts, probes = Counter(), Counter()
    first_body, latency = [], []

    def writes():
        return log_path.read_text().count("presence-upsert")

    async def consume(index):
        await asyncio.sleep(max(0, start + index * ramp / viewers - monotonic()))
        connected = monotonic()
        reader, writer = await asyncio.open_connection("127.0.0.1", port, local_addr=(source, 0))
        try:
            writer.write(b"GET /api/events HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n")
            await writer.drain()
            head = await reader.readuntil(b"\r\n\r\n")
            status = int(head.split()[1])
            counts[f"status_{status}"] += 1
            if status != 200:
                return
            first = True
            tail = b""
            while block := await reader.read(65536):
                if first:
                    first_body.append((monotonic() - connected) * 1000)
                    first = False
                counts["bytes"] += len(block)
                # Include split event headers in the next read, once.
                lines = (tail + block).split(b"\n")
                tail = lines.pop()
                for line in lines:
                    if line.startswith(b"event: "):
                        counts[line[7:].decode("ascii") + "_events"] += 1
            counts["early_eof"] += 1
        finally:
            writer.close()
            await writer.wait_closed()

    before, initial_writes = process_sample(process.pid), writes()
    start = monotonic()
    clients = [asyncio.create_task(consume(i)) for i in range(viewers)]
    try:
        await asyncio.sleep(ramp + .15)
        mid_time = monotonic()
        mid, mid_writes, initial = process_sample(process.pid), writes(), dict(counts)
        for i in range(hold * 2):
            t = monotonic()
            status, _, _ = await exchange(port, "/api/price", source=source)
            probes[f"price_{status}"] += 1
            if status == 200:
                latency.append((monotonic() - t) * 1000)
            status, _, _ = await exchange(port, "/health")
            probes[f"health_{status}"] += 1
            await asyncio.sleep(max(0, mid_time + (i + 1) / 2 - monotonic()))
        end, elapsed = process_sample(process.pid), monotonic() - mid_time
        return dict(viewers=viewers, ramp=ramp, hold=hold, initial=initial, final=dict(counts),
                    first_body_ms=percentiles(first_body), probes=dict(probes),
                    successful_prices_ms=percentiles(latency),
                    ramp_cpu_cores=round((mid["cpu_seconds"] - before["cpu_seconds"]) / (mid_time - start), 4),
                    steady_cpu_cores=round((end["cpu_seconds"] - mid["cpu_seconds"]) / elapsed, 4),
                    end_ramp_rss_mib=mid["rss_mib"], end_rss_mib=end["rss_mib"],
                    ramp_upserts=mid_writes - initial_writes, steady_upserts=writes() - mid_writes)
    finally:
        for task in clients:
            task.cancel()
        for result in await asyncio.gather(*clients, return_exceptions=True):
            if isinstance(result, Exception):
                raise result


async def run_case(binary, source, viewers, ramp, hold, headlines=1, extra=False):
    original = BODIES["news"]
    if headlines == 30:
        BODIES["news"] = "<rss><channel>" + "".join(
            f"<item><title>Local fixture {i} – simulated Bitcoin news with a moderately long headline</title>"
            f"<link>https://example.invalid/bitcoin/news/article-number-{i}</link>"
            "<pubDate>Sun, 27 Dec 2026 00:00:00 +0000</pubDate></item>"
            for i in range(30)) + "</channel></rss>"
    mocks = Mocks()
    try:
        with tempfile.TemporaryDirectory(prefix="btc-sse-") as directory:
            env = dict(os.environ, BTC_LOAD_DIRECTORY=directory, BTC_LOAD_BACKGROUND_REFRESH="1",
                       BTC_LOAD_EXTRA_SLOTS=str(int(extra)), BTC_LOAD_UPSTREAM=f"127.0.0.1:{mocks.start()}")
            ready = Path(directory) / "ready.json"
            log_path = Path(directory) / "fixture.log"
            with log_path.open("w") as log:
                process = subprocess.Popen([str(binary), "--ignored", "--exact", "load_fixture::serve",
                                            "--nocapture"], env=env, stdout=log, stderr=log)
                try:
                    async with asyncio.timeout(15):
                        while not ready.exists() or not ready.stat().st_size:
                            if process.poll() is not None:
                                raise RuntimeError(log_path.read_text())
                            await asyncio.sleep(.05)
                        config = json.loads(ready.read_text())
                        port = int(config["address"].rsplit(":", 1)[1])
                        while (await exchange(port, "/api/price"))[0] != 200:
                            await asyncio.sleep(.05)
                        await asyncio.sleep(.4)
                    result = await measure(port, source, process, log_path, viewers, ramp, hold)
                    result.update(headlines=headlines, max_connections=config["max_connections"],
                                  max_streams=config["max_streams"],
                                  upstreams=dict(Counter(e["provider"] for e in mocks.events)))
                    return result
                finally:
                    process.terminate()
                    try:
                        process.wait(10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
                    if process.returncode:
                        raise RuntimeError(log_path.read_text())
    finally:
        await mocks.stop()
        BODIES["news"] = original


def verify(result):
    """Keep overload responses distinct from lost streams or ordinary request failures."""
    admitted = min(result["viewers"], result["max_streams"])
    counts = result["final"]
    if (counts.get("status_200", 0) != admitted or
            counts.get("status_429", 0) != result["viewers"] - admitted or
            counts.get("early_eof") or counts.get("price_events", 0) < admitted or
            counts.get("news_events", 0) < admitted):
        raise RuntimeError("Unexpected SSE admission, missing initial data or early stream closure")
    samples = result["hold"] * 2
    if result["probes"] != {"price_200": samples, "health_200": samples}:
        raise RuntimeError("Ordinary price or loopback health requests failed")
    if result["ramp_upserts"] > result["ramp"] // 2 + 1:
        raise RuntimeError("Presence transactions exceeded the two-second timer budget")


async def main(binary):
    source = source_address()
    await check_source(source)
    # Original workloads followed by equal-admission controls with a larger local pool.
    for case in [(100, 4, 5), (250, 10, 6), (500, 20, 20), (512, 20, 5), (500, 20, 10, 30),
                 (500, 20, 20, 1, True), (512, 20, 5, 1, True), (500, 20, 10, 30, True)]:
        result = await run_case(binary, source, *case)
        print(json.dumps(result), flush=True)
        verify(result)


if __name__ == "__main__":
    asyncio.run(main(build_fixture()))

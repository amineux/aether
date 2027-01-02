#!/usr/bin/env python3
"""Replay prefix-cache residency under a finite block capacity.

This is a standalone, standard-library model. It counts prefix-block hits,
prefill tokens saved, and evictions. It does not measure device time, decode
cost, transfer, or kernel behavior.

Default input is a documented synthetic fixture generated with a fixed seed.
A JSONL path may be supplied instead. Each JSONL row uses the public FAST'25
trace fields: timestamp (ms), input_length, output_length, and hash_ids.
hash_ids are treated as opaque 512-token prefix-block identities.

Usage:
  python3 tools/runtime-eval/prefix_capacity_model.py
  python3 tools/runtime-eval/prefix_capacity_model.py --trace TRACE.jsonl
  python3 tools/runtime-eval/prefix_capacity_model.py --policy fifo --capacities 4,8,16
"""
from __future__ import annotations

import argparse
import json
import sys
from collections import Counter, OrderedDict
from pathlib import Path

BLOCK_TOKENS = 512
DEFAULT_SEED = 7
DEFAULT_CAPACITIES = (4, 8, 16, 32, 64)
POLICIES = ("lru", "fifo")
SYNTHETIC_REQUESTS = 24


class TraceError(ValueError):
    """The trace or CLI arguments are not usable."""


def duration_ms(output_length, override=None):
    """Occupancy stand-in. Public traces have no completion timestamps."""
    if override is not None:
        if override < 1:
            raise TraceError("duration_ms must be >= 1")
        return int(override)
    if output_length < 0:
        raise TraceError("output_length must be >= 0")
    return max(1, int(output_length))


def full_blocks(input_length, hash_ids):
    if input_length < 0:
        raise TraceError("input_length must be >= 0")
    usable = input_length // BLOCK_TOKENS
    return list(hash_ids[:usable])


def parse_request(row, index):
    if not isinstance(row, dict):
        raise TraceError(f"row {index}: expected an object")
    try:
        timestamp = row["timestamp"]
        input_length = row["input_length"]
        output_length = row["output_length"]
        hash_ids = row["hash_ids"]
    except KeyError as missing:
        raise TraceError(f"row {index}: missing {missing.args[0]}") from None
    for name, value in (
        ("timestamp", timestamp),
        ("input_length", input_length),
        ("output_length", output_length),
    ):
        if type(value) is not int or isinstance(value, bool):
            raise TraceError(f"row {index}: {name} must be an integer")
    if timestamp < 0:
        raise TraceError(f"row {index}: timestamp must be >= 0")
    if not isinstance(hash_ids, list) or any(type(item) is not int or isinstance(item, bool) for item in hash_ids):
        raise TraceError(f"row {index}: hash_ids must be a list of integers")
    override = row.get("duration_ms")
    if override is not None and (type(override) is not int or isinstance(override, bool)):
        raise TraceError(f"row {index}: duration_ms must be an integer")
    blocks = []
    seen = set()
    for block in full_blocks(input_length, hash_ids):
        if block not in seen:
            seen.add(block)
            blocks.append(block)
    return {
        "index": index,
        "timestamp": timestamp,
        "input_length": input_length,
        "output_length": output_length,
        "hash_ids": list(hash_ids),
        "blocks": blocks,
        "suffix_tokens": input_length % BLOCK_TOKENS,
        "duration_ms": duration_ms(output_length, override),
    }


def load_jsonl(path):
    rows = []
    with Path(path).open(encoding="utf-8") as stream:
        for line_number, line in enumerate(stream, 1):
            text = line.strip()
            if not text:
                continue
            try:
                row = json.loads(text)
            except json.JSONDecodeError as error:
                raise TraceError(f"line {line_number}: invalid JSON") from error
            rows.append(parse_request(row, len(rows)))
    if not rows:
        raise TraceError("trace contains no requests")
    rows.sort(key=lambda item: (item["timestamp"], item["index"]))
    return rows


def generate_synthetic_trace(seed=DEFAULT_SEED):
    """Build a small, documented fixture with overlap, sequential reuse, and churn.

    The first ten rows are fixed so tests can name overlap and sequential hits.
    Remaining rows use ``seed`` only to choose unique filler prefixes that force
    eviction at small capacities. Output uses the public FAST'25 JSONL fields.
    """
    if type(seed) is not int or isinstance(seed, bool):
        raise TraceError("seed must be an integer")
    # Shared prefixes: A = 1..4, B = 10..12. Unique filler IDs start at 1000.
    rows = [
        {"timestamp": 0, "input_length": 2048, "output_length": 40, "hash_ids": [1, 2, 3, 4]},
        {"timestamp": 10, "input_length": 2560, "output_length": 15, "hash_ids": [1, 2, 3, 4, 5]},
        {"timestamp": 50, "input_length": 1536, "output_length": 10, "hash_ids": [1, 2, 3]},
        {"timestamp": 55, "input_length": 1536, "output_length": 30, "hash_ids": [10, 11, 12]},
        {"timestamp": 60, "input_length": 2100, "output_length": 8, "hash_ids": [10, 11, 12, 13]},
        {"timestamp": 90, "input_length": 1024, "output_length": 5, "hash_ids": [1, 2]},
        {"timestamp": 100, "input_length": 512, "output_length": 4, "hash_ids": [20]},
        {"timestamp": 101, "input_length": 512, "output_length": 4, "hash_ids": [21]},
        {"timestamp": 102, "input_length": 512, "output_length": 4, "hash_ids": [22]},
        {"timestamp": 103, "input_length": 512, "output_length": 4, "hash_ids": [23]},
    ]
    # Fill to SYNTHETIC_REQUESTS with unique 3-block prefixes, then two late
    # returns to prefixes A and B so capacity changes the late hit counts.
    state = seed & 0xFFFFFFFF
    next_id = 1000
    timestamp = 110
    while len(rows) < SYNTHETIC_REQUESTS - 2:
        state = (1664525 * state + 1013904223) & 0xFFFFFFFF
        span = 2 + (state % 3)
        blocks = list(range(next_id, next_id + span))
        next_id += span
        rows.append({
            "timestamp": timestamp,
            "input_length": span * BLOCK_TOKENS,
            "output_length": 3 + (state % 5),
            "hash_ids": blocks,
        })
        timestamp += 6
    rows.append({
        "timestamp": timestamp + 20,
        "input_length": 2048,
        "output_length": 6,
        "hash_ids": [1, 2, 3, 4],
    })
    rows.append({
        "timestamp": timestamp + 30,
        "input_length": 1536,
        "output_length": 6,
        "hash_ids": [10, 11, 12],
    })
    return rows


def synthetic_requests(seed=DEFAULT_SEED):
    return [parse_request(row, index) for index, row in enumerate(generate_synthetic_trace(seed))]


class PrefixCache:
    """Finite block cache. In-flight blocks stay pinned and are not eviction victims."""

    def __init__(self, capacity, policy):
        if capacity < 0:
            raise TraceError("capacity must be >= 0")
        if policy not in POLICIES:
            raise TraceError(f"policy must be one of {', '.join(POLICIES)}")
        self.capacity = capacity
        self.policy = policy
        self.order = OrderedDict()
        self.pins = Counter()
        self.evictions = 0
        self.uncached_inserts = 0
        self.peak_resident = 0
        self.peak_pinned = 0

    def __contains__(self, block):
        return block in self.order

    def pinned(self, block):
        return self.pins[block] > 0

    def touch(self, block):
        if block in self.order and self.policy == "lru":
            self.order.move_to_end(block)

    def pin(self, block):
        if block in self.order:
            self.pins[block] += 1
            self.peak_pinned = max(self.peak_pinned, len(self.pins))

    def unpin(self, block):
        if self.pins[block] <= 0:
            return
        self.pins[block] -= 1
        if self.pins[block] == 0:
            del self.pins[block]

    def _victim(self):
        for block in self.order:
            if self.pins[block] == 0:
                return block
        return None

    def insert(self, block):
        if self.capacity == 0:
            self.uncached_inserts += 1
            return
        if block in self.order:
            self.touch(block)
            return
        while len(self.order) >= self.capacity:
            victim = self._victim()
            if victim is None:
                self.uncached_inserts += 1
                return
            del self.order[victim]
            self.evictions += 1
        self.order[block] = None
        self.peak_resident = max(self.peak_resident, len(self.order))


def _complete_due(live, cache, now):
    remaining = []
    for request in live:
        if request["end"] <= now:
            for block in request["cached_blocks"]:
                cache.unpin(block)
        else:
            remaining.append(request)
    return remaining


def replay(requests, capacity, policy="lru"):
    """Replay arrivals against one cache. Hits are contiguous prefix blocks only."""
    cache = PrefixCache(capacity, policy)
    live = []
    hit_blocks = 0
    miss_blocks = 0
    overlap_saved = 0
    sequential_saved = 0
    prefix_tokens = 0
    suffix_tokens = 0
    overlapping_requests = 0
    sequential_hit_requests = 0
    full_block_count = 0

    for request in requests:
        now = request["timestamp"]
        live = _complete_due(live, cache, now)
        blocks = request["blocks"]
        full_block_count += len(blocks)
        prefix_tokens += len(blocks) * BLOCK_TOKENS
        suffix_tokens += request["suffix_tokens"]

        request_overlap_hits = 0
        request_sequential_hits = 0
        hit_prefix = []
        missed = False
        for block in blocks:
            if missed or block not in cache:
                missed = True
                miss_blocks += 1
                continue
            hit_blocks += 1
            hit_prefix.append(block)
            cache.touch(block)
            if cache.pinned(block):
                overlap_saved += BLOCK_TOKENS
                request_overlap_hits += 1
            else:
                sequential_saved += BLOCK_TOKENS
                request_sequential_hits += 1

        cached_blocks = []
        for block in blocks:
            cache.insert(block)
            if block in cache:
                cached_blocks.append(block)
                cache.pin(block)
        if request_overlap_hits:
            overlapping_requests += 1
        elif request_sequential_hits:
            sequential_hit_requests += 1
        live.append({
            "end": now + request["duration_ms"],
            "cached_blocks": cached_blocks,
        })

    if requests:
        last_end = max(item["timestamp"] + item["duration_ms"] for item in requests)
        _complete_due(live, cache, last_end)

    saved = overlap_saved + sequential_saved
    prefill_tokens = prefix_tokens + suffix_tokens
    return {
        "capacity_blocks": capacity,
        "policy": policy,
        "requests": len(requests),
        "full_blocks": full_block_count,
        "hit_blocks": hit_blocks,
        "miss_blocks": miss_blocks,
        "block_hit_rate": _rate(hit_blocks, full_block_count),
        "prefix_tokens": prefix_tokens,
        "suffix_tokens": suffix_tokens,
        "prefill_tokens": prefill_tokens,
        "prefill_tokens_saved": saved,
        "overlap_prefill_tokens_saved": overlap_saved,
        "sequential_prefill_tokens_saved": sequential_saved,
        "overlap_share_of_savings": _rate(overlap_saved, saved),
        "requests_with_overlap_hits": overlapping_requests,
        "requests_with_sequential_hits_only": sequential_hit_requests,
        "evictions": cache.evictions,
        "uncached_inserts": cache.uncached_inserts,
        "peak_resident_blocks": cache.peak_resident,
        "peak_pinned_blocks": cache.peak_pinned,
        "prefill_tokens_saved_rate": _rate(saved, prefill_tokens),
    }


def _rate(numerator, denominator):
    if denominator == 0:
        return None
    return round(numerator / denominator, 6)


def parse_capacities(text):
    if text is None:
        return list(DEFAULT_CAPACITIES)
    values = []
    for part in text.split(","):
        part = part.strip()
        if not part:
            continue
        if not part.isdecimal():
            raise TraceError("capacities must be comma-separated integers >= 0")
        values.append(int(part))
    if not values:
        raise TraceError("capacities must name at least one integer")
    return values


def run_model(requests, capacities, policies, source):
    results = []
    for policy in policies:
        for capacity in capacities:
            results.append(replay(requests, capacity, policy))
    unique_blocks = sorted({block for request in requests for block in request["blocks"]})
    return {
        "block_tokens": BLOCK_TOKENS,
        "capacities": list(capacities),
        "duration_model": "duration_ms if present, otherwise max(1, output_length) milliseconds",
        "hit_rule": "contiguous prefix blocks only; a miss stops further hits on that request",
        "pin_in_flight_blocks": True,
        "policies": list(policies),
        "requests": len(requests),
        "source": source,
        "unique_full_blocks": len(unique_blocks),
        "results": results,
    }


def dumps(report):
    return json.dumps(report, indent=2, sort_keys=True) + "\n"


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trace", type=Path, help="JSONL trace with timestamp, input_length, output_length, hash_ids")
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED, help="synthetic fixture seed (default: 7)")
    parser.add_argument("--capacities", help="comma-separated block capacities (default: 4,8,16,32,64)")
    parser.add_argument("--policy", choices=POLICIES + ("both",), default="both")
    parser.add_argument("--write-fixture", type=Path, help="write the synthetic JSONL fixture and exit")
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.write_fixture is not None:
            rows = generate_synthetic_trace(args.seed)
            args.write_fixture.write_text(
                "".join(json.dumps(row, sort_keys=True) + "\n" for row in rows),
                encoding="utf-8",
            )
            return 0
        capacities = parse_capacities(args.capacities)
        policies = list(POLICIES) if args.policy == "both" else [args.policy]
        if args.trace is None:
            requests = synthetic_requests(args.seed)
            source = {"kind": "synthetic", "seed": args.seed, "requests": len(requests)}
        else:
            requests = load_jsonl(args.trace)
            source = {"kind": "jsonl", "path": str(args.trace), "requests": len(requests)}
        sys.stdout.write(dumps(run_model(requests, capacities, policies, source)))
        return 0
    except (OSError, TraceError) as error:
        parser.error(str(error))
        return 2


if __name__ == "__main__":
    sys.exit(main())

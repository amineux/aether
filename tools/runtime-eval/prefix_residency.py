"""Estimate the incremental value of one operator-owned KV prefix from a Mooncake trace.

Usage: python3 prefix_residency.py TRACE.jsonl
Input: github.com/kvcache-ai/Mooncake at 674ad731b169b31ba6515f5622f9fff16111d5b0,
FAST25-release/traces/{toolagent,conversation}_trace.jsonl. Python standard library only.
The first 20% of arrivals select a single candidate template. The remaining 80%
compare cold-started, infinite-capacity private prefix caches with the same caches
plus one permanently resident template. All completed blocks are immediately available
for the next arrival. Partial blocks are always recomputed. The public catalog pays once
at startup and may serve shorter matching prefixes of the selected template.
Eligibility requires independent operator provenance; hashes alone never establish it.
A trace with no eligible public prefix has zero opportunity from this mechanism.

Domains are hypothetical round-robin namespaces. Churn clears the private worker cache
every N requests to that worker. The persistent private comparison is the same domain
count with requests_per_worker=null, so restarting a process need not imply a cold cache.
Counts describe tokens processed, excluding decode, batching, queueing, transfer and
device costs. End-of-run block counts are logical template copies, not peak residency.
See Mooncake FAST'25, MLSys 2024 Prompt Cache, and arXiv:2510.09665 (LMCache).
"""
import argparse
import json
from collections import Counter
from pathlib import Path

BLOCK = 512


def load_requests(path):
    rows = []
    with path.open() as stream:
        for line in stream:
            row = json.loads(line)
            length = row["input_length"]
            blocks = row["hash_ids"][:length // BLOCK]
            rows.append((row["timestamp"], length, blocks))
    return sorted(rows, key=lambda row: row[0])


def select_template(training):
    # Released IDs encode the full ancestry. Store one representative location per ID.
    counts = Counter()
    locations = {}
    for _, _, blocks in training:
        for depth, block in enumerate(blocks, 1):
            counts[block] += 1
            locations.setdefault(block, (blocks, depth))
    repeated = [block for block in counts if counts[block] > 1]
    if not repeated:
        return []
    best = max(repeated, key=lambda b: ((counts[b] - 1) * locations[b][1], -b))
    blocks, depth = locations[best]
    return blocks[:depth]


def replay(rows, template, domains, requests_per_worker=None):
    private = [set() for _ in range(domains)]
    public = set(template)
    base = 0
    shared = len(template) * BLOCK  # Pay to build the catalog once before traffic.
    matched = 0
    for i, (_, length, blocks) in enumerate(rows):
        cache = private[i % domains]
        worker_request_index = i // domains
        if requests_per_worker and worker_request_index % requests_per_worker == 0:
            cache.clear()
        missing = [block for block in blocks if block not in cache]
        suffix = length % BLOCK
        base += len(missing) * BLOCK + suffix
        shared += sum(block not in public for block in missing) * BLOCK + suffix
        cache.update(blocks)
        matched += bool(template and blocks[:len(template)] == template)
    copies = sum(len(cache & public) for cache in private)
    return dict(domains=domains, requests_per_worker=requests_per_worker, requests=len(rows), full_matches=matched,
                baseline_prefill=base, proposed_prefill=shared,
                avoided_prefill_pct=round(100 * (base-shared) / base, 3) if base else None,
                baseline_template_blocks=copies, proposed_template_blocks=len(template))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    args = parser.parse_args()
    requests = load_requests(args.trace)
    split = len(requests) // 5
    template = select_template(requests[:split])
    print(json.dumps(dict(training=split, template_blocks=len(template),
                          scenarios=[replay(requests[split:], template, n)
                                     for n in (1, 8, 64, 256)],
                          churn=[replay(requests[split:], template, 8, life)
                                 for life in (1, 4, 16, 64)]), indent=2))

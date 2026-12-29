# Finite-capacity prefix residency replay

`prefix_capacity_model.py` replays a request trace against a prefix cache that
holds at most **N** blocks. It reports hit rate, prefill tokens saved, evictions,
and how those numbers change across capacities. It also splits saved prefill
tokens into **overlap reuse** and **sequential reuse**.

This is an offline token-count model. It is not a device measurement, a decode
cost model, or a kernel result. Partial suffix tokens (`input_length % 512`)
are always counted as prefill and never saved.

## Run

From the repository root:

```bash
python3 tools/runtime-eval/prefix_capacity_model.py
python3 tools/runtime-eval/prefix_capacity_model.py --policy lru --capacities 4,8,16
python3 -m unittest discover -s tools/runtime-eval/tests -p test_prefix_capacity_model.py -v
```

The default input is a synthetic fixture of 24 requests, seed `7`. The tool
prints stable JSON (`sort_keys=True`) so two runs of the same arguments match.

To replay a local JSONL file with the public FAST'25 fields `timestamp`,
`input_length`, `output_length`, and `hash_ids`:

```bash
python3 tools/runtime-eval/prefix_capacity_model.py --trace TRACE.jsonl
```

The public traces are not vendored here. `hash_ids` are opaque 512-token
prefix-block identities.

## Model

- One shared cache stores prefix blocks. Capacity is a block count.
- Eviction policies: **LRU** (hits and inserts refresh recency) and **FIFO**
  (insertion order; hits do not reorder). Default output reports both.
- Blocks held by in-flight requests are pinned and are not eviction victims.
  If every resident block is pinned, a new block is left uncached and
  `uncached_inserts` increases. `peak_pinned_blocks` counts distinct pinned
  blocks, not pin references.
- A hit is a contiguous prefix match from the first block. The first miss
  stops further hits on that request, even if a later block is still resident.
- Request lifetime is `[timestamp, timestamp + duration)`. `duration_ms` is
  used when a row supplies it; otherwise duration is `max(1, output_length)`
  milliseconds. Public traces do not include completion times, so output
  length is only an occupancy stand-in.
- Equal timestamps complete first when `end <= now`, then admit arrivals in
  input order. Touching intervals do not overlap.
- A saved block is **overlap reuse** when another in-flight request still
  pins it. Otherwise it is **sequential reuse**: the block remained resident
  after earlier users finished.

Default capacities are 4, 8, 16, 32, and 64 blocks. Compare
`prefill_tokens_saved`, `evictions`, and `overlap_share_of_savings` across
those rows. Larger capacity can only be interpreted from the printed counts.

## Limits

The model omits batching, queueing, transfer, decode, and multi-tenant
isolation. Pinning is a residency rule for this replay, not a measured runtime
policy. Numbers in the JSON are counts from the supplied or synthetic trace
only.

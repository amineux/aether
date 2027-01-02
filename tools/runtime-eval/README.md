# Aether external-runtime evaluation toolkit

Run **real IREE-compiled CPU workloads** alone and together, check numerical
results and input rejection, and keep the exact binaries/inputs for replay.
This is Aether's first external-runtime adapter. It uses IREE's Python APIs;
it is not a new IREE HAL driver and does not route work through Aether's kernel.
The existing Rust `make eval-run` work evaluates Aether's software model and
remains separate. No `IreeHalCmd` packet or kernel ABI change is required.

## First run (Linux x86_64, Python 3.12+)

From the repository root:

```bash
python3 -m venv /tmp/aether-eval-venv
. /tmp/aether-eval-venv/bin/activate
python -m pip install -c tools/runtime-eval/constraints.txt './tools/runtime-eval[iree]'
aether-eval doctor
aether-eval init --output /tmp/aether-scenario.json
aether-eval run /tmp/aether-scenario.json --output /tmp/aether-first-run
# Open /tmp/aether-first-run/report.html in your browser.
aether-eval replay /tmp/aether-first-run --output /tmp/aether-replayed
```

Use new output paths on subsequent runs; existing results are never overwritten.
Installation downloads the real IREE compiler/runtime and NumPy. Kernel, Rust,
QEMU, GPU access and vendor credentials are not required. Other hosts are not
validated yet. The toolkit is installable from source; it is not published to PyPI.
Without the `[iree]` extra, `init`, scenario validation and report code remain
available, and `doctor` explains the missing adapter dependencies.

## Application example

Two generated workloads represent parts of an edge application:

- **Image preprocessing:** convert a grayscale frame's float32 pixel values
  from 0–255 into normalized 0–1 values.
- **Feature projection:** multiply a batch of feature vectors by a projection
  matrix while the foreground preprocessing runs.

These are real computations, not recorded timing fixtures. Inputs are synthetic;
there is no camera, pretrained image classifier, embedding model or customer
workload in this example. Add a partner's real workload before drawing application
performance conclusions. The adapter boundary lives in `iree_cpu.py`; a new
backend must declare and test its supported checks rather than inherit passes.

## Configure the experiment

Edit the JSON created by `init`:

| Field | Meaning |
| --- | --- |
| `seed` | Seed for generated input data and phase ordering |
| `samples` | Measured invocations per workload, phase and round (3–1000) |
| `rounds` | Repeated rounds with randomized solo/shared phase order (1–20) |
| `warmup` | Unmeasured calls before each batch (0–100) |
| `timeout_seconds` | Whole worker deadline, including compilation (1–3600) |
| `workloads[].shape` | `[height,width]` for normalize; `[m,k,n]` for matmul (2–1024 per dimension) |
| `workloads[].deadline_ms` | Optional threshold for reporting deadline misses; descriptive unless a miss-rate gate is requested |
| `workloads[].max_deadline_miss_rate` | Optional gate on this workload's shared miss fraction, in [0,1]; requires `deadline_ms` |
| `max_p95_slowdown` | Optional CI gate on shared p95 / solo p95 for both workloads |
| `min_host_overlap_rate` | Optional minimum fraction of shared pairs with positive host overlap, in [0,1], required in every round |

Default: 10 samples × 3 rounds × 2 phases × 2 workloads = 120 measured calls.
No performance gate is enabled by default. Adding `"max_p95_slowdown": 2.0`
requires both observed ratios to be at most 2.0. Set thresholds from repeated
measurements on a controlled runner; shared CI timing is noisy.

For a workload with `"deadline_ms": 20`, adding `"max_deadline_miss_rate": 0.05`
requires at most 5% of its measured shared calls to take strictly more than
20 ms. Equality meets the deadline. The limit is inclusive; 0 requires zero
observed misses and 1 permits all observed calls to miss. Counts aggregate all
configured rounds; solo misses remain a comparison, not part of this gate.
The JSON summary and HTML report label the gate as passed, failed or not_requested.
A failed requested gate makes a complete run exit 1 and is retained on replay.
It evaluates the recorded experiment, not future latency or a hard real-time
guarantee, and supplies no Aether kernel policy enforcement.

Unknown fields, duplicate keys, unsupported operations, unbounded sizes and
non-finite numeric values are rejected. JSON cannot specify shell commands.

## What is measured

One IREE `local-task` device is shared by two separate runtime contexts in one
process. Solo batches invoke one workload at a time; shared batches use two host
threads synchronized before each measured request and after both timed calls
finish, before either reference check. This evaluates concurrent
submissions, not isolation between processes or proof of simultaneous execution.

The monotonic clock spans invocation through output materialization on the host.
It includes input/output transfers and Python/runtime call overhead. Compilation,
loading, warmup and NumPy correctness checking are excluded.
Post-invocation synchronization waits are also excluded. A faster workload waits
for its peer before checking its output, so its checker cannot add CPU load to
the peer's timed invocation. These are paired requests, not independent streams
or a sustained-throughput measurement.

Check **Shared host timing** before interpreting slowdown. A barrier can release
both threads and still leave one invocation finished before its peer starts.
In `result.json`, `host_overlap.by_round_ns[round][sample]` records the duration
common to both timed host intervals in nanoseconds (zero for touching or
disjoint intervals). The report counts positive intersections over all shared
pairs. Even a brief intersection counts; this neither measures device utilization
nor proves simultaneous device execution. By default overlap does not affect
pass criteria. For example, `"min_host_overlap_rate": 0.8` requires at least 80%
overlap in **each** round; a strong round cannot mask a mostly serial one.
The JSON and HTML show the weakest round and gate outcome. A failed gate leaves
the full latency samples intact and exits 1. Replay measures new intervals and
applies the saved threshold to those intervals.

Each shared call also records `overlap_ratio` in `[0.0, 1.0]`: the fraction of
**that call's** timed host duration that intersected its peer. The two calls in
a pair can have different ratios when their durations differ. Ratios are derived
from the same monotonic start/end timestamps already stored for latency; they
add no extra timed work. Zero-duration windows contribute `0.0`. Touching
intervals remain non-overlapping, matching `by_round_ns`.

`result.json` keeps the previous `host_overlap` keys (`pairs`,
`overlapping_pairs`, `by_round_ns`, and `gate`) unchanged. New optional fields:

| Field | Meaning |
| --- | --- |
| `host_overlap.by_round_ratio[workload][round][sample]` | Per-call `overlap_ratio` for that shared invocation |
| `host_overlap.tail_attribution.buckets` | Fixed labels `0%`, `(0%, 50%]`, `(50%, 100%]` |
| `host_overlap.tail_attribution.by_round_ratio` | Same per-call ratios, grouped with the attribution block |
| `host_overlap.tail_attribution.by_workload[name].buckets[label]` | Count plus nearest-rank p50/p95 (and min/mean/max) of shared latencies in that bucket |
| `host_overlap.tail_attribution.by_workload[name].high_vs_low` | p50/p95 deltas: high-overlap `(50%, 100%]` minus low-overlap `0%` |

Empty buckets keep `count: 0` and null percentiles. If either the high-overlap
or the `0%` bucket has no positive-duration samples, the deltas are null.
A round whose calls all fall in one bucket is valid; it simply cannot support a
high-versus-low comparison.

The HTML report adds an **Overlap-Stratified Tail Attribution** table labeled as
host-observed concurrency evidence. Interpret a higher high-overlap p95 than
the `0%` bucket as a host-side interference fingerprint for that run, not as
hardware isolation proof, device occupancy, or a kernel scheduling verdict.
Older summaries that omit these fields still render; the new table appears only
when `tail_attribution` is present. Attribution never changes pass criteria,
never filters latency samples, and is recomputed on replay from the new windows.

Nearest-rank p95, mean, minimum, maximum, counts and per-round ratios are recorded
with all raw samples. CPU resources are not reserved; power state and other host workloads
can affect the result. It is not a hardware throughput benchmark.

Summaries require exactly one measurement for each workload, phase, round and
sample index. Duplicate, missing, out-of-range or unrecognized records fail
validation instead of contributing to a passing result. Latencies must be
positive finite numbers; booleans and numeric strings are refused.

Every measured output is compared with a NumPy reference (rtol/atol 1e-4).
Each workload also checks malformed-shape rejection and a valid invocation after
that refusal. Only the expected IREE invalid-argument shape error counts as a
successful refusal; an arbitrary crash does not.

## Evidence and replay

Each directory contains scenario, result/environment, raw samples, worker logs,
MLIR sources, compiled `.vmfb` modules, input/reference `.npz` arrays and their
SHA-256 manifest. Replay checks hashes, copies the artifacts, and executes the
same compiled modules and arrays without recompilation. It makes new timing
measurements; exact latency reproduction is not promised. The saved code still
requires a compatible CPU platform and IREE version. Package versions and source
commit/changes are recorded when the installed package resides in a checkout.

Replay **only trusted bundles**: VMFBs contain executable code. Checksums detect
accidental alteration; they do not authenticate an author or certify safety.
Hashing does not prove a test ran. Commercial data should not be committed.

A timeout kills the worker process group on Linux and preserves its diagnostics
and completed measurement batches. Failures retain a non-passing JSON/HTML report.
Exit codes: 0 = checks and requested gates passed; 1 = worker/check/gate failure;
2 = setup, scenario or artifact error. A process interrupted by the user retains
its initial non-passing report.

**Hardware tenant isolation and Aether kernel policy enforcement are unsupported
on this adapter**, always labeled as such. This toolkit supplies no claim of
production readiness, a security certification, or superiority to other runtimes.

## Tests

```bash
AETHER_IREE_TEST=1 python -m unittest discover -s tools/runtime-eval/tests -v
```

The integration tests actually compile, run, check, replay and exercise failing
p95 and deadline-miss gates. A failed deadline gate stays failed on replay;
an inclusive limit of 1 permits all observed misses. CI installs the adapter
and always enables these tests.
Unit tests also cover malformed scenarios, tampered artifacts, missing samples,
timeouts, output preservation, overlap-ratio buckets, zero-duration windows,
single-bucket rounds, and HTML rendering of older summaries. No GPU hardware is
needed.

API references: [IREE Python bindings](https://iree.dev/reference/bindings/python/)
and [CPU deployment](https://iree.dev/guides/deployment-configurations/cpu/).

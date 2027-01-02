# Development cycle: deliver evidence before expanding scope

This backlog starts from public main `6b9aec8`. It proposes work, not completed
customer or hardware validation. Record the actual source SHA, environment and
result for each execution; historical scoreboard numbers are not a fresh run.
The maintainer assigns people to the owner roles before work starts.

Follow [CONTRIBUTING.md](../CONTRIBUTING.md): inspect open PRs, use one task per
branch, reconcile current main, and require green checks for the final revision.
At this baseline, PRs #369–#371 already own overlap documentation, interval
auditing and overlap-stratified reporting; #341 owns prefix-residency replay;
#340 owns the first demo invitation. Review or reuse those changes rather than
starting competing implementations.

## 1. Deliver a trustworthy host evidence bundle

**Owner:** evidence engineer. **Reviewer:** a second engineer.

The existing baseline is `scripts/collect_evidence.py` plus
`scripts/investor_report.py`. CI's `host-evidence` job runs both and retains the
bundle even when checks fail. Preserve that behavior when tightening validation.

On a Linux host with Rust, Git, Python and GNU Make, from a clean commit:

```bash
python3 -m unittest discover -s scripts -p test_collect_evidence.py
python3 -m unittest discover -s scripts -p test_investor_report.py
python3 -m unittest discover -s scripts -p test_evidence_pack.py
python3 -m unittest discover -s scripts -p test_verify.py
python3 scripts/verify.py
python3 scripts/collect_evidence.py --output /tmp/aether-cycle-host
python3 scripts/investor_report.py /tmp/aether-cycle-host
```

Use a new output directory on every run. `verify.py` compares actual refusal
counts and output hashes with the scoreboard contract. The bundle records source
provenance and individual command results; the report must retain failures.

**Deliverable / gate:** one complete bundle tied to a clean source revision,
matching required commands and checksums; regression tests must reject incomplete,
modified or misattributed evidence. Have the reviewer reproduce one passing and
one deliberately invalid fixture. Stop sharing a verified label if either fails.
This establishes host-model evidence only.

## 2. Establish a controlled external-runtime baseline

**Owner:** runtime evaluation engineer. **Reviewer:** performance engineer.

Use the existing IREE CPU adapter rather than inventing another software backend.
It runs real compiled computations, but it does not route work through Aether's
kernel. Its two synchronized host threads do not prove simultaneous device
execution or tenant isolation. See [the toolkit](../tools/runtime-eval/README.md).

```bash
python3 -m venv /tmp/aether-cycle-runtime-venv
. /tmp/aether-cycle-runtime-venv/bin/activate
python -m pip install -c tools/runtime-eval/constraints.txt './tools/runtime-eval[iree]'
AETHER_IREE_TEST=1 python -m unittest discover -s tools/runtime-eval/tests -v
aether-eval doctor
aether-eval init --output /tmp/aether-cycle-scenario.json
aether-eval run /tmp/aether-cycle-scenario.json --output /tmp/aether-cycle-runtime
aether-eval replay /tmp/aether-cycle-runtime --output /tmp/aether-cycle-replay
```

**Deliverable / gate:** retain all raw samples, inputs, compiled artifacts,
environment and reports from an initial run and a replay. Repeat the experiment
three times using new output paths on the same controlled Linux x86_64 host.
Choose any p95, deadline-miss and minimum-overlap thresholds before the evaluation
that uses them; retain failed gates. Report each round's host overlap rather than
interpreting pooled latency alone. Stop performance interpretation if requested
overlap fails; stop correctness interpretation on any mismatched output. Do not
filter failing samples or claim exact timing reproduction. Shared CI timing is
not a product performance baseline.

Keep the same CPU placement for compared runs and inspect
`environment.cpu_affinity_ids` in `result.json`. This is the calling thread's
allowed logical CPU set at environment capture (`null` when unavailable).
It does not record where every invocation ran, reserve CPUs or describe quota.
Compare `environment.cpu_bandwidth` separately. On a supported Linux cgroup v2
layout it captures the tightest quota and period from the calling thread's
visible cgroups, in microseconds, or reports no visible finite cap.
An unavailable reading is not an unlimited
budget. This snapshot cannot see hidden ancestors or show actual throttling,
CPU entitlement, or how the quota was shared with other processes.

The `cpu_throttling` result gives counter changes for the CLI's leaf cgroup
over the worker call, including startup, compilation (when enabled), warmup,
and both measured phases. Use an isolated cgroup for comparisons: these
counters include other work accounted to the same cgroup and do not establish
which invocation was throttled. Zero does not rule out ancestor throttling;
unsupported or inconsistent captures are reported as unavailable.

`worker_elapsed_ns` records monotonic wall time for the full worker call,
including startup, compilation when enabled, warmup, and both measured phases.
It excludes the CLI's replay copy, counter reads, and report writing. A timeout
can include time spent terminating the worker. A run that never reaches the
worker has no measurement. This field does not separate solo and shared phase
time and cannot substitute for a provider's measured billing interval.

Compare two completed captures from the same clean checkout without rerunning
either bundle:

```bash
PYTHONPATH=tools/runtime-eval/src python -m aether_eval.compare_runs BASELINE CANDIDATE
```

Use that same source path when recording captures so the revision is recorded.
The comparison requires matching captured inputs, binaries, scenario, CPU
affinity and runtime versions. Keep failed gates visible when interpreting any
on-time count changes. Matching the recorded fields does not establish that
load, quota, or other host conditions were equivalent.

## 3. Preserve the supported boot and admission contracts

**Owner:** systems engineer. **Reviewer:** kernel maintainer.

The baseline CI already gates x86_64, RISC-V and AArch64 QEMU boots, plus admission
profiling. Changes to core, kernel or drivers must retain their existing refusal
and success markers. Do not add a new architecture to replace these gates.

```bash
cargo test --workspace --locked
make diligence-demo
make red-team
make atomic-pipeline
make qemu-ci
make qemu-blk-ci
make qemu-pcid-ci
make qemu-nopcid-ci
make qemu-smp-ci
make qemu-riscv-ci
make qemu-aarch64-ci
```

Use the targets, packages and Rust toolchain installation in
[ci.yml](../.github/workflows/ci.yml) on suitable Linux runners; install all three
guest targets before local multi-architecture boot checks. The admission profile
job pins Rust 1.88.0 and retains stack and host-latency artifacts separately.

**Deliverable / gate:** green final-revision CI for the affected contracts, with
logs tied to that revision. `cargo check` alone is not test or boot evidence.
Compare admission artifacts on an unchanged toolchain/environment before setting
a resource budget. Stop a kernel/driver merge on a missing or failed boot; no
QEMU result closes a physical hardware-isolation gate.

## 4. Obtain an independent, bounded evaluation

**Owner:** maintainer / customer discovery lead. **Reviewer:** prospective
customer's named engineer, once one agrees to participate.

Start with [DISCOVERY.md](business/DISCOVERY.md), then fill one
[evaluation record](business/EVALUATION.md). Reuse the first-contact work in
PR #340 rather than counting a draft invitation as outreach. No customer contact
or commitment is established by this backlog.

**Deliverable / gate:** one written problem, buyer's current baseline, workload,
environment, technical owner, end date and numerical acceptance thresholds agreed
before execution. An independent engineer must reproduce the selected result and
explain its relevance. Keep names, interviews, workloads and commercial terms in
private storage; publish only a permitted redacted result. Stop integration scope
growth without environment access and a named owner. If the buyer's existing
approach meets the criteria, record that outcome and reconsider the offer.

## Publication boundary for every track

Keep proprietary experiments, potential inventions, customer material and pricing
outside the public checkout; follow [the private-work boundary](PRIVATE_WORK.md).
Git ignores are an accident-prevention aid, not an
IP classification or confidentiality guarantee. Before staging, inspect the
complete diff and artifact contents; publish public maintenance and permissioned
evidence only. Do not upload private experiment results through CI artifacts,
issue bodies, screenshots or report attachments.

At the cycle review, list completed deliverables, failed gates, blocked access,
reviewers and next actions. Count a passed test as a passed test, a reproduced
evaluation as a reproduced evaluation, and collected payment only from its private
record. No valuation, research novelty or production-readiness conclusion follows
from this backlog.

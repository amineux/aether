# Aether scoreboard: measurable axes

Host tests, refusal/coverage counts and source-size measurements were refreshed
on `817c4e1131` (7 December 2026): 1044 Rust tests pass; the 100-refusal hash is
unchanged and error coverage is 153/146/7 (the generation-exhaustion revision of
17 November 2026 named `CapError::GenerationMismatch`). Commands below reproduce those checks.
Structural values are checked against the current tree by the gates below.
The unsafe budget was updated on 8 December 2026 for one additional ring-3
native memory-fault probe block; the kernel unsafe count remains 227.

Other runtime rows retain the historical `ee7e40f` baseline (#250, 24 October 2026), not a new measurement. <!-- evidence-lag: historical -->
A dated historical measurement is not evidence of the latest revision. If a
number disagrees with its command, the command wins and this file is stale.

The structural numbers (unsafe budget, API surface, Kani harness count, ISAs
in CI) are also gated: `core/tests/scoreboard.rs` recomputes them from the
tree under `cargo test --workspace` and fails if this file drifts. Run-time
numbers (test count, refused lines, coverage) have their own gates, named in
each row.

This replaces "how much better" with axes anyone can check. The **Behind**
section is part of the scoreboard, not a footnote.

## Axes

| Axis | Aether measurements (scope/date above) | Reproduce | Reference point (cited) |
| --- | --- | --- | --- |
| Named refused attack classes | **100** `result=refused` lines: 99 named single-attack lines + 1 `tenant-fuzz` line (seed `0x5AE7`, 4096 ops, 30 variants, `escapes=0 unnamed=0`). The fuzz now exercises tenant-checked `unmap` / `unmap_stream` / `unmap_for` against another tenant's pin | `cargo run -q --locked -p aether-redteam \| grep -c result=refused` | No public refusal catalogue was found for MIG, MPS or XDNA; MIG documents fault, memory and bandwidth isolation enforced in hardware [MIG][MPS][XDNA] |
| Isolation conformance kit | **15** attack classes, `aether-soft` backend: `refused=15 accepted=0` (`result=conformant`). The weak teaching stub fails with `accepted=10`, so the kit can fail | `cargo run -q --manifest-path examples/isolation-kit/Cargo.toml --release \| grep '^\[isolation-kit\] backend='` | XDNA partitions by column and MI300X by CPX/NPS mode, in silicon [XDNA][MI300X] |
| Tested isolation properties | 11 defended invariants (DILIGENCE §Security invariants, host-tested); 5 capability-tree properties (P-Revoke, P-Unrelated, P-Named, P-Unforge, P-Monotone) in 16 tests; two-world noninterference: `seeds=512 ops=172032 divergences=0`, **7/7** negative controls caught. Tests, not proofs | `cargo run --locked --release -q -p aether-redteam --example noninterference -- 512 16 \| grep -E 'worlds=\|caught=true'` and `grep -c '#\[test\]' core/src/caps_props.rs` | seL4 has machine-checked integrity and confidentiality proofs on verified AArch64 and RISC-V configurations [seL4-VC] |
| Bounded model checking | **18** Kani harnesses (arena 7, SMMU 4, caps 3, KV 3, sysnr 1). Not run in CI and not re-run for this file; `make kani` takes tens of minutes. Bounded checks, not a full proof | `grep -c '#\[kani::proof\]' proofs/src/*_proofs.rs` | Asterinas publishes a soundness analysis of its unsafe core plus Verus work [OSTD-sound]; seL4 [seL4-VC] |
| Error variants exercised vs allowlisted | **153** `*Error` variants in core/hal/drivers/kernel: **146** named in tests or demos, **7** allowlisted with a reason, and none of the 7 is a tenant refuse path waiting for a test: 4 kernel syscall errno (`SysError`, QEMU-only), 2 on the kill list (`RelocError::BadMagic` / `Truncated`), 1 dead but kept for ABI (`OpKernelError::Cap`, refused first as `NotBound`). The generation-exhaustion refusal names the existing `CapError::GenerationMismatch` and removes its stale allowlist entry; #230 named `BootFsError::NoRoom`; #222 adds the tested `CapError::RevokeTooLarge` refusal | `cargo test -q --locked -p aether-core --test error_coverage -- --nocapture \| grep variants=` | No comparable published number found in the cited projects |
| Host tests | **1044** passed, 0 failed (measured 7 December 2026 on `817c4e1131`; includes SID-at-submit edges: `SID_SUBMIT_A` / `SID_SUBMIT_B` pack chiplet 0 tile 2 and chiplet 1 tile 3 at SSID 1 on distinct STEs, the three SID clips are deterministic, SET_SID refuses a never-seen, captured-only or out-of-range SSID (`StreamAbort`) and a non-Memory or MAP-less cap (`NoMemoryCap`) without arming the latch, a refused cross-tenant or unbound SET_SID keeps the previously armed SID, the submit path refuses `SubmitSid` before `WrongStream` (a sibling SSID on the armed STE) before `CrossTenant`, `unbind_cd` returns one budget slot and clears the latch only when it drops the armed CD, FLR on an STE drops every SSID and a sibling-SSID latch while the peer tenant's STE, pin and budget stay intact, frame reservations bounded to valid managed ranges (#333); OperatorKernelHandle edges: the badge packs topology in bits 0..7 and class in bits 8..15 for all 7 bindable pairs and round-trips, a forged Tree+Curl / Tree+Harmonic badge or an unknown topology / class byte decodes to no handle, `from_cap` refuses a non-OperatorKernel cap and takes the id from the cap object, inject flags are ASYNC plus TREE_OFFLOAD (tree) or RING_RESERVE (ring) only, a derived BIND-without-SUBMIT cap or a cap naming a different handle (id, topology or class) is `NotBound` with nothing queued, the injected header carries the cap badge, local route, sender tenant, bound class and Exchange phase, a forged sender tenant is refused by the checked send, matched `admit_as` charges only its class until `QuotaExceeded`, retired thread slots recycled with generation handles (#331); SoftSFI edges: a SID range is half-open, honours its write bit and a wrapping range covers nothing, a sandbox holds at most 8 ranges and refuses a span straddling two adjacent windows, `from_iommu` keeps only that SID's pins with their write bits, the verifier ignores writes to r0, treats a loaded value or known + unknown as an unknown base and refuses an overflowing constant base, DMA refuses zero, non-word and over-u32 lengths, copies up to the window end but not one word past it, and may read but not write a read-only window, `atomic_add` wraps u32 and returns the old word, flat clip memory faults below its base and past its last word even after a verified program, misaligned physical frame frees refused (#329); OperatorInject edges: republishing a slot bumps its version and the table version without a relaunch, so the old version is `StaleVersion` and the new one admits (a stopped worker observes the table on its next start), out-of-range slots are `UnknownSlot` and the kindless slot 3 or a kind/slot mismatch is `BadArg` without bumping the table, submit refuses in the order NotRunning, `BadArg` (n = 0), `UnknownSlot`, `StaleVersion`, `Oob` with memory and the call count untouched, a read-only window admits a source but refuses a destination or a span straddling two ranges, spans that wrap the address space are `Oob` rather than a panic, saxpy / scale wrap i32 with a negative alpha and never write the source, flat clip memory honours its base and last whole word, the packed call layout writes zero padding and refuses unknown kind bytes, frame allocation scans free frames by bitmap word (#327), illegal instructions in user clones contained (#326); AETHFS01 boot-image edges: the parser refuses overlapping payloads in either directory order but admits adjacent ones, refuses a payload starting inside the directory and a payload ending past a truncated image (a cut directory is `Truncated`), seeding without `/init` is `NotFound` and seeds nothing, an 8-file image keeps directory order and seeds only `/init` and `/probe`, the packer pads to whole sectors (exact fit, one-byte spill, one byte short is `NoRoom` with the buffer untouched), zero-length files round-trip; SoftChipletSync / SoftCCT edges: an arrive refused by a full CCT (`CreditExhausted`) no longer consumes the worker slot, so the last worker can retry and still issue its package fence (bug fix), `note()` dispatches write / read / bare jobs (a read-only job waits without consuming a slot), `open()` resets event counters while CCT rows persist and a stale pending fence is not replayed, a deferred package fence is issued once and later cross-chiplet waits observe it without re-counting, out-of-range chiplets are refused by arrive / wait / expect / record without side effects, SoftCct `clear_event` keeps rows while `clear` frees slots, scope wire values 4..=255 decode to None; SparsifiedCollective edges: the harmonic threshold is strict `<` at the u32 edges (threshold 0 keeps every harmonic, `u32::MAX` keeps only `u32::MAX`), Ring+Harmonic is thresholded like Torus, `decide_header` / `from_header` agree with `bind` across all 9 topology×class pairs, a Drop still refuses a cap naming another kernel, a BIND-without-SUBMIT cap, an empty slot or a wrong-kind cap as NotBound without charging quota, a Keep runs the checked send while a Drop never touches the fabric, bank-color gate edges: Compute reports Uncolored before ForeignTenant before ForeignBank, job tenant 0 never claims an unassigned arena, only Exchange bypasses the gate (Barrier is gated like Compute), an arena is painted with the bank actually granted at alloc, an uncolored arena admits Compute only after an ownership transfer, native boot images preflighted before loading memory (#319), two-tenant blast-clip edges: the report's event count never rescues a failed axis, the SpectralCut capability gate refuses NotBound before a CrossCut placement check, a refused cross-tenant mint consumes no slot, a tenant's CPtr value names only its own table slot, unbound-SID, wrong-SID and cross-tenant SMMU refusals leave both pins resolving, failed anonymous mapping transactions rolled back (#317), FlowHodgeQuota edges: FlowClass tags past 2 refuse to decode and class bits equal the badge constants, a tree-offload topology refusal wins over an exhausted quota and charges nothing, each class exhausts its own budget without wrapping at zero, a WRITE-only FlowQuota cap with the class bit authorizes while a zero badge or wrong kind refuses, clone entry and stack validated before thread allocation (#315), user-ABI gate edges: an empty range may sit at a window's exclusive end and a wrapping `ptr + len` is refused, adjacent RISC-V/aarch64 image and grow windows never merge into one range, each grow window admits a full-window mmap but not one shifted a page, first-fit reuses an exact hole and ignores mappings outside its window, a clone stack top must be 16-byte aligned and above the window base, the page gate names the refused page base and never consults pages for wrapping or empty ranges, a refused 65-byte IPC payload keeps the prior one and a forged `len` cannot read past 64 bytes, shared-root user-thread retirement (#313), CPU-queue edges: id 0, duplicate and full-table spawns refused, empty-queue ops are no-ops while ticks still count, a slice counts down before rotating, a lone thread refills its slice without switching, broadcast wake matches the exact wait reason, `cancel_recv_if` visits and wakes only selected receive waiters (accelerator waiters untouched), rotation skips blocked slots and wraps, endpoint close cancels blocked receivers (#311), ramfs edges: a 16-byte name (leading `/` included) admits and 17 refuses, non-ASCII/NUL/separator names refused, at capacity a bad name stays BadName and a held name stays Exists before Full, refused seeds consume no fd slot, two handles on one file keep independent cursors, an empty buffer or past-EOF cursor reads 0, seeded files borrow the caller's bytes without copying, endpoint grant revocation and unauthorized-receiver cancel (#309), SoftGreenCtx pool edges: memcpy bandwidth no longer inflates when large byte counts overflow 32-bit cycle math (solo stays 1000 milli), zero SM or WQ budgets refused without charging, split/share refused on a used pool, a ghost migrate destination leaves the source binding intact, a refused memcpy does not consume a pending wave submit, attenuated endpoint caps granted across boot spaces (#306), CP fence timeline edges: refused submits consume no seq or credit, the 32-seq software cap holds above partition credits, out-of-order or never-issued retire is not ready while an already-retired seq is refused, a timed-out pred lets its successor retire, boot images isolated in separate capability spaces (#303), typed-window pin edges: non-MAP caps refused before tenant or range checks, a mismatched SID refused before any pin, same-SID overlap refused, unmap of an unmapped IOVA or with a non-MAP cap leaves the pin live, accelerator submissions backpressured until the prior result is consumed (#301), and SVA pin edges: zero-length or overflowing VA/PA and non-MAP caps refused without pinning, VA or guest-PA overlap on one SSID refused, a foreign tenant cannot bind, map or unmap on a bound SSID), and partition admission edges: tile/bank ids past the 32-bit mask refused, inclusive chiplet range, Soft HBM meter refusals leave usage unchanged and saturate instead of wrapping) | `cargo test --workspace --locked 2>&1 \| grep '^test result:' \| awk '{p+=$4; f+=$6} END {print "passed="p, "failed="f}'` | Assurance comparison is the proofs row above, not test counts |
| Architectures booted in CI | **3** ISAs in QEMU: x86_64 (5 configs: plain, virtio-blk, PCID, no-PCID, `-smp 2`), riscv64 `virt`, aarch64 `virt`; riscv64 and aarch64 read their memory map from the FDT (`[mm] fdt mmap ok`). CI and dependency audit green on verified main `8ba9469` (#333, 7 December 2026); this is a main baseline, not a result for later revisions. **0** physical boards | `grep -E 'run: make qemu' .github/workflows/ci.yml` and `gh run list --branch main --workflow ci --limit 1` | seL4 verified configurations name physical Arm and RISC-V platforms [seL4-VC]; Hubris ships on Oxide hardware [Hubris] |
| Unsafe budget | **251** `unsafe` keywords across **34** files: kernel 227, drivers 6 (`mmio.rs`, `softnpu.rs`), ring-3 user programs 18; 17 `SAFETY:` comments. `core/` is `#![forbid(unsafe_code)]`. Any change needs an edit to `unsafe-budget.txt` | `cargo test -q --locked -p aether-core --test unsafe_budget -- --nocapture \| grep budget_ok` | Asterinas confines unsafe to OSTD, about 14% of its codebase, with a published soundness analysis [Asterinas-ATC25][OSTD-sound] |
| Trusted (ring-0) code size | **56,210** lines: core 36,184 + kernel 9,843 + drivers 8,986 + boot 892 + hal 305 (source `817c4e1131`) | `find core/src drivers/src kernel/src hal/src boot -type f \( -name '*.rs' -o -name '*.S' -o -name '*.s' -o -name '*.asm' -o -name '*.ld' \) -print0 \| xargs -0 cat \| wc -l` | Asterinas puts its unsafe, trusted part in OSTD, about 14% of its codebase [Asterinas-ATC25] |
| API surface | **16** syscalls (0–15; 0–8 frozen); `IreeHalCmd` v1 = **96** bytes; `AccelDevice` = **23** methods, of which **5** have no default (`probe`, `submit`, `poll`, `map`, `name`) | `grep -cE '^pub const SYS_[A-Z_]+: u64 = [0-9]+;' core/src/sysnr.rs`, `grep 'IREE_HAL_CMD_SIZE: usize' drivers/src/ireecp.rs`, `awk '/^pub trait AccelDevice/{f=1} f&&/^}/{f=0} f' hal/src/lib.rs \| grep -cE '^    fn '` | Asterinas implements 210+ Linux syscalls [Asterinas-ATC25]; Linux IOMMUFD defines about 20 ioctls [IOMMUFD-h] |
| Determinism | Red-team stdout byte-identical across 2 runs (sha256 `38815469…058582`, full value in the `verify` line below); diligence demo (52 lines) byte-identical; two-tenant demo log byte-identical. Gated under `cargo test` by `examples/{red-team,diligence-demo}/tests/determinism.rs` | `for i in 1 2; do cargo run -q --locked -p aether-redteam \| sha256sum; done` | No comparable published number found in the cited projects |
| Real workloads end to end | **0 real models.** `two-tenant-infer` runs a tiny 5-layer i32 MLP (Wave/Relu/MatMul/Add/Max) on SoftNPU research ops for 2 tenants; outputs match a CPU reference; attacker tenant: `attacks=9 refused=9` | `cargo run --locked -q -p aether-redteam --example two_tenant_infer \| tail -n 1` | IREE, TVM and tt-metal run real models on real targets [IREE-deploy][TVM][tt-metal] |
| Hardware isolation | **0.** Soft SMMU, software NoI and software green contexts; a real device can DMA past them | `grep -n 'Not enforced in hardware' docs/DILIGENCE.md` | MIG partitions in hardware [MIG]; MI300X CPX/NPS [MI300X]; XDNA column partitions [XDNA] |

## Behind (stated plainly)

- **No proofs.** Aether has tests, a seeded fuzz, a noninterference harness and
  18 bounded Kani harnesses that CI does not run. seL4 has machine-checked
  proofs [seL4-VC]; Asterinas has a soundness analysis for its unsafe core
  [OSTD-sound]. Aether has neither.
- **No silicon.** 0 physical boards. All 3 ISAs boot only in QEMU. SMP is a
  2-hart smoke test.
- **No real models.** The only end-to-end workload is a tiny i32 MLP on
  SoftNPU research ops. IREE, TVM and tt-metal run real models [IREE-deploy][TVM][tt-metal].
- **Software SMMU / NoI.** Stream IDs, IOVA tables, NoI admission and green
  contexts are software models. MIG, MI300X and XDNA isolate in hardware
  [MIG][MI300X][XDNA]. #161 is addressed at the software API boundary by tenant-checked unmap; hardware isolation remains absent.
- **No customer contact.** No discovery interview has been recorded. The
  plan (what the harness offers an NPU runtime team, questions, yes and kill
  criteria) is [business/DISCOVERY.md](business/DISCOVERY.md).
- **No UCIe transport** and no measured interference on real memory.
- **No performance numbers.** This file makes no throughput, latency or
  silicon-schedule claims.
- **7 error variants** are allowlisted rather than exercised by a test: kernel
  errno, kill-listed parsers and one dead ABI wrapper. #230 named
  `BootFsError::NoRoom` and dropped boot tooling from the list. The needle list
  is closed; new coverage needs new refuse paths, not more tests.
  [business/ALLOWLIST.md](business/ALLOWLIST.md) explains each of the 7.

## Gated values

Checked by `core/tests/scoreboard.rs` (`cargo test -p aether-core --test scoreboard -- --nocapture`):

```text
scoreboard unsafe_total=251 unsafe_files=34
scoreboard syscalls=16 iree_hal_cmd_bytes=96
scoreboard accel_device_methods=23 accel_device_required=5
scoreboard kani_harnesses=18 ci_isas=3
```

Run-time values, re-measured by `make verify` (or `python3 scripts/verify.py`
without GNU make), which re-runs host tests, the diligence and red-team clips
and the error-coverage matrix, prints the red-team stdout sha256, and fails if
any value below disagrees with the run:

```text
verify refused=100 variants=153 named=146 allowlisted=7 redteam_sha256=388154698556aa46a16d869e61d53ad96b70132857e7b5f67bc4869052058582
```

## Sources

- [seL4-VC] https://docs.sel4.systems/projects/sel4/verified-configurations.html
- [Hubris] https://hubris.oxide.computer/reference/ · https://github.com/oxidecomputer/hubris
- [Asterinas-ATC25] https://www.usenix.org/system/files/atc25-peng-yuke.pdf
- [OSTD-sound] https://asterinas.github.io/book/ostd/soundness/index.html · https://github.com/asterinas/vostd
- [IOMMUFD-h] https://github.com/torvalds/linux/blob/master/include/uapi/linux/iommufd.h
- [MIG] https://docs.nvidia.com/datacenter/tesla/mig-user-guide/latest/introduction.html
- [MPS] https://docs.nvidia.com/deploy/mps/latest/when-to-use-mps.html
- [MI300X] https://instinct.docs.amd.com/projects/amdgpu-docs/en/latest/gpu-partitioning/mi300x/overview.html
- [XDNA] https://kernel.org/doc/html/latest/accel/amdxdna/amdnpu.html
- [IREE-deploy] https://iree.dev/guides/deployment-configurations/
- [TVM] https://tvm.apache.org/docs/arch/relax_vm.html
- [tt-metal] https://github.com/tenstorrent/tt-metal

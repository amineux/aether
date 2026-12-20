# Security model (research prototype)

Aether's isolation story is **capabilities + tenants**, not POSIX users.
This is the invariant we would defend in a design review — and the places
v0.1 is still incomplete.

## What a task can name

A task holds a `CapTable` of 32 slots. A `CPtr` is an index into *that*
table. Slot `7` in tenant A's table is unrelated to slot `7` in tenant B's
table. There is no global “handle namespace” to guess.

The kernel decodes the complete 64-bit syscall capability argument before
looking up the 16-bit slot. `SYS_SEND`, `SYS_RECV`, `SYS_MAP`, `SYS_ACCEL_SUBMIT`
and `SYS_ACCEL_WAIT` reject nonzero upper bits with `NoCap`; a value such as
`0x1_0001` cannot alias slot `1`. Width validation is followed by the existing
slot, kind and rights checks. This closes an input-validation defect, not a
claim that the alias granted a capability the caller did not already hold.
`SYS_ARENA_ALLOC` likewise rejects bank IDs larger than 255 with `Inval`, before
allocation, rather than wrapping them onto a lower bank. In-range IDs still go
through the allocator's existing bank selection rules.

Host regression tests cover high bits and valid handles. The userspace `/init`
smoke tries oversized arguments against live slots through all five syscalls
and checks the existing error channel, then continues through normal map/submit
operations. Every QEMU CI variant requires `[init] wide syscall arguments refused`.
Syscall numbers, structures and `IreeHalCmd` remain unchanged.

Each `Capability` stores:

- `kind` — Memory, Endpoint, AccelQueue, Notification, SpectralCut,
  FlowQuota, Activity, Partition, OperatorKernel
- `rights` — subset of READ/WRITE/GRANT/MAP/SUBMIT/WAIT/EXECUTE/BIND/UNIFIED
  (`UNIFIED` is never in `MEM_FULL`)
- `object` — kernel object id
- `generation` — bumped at mint; with `tenant` this is the derivation node
- `tenant` — must match the table owner at lookup
- `parent` — derivation edge (set on derive / GRANT-copy)

Production tables share a process/boot-wide atomic mint-generation allocator.
Generations run from 1 through `u32::MAX` without reuse across tables, including
separate tables for the same tenant. This keeps `(tenant, generation)` derivation
IDs distinct and preserves legitimate same-tenant KV grants. `CapTable::new`
remains const and does not reset the shared allocator. Relaxed atomics allocate
unique numbers; callers still synchronize publication and mutation of tables.

After the final generation, mint returns `GenerationMismatch` before changing
slots; derive and GRANT-copy/move propagate that refusal. Revocation frees slots
but cannot reset exhaustion. The limit is now shared by all production tables
for the process/boot lifetime, not a separate quota per table. Existing caps and
revocation remain usable. Raw CPtrs still name recyclable slots.

Cloning a table preserves its existing capabilities and their identities, so a
clone is an authority snapshot, not a new isolation domain. Future mints in the
original and clone use the shared allocator and cannot collide. Named-table
revocation still reaches only the explicitly supplied tables; this change adds
neither a global CNode registry nor a user-facing per-process cap-table syscall.

## IPC receive completion

Both `SYS_SEND` and the kernel fabric ping complete a blocked receive from the
checked endpoint FIFO, not a separate copy of the sender's input. Completion
dequeues exactly one message and copies its stored badge, flags and payload.
This keeps the queued and blocked paths consistent, including the endpoint-cap
badge fallback when the caller supplied zero, and releases the queue slot.

Only the waiter whose saved output buffer was handled becomes Ready. Other
receivers on the endpoint remain blocked until their own completion. An empty
or unauthorized dequeue does not touch the saved buffer or wake the waiter.
The current BSP-only userspace scheduler serializes selection, dequeue, copy,
saved errno and targeted wake under the interrupt-disabling World lock.

A failed copy returns the negative syscall error to that receiver instead of
success. The message is consumed, matching the immediate receive path; there is
no retry/requeue guarantee for an invalid receive buffer. Host regressions cover
FIFO/header fidelity, capacity reuse, ownership, copy failure and targeted wake.
All seven QEMU gates require the cloned-thread protocol to receive two distinct
messages around a known-window/unmapped-buffer copy fault, plus an actual kernel
blocked-delivery marker. This does not change the IPC ABI. The current boot
capability spaces are described below.

## Accelerator wait completion

Immediate and blocked `SYS_ACCEL_WAIT` paths use the same one-slot completion
consumer. A result is taken before copy and cannot satisfy another wait. An empty
slot does not call the output function, clear a saved buffer or wake a waiter.
For blocked waits, publishing the result, taking it, writing the selected output,
saving the syscall result and targeted wake run under the World lock with
interrupts disabled on the current BSP-only userspace scheduler. Other accelerator
and IPC waiters remain blocked until their own completion.

Copy faults return the actual negative syscall errno to the selected waiter,
rather than success. The completion is consumed on copy failure, matching the
immediate path. Device status/cycle fields remain completion data, not copy errno.
Cloned-thread boot checks cover valid/fault/valid waits submitted one at a time,
reject stale early returns and require increasing job sequences for valid results;
the original parent-side matmul wait then receives a later completion. All seven
QEMU gates require both the user protocol and an actual blocked-completion marker.

The single-result pipeline admits a new `SYS_ACCEL_SUBMIT` only when no job is
pending and no unread completion occupies the cache. After existing capability,
shape, address and operation validation, a busy pipeline returns `Again` before
allocating a timeline fence or calling the device. Admission and device submission
run under the World lock, preventing a competing caller or IRQ from crossing the
capacity check. A successful submit marks the job pending; a failed device submit
keeps the slot idle and retains the existing fence-timeout cleanup.

A completed but unread result is never cleared by a new submit. Consuming it,
including a copy-fault consumption, releases admission capacity. The boot regression
leaves a result unread, requires six valid submissions to return `Again`, checks
that the original result survives with the next device sequence, and retries
successfully after consumption. All seven QEMU gates require this result and a
kernel cache marker; host tests additionally cover the in-flight guard and failed
submission retry. The cache still holds one completion rather than a general
multi-job result queue. These are software checks, not new hardware isolation.

## Invariants (implemented and tested)

1. **No cross-tenant mint.** `CapTable::mint` rejects a cap whose tenant
   field is not the table owner.
2. **Monotonic derive.** Rights may only shrink. `WouldEscalate` otherwise.
3. **GRANT required to transfer.** No silent aliasing of a cap to another
   table without GRANT.
4. **Kind + rights checked on use.** `require(cptr, AccelQueue, SUBMIT)`
   fails for a Memory cap or a read-only queue cap.
5. **Isolation demo.** Tenant B does not `holds(Memory, A's arena)` and
   cannot `require` A's `CPtr` (the slot is empty in B's table).
6. **Cut bind.** `SpectralCut` requires `BIND`. Tenant B does not hold
   A's cut. Cross-cut placements are `CutError::CrossCut`.
7. **Hodge class.** `FlowQuota` badge is a class mask. Harmonic +
   `TREE_OFFLOAD` is refused even if the tenant is authorized (`deadlock`).
   An `OperatorKernel` cap binds one topology to one class; Tree+Harmonic
   / Tree+Curl refuse at bind, and inject of a different class is
   `ClassMismatch`. `SparsifiedCollective` may drop below-threshold
   harmonic before enqueue; it does not bypass Harmonic+TREE refuse.
8. **Activity + partition.** A virt accel is an `Activity` cap, not an
   ioctl. Jobs bind a `PartitionProfile` (spatial slice, credits, blast
   radius). Isolation is spatial (slices/columns) first, temporal second—QoS and blast radius are invariants.
9. **Typed spaces.** A Memory cap does not imply a unified VAS.
   `CapRights::UNIFIED` must be granted explicitly. `TypedWindow` is a
   Soft-SMMU pin stub (Exploration E); foreign-tenant windows are
   `CrossCut`. Not a CXL.mem decoder.
10. **Revoke descendants.** `derive` and GRANT-copy record a parent edge.
    `revoke(parent)` empties that lineage in the same table;
    `revoke_in(parent, others)` empties grant-children in the named
    tables too. A lineage larger than the 64-node walk bound returns
    `RevokeTooLarge` before any slot changes. Unrelated caps stay.
    See [bounded revocation](CAP_REVOCATION.md) for the named-table limits.

This is a research-prototype capability machine (Helios / M3 / Barrelfish /
Twizzler-shaped names, seL4-inspired CPtrs). It does **not** claim
seL4-level proofs. Formal caps are not a calendar item.

Host tests in `core/src/caps.rs`, `core/src/caps_props.rs`,
`core/src/demo.rs`, and `core/src/blast.rs` lock the statements below.
The blast-radius diligence clip serial-prints `[blast]` after CrossCut
and wrong-SID refuse. The SID-at-submit clip serial-prints `[sid]` after
two-tenant SET_SID, refuse-until-armed, and per-tenant SID budget
(`core/src/sid.rs`). Host1x is inspiration only — not a Tegra driver
and not hardware-grade isolation. The software SID budget (4 Bound CDs
per tenant) plus the `inject_wrong_sid` / `SubmitSid` host tests are
the isolation we can unit-test today; they are not a silicon SID
allocator or a Host1x fault-injection campaign.

SoftCmdFirewall (`drivers/src/firewall.rs`) copies the Soft-CP
command image into a kernel-owned arena **before** opcode / reloc /
SID / addr-cap validate, then enqueues the copy. That is Host1x's
copy-then-validate lesson: a client that mutates the buffer in the
validate window cannot sneak a rewritten stream. It is **integrity
of the command stream only** — not confidential GPU, not HBM
encryption, not GPU-CC HMAC (optional later), and not NVIDIA SEC2.
Serial: `[firewall]`.

SoftChipletSync (`core/src/chipsync.rs`) is a software fence-domain
model (scoped timelines + SoftCCT last-writer elision). It is **not**
a coherence protocol, not UCIe, not a Vulkan / ROCm product, and not
hardware-grade isolation across chiplets.

SoftGreenCtx (`core/src/greenctx.rs`) is a software SM/WQ partition
on Soft-CP. CUDA Green Contexts / DetShare are inspiration only. It
is **not** HW MIG, not a BAR firewall, and not silicon SM isolation.
Host tests measure memcpy-like interference; they are not FLOPs.

SoftSFI (`core/src/softsfi.rs`) is a toy Soft-CP bytecode sandbox
(GPU-AToLL-shaped SFI). Every modeled load/store/dma/`atomic_add`
proves `base+bound` in the SID-allowed range. `atomic_add` is a
sequential toy RMW, not a coherent hardware atomic. It is **not** an
NVVM pipeline and **not** “safe multi-tenant kernels.” Tensor copies
are **not** in the modeled ISA. Heap/alloc is a **named** opcode
that is refused (`SfiError::Unmodeled`) — not a bump allocator.
Skip-verify fault injection still traps on the SID window and does
not cross-read. Software only. Sell clip: `[softsfi] heap=refused`.

PASID / SVA (`core/src/sva.rs`, `IommuMap::bind_mm` / `map_va` /
`unmap_va`) binds a process mm to a Soft-SMMU SSID so Soft-CP DMA
uses that process VA. Host unmap invalidates the SSID ATC. Unmap is
tenant-checked (Memory+MAP cap; another tenant's pin is
`MapError::CrossTenant` and stays mapped; issue #161). Skipping
invalidate is a stale translate. Linux SVA / PASID inspiration. It
is **not** ARM SVA, **not** PCIe PASID/PRI, **not** CUDA UVA, and
**not** zero-copy SVA without invalidate. No new syscall.

Stream-qualified SVA unmap selects the pin on the requested full SID before
checking its owning tenant. Two process contexts may use the same VA; a pin
inserted earlier on another SID must not shadow the requested mapping. Normal
unmap invalidates only the selected SID's ATC; the explicit keep-ATC fault path
selects the same pin but preserves its stale translation until invalidation.
Other streams' mappings and cached translations remain live. CrossTenant and
WrongStream refusals remain unchanged when no matching stream pin exists.
The stream-less unmap API is unchanged. These are software-table checks, not
hardware PASID isolation or per-root retirement.

OperatorInject (`core/src/opinject.rs`) is a Soft-CP resident worker
plus a versioned function table (`memcpy` / `saxpy`, hot-add `scale`).
GPUOS / Mirage MPK are inspiration only. It is **not** NVRTC, CUDA, a
vendor compiler, or a full LLM compiler. SID-at-submit and
SoftCmdFirewall copy-then-validate still gate every call. Serial:
`[opinject]`.

The host sell-path `make red-team` (`examples/red-team`) prints one
line per named attack (`[redteam] attack=… result=refused`) by calling
those same clips. It does not add isolation. Closer: not confidential
GPU, not HW MIG, Soft SMMU is software.

## CDT properties (host tests, not a proof)

Aether stores a parent pointer (`CdtNode` = table owner + mint
generation). The tests in `core/src/caps_props.rs` are property /
exhaustive cases on that pointer. They are **not** a proof, **not** a
syscall, and **not** a reason to schedule a formal cap kernel.

| Id | Statement |
| --- | --- |
| **P-Revoke** | mint → derive (optional GRANT-copy) → `revoke_in(root, named tables)` empties descendants in those tables |
| **P-Unrelated** | a cap outside that lineage stays live |
| **P-Named** | GRANT-copy across tables is collected only if the dest table is passed to `revoke_in`; `revoke` alone leaves the foreign child live |
| **P-Unforge** | `mint` rejects a foreign tenant; a `CPtr` is a slot in *one* table |
| **P-Monotone** | derive / GRANT may only shrink rights; GRANT is required |

`revoke_in` walks tables the caller names. A GRANT-child in a table
that was not passed survives — that is `P-Named`, not a missing global
walk. No `SYS_REVOKE`. Syscall numbers 0–8 stay frozen.

## What we do *not* yet enforce

These are marked so a security review does not assume them:

| Gap | Risk | Roadmap |
| --- | --- | --- |
| Init is kernel-mode | A buggy demo can touch any PA | Ring-3 / U-mode / EL0 + user page tables — **landed** on x86, RISC-V, and aarch64: `/init` is user; send/recv/map/accel `require()` the CPtr. Kernel `run_boot_demo` is still a trusted self-check. |
| Send path in the kernel demo does not re-walk the sender CPtr on every fabric.send | A kernel-internal caller could pass a raw EndpointId | `SYS_SEND` is the user send path and always `require`s WRITE |
| No hardware SMMU | A real device DMA can ignore Soft SMMU | Soft SMMU walks STE→CD→S1/S2, hardens SSID/CD, aborts until Bound, ATS-invalidates a software ATC, allocates non-identity IOVA, refuses maps/binds without Memory+MAP, and (Soft-CP / IreeShapedCp) refuses DMA until SET_SID is armed for that submit; `TypedWindow` is a software pin stub; hardware SMMU still needs partner silicon |
| User revoke is endpoint-only | SYS_CAP_REVOKE retains Endpoint+GRANT and reclaims descendants across the two boot spaces; blocked receives losing READ return NoCap | Memory/accelerator revocation and task lifetime cleanup remain open |
| `revoke` is not a global CNode walk | A GRANT-child in a table the caller did not pass to `revoke_in` survives | Explicit named-table walk; not a seL4 MDB |
| Identity islands on kernel CR3 | Bulk 4 GiB identity is unmapped. Remaining supervisor islands: low 2 MiB (SIPI / mailbox / trampoline), virtio-blk window, APIC MMIO. SoftNPU is Soft SMMU + HH. User CR3 has no identity (KPTI subset). `USER_MMAP_BASE` is user-only, not an identity island | Meltdown-complete trampoline unmap; POSIX MM |
| COW is one 4 KiB page | `/init` + `/probe` share one RO template until a write fault; `SYS_CLONE` shares the broken page | `fork`-shaped aspace clone |
| `SYS_MMAP` is a 64 KiB anon window | First-fit 4 KiB USER pages at `0x02C0_0000` (after virtio-blk); no file / no `MAP_SHARED` / no `munmap` | POSIX `mmap` / file-backed / `MAP_SHARED` |
| `SYS_UNMAP` names only tracked `SYS_MAP` pins | Number 5 and `(vaddr, len)` are unchanged. World retains exact IOVA starts and Memory+MAP authority in a bounded `MAX_MAPS` table; each live pin can be removed independently. Boot pins are separate. `len` is ignored and `SYS_MMAP` pages are not individually unmapped | Per-task authority/revocation and finer CPU-page unmapping remain open |
| SoftSFI tensor / heap | A kernel that used those ops would bypass the toy sandbox | Named refuse: `SfiError::Unmodeled` (`SoftOp::Tensor`, `SoftOp::Heap`). `atomic_add` is SID-proved (in-range accept, cross-tenant `Oob`) but is a sequential toy RMW, not full SFI. Heap is refused, not a modeled bump allocator. Not a GPU-AToLL port. Hardware SMMU / real SFI still need partner silicon |
| No crypto / measured boot | Out of scope for v0.1 | — |

## Multi-tenant weights / KV

The intended story:

- Tenant A's weights live in an arena minted to A.
- The NPU queue receives a **derived** Memory cap (READ, maybe not GRANT).
- Tenant B never receives a cap to that object. Knowing the physical
  address (if it leaked) is not enough once a hardware IOMMU is present.
  v0.1 has Soft SMMU (software STE→CD→S1/S2 walk + ATS invalidate).
  That is **policy complete and software-mechanism present**; a real
  device can still ignore it. Hardware SMMU needs partner silicon.

Ring-3 is live; each user *task* has its own PML4 with USER only on its
2 MiB ELF window (the other user window is unmapped). `SYS_CLONE`
threads share that PML4 — they are not a second isolation domain.
CR4.SMEP/SMAP are on. The map API refuses a pin without a Memory cap, allocates a
non-identity IOVA per stream, and refuses wrong-stream / cross-tenant
unmap. `SYS_UNMAP` (number 5, same arguments) returns that result:
`-NoCap` for a root without a registered capability table or when World has no tracked syscall pins, `-Fault` for an unknown or
interior address, or a pin owned by a different address-space root, or a refused/missing device
pin, and `0` when the caller's named tracked pin was dropped. Authority is removed only after device unmap succeeds; refusal
preserves the other entries. Map reserves tracking capacity before pinning, and
a failed map leaves that capacity available for retry. The table has `MAX_MAPS`
slots; the software IOMMU's own limit includes boot pins and may be reached first.
Map/unmap and tracking updates run under the World lock. `len` is ignored and CPU
user mappings are retained: this is not `munmap` of `SYS_MMAP` pages. The stored
capability snapshots remain part of the single shared kernel World. Each syscall
pin is tagged with the trusted caller's address-space root at map time and can be
unmapped only from that root. SYS_CLONE siblings share the root and pin authority;
separate roots cannot consume each other's recorded unmap authority even within
the same tenant.

### Boot capability spaces

World stores separate capability tables for the two current boot images. Trusted
boot code binds /init's loaded root once; on x86 it also binds /probe's loaded
root to a fresh table containing just a private Endpoint READ|WRITE cap (no
GRANT). Both images remain in tenant 1. CPtr 0 names different endpoints in the
two tables; a CPtr is never a global object id. All capability syscalls select
the table using the scheduler's trusted current root. Zero, unbound and unknown
roots have no bootstrap fallback and return NoCap before touching user buffers.
Blocked IPC delivery uses the saved waiter's root to select its table owner.

/probe has no queue or memory cap, and cannot inherit /init's caps by guessing
slots. SYS_ARENA_ALLOC remains an explicit init-only boot policy until an
allocator-cap ABI exists. SYS_UNMAP uses the registered root and recorded per-pin
authority; a foreign/missing pin returns Fault when pins exist, NoCap when the
set is empty. SYS_CLONE siblings share their root's actual table, not snapshots.
Kernel-internal ping sends remain trusted through the bootstrap table.

Host tests exercise table selection, same-tenant slot separation, grant limits,
shared-root visibility and refused rebinding. The five x86 QEMU gates require
/probe's private endpoint round-trip (including badge and payload), plus refusal
of absent endpoint, queue, memory and allocator authority and invalid unmap.
All three architecture demos still exercise /init and cloned-thread IPC, DMA
unmap and accelerator completion. This is a bounded two-image boot registry,
not dynamic cap-space creation, separate-tenant scheduling,
memory/accelerator revocation or hardware isolation. Roots cannot be rebound.
SYS_CAP_GRANT (12) copies only endpoint READ/WRITE rights between these registered
spaces under the World lock. It resolves a full-width target TID with bounds and
live-user checks, requires the source Endpoint+GRANT, and retains the source.
It refuses same-space targets, GRANT propagation, memory/queue sharing, empty or
out-of-width rights and escalation. A full target returns Again without changing
either table; other refusals return NoCap. The receiving CPtr is returned to the
grantor and must be learned out of band. The x86 boot demo reserves /probe slot 1:
after /init grants WRITE, /probe's read and onward-grant attempts still fail,
then it sends the distinct payload back to /init. All seven boot gates require
invalid-target/authority refusals; the five x86 gates also require this cross-root
message. Host regressions cover attenuation, parent/badge identity, refused
non-endpoints/GRANT, full-width rights, root validation and full-table atomicity.
SYS_CAP_REVOKE (13) requires the caller's Endpoint+GRANT and removes descendants
across both registered tables while retaining the selected root capability.
The bounded core walk plans the complete lineage before mutation; a refusal
changes no slots and triggers no waiter cancellation. Freed slots can be
regranted with fresh generations. Unrelated capabilities, even on the same
endpoint object, are outside that lineage.

Revocation and receive cancellation run in one interrupt-disabled World critical
section on the BSP-only userspace scheduler. A blocked receive remains valid if
its root still holds any Endpoint+READ on its saved endpoint. Otherwise its saved
output pointer is discarded, saved errno becomes NoCap, and that receiver becomes
Ready. No FIFO entry is dequeued or copied; previously sent messages remain for
an authorized receiver. Accelerator waiters are untouched. Blocked delivery also
rechecks READ authority. Slot reuse cannot resurrect a canceled receive.

The five x86 gates require actual blocked-read cancellation, an untouched output
buffer, regrant into the freed slot, continued private IPC and a distinct message
after revocation. All seven gates require revoke authority/flags refusals and
retained source authority. Host tests cover exact-bound reclamation, oversized
atomic refusal, root aliases, selective cancellation and FIFO preservation.
This remains endpoint-only revocation over two boot tables: no memory/accelerator
revocation, dynamic process registry or task lifetime cleanup.

SYS_EP_CLOSE (14) additionally requires the fabric endpoint's owner to match the
calling table. It preflights this before deleting the root and descendants in
both boot tables, then closes the object under the same World lock. Every blocked
receive on that object returns NoCap, even if an independent READ cap remains.
No user copy or FIFO dequeue occurs. Checked fabric receive refuses Closed before
pop, including for an empty queue, and checks ownership before revealing closure.
This prevents a stale alias from blocking after teardown. Pending data is retained
for trusted diagnostics until slot reuse; fresh endpoints get fresh IDs, so old
object IDs cannot reach the new endpoint. Other endpoints/accelerator waiters stay
valid. The five x86 gates require real blocked close cancellation with an untouched
buffer and surviving private IPC; all seven require close refusal and invalidated
source handles. Root/cap/owner preflight and slot-reuse behavior are host-tested.
This is not task reaping or memory/DMA teardown.

SYS_EXIT still shuts down the guest. SYS_THREAD_EXIT (15) retires a user clone
only while another live thread shares its root and a ready successor exists.
The policy checks queue liveness and trusted roots before mutation; kernel or
other-root threads do not satisfy the sibling requirement. The retired queue
entry cannot be scheduled or woken. Its saved user buffer and root lookup are
cleared. Its old TID remains invalid and its kernel stack is not overwritten
until a later SYS_CLONE user entry: the retirement trap itself still uses it.

The fixed eight-slot BSP scheduler now uses generation-tagged u32 TIDs, exported
as zero-extended u64 handles. A reused slot adds eight to its previous handle;
lookup checks the complete installed identity before exposing a root or writing
saved completion state. A stale/high-bit handle cannot alias the new occupant.
Overflow leaves that slot quarantined rather than repeating a handle. First-use
and boot IDs remain unchanged. The queue stores full handles, not slot indices.

Only used entries whose root was cleared by successful shared-root retirement
are candidates. Unused slots are preferred. Recycling occurs in the IRQ-masked
BSP SYS_CLONE path after a new user trap has entered on the survivor's stack;
the exact guard also excludes the current slot, malformed/overflowing frame
bounds and overlap between that active frame and the retired kernel stack. The
new frame replaces saved registers and the retired stack is reset at installation.
Do not invoke this path before trap return or generalize it to AP userspace,
NMI scheduling or arbitrary kernel-side allocation: those need a stronger lifetime
protocol. Current APs run only kernel code. No architecture return assembly changed.

Shared caps, pages and DMA remain live for the sibling. No automatic endpoint
close, last-root teardown or process cleanup is performed. The last root thread
returns Again and remains running. This change recycles thread slots/stacks; it
does not add join/status retrieval or free shared address spaces.

All seven QEMU gates retain the original exit/fault and IPC/DMA/accelerator gates,
and additionally require twelve sequential clone/retire cycles with distinct TIDs,
last-root refusal after each cycle, and another native illegal-instruction fault
after slot reuse. This exceeds the table capacity. Host tests exercise exact
handle matching, generation/overlap/wrap guards and repeated CpuQueue retirement
with stale wake refusal. Root-reuse cleanup remains required before process roots
can be recycled.
Ordinary user memory faults can now retire a clone through the same shared-root
policy (status 257): x86 user #PF after COW repair fails, RISC-V synchronous
instruction/load/store page faults, and AArch64 lower-EL instruction/data aborts
with translation/permission FSCs. Saved privilege must identify userspace. x86
reserved-bit and unsupported syndrome bits, RISC-V access faults/interrupts and
Arm same-EL/external/alignment aborts remain excluded. Both x86 #PF IDTs use
interrupt gates to preserve the IRQ-masked BSP retirement contract. Kernel and
last-root faults gain no new recovery path. Shared pages/caps/DMA remain live;
there is no root recycling, process cleanup or general availability guarantee.

All seven boot gates additionally require three real user clones to fault on
read, write and instruction fetch of an address without user permission, after
slot reuse. Each must disappear from the same-root liveness count while the
parent stays alive; subsequent IPC/DMA/accelerator and existing COW gates remain
required. Host tests exhaustively check saved privilege, cause/class and syndrome
refusals using the exact predicates compiled into the trap handlers.

Treat isolation as “the cap tables + Soft SMMU + task-local
USER leaves do the right thing” — which is the part we can unit-test
and boot-test today — not “the hardware cannot cheat.” The kernel
is linked at `0xffffffff80400000` and may run at a 16/32 MiB slide
after PIE `.rela.dyn` apply; the unused HH alias is unmapped. The
trampoline identity 4 GiB is torn down on the **kernel** CR3 except
SIPI / mailbox / trampoline / virtio-blk / APIC islands. SoftNPU
DMA is Soft SMMU + HH (`KernelDma`).
User CR3 maps only the
ELF window plus a 4 KiB supervisor trampoline — a forged low kernel
pointer is not present there. That is a KPTI subset, not
Meltdown-complete (trampoline pages remain mapped). PCID tags
KPTI `mov cr3` when CPUID advertises it so the switch is not a
full TLB flush; stock `qemu64` often falls back to a full flush.
PCID is not a speculation barrier. A documented **COW subset**
maps one shared 4 KiB USER page (`0x0280_0000`) read-only in
`/init` and `/probe`; a write fault copies the frame on that
aspace only. That is not `fork` and not POSIX `mmap`. RISC-V /
aarch64 do not map it. SoftNPU DMA still uses kernel CR3.

## Covert channels

Scheduler timing, DRAM bank contention, and NPU occupancy are classic
side channels. v0.1 does not mitigate them. A production AI-chip OS would
need cache coloring / bank partitioning and probably a deterministic
wave scheduler for high-assurance tenants.

### AArch64 user trap register preservation

EL0 return restores IP0/IP1 (`x16`/`x17`) only after selecting the destination
kernel stack. Reusing `x16` for that selection after restoring user registers
would corrupt a live EL0 value across SVC or timer preemption. The AArch64 QEMU
gate requires sentinel values to survive repeated `SYS_YIELD` calls, alongside
the cloned-thread DMA unmap check. This is a register-preservation regression,
not a complete scheduler or trap-handler proof.

### Clone mapping preflight

`SYS_CLONE` validates its initial entry byte and 16-byte stack landing area in
its caller's trusted root before allocating a TID. Both must be USER mappings;
the stack must also be writable. Range-valid foreign image windows and missing
or read-only stack pages return Fault without changing the task table. This
uses the same page walker as user copies. It does not enforce execute permission
or instruction alignment, validate future stack growth, or replace fault handling.
Host tests exercise the actual shared gate and short-circuit behavior. Every
QEMU boot gate requires repeated foreign-window refusals followed by successful
shared-root clones, demonstrating that refused requests preserve TID capacity.

### Anonymous mapping failure rollback

The IRQ-masked `SYS_MMAP` transaction journals each changed leaf/parent PTE and
every new data/table frame. A refusal restores writes in reverse order, invalidates
the target translations, then returns the frames. On x86 without PCID the user
root is inactive during updates and its next CR3 load flushes translations; PCID
roots are explicitly invalidated. RISC-V/AArch64 use their existing full TLB
barriers. APs remain kernel-only, so this is not a multi-CPU user TLB shootdown.

The journal is allocation-free and bounded for the 16-page grow-window maximum.
Capacity exhaustion refuses before an unrecorded allocation/write. Postconditions
check every new page for USER+RW, a 4 KiB leaf, and no kernel-root USER mapping
before commit. Successful pages retain their frames; syscall 5 still unpins DMA
rather than freeing these CPU mappings.

Host regressions cover reverse restoration, invalidation-before-free ordering,
allocation/write limits, allocation failure and ownership transfer on commit.
All seven QEMU gates require a real boot-time selfcheck that injects a second-data-
frame allocation failure after a mapped prefix and collides with a pre-existing
leaf. Each failure must preserve both page-table observations and allocator usage;
the collision fixture is rolled back as well before userspace starts. This is
software/QEMU evidence, not hardware isolation or general address-space teardown.

### Static boot ELF preflight

Before reserving frames, zeroing the image window or copying any load segment,
the boot loader binds `e_machine` to the running CPU architecture. It requires
the entry byte to belong to file-backed bytes of an executable PT_LOAD, refuses
overlapping nonempty memory spans (including BSS tails), and verifies that every
load remains in the assigned user window. Program-header table arithmetic and
segment address arithmetic are checked before indexing, including hostile
near-u64-limit offsets. Malformed images return existing ELF error classes.

The shared parser/preflight is exercised by host regressions; all seven QEMU
gates require successful preflight of the real native boot image(s) and the
existing complete user protocols. These checks validate static image structure,
not instruction contents, authenticity or a secure-boot signature. Executable
segment flags gate the initial entry only: user image mappings still have their
existing coarse permissions, so this does not claim W^X or NX enforcement.
ET_DYN/relocations, dynamic linking and address-space teardown remain unsupported.

### Private address-space construction rollback

The three boot address-space constructors stage their complete owned-table set
before building: four pages on x86, two on RISC-V/AArch64. Any allocation failure
frees exactly the allocated prefix; a later missing-parent refusal frees the full
set. Construction writes only new, unpublished frames. Borrowed kernel tables,
image memory and x86 trampoline frames are never recursively freed. Ownership
transfers on success, and x86 PCID registration occurs only after that transfer.
No TLB shootdown is needed for roots that have never been installed or registered.

Host regressions exercise each allocation failure, late validation refusal and
ownership transfer through the exact shared helper. Every QEMU boot gate also
requires real allocator fault injection at every native construction stage,
successful private construction/cleanup, and a restored allocator frame count.
RISC-V/AArch64 additionally require the real missing-parent refusal to restore
that count. Test roots are never installed or registered; existing boot protocols
then exercise the normal public constructor.

This helper covers private page-table allocation failure. Destruction of active
address spaces and shared-root resource teardown remain unsupported. The boot-image loader
separately manages reservations and copy ordering, as described below. Existing
SMP/PCID limitations remain.

### Boot-image reservation and preparation failures

ELF preflight is followed by an exclusive, bounded reservation of the complete
image window under the frame-allocator lock. Every page must be managed and free;
an occupied page, memory-map hole, clipped range or malformed bound refuses before
changing any bitmap bit. This prevents the loader from overwriting an existing
allocation and keeps page-table preparation out of the image's physical window.

Only after address-space preparation succeeds does the loader zero/copy the image
and commit its reservation. Preparation refusal drops the reservation guard and
returns all claimed pages; it never invokes the image-copy callback. Existing
private-table rollback handles partial table allocations independently. Successful
loads retain the image reservation and root as before. The bitmap geometry is
fixed throughout boot, and held image pages must not be freed by other code.

Host tests exercise the exact reservation helper and the actual frame allocator/
guard, including occupied/unmanaged refusals, allocator exclusion during preparation,
rollback, copy ordering and commit. Each QEMU boot gate requires an injected
preparation refusal through the real loader before its normal image load and an
unchanged allocator frame count. The subsequent existing boot protocols validate
successful loading. The guest refusal injects a None result at preparation, while
the separate native constructor selfcheck exercises actual frame-allocation failures.
This does not implement destruction of active address spaces or retired threads.

### Shared-root illegal-instruction containment

Native trap handlers can retire a user clone that executes an illegal instruction
through the existing shared-root thread retirement path: x86 ring-3 #UD (vector 6),
RISC-V U-mode illegal instruction (scause 2, SPP clear), or AArch64 EL0t unknown
instruction class (EC 0). AArch32 modes, interrupt causes, other exception classes
and kernel-origin faults are excluded. The saved privilege metadata is checked
before retirement; a live same-root sibling and ready successor are still required.

The faulting TID is invalidated and its stack is retained through trap return;
later-trap reuse follows the shared-root rules above. Its user-buffer/root lookup
is cleared; shared capabilities, mappings and DMA remain with the sibling root.
Diagnostic retirement status is 256; there is no join/status retrieval API. An
unrecoverable or last-root fault retains the previous architecture behavior.
This is not general process fault isolation, active-root teardown or a join API.

Host regressions exercise the exact native privilege/syndrome predicates. Every
QEMU gate requires a clone to execute UD2, a zero RISC-V instruction, or AArch64
UDF and never resume after it. The parent must continue, observe no live sibling
from the retired slot, then create the normal long-lived clone and complete the
existing IPC, DMA and accelerator protocols. One new unsafe block in /init exists
only to emit these intentional faulting instructions; the budget records it.

### Bounded physical frame reservations

The kernel frame allocator reserves only managed pages intersecting a nonempty
half-open byte range. Empty/reversed ranges are no-ops; clipping to the pool
precedes page indexing, so out-of-pool spans and `u64::MAX` endpoints cannot
cause an unbounded scan or wrap an address cursor. Repeated reservations retain
existing allocations and accounting. `drivers/tests/kernel_frame.rs` exercises
the actual allocator against a byte-intersection oracle at ordinary and high
physical addresses. This does not add frame ownership checks to `free`, runtime
address-space teardown, or address-space root reuse.

### Initial private page-table ownership

Each boot-root constructor now records its freshly allocated private tables
before returning the root or registering an x86 PCID. The bounded record holds
eight roots with up to 32 private frames each, initially populated with the
constructor tables (x86: four; RISC-V/AArch64: two).
It accepts only complete, distinct aligned frame sets containing their root;
unknown/duplicate roots, cross-root overlap and exhausted metadata refuse
without changing earlier records. A record refusal after native table building
returns every new private frame, in reverse order, before publication.

Copied kernel/image/trampoline pointers are borrowed and are never inferred as
owned tables. The record has no removal or root-reuse API. It is deliberately
incomplete: shared capabilities,
DMA pins and TLB/PCID lifetime still need ownership and quiescence protocols
before last-root teardown can be implemented. No active address space is freed.
Host tests exercise the exact registry/build path; all seven boot gates require
initial ownership records and native metadata-refusal rollback selfchecks.


Anonymous mmap commits append the transaction's exact newly allocated data and
table frames to that root's record before clearing the undo journal. Unknown
roots refuse before allocation. Duplicate/unaligned/overlapping frames or a full
record refuse atomically; the retained journal restores PTEs, invalidates the
root, then returns frames, with no ownership prefix published. Metadata refusal
returns Again. The 32-frame per-root bound covers the current 16-page mmap
window plus initial tables and new anonymous page tables. No frame is reclaimed
from an active root, and this remains a prerequisite rather than teardown.

Native boot selfchecks inject metadata refusal after real page-table writes and
check mappings, allocator usage and persistent record length remain unchanged.
All seven boot gates also require a real successful mmap ownership commit and
retain the existing COW/IPC/DMA/user-fault probes. Host regressions exercise the
actual journal and record together for successful transfer and failed commit.

### Transactional x86 COW ownership

Boot COW setup journals both root mappings together. New private page tables are
recorded in one atomic two-root transfer; the shared template stays globally held
by COW_TEMPLATE and is borrowed by both roots. Huge/occupied leaves refuse instead
of being overwritten. A construction/metadata refusal restores both roots and
invalidates both contexts before freeing new tables and the uncommitted template;
live ownership records and COW globals stay unchanged.

A write fault on the recorded read-only template copies into a journal-owned
private page, updates the leaf and records the frame before commit. Metadata
refusal restores and invalidates the read-only leaf before freeing the new page.
Unknown roots and non-template leaves refuse. BSP IRQ masking covers publication.
The five x86 boot gates require real setup/copy refusal selfchecks preserving
PTEs, allocator usage and record counts, followed by successful private-table and
copy ownership, plus existing sibling-template/COW and IPC/DMA/user-fault gates.
Host tests exercise the actual journal and ledger for two-root atomicity and free
ordering. No unsafe code is added.

This is the existing x86 boot-template subset, not general fork or COW on all
three ISAs. Shared-resource retirement, capabilities, DMA and TLB/PCID
quiescence still need protocols before last-root teardown; no
active root or committed private frame is reclaimed.

### Retained boot-image ownership

The loader holds its exclusive allocator reservation while constructing the
private root. The exact aligned image span (up to 2 MiB) and initial private
tables enter one root record before PCID registration, image copy or root return.
A metadata refusal leaves the ledger unchanged, returns new tables through the
existing constructor rollback and drops the image guard without copying bytes.
Successful copy commits the bitmap claim while the span remains queryable in
the root record; 512 image pages do not consume the 32-entry private-frame bound.

Image spans cannot overlap one another or any recorded private table/data frame.
Later initial-table, mmap and COW transfers also reject aliases into any image
span, including another root's image; adjacent spans are permitted. All seven
QEMU gates require the native proof of exact init/probe image-span ownership.
Host tests cover malformed/overlapping spans, capacity refusal, later aliases
and actual allocator/build/record/copy ordering. This tracks exclusive boot
reservations only, not shared image references or runtime unload. The ledger
still has no removal API; capabilities, DMA, shared COW-template retirement and
TLB/PCID quiescence must be settled before any last-root reclamation.

### Shared COW-template root references

The x86 boot-COW ledger now owns the single shared template separately from
root-private frames and records the exact referencing roots. Setup accepts its
private mapping tables, shared owner and one/two root references in one metadata
transaction. Refusal leaves all live records unchanged so the existing page
journal can undo both mappings before freeing the uncommitted template/tables.

A private-copy fault requires that root's template reference and a matching
read-only PTE. After PTE replacement/invalidation, one metadata commit owns the
new data frame and detaches only the faulting root. Capacity/alias/stale-root or
wrong-template refusal retains the reference and journal rollback restores the
read-only leaf. Repeated detach cannot append another frame or underflow a
count: counts derive from root membership, not an independently updated counter.
SYS_CLONE threads sharing a root do not add address-space references.

Template frames cannot become initial/private/mmap/COW-copy frames or fall
inside an image span, even after every root has copied away. The global owner
retains the allocation with zero references; no free, root removal, reattachment
or reuse API is added. Native setup/copy refusal snapshots include reference
state. All five x86 boot gates require exact initial references and post-copy
detachment while the sibling remains read-only. Host regressions exercise the
actual ledger and journal together. This remains one boot template, not general
fork, shared-image lifetime or all-ISA COW. Capability/DMA retirement and hardware
quiescence are still required before last-root/shared-page reclamation.

### DMA pin retirement waits for the software queue

SoftNPU unmap now refuses with Busy until submitted, completed and driver-consumed
queue indices agree. Doorbell/IRQ flags alone are insufficient: taking a job can
clear the doorbell before its DMA has completed. This conservatively holds every
pin while any queue work remains, including unrelated pins, and makes no mapping
or per-root authority change on refusal. DmaPins keeps its stored authority so a
correct caller can retry after completion consumption. SYS_UNMAP translates Busy
to Again; exact-root/start and tenant/capability checks still apply.

A host regression reproduced successful unmap immediately after a valid matrix
job submission before this fix. The corrected path retains the pin, completes
the calculation, refuses again before polling, then permits unmap after poll.
Additional tests cover taken-but-incomplete work with clear notification flags,
multiple jobs, failed execution, and direct driver calls. This is serialization
of the synchronous software device, not hardware IOMMU/ATS invalidation, DMA
engine shutdown or last-root teardown. Boot pins and physical pages are not
released automatically; capability/DMA lifetime and hardware quiescence still
need an explicit root-retirement protocol.

The Rust host `PathABar` enforces the same queue-idle unmap guard on its distinct
SID. A regression reproduced successful unmap with two matrix jobs queued; the
guard now preserves their mapping through the final consumed completion. Tests
also check fault-result consumption, foreign-tenant refusal after retirement,
and a refused submission leaving the queue idle for a fresh map/unmap. Busy is
checked before authority, as on SoftNPU; idle calls retain their normal authority
errors. Public IOMMU-table fault injection can bypass this adapter guard. This is
host-model serialization, not a PCI guest driver, optional C-device validation,
per-root teardown or physical DMA-engine shutdown.

### Unread completion backpressure

The software MMIO ring budgets submitted minus driver-consumed work, rather than
submitted minus device-completed work. An unread used entry continues to own its
slot. Before this fix, eight jobs serviced without polling allowed a ninth
submission to overwrite a result before delivery. Full-ring refusal now changes
neither the BAR nor SoftNPU's completed-fence state. Consuming one result admits
exactly one new submission; queued descriptors and unread results retain order
when the physical ring slot is reused.

Host regressions exercise successful/error completion preservation, mixed queued
and completed occupancy, repeated refusal/retry, and the actual driver plus DMA
pin table. Pins remain held until all results are consumed, including work
admitted after a single slot is released. No unsafe, wire-layout change, kernel
root/page reclamation or hardware DMA-quiescence protocol is added.

### Software queue counter rollover

The Rust MMIO queue advances all four u32 cursors with wrapping addition. Empty
checks use cursor equality; doorbell/IRQ clearing uses equality of the next
wrapped cursor and producer cursor. This avoids debug overflow panics and the
optimized-build stall where a high consumer cursor was mistaken for an empty
queue after the producer wrapped to zero. Polling tests actual producer/consumer
equality even without an IRQ flag, so wrapped used=0 cannot hide unread work.

A seeded boundary regression failed before the fix in both debug (overflow) and
release (wrapped avail job lost). Three regressions verify continued operation,
full-ring refusal without BAR mutation, exactly-one-slot reuse per consumed
completion, FIFO delivery, error completions, and polling without notification.
They exercise the actual Rust queue near u32::MAX without billions of warmup
jobs. Existing golden wire/trace and pin-retirement gates remain. This does not
add a hardware DMA-quiescence or root-reclamation protocol, validate arbitrary
corrupted cursor states, or change the optional C QEMU-device implementation.

### Optional kernel heap bounds

The optional 64 KiB kernel bump heap normalizes alignment to at least 16 bytes,
then refuses non-power-of-two alignment, rounding overflow and out-of-capacity
requests without changing its cursor. A regression using the actual allocator
reproduced debug overflow and optimized-build accounting loss for an extreme
invalid alignment. Host coverage checks refusal/retry, payload canaries,
alignment padding, disjoint returned ranges and exact-capacity exhaustion.
The heap still has no free; `init` is a whole-heap reset and callers must not
retain live allocations across it. This is internal allocator correctness,
not per-root reclamation or a demonstrated userspace exploit.

### Frame initialization clips before rounding

The bitmap allocator discards empty/reversed intersections before rounding a
region's start. A fragment near u64::MAX outside the managed bitmap cannot wrap
into low RAM and release reserved holes. If the initial lowest address cannot
round up to a representable 4 KiB boundary, initialization leaves an empty pool.
The actual-allocator host regression reproduced both a debug rounding panic and
an optimized allocation of a reserved low hole before this fix; it also checks
a highest complete frame, partial tails, malformed region entries and recovery.
This guards the internal initialization API. Boot map parsers still enforce
their existing identity-window limits; no high-physical-memory support,
physical-hardware validation or root reclamation is claimed.

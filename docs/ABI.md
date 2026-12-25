# Host ABI (PJRT / IREE HAL shaped)

The kernel stays a **submission shim + resource solver**. Compilers own
the ISA, graph IR, and fusion. Aether does not grow an in-kernel ML
intermediate representation.

The host-facing nouns match a PJRT / IREE HAL sketch:

| Object | Aether type | Role |
| --- | --- | --- |
| Device | `abi::Device` / `Activity` | A compute unit on the fabric, not an ioctl node |
| MemorySpace | `space::MemorySpace` | `HOST`, `DEVICE_HBM`, `TILE_SRAM`, `CXL_REGION`, `SCRATCH`, `STREAMING` |
| TypedWindow | `window::TypedWindow` | `{ base, len, kind: Hbm\|CxlMemStub\|Dram, sid }` — Soft SMMU pin stub; not CXL.mem silicon |
| Buffer | `abi::Buffer` | Bound to one space + a `(place, local)` address |
| Executable | `abi::Executable` | Opaque `isa_blob_id`; kernel does not parse it |
| Event | `abi::Event` | Research noun over existing fences: a `FenceId` on a partition timeline, or SoftChipletSync chiplet/package scope. Not `GetPjRtApi`, not XLA. |

## What the kernel will do

- Admit a job against a **partition** (spatial slice, credits, blast radius).
- Order submit → wait → complete on a CP-shaped timeline seq.
  Timeout outcomes are retained for the most recent 32 retirements. When a
  timeout leaves that history, waits at or below its sequence return
  `FenceNotReady`, including old successes in that prefix. They never infer
  success from a forgotten failure. Keep returned `Fence` records for permanent
  outcomes. Successful older waits remain available above that cutoff; credits,
  retirement order and dependency submission use the watermark as before.
  Sequence IDs never wrap: `u64::MAX - 1` is the last issuable ID and
  `next_seq() == u64::MAX` denotes exhaustion. Further submissions return
  `FenceNotReady` without changing credits or predecessors; already-issued
  fences can still complete or time out. Zero remains the no-fence sentinel.
  `timeout` is a software overlay (releases a credit; not a device
  IRQ). `AccelJobDesc.fence_id` / `CpCmd` stay a `u64` seq.
- Move Memory caps and pin local places.
- Account Hodge flow class and SpectralCut placement.
- Bind an `OperatorKernelHandle` (collective topology × Hodge class)
  as a cap. No new syscall; host / kernel-internal API only.
- Tag Soft-CP DMA / collective submit with that class
  (`AccelJobDesc.flow`, software enum). SoftNoI may refuse Curl when
  reserved ring capacity is gone. Not a vendor header.
- Sparsify that handle (or a FlowClass header) by dropping harmonic
  energy strictly below an integer milli threshold before inject.
  Hodge refuse is unchanged. No new syscall.

## What the kernel will not do

- Lower, fuse, or canonicalize a tensor graph.
- Invent a CUDA stream or a default unified virtual address space.
- Treat UCIe / EMIB / CXL as a programming model. Those are transports;
  the programming model is activities, places, and fences.
  [`TypedWindow`](../core/src/window.rs) (`CxlMemStub`) is an exploration
  stub for typed fabric memory, **not** a CXL.mem programming model.

A runtime (IREE, XLA/PJRT, a vendor compiler) compiles to the tile ISA,
then submits `AccelJobDesc` records through an `Activity` endpoint.
`Wave` in v0.1 is a software stand-in for one compiled dispatch, not a
fusion pass.

## Host crate (`aether-pjrt`)

`core/src/abi.rs` names the nouns. The working host session is
`host/aether-pjrt`: a `std` workspace crate that creates a device,
allocates typed buffer places, pins them through Soft SMMU, submits
matmul/wave, and waits on an event/fence. Event create / record / wait
on the host shim lower onto that same timeline (chiplet or package
scope where SoftChipletSync already exists). The IREE/PJRT contract
packs frozen `IreeHalCmd` and submits through IreeShapedCp. SoftNPU
is an extra host backend; `make qemu` stays path B. Not Soft-CP, not
a fake vendor runtime. Not `GetPjRtApi`, not XLA.

`examples/accel-client` is a second tiny host client of that same
96-byte image (doorbell sketch). It is not a PJRT plugin and not a
MicroPerceptron port. `host/aether-mp-shim` is a MicroPerceptron-shaped
thin consumer of the same image (inspiration name only; secondary to
`aether-pjrt`; research sketch). A full port stays later and optional.

That crate (`aether-pjrt`) is the **partner compiler contract** sketched against public
PJRT / IREE HAL vocabulary. It is not a PJRT plugin, not an IREE HAL
driver, and not a partnership claim. See [HOST.md](HOST.md). The
call fill-in is [DESIGN_WIN.md](DESIGN_WIN.md).

## Syscall numbers (frozen 0–10; 11 additive)

Ring-3 / U-mode uses the same numbers on every arch. x86_64 is the
System V / Linux register convention: `rax` = number, `rdi,rsi,rdx` =
args, `rcx`/`r11` clobbered by `syscall`. Negative `rax` is `-SysError`.
RISC-V U-mode uses the Linux RISC-V convention: `a7` = number,
`a0,a1,a2` = args, return in `a0` (negative is `-SysError`). Entry is
`ecall`; the kernel returns with `sret`. aarch64 EL0 uses the Linux
AArch64 convention: `x8` = number, `x0,x1,x2` = args, return in `x0`.
Entry is `svc #0`; the kernel returns with `eret`.

| nr | Name | Notes |
| --- | --- | --- |
| 0 | `debug_print(ptr,len)` | User pointer, max 256 bytes |
| 1 | `yield()` | Reschedule |
| 2 | `send(ep_cptr, msg_ptr)` | `require(Endpoint, WRITE)` then fabric.send |
| 3 | `recv(ep_cptr, msg_out)` | `require(Endpoint, READ)`; blocks if empty |
| 4 | `map(mem_cptr, vaddr, flags)` | `require(Memory, MAP)`; USER bit on 2 MiB |
| 5 | `unmap(vaddr, len)` | Same number and `(vaddr, len)` args. Drops only the exact caller-root-owned `map` Soft-SMMU pin, using its stored Memory+MAP authority. Returns `0`, `-NoCap` if no tracked pins remain, `-Again` while submitted or unconsumed SoftNPU queue work prevents retirement, or `-Fault` for a missing/refused pin. Refusal preserves the pin for retry. `len` is ignored. Not `munmap` of `SYS_MMAP` pages. |
| 6 | `accel_submit(queue_cptr, job_ptr)` | `require(AccelQueue, SUBMIT)` |
| 7 | `accel_wait(queue_cptr, cpl_out)` | `require(AccelQueue, WAIT)`; blocks |
| 8 | `arena_alloc(size, flags, bank)` | Mints a Memory cap |
| 9 | `exit(status)` | x86 `isa-debug-exit`; RISC-V sifive_test; aarch64 Angel SYS_EXIT (additive; 0–8 unchanged) |
| 10 | `clone(entry, stack, flags)` | User thread on the caller's PML4 / satp / TTBR0. `flags` must be 0. Returns child tid. Child starts at `entry` with arg0 = tid and `rsp`/`sp` = `stack`. Additive; 0–9 unchanged. |
| 11 | `mmap(addr, len, flags)` | Anonymous grow. `flags` must be 0. `addr` 0 = first free page in the grow window; nonzero must be page-aligned and in that window. Returns VA. Additive; 0–10 unchanged. |
| 12 | `cap_grant(src_cptr, target_tid, rights)` | Copy endpoint READ/WRITE rights to a live user's different registered cap space. Requires Endpoint+GRANT and attenuation; nonzero rights must contain only READ (1) and/or WRITE (2). Returns destination CPtr; source retained. Other authority/targets refused with `-NoCap`, full destination with `-Again`. Additive; 0–11 unchanged. |
| 13 | `cap_revoke(src_cptr, flags, reserved)` | Requires Endpoint+GRANT. Revoke descendants across registered boot cap spaces, retaining the source. Both trailing args must be 0. Returns 0; `-Inval` for reserved args, `-NoCap` for refused authority. Blocked receives losing READ return `-NoCap`; queued messages are retained. Additive; 0–12 unchanged. |
| 14 | `ep_close(src_cptr, flags, reserved)` | Requires Endpoint+GRANT and endpoint ownership. Deletes the source and descendants across boot cap spaces and closes the fabric object. Trailing args must be 0. Returns 0, `-Inval` for reserved args, `-NoCap` for refused authority. All blocked receives on the closed object return `-NoCap`. Additive; 0–13 unchanged. |
| 15 | `thread_exit(status, flags, reserved)` | Shared-root user-thread retirement. Trailing args must be 0. Success never resumes the caller. `-Inval` for reserved args; `-Again` unless a live sibling shares the root and a ready successor exists. Old TID invalidated; slot reuse deferred to a later user trap with a fresh generation; shared objects retained. Status is diagnostic only, without a join API. Additive; 0–14 unchanged. |

`SYS_MMAP` failure is atomic for page-table edits and frame ownership: a failed
multi-page request restores its original PTEs and releases every newly allocated
data/table frame. Data-frame exhaustion returns `-Again`; a failed page-table
allocation, mapping collision or failed postcondition returns `-Fault`, preserving
the existing error classes. Existing pages are preserved. The bounded undo
journal covers the current 16-page maximum; no ABI numbers or layouts change.
This is allocation rollback, not `munmap`, demand paging or address-space reaping.

`SYS_CAP_GRANT` is a bounded endpoint-copy operation between the current boot
spaces. The full-width target TID is checked for a live user thread and resolved
to its trusted scheduler root; no root or tenant is supplied by userspace.
Cloned threads identify their shared cap space; same-space grants are refused.
The destination learns its returned slot through an agreed out-of-band protocol
(the boot demo reserves /probe slot 1). This is not a receive-notification or a
new address-space constructor. GRANT propagation, move, zero/unknown/high rights,
memory and accelerator caps are refused. Copies preserve the badge and record a
derivation edge. SYS_CAP_REVOKE reclaims descendant slots; there is no general
memory/accelerator revocation or task cleanup. Generation exhaustion
fails closed as NoCap.

SYS_CAP_REVOKE requires the caller's Endpoint+GRANT capability and preserves its
identity and rights, permitting regrant after revocation. It uses the bounded
named-table walk across the current boot registry; a refused walk changes no
slot or waiter. Under the World lock on the BSP-only userspace scheduler, a
blocked receive is canceled if its root no longer holds any READ capability on
its saved endpoint. Its output pointer is cleared, its saved return becomes
-NoCap and only then it becomes Ready. No user copy or FIFO dequeue occurs.
Other READ authority, private endpoints and accelerator waiters remain valid.
This is object-based receive authority, not a promise to retain a particular
CPtr generation for a blocked syscall. Regranting a reclaimed slot cannot revive
a canceled receive. Sent messages remain queued for an authorized receiver.

SYS_EP_CLOSE differs from retaining-root revocation: the selected root is deleted.
Ownership is checked before the bounded lineage walk; refused preflight/walk
changes neither capabilities nor fabric. Close and receive cancellation run
under World lock. Every waiter on the closed object is canceled, including one
with an independent READ lineage; output pointers are discarded without copy.
Other endpoints and accelerator waiters remain valid. Future checked receives on
the closed fabric ID return Closed rather than WouldBlock, so a surviving stale
alias cannot block forever (World maps this fabric refusal to Inval). Queued
messages remain for trusted diagnostics until the slot is reused; they are not
sent to canceled receivers. Fabric IDs are never reused, even when a closed slot
is allocated again. Raw CPtrs remain recyclable slot indexes, not versioned handles.
This does not implement thread exit, root recycling or general object destruction.

SYS_THREAD_EXIT retires only the caller's CPU queue entry and clears its saved
user-buffer pointer/root lookup. It switches to a ready successor through the
existing trap-frame path. The old TID remains invalid and its kernel stack stays
untouched through that trap's return. On a later IRQ-masked BSP SYS_CLONE entry,
an unused slot is preferred; otherwise a retired slot may be reset only when it
is not the current slot and its stack does not overlap the active trap frame.
The low three TID bits identify the eight-entry slot table; reuse increments the
u32 generation by eight. Lookup compares the complete zero-extended handle, so
an old TID or a high-bit alias cannot name the new occupant. Generation overflow
refuses reuse instead of wrapping. Boot TIDs and first-use handles are unchanged.
Retired IDs cannot be grant destinations. Shared capabilities, page tables, user
memory and DMA pins remain owned by the live sibling root. The last live thread
of a root is refused with Again, even if another root or kernel thread is runnable.
A blocked live sibling counts for root lifetime, but a ready successor is still
required. Clone still returns Again when every slot is live or no retired slot
is eligible. This is bounded thread-slot recycling, without a join/status API or
address-space teardown. SYS_EXIT (9) still shuts down the guest.

A user clone's native illegal-instruction trap can use the same shared-root
retirement path (diagnostic status 256). It never resumes the faulting caller;
the old TID is invalidated and stack reuse follows the same later-trap rules; shared resources stay with live siblings.
Saved user-mode #UD / scause 2 / AArch64 EC 0 remain eligible. Ordinary user
memory faults also use this path (diagnostic status 257): x86 #PF with U/S set
and only P/W/U/I-D syndrome bits, RISC-V synchronous instruction/load/store
page faults (12/13/15), and AArch64 lower-EL instruction/data aborts (EC 0x20/0x24)
with translation/permission FSCs. x86 COW repair is attempted first; both normal
and KPTI #PF gates mask IRQs during retirement. Kernel-origin faults, x86
reserved-bit/unsupported syndromes, RISC-V access faults, Arm external/alignment
aborts, other exceptions and last-root faults keep their prior behavior. This adds no
syscall, join API, active-root teardown or general fault isolation guarantee.

`SYS_CLONE` is a **documented subset**, not Linux `clone` and not
`fork`: no new address space, no TLS, no files, no `CLONE_*` flags.
`entry` and `stack` must sit in the same known user window (16-byte
aligned stack). Before allocating a TID, the kernel checks the entry byte is
USER-mapped in the caller's actual root and the 16 bytes below stack-top are
USER-mapped and writable. Missing/readonly mappings return `-Fault` without
consuming a TID. A numerically valid foreign image window is insufficient.
This initial landing check does not validate execute permission, instruction
alignment, the entire future stack, or later accesses. `SYS_EXIT` is still
guest-wide (isa-debug-exit / sifive_test), so the child must not call it.
A clone shares its caller's capability space. `/probe` remains a second ELF
with its own root and capability table — that is not this syscall.

No new syscall for COW. The kernel maps one shared 4 KiB USER page
at `USER_COW_BASE` (`0x0280_0000`) read-only into x86 `/init` and
`/probe`. A write fault allocates a private copy on that aspace.
`user_range_known` accepts the page so a later copy helper can name
it; `SYS_CLONE` entry/stack must still sit in an ELF window.
Numbers **0–10 stay frozen**. RISC-V / aarch64 do not map the VA.

`SYS_MMAP` is a **documented subset**, not POSIX `mmap`: no file,
no `MAP_SHARED`, no `PROT_*` / `MAP_*` bits, no `munmap` of
individual pages (`SYS_UNMAP` does not unmap `SYS_MMAP` pages; those
pages are not DMA-pinned). `SYS_UNMAP` does return the Soft-SMMU pin
result on the existing negative `SysError` channel (number and args
unchanged; a miss is not a silent success). The kernel allocates
4 KiB frames and maps them USER+RW in the caller's PML4 / satp /
TTBR0. `addr` 0 is first-fit in a fixed grow window
(`USER_MMAP_BASE` `0x02C0_0000` on x86, after virtio-blk;
`USER_RV_MMAP_BASE` / `USER_AA_MMAP_BASE` after the ELF window).
64 KiB cap. SoftNPU stays on kernel CR3. Soft SMMU is unchanged
(these pages are not DMA-pinned). `SYS_CLONE` siblings share the
grown region; `/probe` has its own PML4 and does not. Numbers
**0–10 stay frozen**.

User blobs: `UserIpcMsg`, `UserAccelJob`, `UserCompletion` in
`core/src/sysnr.rs`. `/init` is granted CPtr 0 (endpoint) and CPtr 1
(accel queue) before the ring-3 drop.

`UserAccelJob` has no `dtype` field (wire unchanged). Ring-3 `/init`
submits I32. Additive `DType` values on `AccelJobDesc` / `CpCmd` /
`AccelJobWire` / `IreeHalCmd`: `I32=0`, `F16=1`, `F32=2`. `IreeHalCmd`
stores IREE `iree_hal_element_type_t` (`INT_32` / `FLOAT_16` /
`FLOAT_32`), not the Aether `DType` byte. Documented in
[ACCEL.md](ACCEL.md). Do not reshape `UserAccelJob` without a version
bump there.

## Boot ramfs (kernel-internal)

The ELF loader opens `/init` (and optional `/probe`) from an
in-kernel ramfs (`core/src/ramfs.rs`: `seed` / `open` / `read`).
Boot seeds those names from an x86 virtio-blk AETHFS01 image when
a drive is present, otherwise from the embedded ELF blobs. This is
**not** a user syscall: numbers **0–10 stay frozen**; `SYS_MMAP` (11) and
`SYS_CAP_GRANT` (12), `SYS_CAP_REVOKE` (13), and `SYS_EP_CLOSE` (14) and `SYS_THREAD_EXIT` (15) are additive slots. No `SYS_OPEN` / `SYS_READ`.
SoftNPU stays the in-kernel BAR.

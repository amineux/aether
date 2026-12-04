//! OperatorInject: Soft-CP resident worker + versioned operator table.
//!
//! [GPUOS][gpuos] / [Mirage MPK][mirage] inspiration: one resident worker
//! stays up; the host publishes operator slots (a versioned function table);
//! a new fused op **hot-adds** without relaunch. Own bytecode / IR only —
//! **not** NVRTC, **not** CUDA, **not** a full LLM compiler, **not** NVIDIA.
//! Distinct from [`crate::opkernel::OperatorKernelHandle`] (Hodge collective
//! inject).
//!
//! Built-in slots: [`InjectKind::Memcpy`] and [`InjectKind::Saxpy`]. The
//! third slot ([`InjectKind::Scale`]) is unpublished until
//! [`OperatorInject::hot_add_scale`]. SID windows still gate every submit
//! ([`crate::softsfi::SidSandbox`]).
//!
//! [gpuos]: https://github.com/XpuOS
//! [mirage]: https://github.com/mirage-project/mirage
//!
//! Mirage's persistent kernel (MPK) fuses tensor ops into a resident GPU
//! kernel so a new fused graph does not relaunch CUDA. GPUOS / XpuOS is the
//! resident-service shape: a live worker that receives host-published work.
//! This crate copies **neither** — a software table + loop on Soft-CP.

use crate::iommu::StreamId;
use crate::softsfi::{SidSandbox, WORD};
use crate::types::{ChipletId, TileId};

/// Software cap on the function table. Not a hardware I-cache.
pub const MAX_OP_SLOTS: usize = 4;
/// Packed call image. Own IR, not NVVM / PTX.
pub const OP_CALL_SIZE: usize = 32;
/// Canonical memcpy / saxpy / scale length (I32 words). Compact kernel clip.
pub const DEMO_WORDS: u32 = 4;

/// Soft-CP-shaped SSID (ssid = 1). Same family as SoftSFI, not blast ssid 0.
pub const OPINJECT_SID: u32 = StreamId::accel(ChipletId(0), TileId(2), 1).0;
/// Toy clip window (src at 0, dst at 16). Kernel self-check stays off a big stack.
pub const OPINJECT_BASE: u64 = 0x00;
pub const OPINJECT_SPAN: u64 = 0x20;
pub const OPINJECT_DST: u64 = 0x10;

pub const SLOT_MEMCPY: u8 = 0;
pub const SLOT_SAXPY: u8 = 1;
/// Unpublished until [`OperatorInject::hot_add_scale`].
pub const SLOT_SCALE: u8 = 2;

/// Injectable operator. Own ISA — not a CUDA kernel and not SoftNPU `AccelOp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InjectKind {
    /// `dst[i] = src[i]` (word copy).
    Memcpy = 0,
    /// `dst[i] = alpha * src[i] + dst[i]` (SAXPY).
    Saxpy = 1,
    /// `dst[i] = alpha * src[i]`. Hot-added third; unpublished at seed.
    Scale = 2,
}

impl InjectKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Memcpy),
            1 => Some(Self::Saxpy),
            2 => Some(Self::Scale),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Memcpy => "memcpy",
            Self::Saxpy => "saxpy",
            Self::Scale => "scale",
        }
    }

    pub const fn slot(self) -> u8 {
        self as u8
    }
}

/// One versioned function-table entry. Host publishes; the resident worker
/// looks up by slot + version. Not an ELF, not NVRTC cubin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpSlot {
    pub kind: InjectKind,
    pub version: u32,
    pub published: bool,
}

impl OpSlot {
    pub const fn empty() -> Self {
        Self {
            kind: InjectKind::Memcpy,
            version: 0,
            published: false,
        }
    }
}

/// Versioned operator table the resident worker dispatches through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpTable {
    slots: [OpSlot; MAX_OP_SLOTS],
    pub table_version: u32,
}

impl Default for OpTable {
    fn default() -> Self {
        Self::new()
    }
}

impl OpTable {
    pub const fn new() -> Self {
        Self {
            slots: [OpSlot::empty(); MAX_OP_SLOTS],
            table_version: 0,
        }
    }

    pub fn get(self, slot: u8) -> Option<OpSlot> {
        let i = slot as usize;
        if i >= MAX_OP_SLOTS {
            return None;
        }
        let s = self.slots[i];
        if s.published {
            Some(s)
        } else {
            None
        }
    }

    /// Publish or replace a slot. Bumps `table_version`. Does **not**
    /// relaunch the worker — that is the hot-add contract.
    pub fn publish(&mut self, slot: u8, kind: InjectKind) -> Result<u32, InjectError> {
        let i = slot as usize;
        if i >= MAX_OP_SLOTS {
            return Err(InjectError::UnknownSlot);
        }
        if kind.slot() != slot {
            return Err(InjectError::BadArg);
        }
        let prev = self.slots[i];
        self.slots[i] = OpSlot {
            kind,
            version: prev.version.saturating_add(1).max(1),
            published: true,
        };
        self.table_version = self.table_version.saturating_add(1);
        Ok(self.slots[i].version)
    }
}

/// One resident worker. `epoch` / `launches` increment only on
/// [`ResidentWorker::start`], never on a table publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResidentWorker {
    pub epoch: u32,
    pub launches: u32,
    pub running: bool,
    pub table_seen: u32,
    pub calls: u32,
}

impl Default for ResidentWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl ResidentWorker {
    pub const fn new() -> Self {
        Self {
            epoch: 0,
            launches: 0,
            running: false,
            table_seen: 0,
            calls: 0,
        }
    }

    pub fn start(&mut self) -> Result<(), InjectError> {
        if self.running {
            return Err(InjectError::Busy);
        }
        self.epoch = self.epoch.saturating_add(1);
        self.launches = self.launches.saturating_add(1);
        self.running = true;
        Ok(())
    }

    pub fn stop(&mut self) {
        self.running = false;
    }

    /// Observe a newer table. Not a relaunch.
    pub fn observe(&mut self, table: &OpTable) {
        self.table_seen = table.table_version;
    }
}

/// Packed 32-byte call. Layout is the toy contract, not NVVM.
///
/// ```text
///  0     slot u8
///  1     kind u8
///  2..4  pad
///  4..8  version u32
///  8..12 n u32          (I32 words)
/// 12..16 alpha i32      (saxpy / scale)
/// 16..24 src u64        (IOVA / sandbox linear)
/// 24..32 dst u64
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpCall {
    pub slot: u8,
    pub kind: InjectKind,
    pub version: u32,
    pub n: u32,
    pub alpha: i32,
    pub src: u64,
    pub dst: u64,
}

impl OpCall {
    pub const fn new(
        slot: u8,
        kind: InjectKind,
        version: u32,
        n: u32,
        alpha: i32,
        src: u64,
        dst: u64,
    ) -> Self {
        Self {
            slot,
            kind,
            version,
            n,
            alpha,
            src,
            dst,
        }
    }

    pub fn memcpy(version: u32, n: u32, src: u64, dst: u64) -> Self {
        Self::new(SLOT_MEMCPY, InjectKind::Memcpy, version, n, 0, src, dst)
    }

    pub fn saxpy(version: u32, n: u32, alpha: i32, src: u64, dst: u64) -> Self {
        Self::new(SLOT_SAXPY, InjectKind::Saxpy, version, n, alpha, src, dst)
    }

    pub fn scale(version: u32, n: u32, alpha: i32, src: u64, dst: u64) -> Self {
        Self::new(SLOT_SCALE, InjectKind::Scale, version, n, alpha, src, dst)
    }

    pub fn to_le_bytes(self) -> [u8; OP_CALL_SIZE] {
        let mut b = [0u8; OP_CALL_SIZE];
        b[0] = self.slot;
        b[1] = self.kind as u8;
        b[4..8].copy_from_slice(&self.version.to_le_bytes());
        b[8..12].copy_from_slice(&self.n.to_le_bytes());
        b[12..16].copy_from_slice(&self.alpha.to_le_bytes());
        b[16..24].copy_from_slice(&self.src.to_le_bytes());
        b[24..32].copy_from_slice(&self.dst.to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: [u8; OP_CALL_SIZE]) -> Result<Self, InjectError> {
        let kind = InjectKind::from_u8(b[1]).ok_or(InjectError::BadArg)?;
        if b[0] != kind.slot() {
            return Err(InjectError::BadArg);
        }
        Ok(Self {
            slot: b[0],
            kind,
            version: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            n: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            alpha: i32::from_le_bytes(b[12..16].try_into().unwrap()),
            src: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            dst: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectError {
    /// Worker is not in the resident loop.
    NotRunning,
    /// `start` while already running. Hot-add must not take this path.
    Busy,
    /// Slot empty, out of range, or kind/slot mismatch.
    UnknownSlot,
    /// Call version does not match the published slot.
    StaleVersion,
    /// Src/dst span escapes the SID window.
    Oob,
    /// n = 0, overflow, or malformed bytecode.
    BadArg,
}

impl InjectError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotRunning => "NotRunning",
            Self::Busy => "Busy",
            Self::UnknownSlot => "UnknownSlot",
            Self::StaleVersion => "StaleVersion",
            Self::Oob => "Oob",
            Self::BadArg => "BadArg",
        }
    }
}

/// Word-addressed backing. Soft-CP maps IOVA → PA before this trait.
pub trait OpMem {
    fn load_i32(&self, addr: u64) -> Result<i32, InjectError>;
    fn store_i32(&mut self, addr: u64, val: i32) -> Result<(), InjectError>;
}

/// Flat host / kernel clip memory. Addresses are sandbox linear, not IOVA.
pub struct FlatOpMem<'a> {
    pub base: u64,
    pub bytes: &'a mut [u8],
}

impl OpMem for FlatOpMem<'_> {
    fn load_i32(&self, addr: u64) -> Result<i32, InjectError> {
        let off = addr.checked_sub(self.base).ok_or(InjectError::Oob)? as usize;
        if off
            .checked_add(4)
            .map(|e| e > self.bytes.len())
            .unwrap_or(true)
        {
            return Err(InjectError::Oob);
        }
        let mut b = [0u8; 4];
        b.copy_from_slice(&self.bytes[off..off + 4]);
        Ok(i32::from_le_bytes(b))
    }

    fn store_i32(&mut self, addr: u64, val: i32) -> Result<(), InjectError> {
        let off = addr.checked_sub(self.base).ok_or(InjectError::Oob)? as usize;
        if off
            .checked_add(4)
            .map(|e| e > self.bytes.len())
            .unwrap_or(true)
        {
            return Err(InjectError::Oob);
        }
        self.bytes[off..off + 4].copy_from_slice(&val.to_le_bytes());
        Ok(())
    }
}

/// Resident worker + versioned table. One of these lives on Soft-CP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperatorInject {
    pub table: OpTable,
    pub worker: ResidentWorker,
}

impl Default for OperatorInject {
    fn default() -> Self {
        Self::new()
    }
}

impl OperatorInject {
    pub const fn new() -> Self {
        Self {
            table: OpTable::new(),
            worker: ResidentWorker::new(),
        }
    }

    /// Canonical Soft-CP seed: one resident loop, memcpy + saxpy published.
    pub fn with_resident_memcpy_saxpy() -> Self {
        let mut s = Self::new();
        let _ = s.start();
        let _ = s.publish(SLOT_MEMCPY, InjectKind::Memcpy);
        let _ = s.publish(SLOT_SAXPY, InjectKind::Saxpy);
        s
    }

    pub fn start(&mut self) -> Result<(), InjectError> {
        self.worker.start()?;
        self.worker.observe(&self.table);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.worker.stop();
    }

    pub const fn running(&self) -> bool {
        self.worker.running
    }

    pub const fn epoch(&self) -> u32 {
        self.worker.epoch
    }

    pub const fn launches(&self) -> u32 {
        self.worker.launches
    }

    pub fn slot_version(&self, slot: u8) -> Option<u32> {
        self.table.get(slot).map(|s| s.version)
    }

    pub fn publish(&mut self, slot: u8, kind: InjectKind) -> Result<u32, InjectError> {
        let v = self.table.publish(slot, kind)?;
        if self.worker.running {
            self.worker.observe(&self.table);
        }
        Ok(v)
    }

    /// Hot-add the third op. Worker epoch / launches must not change.
    pub fn hot_add_scale(&mut self) -> Result<u32, InjectError> {
        if !self.worker.running {
            return Err(InjectError::NotRunning);
        }
        self.publish(SLOT_SCALE, InjectKind::Scale)
    }

    /// SID-gated dispatch through the resident worker. Copy-then-validate of
    /// the packed [`OpCall`] belongs on the Soft-CP host (SoftCmdFirewall).
    pub fn submit(
        &mut self,
        call: &OpCall,
        sandbox: &SidSandbox,
        mem: &mut impl OpMem,
    ) -> Result<(), InjectError> {
        if !self.worker.running {
            return Err(InjectError::NotRunning);
        }
        if call.n == 0 {
            return Err(InjectError::BadArg);
        }
        let slot = self.table.get(call.slot).ok_or(InjectError::UnknownSlot)?;
        if slot.kind != call.kind {
            return Err(InjectError::UnknownSlot);
        }
        if slot.version != call.version {
            return Err(InjectError::StaleVersion);
        }
        let bytes = (call.n as u64).saturating_mul(WORD as u64);
        prove_span(sandbox, call.src, bytes, false)?;
        prove_span(sandbox, call.dst, bytes, true)?;
        run_op(call, mem)?;
        self.worker.calls = self.worker.calls.saturating_add(1);
        self.worker.observe(&self.table);
        Ok(())
    }
}

fn prove_span(sandbox: &SidSandbox, base: u64, bytes: u64, write: bool) -> Result<(), InjectError> {
    if bytes == 0 {
        return Err(InjectError::BadArg);
    }
    let end = base.checked_add(bytes).ok_or(InjectError::Oob)?;
    if sandbox.covers(base, end, write) {
        Ok(())
    } else {
        Err(InjectError::Oob)
    }
}

fn run_op(call: &OpCall, mem: &mut impl OpMem) -> Result<(), InjectError> {
    for i in 0..call.n {
        let off = (i as u64).saturating_mul(WORD as u64);
        let src = call.src.checked_add(off).ok_or(InjectError::Oob)?;
        let dst = call.dst.checked_add(off).ok_or(InjectError::Oob)?;
        let x = mem.load_i32(src)?;
        let y = match call.kind {
            InjectKind::Memcpy => x,
            InjectKind::Saxpy => {
                let old = mem.load_i32(dst)?;
                call.alpha.wrapping_mul(x).wrapping_add(old)
            }
            InjectKind::Scale => call.alpha.wrapping_mul(x),
        };
        mem.store_i32(dst, y)?;
    }
    Ok(())
}

fn toy_sandbox() -> SidSandbox {
    use crate::softsfi::SidRange;
    let mut s = SidSandbox::new(StreamId::from_raw(OPINJECT_SID));
    let _ = s.push(SidRange::new(OPINJECT_BASE, OPINJECT_SPAN, true));
    s
}

/// Host-identical clip. Kernel prints `[opinject] …`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpInjectReport {
    pub memcpy_ok: bool,
    pub saxpy_ok: bool,
    pub scale_refused_before: bool,
    pub hot_add_no_relaunch: bool,
    pub scale_ok: bool,
    pub sid_oob: bool,
}

impl OpInjectReport {
    pub fn all_ok(&self) -> bool {
        self.memcpy_ok
            && self.saxpy_ok
            && self.scale_refused_before
            && self.hot_add_no_relaunch
            && self.scale_ok
            && self.sid_oob
    }
}

fn read_i32(bytes: &[u8], off: usize) -> i32 {
    let mut b = [0u8; 4];
    if off + 4 <= bytes.len() {
        b.copy_from_slice(&bytes[off..off + 4]);
    }
    i32::from_le_bytes(b)
}

/// Resident memcpy + saxpy, hot-add scale without relaunch, SID OOB refuse.
#[inline(never)]
pub fn run_opinject_demo() -> OpInjectReport {
    let mut bytes = [0u8; OPINJECT_SPAN as usize];
    for i in 0..DEMO_WORDS {
        let off = (i as usize) * 4;
        bytes[off..off + 4].copy_from_slice(&(i as i32 + 1).to_le_bytes());
    }

    let sandbox = toy_sandbox();
    let mut inj = OperatorInject::with_resident_memcpy_saxpy();
    let epoch0 = inj.epoch();
    let launches0 = inj.launches();

    let mv = inj.slot_version(SLOT_MEMCPY).unwrap_or(0);
    let sv = inj.slot_version(SLOT_SAXPY).unwrap_or(0);
    {
        let mut mem = FlatOpMem {
            base: OPINJECT_BASE,
            bytes: &mut bytes,
        };
        let memcpy_ok = inj
            .submit(
                &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_DST),
                &sandbox,
                &mut mem,
            )
            .is_ok();
        let memcpy_ok = memcpy_ok
            && read_i32(&bytes, OPINJECT_DST as usize) == 1
            && read_i32(&bytes, OPINJECT_DST as usize + 12) == 4;

        let before_scale = inj.submit(
            &OpCall::scale(1, DEMO_WORDS, 3, OPINJECT_BASE, OPINJECT_DST),
            &sandbox,
            &mut FlatOpMem {
                base: OPINJECT_BASE,
                bytes: &mut bytes,
            },
        );
        let scale_refused_before = before_scale == Err(InjectError::UnknownSlot);

        let saxpy_ok = inj
            .submit(
                &OpCall::saxpy(sv, DEMO_WORDS, 2, OPINJECT_BASE, OPINJECT_DST),
                &sandbox,
                &mut FlatOpMem {
                    base: OPINJECT_BASE,
                    bytes: &mut bytes,
                },
            )
            .is_ok();
        // dst was a copy of src (1,2,3,4); saxpy α=2 → 2*src+dst = 3*(1,2,3,4)
        let saxpy_ok = saxpy_ok
            && read_i32(&bytes, OPINJECT_DST as usize) == 3
            && read_i32(&bytes, OPINJECT_DST as usize + 4) == 6;

        let hot = inj.hot_add_scale();
        let hot_add_no_relaunch = hot.is_ok()
            && inj.epoch() == epoch0
            && inj.launches() == launches0
            && inj.running()
            && launches0 == 1;

        let scv = inj.slot_version(SLOT_SCALE).unwrap_or(0);
        let scale_ok = inj
            .submit(
                &OpCall::scale(scv, DEMO_WORDS, 10, OPINJECT_BASE, OPINJECT_DST),
                &sandbox,
                &mut FlatOpMem {
                    base: OPINJECT_BASE,
                    bytes: &mut bytes,
                },
            )
            .is_ok();
        let scale_ok = scale_ok && read_i32(&bytes, OPINJECT_DST as usize) == 10;

        let sid_oob = inj.submit(
            &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_SPAN),
            &sandbox,
            &mut FlatOpMem {
                base: OPINJECT_BASE,
                bytes: &mut bytes,
            },
        ) == Err(InjectError::Oob);

        OpInjectReport {
            memcpy_ok,
            saxpy_ok,
            scale_refused_before,
            hot_add_no_relaunch,
            scale_ok,
            sid_oob,
        }
    }
}

/// Host red-team report for OperatorInject stale OpCall version refuse.
///
/// Sell line `[redteam] attack=opinject-stale-version` — existing
/// [`OperatorInject::submit`] path only. Correct slot version admits;
/// wrong version → [`InjectError::StaleVersion`]. **Not** HW MIG / BAR0 /
/// SoftNPU / CapTable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpInjectStaleVersionReport {
    /// Correct-version memcpy admits.
    pub current_ok: bool,
    /// Stale version → `InjectError::StaleVersion`.
    pub stale_refused: bool,
}

impl OpInjectStaleVersionReport {
    pub fn all_ok(&self) -> bool {
        self.current_ok && self.stale_refused
    }
}

/// OperatorInject `submit` with wrong OpCall version → [`InjectError::StaleVersion`].
/// Version gate — not HW MIG / BAR0 / SoftNPU / CapTable.
pub fn run_opinject_stale_version_demo() -> OpInjectStaleVersionReport {
    let mut bytes = [0u8; OPINJECT_SPAN as usize];
    for i in 0..DEMO_WORDS {
        let off = (i as usize) * 4;
        bytes[off..off + 4].copy_from_slice(&(i as i32 + 1).to_le_bytes());
    }
    let sandbox = toy_sandbox();
    let mut inj = OperatorInject::with_resident_memcpy_saxpy();
    let mv = inj.slot_version(SLOT_MEMCPY).unwrap_or(0);
    let mut mem = FlatOpMem {
        base: OPINJECT_BASE,
        bytes: &mut bytes,
    };
    let current_ok = inj
        .submit(
            &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_DST),
            &sandbox,
            &mut mem,
        )
        .is_ok();
    let stale_refused = inj.submit(
        &OpCall::memcpy(99, DEMO_WORDS, OPINJECT_BASE, OPINJECT_DST),
        &sandbox,
        &mut mem,
    ) == Err(InjectError::StaleVersion);

    OpInjectStaleVersionReport {
        current_ok,
        stale_refused,
    }
}

/// Host red-team report for OperatorInject SidSandbox OOB refuse.
///
/// Sell line `[redteam] attack=opinject-oob` — existing
/// [`OperatorInject::submit`] span escaping [`SidSandbox`] →
/// [`InjectError::Oob`]. In-window memcpy admits. **Not** softsfi-oob /
/// outside-slice / HW MIG / BAR0 / SoftNPU / CapTable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpInjectOobReport {
    /// In-sandbox memcpy admits.
    pub in_window_ok: bool,
    /// Span escaping SidSandbox → `InjectError::Oob`.
    pub oob_refused: bool,
}

impl OpInjectOobReport {
    pub fn all_ok(&self) -> bool {
        self.in_window_ok && self.oob_refused
    }
}

/// OperatorInject `submit` with span escaping SidSandbox → [`InjectError::Oob`].
/// SID window gate — not softsfi-oob / outside-slice / HW MIG / BAR0.
pub fn run_opinject_oob_demo() -> OpInjectOobReport {
    let mut bytes = [0u8; OPINJECT_SPAN as usize];
    for i in 0..DEMO_WORDS {
        let off = (i as usize) * 4;
        bytes[off..off + 4].copy_from_slice(&(i as i32 + 1).to_le_bytes());
    }
    let sandbox = toy_sandbox();
    let mut inj = OperatorInject::with_resident_memcpy_saxpy();
    let mv = inj.slot_version(SLOT_MEMCPY).unwrap_or(0);
    let mut mem = FlatOpMem {
        base: OPINJECT_BASE,
        bytes: &mut bytes,
    };
    let in_window_ok = inj
        .submit(
            &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_DST),
            &sandbox,
            &mut mem,
        )
        .is_ok();
    // dst at OPINJECT_SPAN escapes the toy SidSandbox window [BASE, BASE+SPAN).
    let oob_refused = inj.submit(
        &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_SPAN),
        &sandbox,
        &mut mem,
    ) == Err(InjectError::Oob);

    OpInjectOobReport {
        in_window_ok,
        oob_refused,
    }
}

/// Host red-team report for OperatorInject submit while worker not running.
///
/// Sell line `[redteam] attack=opinject-not-running` — existing
/// [`OperatorInject::submit`] (and hot_add_scale) when worker stopped →
/// [`InjectError::NotRunning`]. Start then submit admits. **Not**
/// StaleVersion / Oob / Busy / UnknownSlot; not HW MIG / BAR0 / SoftNPU /
/// CapTable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpInjectNotRunningReport {
    /// Submit while stopped → `InjectError::NotRunning`.
    pub not_running_refused: bool,
    /// After `start`, published memcpy admits.
    pub after_start_ok: bool,
}

impl OpInjectNotRunningReport {
    pub fn all_ok(&self) -> bool {
        self.not_running_refused && self.after_start_ok
    }
}

/// OperatorInject `submit` while worker not running → [`InjectError::NotRunning`].
/// Worker-running gate — not StaleVersion / Oob / Busy / UnknownSlot.
pub fn run_opinject_not_running_demo() -> OpInjectNotRunningReport {
    let mut bytes = [0u8; OPINJECT_SPAN as usize];
    for i in 0..DEMO_WORDS {
        let off = (i as usize) * 4;
        bytes[off..off + 4].copy_from_slice(&(i as i32 + 1).to_le_bytes());
    }
    let sandbox = toy_sandbox();
    // Seed table without starting the resident worker.
    let mut inj = OperatorInject::new();
    let _ = inj.publish(SLOT_MEMCPY, InjectKind::Memcpy);
    let mv = inj.slot_version(SLOT_MEMCPY).unwrap_or(0);
    let mut mem = FlatOpMem {
        base: OPINJECT_BASE,
        bytes: &mut bytes,
    };
    let not_running_refused = inj.submit(
        &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_DST),
        &sandbox,
        &mut mem,
    ) == Err(InjectError::NotRunning)
        && inj.hot_add_scale() == Err(InjectError::NotRunning);
    let _ = inj.start();
    let after_start_ok = inj
        .submit(
            &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_DST),
            &sandbox,
            &mut mem,
        )
        .is_ok();

    OpInjectNotRunningReport {
        not_running_refused,
        after_start_ok,
    }
}

/// Host red-team report for ResidentWorker start while already running.
///
/// Sell line `[redteam] attack=opinject-busy` — existing
/// [`ResidentWorker::start`] / [`OperatorInject::start`] while running →
/// [`InjectError::Busy`]. First start OK; second Busy; hot-add still works
/// without calling start again. **Not** NotRunning / xqueue Busy /
/// greenctx Busy; not HW MIG / BAR0 / SoftNPU / CapTable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpInjectBusyReport {
    /// First `start` admits.
    pub first_ok: bool,
    /// Second `start` while running → `InjectError::Busy`.
    pub busy_refused: bool,
    /// Hot-add scale without relaunch (epoch / launches unchanged).
    pub hot_add_no_relaunch: bool,
}

impl OpInjectBusyReport {
    pub fn all_ok(&self) -> bool {
        self.first_ok && self.busy_refused && self.hot_add_no_relaunch
    }
}

/// OperatorInject / ResidentWorker `start` while already running → [`InjectError::Busy`].
/// Start-once gate — not NotRunning / xqueue Busy / greenctx Busy.
pub fn run_opinject_busy_demo() -> OpInjectBusyReport {
    let mut inj = OperatorInject::new();
    let first_ok = inj.start().is_ok() && inj.running() && inj.launches() == 1;
    let busy_refused = inj.start() == Err(InjectError::Busy);
    let epoch0 = inj.epoch();
    let launches0 = inj.launches();
    let hot = inj.hot_add_scale();
    let hot_add_no_relaunch = hot.is_ok()
        && inj.epoch() == epoch0
        && inj.launches() == launches0
        && inj.running()
        && launches0 == 1
        && inj.table.get(SLOT_SCALE).is_some();

    OpInjectBusyReport {
        first_ok,
        busy_refused,
        hot_add_no_relaunch,
    }
}

/// Host red-team report for OperatorInject BadArg refuse.
///
/// Sell line `[redteam] attack=opinject-bad-arg` — existing
/// [`OpTable::publish`] / [`OpCall::from_le_bytes`] / [`OperatorInject::submit`]
/// paths that already return [`InjectError::BadArg`] (e.g. `kind.slot() != slot`
/// on publish; `n == 0` on submit). Valid publish admits. **Not**
/// UnknownSlot / StaleVersion / Oob / NotRunning / Busy; not CapTable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpInjectBadArgReport {
    /// Matching slot/kind publish admits.
    pub publish_ok: bool,
    /// `kind.slot() != slot` on publish → `InjectError::BadArg`.
    pub publish_mismatch: bool,
    /// Packed OpCall with slot≠kind.slot() decode → `InjectError::BadArg`.
    pub decode_mismatch: bool,
    /// Submit with `n == 0` → `InjectError::BadArg`.
    pub submit_zero_n: bool,
}

impl OpInjectBadArgReport {
    pub fn all_ok(&self) -> bool {
        self.publish_ok && self.publish_mismatch && self.decode_mismatch && self.submit_zero_n
    }
}

/// OperatorInject publish / decode / submit BadArg paths → [`InjectError::BadArg`].
/// Arg gate — not UnknownSlot / StaleVersion / Oob / NotRunning / Busy / CapTable.
pub fn run_opinject_bad_arg_demo() -> OpInjectBadArgReport {
    let mut table = OpTable::new();
    let publish_ok = table.publish(SLOT_MEMCPY, InjectKind::Memcpy).is_ok();
    let publish_mismatch =
        table.publish(SLOT_MEMCPY, InjectKind::Saxpy) == Err(InjectError::BadArg);

    // Packed: slot byte = SLOT_MEMCPY, kind byte = Saxpy → BadArg at decode.
    let mut packed = [0u8; OP_CALL_SIZE];
    packed[0] = SLOT_MEMCPY;
    packed[1] = InjectKind::Saxpy as u8;
    let decode_mismatch = OpCall::from_le_bytes(packed) == Err(InjectError::BadArg);

    let mut bytes = [0u8; OPINJECT_SPAN as usize];
    let sandbox = toy_sandbox();
    let mut inj = OperatorInject::with_resident_memcpy_saxpy();
    let mv = inj.slot_version(SLOT_MEMCPY).unwrap_or(0);
    let mut mem = FlatOpMem {
        base: OPINJECT_BASE,
        bytes: &mut bytes,
    };
    let zero = OpCall::memcpy(mv, 0, OPINJECT_BASE, OPINJECT_DST);
    let submit_zero_n = inj.submit(&zero, &sandbox, &mut mem) == Err(InjectError::BadArg);

    OpInjectBadArgReport {
        publish_ok,
        publish_mismatch,
        decode_mismatch,
        submit_zero_n,
    }
}

/// Host red-team report for OperatorInject submit unknown / mismatched slot.
///
/// Sell line `[redteam] attack=opinject-unknown-slot` — existing
/// [`OperatorInject::submit`] empty or kind-mismatched slot →
/// [`InjectError::UnknownSlot`]. Published SLOT_MEMCPY admits. **Not**
/// StaleVersion / Oob / NotRunning; not CapTable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpInjectUnknownSlotReport {
    /// Published memcpy admits.
    pub published_ok: bool,
    /// Unpublished scale slot → `InjectError::UnknownSlot`.
    pub empty_refused: bool,
    /// Slot/kind mismatch → `InjectError::UnknownSlot`.
    pub mismatch_refused: bool,
}

impl OpInjectUnknownSlotReport {
    pub fn all_ok(&self) -> bool {
        self.published_ok && self.empty_refused && self.mismatch_refused
    }
}

/// OperatorInject `submit` empty or mismatched slot → [`InjectError::UnknownSlot`].
/// Slot table gate — not StaleVersion / Oob / NotRunning / CapTable.
pub fn run_opinject_unknown_slot_demo() -> OpInjectUnknownSlotReport {
    let mut bytes = [0u8; OPINJECT_SPAN as usize];
    for i in 0..DEMO_WORDS {
        let off = (i as usize) * 4;
        bytes[off..off + 4].copy_from_slice(&(i as i32 + 1).to_le_bytes());
    }
    let sandbox = toy_sandbox();
    let mut inj = OperatorInject::with_resident_memcpy_saxpy();
    let mv = inj.slot_version(SLOT_MEMCPY).unwrap_or(0);
    let mut mem = FlatOpMem {
        base: OPINJECT_BASE,
        bytes: &mut bytes,
    };
    let published_ok = inj
        .submit(
            &OpCall::memcpy(mv, DEMO_WORDS, OPINJECT_BASE, OPINJECT_DST),
            &sandbox,
            &mut mem,
        )
        .is_ok();
    // SCALE unpublished at seed → UnknownSlot (empty slot).
    let empty_refused = inj.submit(
        &OpCall::scale(1, DEMO_WORDS, 1, OPINJECT_BASE, OPINJECT_DST),
        &sandbox,
        &mut mem,
    ) == Err(InjectError::UnknownSlot);
    // Published MEMCPY slot with Saxpy kind → UnknownSlot (kind mismatch).
    let mismatch = OpCall::new(
        SLOT_MEMCPY,
        InjectKind::Saxpy,
        mv,
        DEMO_WORDS,
        0,
        OPINJECT_BASE,
        OPINJECT_DST,
    );
    let mismatch_refused =
        inj.submit(&mismatch, &sandbox, &mut mem) == Err(InjectError::UnknownSlot);

    OpInjectUnknownSlotReport {
        published_ok,
        empty_refused,
        mismatch_refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::softsfi::SidRange;

    fn sandbox() -> SidSandbox {
        toy_sandbox()
    }

    #[test]
    fn seed_publishes_memcpy_saxpy_not_scale() {
        let inj = OperatorInject::with_resident_memcpy_saxpy();
        assert!(inj.running());
        assert_eq!(inj.launches(), 1);
        assert!(inj.table.get(SLOT_MEMCPY).is_some());
        assert!(inj.table.get(SLOT_SAXPY).is_some());
        assert!(inj.table.get(SLOT_SCALE).is_none());
    }

    #[test]
    fn memcpy_and_saxpy_on_resident_worker() {
        let r = run_opinject_demo();
        assert!(r.memcpy_ok);
        assert!(r.saxpy_ok);
        assert!(r.all_ok());
    }

    #[test]
    fn hot_add_scale_does_not_relaunch() {
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let epoch = inj.epoch();
        inj.hot_add_scale().unwrap();
        assert_eq!(inj.epoch(), epoch);
        assert_eq!(inj.launches(), 1);
        assert!(inj.table.get(SLOT_SCALE).is_some());
        // A real relaunch would bump launches.
        inj.stop();
        inj.start().unwrap();
        assert_eq!(inj.launches(), 2);
        assert_eq!(inj.epoch(), epoch + 1);
    }

    #[test]
    fn stale_version_and_unknown_slot_refuse() {
        let mut bytes = [0u8; 32];
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let mut mem = FlatOpMem {
            base: 0,
            bytes: &mut bytes,
        };
        let sb = sandbox();
        assert_eq!(
            inj.submit(&OpCall::memcpy(99, 1, 0, 16), &sb, &mut mem),
            Err(InjectError::StaleVersion)
        );
        assert_eq!(
            inj.submit(&OpCall::scale(1, 1, 1, 0, 16), &sb, &mut mem),
            Err(InjectError::UnknownSlot)
        );
    }

    #[test]
    fn sid_oob_refused() {
        let mut bytes = [0u8; 32];
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let mv = inj.slot_version(SLOT_MEMCPY).unwrap();
        let mut mem = FlatOpMem {
            base: 0,
            bytes: &mut bytes,
        };
        let mut tight = SidSandbox::new(StreamId::from_raw(OPINJECT_SID));
        let _ = tight.push(SidRange::new(0, 8, true));
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, 4, 0, 16), &tight, &mut mem),
            Err(InjectError::Oob)
        );
    }

    #[test]
    fn bytecode_roundtrip() {
        let c = OpCall::saxpy(3, 8, -2, 0x1000, 0x2000);
        assert_eq!(OpCall::from_le_bytes(c.to_le_bytes()).unwrap(), c);
    }

    #[test]
    fn demo_report_all_ok() {
        assert!(run_opinject_demo().all_ok());
    }

    #[test]
    fn opinject_stale_version_demo_all_ok() {
        let r = run_opinject_stale_version_demo();
        assert!(r.current_ok, "correct version admits");
        assert!(r.stale_refused, "stale version → StaleVersion");
        assert!(r.all_ok());
    }

    #[test]
    fn opinject_oob_demo_all_ok() {
        let r = run_opinject_oob_demo();
        assert!(r.in_window_ok, "in-sandbox memcpy admits");
        assert!(r.oob_refused, "escaping SidSandbox → Oob");
        assert!(r.all_ok());
    }

    #[test]
    fn opinject_not_running_demo_all_ok() {
        let r = run_opinject_not_running_demo();
        assert!(
            r.not_running_refused,
            "submit/hot_add while stopped → NotRunning"
        );
        assert!(r.after_start_ok, "start then submit admits");
        assert!(r.all_ok());
    }

    #[test]
    fn opinject_busy_demo_all_ok() {
        let r = run_opinject_busy_demo();
        assert!(r.first_ok, "first start admits");
        assert!(r.busy_refused, "second start → Busy");
        assert!(r.hot_add_no_relaunch, "hot-add without relaunch");
        assert!(r.all_ok());
    }

    #[test]
    fn opinject_bad_arg_demo_all_ok() {
        let r = run_opinject_bad_arg_demo();
        assert!(r.publish_ok, "matching publish admits");
        assert!(r.publish_mismatch, "kind.slot()!=slot → BadArg");
        assert!(r.decode_mismatch, "packed slot≠kind → BadArg");
        assert!(r.submit_zero_n, "submit n==0 → BadArg");
        assert!(r.all_ok());
    }

    #[test]
    fn opinject_unknown_slot_demo_all_ok() {
        let r = run_opinject_unknown_slot_demo();
        assert!(r.published_ok, "published SLOT_MEMCPY admits");
        assert!(r.empty_refused, "unpublished scale → UnknownSlot");
        assert!(r.mismatch_refused, "kind mismatch → UnknownSlot");
        assert!(r.all_ok());
    }

    fn seeded_mem() -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for i in 0..8u32 {
            let off = (i * 4) as usize;
            bytes[off..off + 4].copy_from_slice(&(i as i32 + 1).to_le_bytes());
        }
        bytes
    }

    #[test]
    fn republish_bumps_versions_and_stales_old_calls_without_relaunch() {
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let v1 = inj.slot_version(SLOT_MEMCPY).unwrap();
        let tv = inj.table.table_version;
        assert_eq!(inj.worker.table_seen, tv);
        let v2 = inj.publish(SLOT_MEMCPY, InjectKind::Memcpy).unwrap();
        assert_eq!(v2, v1 + 1);
        assert_eq!(inj.table.table_version, tv + 1);
        assert_eq!(inj.worker.table_seen, tv + 1, "running worker observes");
        assert_eq!(inj.launches(), 1);
        // Republishing one slot leaves the other slot's version alone.
        assert_eq!(inj.slot_version(SLOT_SAXPY), Some(1));

        let mut bytes = seeded_mem();
        let mut mem = FlatOpMem {
            base: 0,
            bytes: &mut bytes,
        };
        let sb = sandbox();
        assert_eq!(
            inj.submit(&OpCall::memcpy(v1, 1, 0, OPINJECT_DST), &sb, &mut mem),
            Err(InjectError::StaleVersion)
        );
        assert_eq!(
            inj.submit(&OpCall::memcpy(v2, 1, 0, OPINJECT_DST), &sb, &mut mem),
            Ok(())
        );

        // Publishing while stopped bumps the table but the worker does not
        // observe it until the next start.
        inj.stop();
        let seen = inj.worker.table_seen;
        inj.publish(SLOT_SAXPY, InjectKind::Saxpy).unwrap();
        assert_eq!(inj.worker.table_seen, seen);
        inj.start().unwrap();
        assert_eq!(inj.worker.table_seen, inj.table.table_version);
        assert_eq!(inj.launches(), 2);
    }

    #[test]
    fn table_refuses_out_of_range_and_kindless_slots_without_bumping() {
        let mut t = OpTable::new();
        assert_eq!(t.get(MAX_OP_SLOTS as u8), None);
        assert_eq!(t.get(u8::MAX), None);
        // An unpublished slot reads as absent even though it holds a default.
        assert_eq!(t.get(SLOT_MEMCPY), None);
        assert_eq!(
            t.publish(MAX_OP_SLOTS as u8, InjectKind::Memcpy),
            Err(InjectError::UnknownSlot)
        );
        // Slot 3 is in range but no InjectKind lives there.
        assert_eq!(t.publish(3, InjectKind::Scale), Err(InjectError::BadArg));
        assert_eq!(
            t.publish(SLOT_SAXPY, InjectKind::Memcpy),
            Err(InjectError::BadArg)
        );
        assert_eq!(t.table_version, 0, "refused publishes do not bump");
        assert_eq!(t, OpTable::new());
        assert_eq!(t.publish(SLOT_SCALE, InjectKind::Scale), Ok(1));
        assert_eq!(t.table_version, 1);
        assert_eq!(
            t.get(SLOT_SCALE),
            Some(OpSlot {
                kind: InjectKind::Scale,
                version: 1,
                published: true,
            })
        );
    }

    #[test]
    fn submit_refusal_order_and_refusals_leave_memory_and_calls_untouched() {
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let mv = inj.slot_version(SLOT_MEMCPY).unwrap();
        let mut bytes = seeded_mem();
        let before = bytes;
        let mut mem = FlatOpMem {
            base: 0,
            bytes: &mut bytes,
        };
        let mut tight = SidSandbox::new(StreamId::from_raw(OPINJECT_SID));
        let _ = tight.push(SidRange::new(0, 8, true));

        // n == 0 beats a missing slot, a stale version and an escaping span.
        assert_eq!(
            inj.submit(&OpCall::scale(99, 0, 1, 0, 0x1000), &tight, &mut mem),
            Err(InjectError::BadArg)
        );
        // Missing slot beats a stale version.
        assert_eq!(
            inj.submit(&OpCall::scale(99, 1, 1, 0, 0x1000), &tight, &mut mem),
            Err(InjectError::UnknownSlot)
        );
        // Kind/slot mismatch on a published slot is UnknownSlot, before version.
        let mismatch = OpCall::new(SLOT_MEMCPY, InjectKind::Saxpy, 99, 1, 1, 0, 4);
        assert_eq!(
            inj.submit(&mismatch, &tight, &mut mem),
            Err(InjectError::UnknownSlot)
        );
        // Stale version beats an escaping span.
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv + 1, 1, 0, 0x1000), &tight, &mut mem),
            Err(InjectError::StaleVersion)
        );
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, 1, 0, 0x1000), &tight, &mut mem),
            Err(InjectError::Oob)
        );
        // NotRunning beats everything, including n == 0.
        inj.stop();
        assert_eq!(
            inj.submit(&OpCall::scale(99, 0, 1, 0, 0x1000), &tight, &mut mem),
            Err(InjectError::NotRunning)
        );
        assert_eq!(inj.hot_add_scale(), Err(InjectError::NotRunning));
        assert_eq!(inj.slot_version(SLOT_SCALE), None);
        assert_eq!(inj.worker.calls, 0);
        assert_eq!(bytes, before);
    }

    #[test]
    fn read_only_window_admits_source_but_refuses_destination() {
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let mv = inj.slot_version(SLOT_MEMCPY).unwrap();
        let mut sb = SidSandbox::new(StreamId::from_raw(OPINJECT_SID));
        let _ = sb.push(SidRange::new(0, 0x10, false));
        let _ = sb.push(SidRange::new(0x10, 0x10, true));
        let mut bytes = seeded_mem();
        let mut mem = FlatOpMem {
            base: 0,
            bytes: &mut bytes,
        };
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, 4, 0, 0x10), &sb, &mut mem),
            Ok(())
        );
        // Writing into the read-only half is refused even though it is mapped.
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, 4, 0x10, 0), &sb, &mut mem),
            Err(InjectError::Oob)
        );
        // A span straddling both ranges is covered by neither single range.
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, 2, 0x0c, 0x18), &sb, &mut mem),
            Err(InjectError::Oob)
        );
        assert_eq!(inj.worker.calls, 1);
        assert_eq!(read_i32(&bytes, 0x10), 1);
        assert_eq!(read_i32(&bytes, 0x1c), 4);
        assert_eq!(read_i32(&bytes, 0x00), 1, "read-only half untouched");
    }

    #[test]
    fn spans_that_wrap_the_address_space_are_oob_not_panics() {
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let mv = inj.slot_version(SLOT_MEMCPY).unwrap();
        let mut bytes = seeded_mem();
        let mut mem = FlatOpMem {
            base: 0,
            bytes: &mut bytes,
        };
        let mut wide = SidSandbox::new(StreamId::from_raw(OPINJECT_SID));
        let _ = wide.push(SidRange::new(0, u64::MAX, true));
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, 2, u64::MAX - 3, 0), &wide, &mut mem),
            Err(InjectError::Oob)
        );
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, 1, 0, u64::MAX - 1), &wide, &mut mem),
            Err(InjectError::Oob)
        );
        // Largest n: span proof passes the wide window, flat memory refuses.
        assert_eq!(
            inj.submit(&OpCall::memcpy(mv, u32::MAX, 0, 0), &wide, &mut mem),
            Err(InjectError::Oob)
        );
        assert_eq!(inj.worker.calls, 0);
    }

    #[test]
    fn saxpy_and_scale_wrap_i32_and_honor_negative_alpha() {
        let mut inj = OperatorInject::with_resident_memcpy_saxpy();
        let sv = inj.slot_version(SLOT_SAXPY).unwrap();
        let cv = inj.hot_add_scale().unwrap();
        let mut bytes = [0u8; 32];
        bytes[0..4].copy_from_slice(&i32::MAX.to_le_bytes());
        bytes[4..8].copy_from_slice(&(-3i32).to_le_bytes());
        bytes[16..20].copy_from_slice(&1i32.to_le_bytes());
        bytes[20..24].copy_from_slice(&10i32.to_le_bytes());
        let mut mem = FlatOpMem {
            base: 0,
            bytes: &mut bytes,
        };
        let sb = sandbox();
        inj.submit(&OpCall::saxpy(sv, 2, 2, 0, OPINJECT_DST), &sb, &mut mem)
            .unwrap();
        assert_eq!(
            mem.load_i32(0x10),
            Ok(i32::MAX.wrapping_mul(2).wrapping_add(1))
        );
        assert_eq!(mem.load_i32(0x14), Ok(4));
        inj.submit(&OpCall::scale(cv, 2, -1, 0, OPINJECT_DST), &sb, &mut mem)
            .unwrap();
        assert_eq!(mem.load_i32(0x10), Ok(-i32::MAX));
        assert_eq!(mem.load_i32(0x14), Ok(3));
        // Source words are read-only for every op.
        assert_eq!(mem.load_i32(0x00), Ok(i32::MAX));
        assert_eq!(mem.load_i32(0x04), Ok(-3));
        assert_eq!(inj.worker.calls, 2);
    }

    #[test]
    fn flat_mem_bounds_respect_base_and_last_word() {
        let mut bytes = [0u8; 8];
        let mut mem = FlatOpMem {
            base: 0x100,
            bytes: &mut bytes,
        };
        assert_eq!(mem.load_i32(0xfc), Err(InjectError::Oob), "below base");
        assert_eq!(mem.store_i32(0xff, 1), Err(InjectError::Oob));
        assert_eq!(mem.store_i32(0x104, -7), Ok(()), "last whole word");
        assert_eq!(mem.load_i32(0x104), Ok(-7));
        assert_eq!(mem.load_i32(0x105), Err(InjectError::Oob), "straddles end");
        assert_eq!(mem.store_i32(0x108, 1), Err(InjectError::Oob), "past end");
        assert_eq!(mem.load_i32(u64::MAX), Err(InjectError::Oob));
        assert_eq!(bytes, [0, 0, 0, 0, 0xf9, 0xff, 0xff, 0xff]);
    }

    #[test]
    fn bytecode_layout_kinds_and_error_names() {
        let c = OpCall::scale(0x0102_0304, 7, i32::MIN, u64::MAX, 0x1122_3344_5566_7788);
        let b = c.to_le_bytes();
        assert_eq!(b[0], SLOT_SCALE);
        assert_eq!(b[1], InjectKind::Scale as u8);
        assert_eq!(&b[2..4], &[0, 0], "pad written as zero");
        assert_eq!(&b[4..8], &[4, 3, 2, 1]);
        assert_eq!(&b[12..16], &i32::MIN.to_le_bytes());
        assert_eq!(&b[16..24], &[0xff; 8]);
        assert_eq!(&b[24..32], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(OpCall::from_le_bytes(b), Ok(c));
        let m = OpCall::memcpy(1, 1, 2, 3);
        assert_eq!(OpCall::from_le_bytes(m.to_le_bytes()), Ok(m));

        for bad in [3u8, 0x80, u8::MAX] {
            let mut x = b;
            x[0] = bad;
            x[1] = bad;
            assert_eq!(OpCall::from_le_bytes(x), Err(InjectError::BadArg));
        }

        for k in [InjectKind::Memcpy, InjectKind::Saxpy, InjectKind::Scale] {
            assert_eq!(InjectKind::from_u8(k.slot()), Some(k));
        }
        assert_eq!(InjectKind::Saxpy.as_str(), "saxpy");
        for e in [
            InjectError::NotRunning,
            InjectError::Busy,
            InjectError::UnknownSlot,
            InjectError::StaleVersion,
            InjectError::Oob,
            InjectError::BadArg,
        ] {
            assert_eq!(e.as_str(), format!("{e:?}"));
        }
    }
}

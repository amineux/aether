//! Aether core: capability fabric, tile scheduler, tensor arenas, accel jobs.
//!
//! This crate is `no_std` and allocation-free so the same invariants run on the
//! host (`cargo test`) and inside the freestanding kernel.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod abi;
pub mod admission;
pub mod accel;
pub mod activity;
pub mod arena;
pub mod aspace;
pub mod blast;
pub mod bootfs;
pub mod caps;
pub mod chipsync;
pub mod color;
pub mod cut;
pub mod demo;
pub mod elf;
pub mod fabric;
pub mod fdt;
pub mod fence;
pub mod greenctx;
pub mod hodge;
pub mod iommu;
pub mod kvfabric;
pub mod laplacian;
pub mod leaselab;
pub mod mmap;
pub mod noi;
pub mod observe;
pub mod opinject;
pub mod opkernel;
pub mod partition;
pub mod phase;
pub mod preempt;
pub mod ramfs;
pub mod reloc;
pub mod sched;
pub mod sid;
pub mod smmu_bringup;
pub mod softfloat;
pub mod softsfi;
pub mod space;
pub mod sparsify;
pub mod sva;
pub mod sysnr;
pub mod types;
pub mod window;

pub use abi::{Buffer, Device, Event, Executable};
pub use accel::{demo_f16_f32_ok, run_accel_shape_overflow_demo, run_accel_unsupported_dtype_demo, AccelError, AccelJobDesc, AccelOp, AccelShapeOverflowReport, AccelUnsupportedDTypeReport, Completion, DType, SoftNpu, TenantQueue};
pub use activity::{Activity, ActivityId, ActivityKind};
pub use arena::{ArenaAllocator, ArenaError, ArenaId, ArenaRequest};
pub use aspace::{
    cr3_pa, cr3_pcid, cr3_tagged, hh_to_phys, identity_keep_2m, identity_keep_pa, kaslr_slide,
    kaslr_slide_valid, kernel_text_va_slid, parse_kaslr_cmdline, phys_to_hh, phys_to_hh_slid,
    phys_to_kva, IdentityAs, PcidAlloc, Sv39As, Ttbr0As, APIC_MMIO_BASE, APIC_MMIO_END,
    CR3_NOFLUSH, CR3_PCID_MASK, CR4_PCIDE, CR4_SMAP, CR4_SMEP, IDENTITY_KEEP_LOW, INVPCID_ALL,
    INVPCID_ALL_GLOBAL, INVPCID_INDIV, INVPCID_SINGLE, KASLR_HH_PD0, KASLR_HH_PD1,
    KASLR_KERNEL_SPAN, KASLR_MAILBOX, KASLR_MAILBOX_RELOCS, KASLR_MAILBOX_SLIDE, KASLR_SLIDE_COUNT,
    KASLR_SLIDE_STRIDE, KERNEL_HH_SPAN, KERNEL_LMA, KERNEL_TEXT_VA, KERNEL_VMA, KPTI_SLOT_BASE,
    KPTI_TRAMP_IDT, KPTI_TRAMP_PAS, KPTI_TRAMP_STACK, KPTI_TRAMP_STACK_TOP, KPTI_TRAMP_VA,
    PCID_KERNEL, PCID_USER_BASE,
};
pub use blast::{run_blast_demo, BlastReport, SID_A, SID_B};
pub use bootfs::{
    pack_bootfs, parse_bootfs, BootFs, BootFsError, BootFsFile, BOOTFS_ENT, BOOTFS_HDR,
    BOOTFS_MAGIC, BOOTFS_MAX_FILES, BOOTFS_NAME, BOOTFS_SECTOR,
};
pub use caps::{CPtr, CapError, CapKind, CapRights, CapTable, Capability, CdtNode};
pub use chipsync::{
    run_chipsync_demo, run_chipsync_unbound_demo, run_softcct_credit_exhausted_demo, run_softcct_incorrect_elision_demo, run_softcct_demo, BufferLabel, ChipletCoherenceTable, ChipletSyncReport, ChipsyncUnboundReport,
    ScopedFence, ScopedWork, SignalKind, SoftCct, SoftCctCreditExhaustedReport, SoftCctIncorrectElisionReport, SoftCctReport, SoftChipletSync, SyncScope,
    DEMO_WORKERS_PER_CHIPLET, MAX_CCT_ENTRIES, MAX_SYNC_CHIPLETS,
};
pub use color::{admit_wave, run_bank_color_demo, run_foreign_tenant_color_demo, run_uncolored_compute_demo, BankColor, BankColorReport, ColorError, ForeignTenantColorReport, UncoloredComputeReport};
pub use cut::{run_cut_empty_part_demo, run_cut_unbalanced_demo, run_cut_too_large_demo, run_cut_conductance_demo, run_cut_not_bound_demo, run_cut_unknown_vertex_demo, AffinityGraph, CutConductanceReport, CutEmptyPartReport, CutUnbalancedReport, CutTooLargeReport, CutUnknownVertexReport, CutError, CutId, CutNotBoundReport, SpectralCut};
pub use demo::{run_boot_demo, DemoReport};
pub use elf::{parse_elf64, ElfError, ElfImage};
pub use fabric::{ChipletRoute, EndpointId, Fabric, FabricError, Message, MsgFlags};
pub use fence::{run_fence_not_ready_demo, Fence, FenceId, FenceNotReadyReport, Timeline, TimelineId, MAX_IN_FLIGHT};
pub use greenctx::{
    run_greenctx_busy_demo, run_greenctx_demo, run_greenctx_exhausted_demo, run_greenctx_overcommit_demo,
    run_greenctx_unbound_demo, GreenCtxBusyReport, GreenCtxError, GreenCtxExhaustedReport, GreenCtxId,
    GreenCtxOvercommitReport, GreenCtxReport, GreenCtxUnboundReport, MemcpyReport, SmWqBudget,
    SoftGreenCtx, SoftGreenPool, DEMO_MEMCPY_BYTES, MAX_GREEN_CTX, SHARED_BW_TAX_MILLI,
    SOFT_SM_POOL, SOFT_WQ_POOL, SPLIT_30, SPLIT_70,
};
pub use hodge::{run_hodge_class_unauthorized_demo, run_hodge_quota_demo, FlowClass, HodgeClassUnauthorizedReport, HodgeError, HodgeQuota, HodgeQuotaReport};
pub use kvfabric::{
    admit_kv_wave, attend, pin_kv, run_kv_fabric_demo, try_regrant, AttendReq, KvError, KvKind,
    KvLedger, KvObject, KvReport, KvWindow, DEMO_BYTES_PER_TOKEN, DEMO_KV_BYTES, DEMO_LAYERS,
    DEMO_TOKENS, DEMO_WEIGHT_BYTES, GRANT_RECORD_BYTES, SID_DECODE, SID_NEIGHBOR, SID_PREFILL,
};
pub use leaselab::{
    plan_locality, verify_lease_admission, ByteRange, LeaseAdmissionError, LeaseRequest, LeaseRights,
    LeaseTuple, LeaseWorld, LocalityPlan, LocalityPlanInput, PlacementPath, COMPUTE_US_PER_PASS,
};
pub use iommu::{
    run_set_sid_cross_tenant_demo, run_smmu_cross_tenant_demo, run_smmu_stream_abort_demo, run_smmu_wrong_stream_demo, run_smmu_not_mapped_demo, run_smmu_overlap_demo, run_smmu_ssid_abort_demo, run_smmu_table_full_demo, run_smmu_window_full_demo, run_stage2_fault_demo, AtcDumpLine, CdTableDump, InvCmd, IommuMap, MapError, MapRequest,
    MappedRegion, MmId, SoftPte, SoftSmmuDump, SetSidCrossTenantReport, SmmuCrossTenantReport, SmmuSsidAbortReport, SmmuStreamAbortReport, SmmuWrongStreamReport, SmmuNotMappedReport, SmmuOverlapReport, SmmuTableFullReport, SmmuWindowFullReport, Stage2FaultReport, SteConfig, SteTableDump,
    StreamId, StreamState, WalkResult, DEFAULT_STREAM, SET_SID, SID_BUDGET_PER_TENANT,
    SOFT_SMMU_IOVA_BASE, SOFT_SMMU_IPA_BASE,
};
pub use laplacian::AffinityLaplacian;
pub use mmap::{
    parse_boot_mmap, plan_frames, span, MapSource, MemoryMap, MmapError, PhysRegion,
    BOOT_RESERVE_FLOOR, FRAME_CAP_BYTES, MB1_BOOT_MAGIC, MB2_BOOT_MAGIC,
};
pub use noi::{
    fabric_is_milli, is_milli, run_softnoi_demo, run_softnoi_exhausted_demo, run_softnoi_ring_exhausted_demo, run_softnoi_unbound_demo, tput_con, tput_solo,
    IsEstimate, NoiError, NoiOccupant, NoiTput, SoftNoI, SoftNoiExhaustedReport, SoftNoiReport, SoftNoiRingExhaustedReport, SoftNoiUnboundReport,
    DEMO_HEAVY_DEMAND, DEMO_LIGHT_DEMAND, IS_BUDGET_MILLI, IS_SOLO_MILLI, MAX_NOI_TENANTS,
    NOI_CAPACITY, NOI_RING_CAPACITY,
};
pub use observe::{EventKind, EventRing, KernelEvent};
pub use opinject::{
    run_opinject_demo, run_opinject_oob_demo, run_opinject_stale_version_demo, run_opinject_not_running_demo, run_opinject_busy_demo, run_opinject_unknown_slot_demo, run_opinject_bad_arg_demo, FlatOpMem, InjectError, InjectKind, OpCall, OpInjectOobReport, OpInjectReport, OpInjectStaleVersionReport, OpInjectNotRunningReport, OpInjectBusyReport, OpInjectUnknownSlotReport, OpInjectBadArgReport, OpSlot, OpTable,
    OperatorInject, ResidentWorker, DEMO_WORDS, MAX_OP_SLOTS, OPINJECT_BASE, OPINJECT_DST,
    OPINJECT_SID, OPINJECT_SPAN, OP_CALL_SIZE, SLOT_MEMCPY, SLOT_SAXPY, SLOT_SCALE,
};
pub use opkernel::{run_hodge_curl_tree_demo, run_hodge_harmonic_tree_demo, run_opkernel_class_mismatch_demo, run_opkernel_fabric_demo, CollectiveKind, HodgeCurlTreeReport, HodgeHarmonicTreeReport, OpKernelClassMismatchReport, OpKernelError, OpKernelFabricReport, OpKernelId, OperatorKernelHandle};
pub use partition::{
    run_hbm_bw_demo, BlastRadius, HbmBwReport, PartitionId, PartitionProfile, QosBudget,
    SoftHbmBwMeter, SpatialSlice,
};
pub use phase::Phase;
pub use preempt::{CpuQueue, ThreadState, WaitWhy};
pub use ramfs::{RamFd, RamFs, RamFsError, RamHandle, INIT_PATH, PROBE_PATH};
pub use reloc::{
    apply_pie_image, apply_rela_bytes, apply_rela_dyn, parse_pie_trailer, parse_rela64, Rela64,
    RelocError, PIE_RELOC_MAGIC, PIE_TRAILER_SIZE, RELA64_SIZE, R_X86_64_RELATIVE,
};
pub use sched::{run_chiplet_scope_demo, run_cut_no_cut_demo, ChipletLocalPolicy, ChipletScopeReport, ChipletTaskScope, CutNoCutReport, Job, JobKind, TileKind, TileScheduler};
pub use sid::{run_sid_budget_demo, run_sid_submit_demo, run_submit_sid_demo, SidBudgetReport, SidSubmitReport, SubmitSidReport, SID_SUBMIT_A, SID_SUBMIT_B};
pub use smmu_bringup::{
    kit_cp_sid, kit_iree_sid, replay_jsonl, write_dump_json, BringupError, KIT_CP_SSID,
    KIT_IREE_SSID,
};
pub use softfloat::{add_f16, add_f32, f16_to_f32, f32_to_f16, mul_f16, mul_f32};
pub use softsfi::{
    execute, execute_unverified, heap_alloc_prog, illegal_width_prog, in_bounds_atomic_prog,
    in_bounds_prog, oob_atomic_prog, oob_load_prog, run, run_softsfi_bad_insn_demo, run_softsfi_demo, tensor_prog,
    unknown_base_load_prog, unknown_base_store_prog, unknown_opcode_prog, verify, FlatMem, Insn,
    Program, SfiError, SfiExec, SfiMem, SidRange, SidSandbox, SoftOp, SoftSfiBadInsnReport, SoftSfiReport, MAX_INSNS,
    MAX_REGS, SFI_SECRET_B, SFI_SID_A, SFI_SID_B, WORD,
};
pub use space::{run_space_not_mappable_demo, FabricAddr, MemorySpace, Place, SpaceError, SpaceNotMappableReport};
pub use sparsify::{decide_header, SparsifiedCollective, SparsifyAction, DEFAULT_THRESHOLD_MILLI};
pub use sva::{run_sva_demo, SvaReport, SVA_LEN, SVA_MM, SVA_PA, SVA_SID, SVA_VA};
pub use sysnr::{
    UserAccelJob, UserCompletion, UserIpcMsg, BLK_WINDOW_BASE, BLK_WINDOW_END, COW_PRIVATE_WORD,
    COW_TEMPLATE_WORD, INIT_EP_CPTR, INIT_QUEUE_CPTR, MMAP_GROW_WORD, SYS_ACCEL_SUBMIT,
    SYS_ACCEL_WAIT, SYS_ARENA_ALLOC, SYS_CLONE, SYS_DEBUG_PRINT, SYS_EXIT, SYS_MAP, SYS_MMAP,
    SYS_RECV, SYS_SEND, SYS_UNMAP, SYS_YIELD, USER_AA_IMAGE_BASE, USER_AA_IMAGE_END,
    USER_AA_MMAP_BASE, USER_AA_MMAP_END, USER_AA_STACK_TOP, USER_COW_BASE, USER_COW_END,
    USER_IMAGE_BASE, USER_IMAGE_END, USER_MMAP_BASE, USER_MMAP_END, USER_MMAP_MAX, USER_PROBE_BASE,
    USER_PROBE_END, USER_PROBE_STACK_TOP, USER_RV_IMAGE_BASE, USER_RV_IMAGE_END, USER_RV_MMAP_BASE,
    USER_RV_MMAP_END, USER_RV_STACK_TOP, USER_STACK_TOP,
};
pub use types::{BankId, ChipletId, PhysAddr, TenantId, TileId};
pub use window::{run_smmu_bad_range_demo, run_typed_window_sid_demo, MappedWindow, SmmuBadRangeReport, TypedWindow, TypedWindowSidReport, WindowKind};

/// Research-prototype version string printed by the boot demo.
pub const VERSION: &str = "0.1.0";
pub const NAME: &str = "Aether";

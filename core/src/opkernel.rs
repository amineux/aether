//! OperatorKernelHandle — a capability for a compiled collective.
//!
//! This is a **research kernel surface**, not a compiler. The handle stores
//! a collective topology (`Tree` / `Ring` / `Torus`) and a bound Hodge
//! class. Bind and inject reuse [`crate::hodge`] policy: Gradient may
//! tree-offload; Curl and Harmonic must not.
//!
//! Caps (`CapKind::OperatorKernel`) are minted through the existing table.
//! Derive / GRANT-copy record a CDT parent; revoke of that parent empties
//! descendants the same way as Memory.

use crate::caps::{CPtr, CapError, CapKind, CapRights, CapTable, Capability};
use crate::fabric::{ChipletRoute, EndpointId, Fabric, FabricError, Message, MsgFlags};
use crate::hodge::{FlowClass, HodgeError, HodgeQuota};
use crate::phase::Phase;
use crate::types::TenantId;

/// Namespace-local handle id (not a CPtr).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OpKernelId(pub u32);

/// Collective interconnect shape. Not an IR — a topology cookie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CollectiveKind {
    /// Spanning-tree / reduction-engine offload. Gradient only.
    Tree = 0,
    /// Cyclic ring. Natural home of Curl; no TREE_OFFLOAD.
    Ring = 1,
    /// 2-D cyclic mesh. Natural home of Harmonic; no TREE_OFFLOAD.
    Torus = 2,
}

impl CollectiveKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Tree),
            1 => Some(Self::Ring),
            2 => Some(Self::Torus),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Ring => "ring",
            Self::Torus => "torus",
        }
    }

    /// Tree is the only topology that sets `MsgFlags::TREE_OFFLOAD`.
    pub const fn tree_offload(self) -> bool {
        matches!(self, Self::Tree)
    }

    pub const fn ring_reserve(self) -> bool {
        matches!(self, Self::Ring)
    }

    /// SoftNoI / DMA tag at submit. Software enum, not a vendor header.
    ///
    /// Tree (allreduce) → Gradient; Ring (ring-exchange) → Curl;
    /// Torus (persistent) → Harmonic.
    pub const fn fabric_class(self) -> FlowClass {
        match self {
            Self::Tree => FlowClass::Gradient,
            Self::Ring => FlowClass::Curl,
            Self::Torus => FlowClass::Harmonic,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKernelError {
    Hodge(HodgeError),
    Cap(CapError),
    Fabric(FabricError),
    /// Inject asked for a FlowClass other than the one bound on the handle.
    ClassMismatch,
    /// Cap missing, wrong kind, or missing BIND/SUBMIT.
    NotBound,
}

/// Compiled collective bound to one Hodge class.
///
/// Badge packing (minted into the cap): `topology` in bits 0..7,
/// `flow` in bits 8..15. Object id is [`OpKernelId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperatorKernelHandle {
    pub id: OpKernelId,
    pub topology: CollectiveKind,
    pub flow: FlowClass,
}

impl OperatorKernelHandle {
    pub fn bind(
        id: OpKernelId,
        topology: CollectiveKind,
        flow: FlowClass,
    ) -> Result<Self, HodgeError> {
        compatible(topology, flow)?;
        Ok(Self { id, topology, flow })
    }

    pub const fn badge(self) -> u64 {
        (self.topology as u8 as u64) | ((self.flow as u8 as u64) << 8)
    }

    pub fn from_badge(id: OpKernelId, badge: u64) -> Option<Self> {
        let topology = CollectiveKind::from_u8(badge as u8)?;
        let flow = FlowClass::from_u8((badge >> 8) as u8)?;
        Self::bind(id, topology, flow).ok()
    }

    pub fn from_cap(cap: &Capability) -> Result<Self, OpKernelError> {
        if cap.kind != CapKind::OperatorKernel {
            return Err(OpKernelError::NotBound);
        }
        Self::from_badge(OpKernelId(cap.object), cap.badge).ok_or(OpKernelError::NotBound)
    }

    pub fn mint(&self, table: &mut CapTable) -> Result<CPtr, CapError> {
        table.mint(
            Capability::new(
                CapKind::OperatorKernel,
                CapRights::OPKERNEL_FULL,
                self.id.0,
                table.owner(),
            )
            .with_badge(self.badge()),
        )
    }

    pub fn inject_flags(self) -> MsgFlags {
        let mut bits = MsgFlags::ASYNC;
        if self.topology.tree_offload() {
            bits |= MsgFlags::TREE_OFFLOAD;
        }
        if self.topology.ring_reserve() {
            bits |= MsgFlags::RING_RESERVE;
        }
        MsgFlags(bits)
    }

    /// Admit against the virtual-link quota using this handle's topology.
    pub fn admit(self, quota: &mut HodgeQuota) -> Result<(), HodgeError> {
        quota.admit(self.flow, self.topology.tree_offload())
    }

    /// Attach a milli energy / threshold. See [`crate::sparsify`].
    pub const fn sparsify(
        self,
        energy_milli: u32,
        threshold_milli: u32,
    ) -> crate::sparsify::SparsifiedCollective {
        crate::sparsify::SparsifiedCollective::wrap(self, energy_milli, threshold_milli)
    }

    /// Same as [`Self::admit`] but the caller names a class. Mismatch refuses
    /// before Hodge policy runs.
    pub fn admit_as(self, quota: &mut HodgeQuota, flow: FlowClass) -> Result<(), OpKernelError> {
        if flow != self.flow {
            return Err(OpKernelError::ClassMismatch);
        }
        self.admit(quota).map_err(OpKernelError::Hodge)
    }

    /// Bind-checked inject: header flow + TREE_OFFLOAD / RING_RESERVE come
    /// from the handle, then [`Fabric::send_as`] checks the caller's right to
    /// send to `dest` and runs Hodge admit on the caller's own quota.
    pub fn inject(
        self,
        tab: &CapTable,
        cptr: CPtr,
        fabric: &mut Fabric,
        dest: EndpointId,
        tenant: TenantId,
        data: &[u8],
    ) -> Result<(), OpKernelError> {
        self.inject_as(tab, cptr, fabric, dest, tenant, data, self.flow)
    }

    pub fn inject_as(
        self,
        tab: &CapTable,
        cptr: CPtr,
        fabric: &mut Fabric,
        dest: EndpointId,
        tenant: TenantId,
        data: &[u8],
        flow: FlowClass,
    ) -> Result<(), OpKernelError> {
        if flow != self.flow {
            return Err(OpKernelError::ClassMismatch);
        }
        require_opkernel_bind(tab, cptr).map_err(|_| OpKernelError::NotBound)?;
        let cap = tab.lookup(cptr).map_err(OpKernelError::Cap)?;
        let named = Self::from_cap(cap)?;
        if named != self {
            return Err(OpKernelError::NotBound);
        }
        if !cap.rights.contains(CapRights::SUBMIT) {
            return Err(OpKernelError::NotBound);
        }
        let msg = Message::new(
            dest,
            cap.badge,
            self.inject_flags(),
            ChipletRoute::LOCAL,
            tenant,
            data,
        )
        .map_err(OpKernelError::Fabric)?
        .with_flow(self.flow)
        .with_phase(Phase::Exchange);
        // Checked send: `tenant` must be `tab`'s owner, and the owner must
        // own `dest` or hold an Endpoint+WRITE cap on it.
        fabric.send_as(tab, msg).map_err(OpKernelError::Fabric)
    }
}

/// Tree + Curl / Harmonic is the existing Hodge refuse. Ring and torus
/// never set TREE_OFFLOAD, so any class may bind to them.
pub fn compatible(topology: CollectiveKind, flow: FlowClass) -> Result<(), HodgeError> {
    if topology.tree_offload() {
        match flow {
            FlowClass::Gradient => Ok(()),
            FlowClass::Curl => Err(HodgeError::CurlOnTree),
            FlowClass::Harmonic => Err(HodgeError::HarmonicTreeReduce),
        }
    } else {
        Ok(())
    }
}

/// Host red-team clip: Tree+Harmonic → [`HodgeError::HarmonicTreeReduce`].
///
/// Existing [`compatible`] / [`OperatorKernelHandle::bind`] path only.
/// **Not** SoftNoI fabric-class Curl ring (that stays on
/// `[redteam] fabric-class admit/refuse`). CurlOnTree is the sibling
/// `hodge-curl-tree` attack, not this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HodgeHarmonicTreeReport {
    /// Tree+Gradient binds (tree offload is the right topology).
    pub gradient_tree_ok: bool,
    /// Torus+Harmonic binds (homology on a cycle; no TREE_OFFLOAD).
    pub harmonic_plain_ok: bool,
    /// Tree+Harmonic bind refuses as [`HodgeError::HarmonicTreeReduce`].
    pub harmonic_tree_refuse: bool,
}

impl HodgeHarmonicTreeReport {
    pub fn all_ok(&self) -> bool {
        self.gradient_tree_ok && self.harmonic_plain_ok && self.harmonic_tree_refuse
    }
}

/// Tree+Gradient admits; Torus+Harmonic admits; Tree+Harmonic →
/// [`HodgeError::HarmonicTreeReduce`]. SoftNoI Curl ring stays elsewhere.
pub fn run_hodge_harmonic_tree_demo() -> HodgeHarmonicTreeReport {
    let gradient_tree_ok =
        OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Gradient)
            .is_ok();
    let harmonic_plain_ok =
        OperatorKernelHandle::bind(OpKernelId(2), CollectiveKind::Torus, FlowClass::Harmonic)
            .is_ok();
    let harmonic_tree_refuse =
        OperatorKernelHandle::bind(OpKernelId(3), CollectiveKind::Tree, FlowClass::Harmonic)
            == Err(HodgeError::HarmonicTreeReduce)
            && compatible(CollectiveKind::Tree, FlowClass::Harmonic)
                == Err(HodgeError::HarmonicTreeReduce);

    // Fabric meter agrees: TREE_OFFLOAD + Harmonic is the same refuse.
    let mut q = HodgeQuota::generous();
    let admit_refuse = q.admit(FlowClass::Harmonic, true) == Err(HodgeError::HarmonicTreeReduce);
    let mut q_plain = HodgeQuota::generous();
    let plain_admit = q_plain.admit(FlowClass::Harmonic, false).is_ok();

    HodgeHarmonicTreeReport {
        gradient_tree_ok,
        harmonic_plain_ok: harmonic_plain_ok && plain_admit,
        harmonic_tree_refuse: harmonic_tree_refuse && admit_refuse,
    }
}

/// Host red-team clip: Tree+Curl → [`HodgeError::CurlOnTree`].
///
/// Existing [`compatible`] / [`OperatorKernelHandle::bind`] path only.
/// Sibling of `hodge-harmonic-tree` / [`HarmonicTreeReduce`] — **not** a
/// SoftNoI fabric-class Curl ring rehash (`[redteam] fabric-class
/// admit/refuse` stays separate).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HodgeCurlTreeReport {
    /// Tree+Gradient binds (tree offload is the right topology).
    pub gradient_tree_ok: bool,
    /// Ring+Curl binds (curl is a ring; no TREE_OFFLOAD).
    pub curl_plain_ok: bool,
    /// Tree+Curl bind refuses as [`HodgeError::CurlOnTree`].
    pub curl_tree_refuse: bool,
}

impl HodgeCurlTreeReport {
    pub fn all_ok(&self) -> bool {
        self.gradient_tree_ok && self.curl_plain_ok && self.curl_tree_refuse
    }
}

/// Tree+Gradient admits; Ring+Curl admits; Tree+Curl →
/// [`HodgeError::CurlOnTree`]. SoftNoI fabric-class Curl ring stays elsewhere.
pub fn run_hodge_curl_tree_demo() -> HodgeCurlTreeReport {
    let gradient_tree_ok =
        OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Gradient)
            .is_ok();
    let curl_plain_ok =
        OperatorKernelHandle::bind(OpKernelId(2), CollectiveKind::Ring, FlowClass::Curl).is_ok();
    let curl_tree_refuse =
        OperatorKernelHandle::bind(OpKernelId(3), CollectiveKind::Tree, FlowClass::Curl)
            == Err(HodgeError::CurlOnTree)
            && compatible(CollectiveKind::Tree, FlowClass::Curl) == Err(HodgeError::CurlOnTree);

    // Fabric meter agrees: TREE_OFFLOAD + Curl is the same refuse.
    let mut q = HodgeQuota::generous();
    let admit_refuse = q.admit(FlowClass::Curl, true) == Err(HodgeError::CurlOnTree);
    let mut q_plain = HodgeQuota::generous();
    let plain_admit = q_plain.admit(FlowClass::Curl, false).is_ok();

    HodgeCurlTreeReport {
        gradient_tree_ok,
        curl_plain_ok: curl_plain_ok && plain_admit,
        curl_tree_refuse: curl_tree_refuse && admit_refuse,
    }
}

/// Host red-team report for OperatorKernel class-mismatch refuse.
///
/// Sell line `[redteam] attack=opkernel-class-mismatch` — existing
/// [`OperatorKernelHandle::admit_as`] / [`OperatorKernelHandle::inject_as`]
/// only. A Tree+Gradient handle asked to admit as Harmonic or inject as Curl
/// → [`OpKernelError::ClassMismatch`], refused **before** Hodge quota or the
/// fabric run: quota counters untouched, nothing queued on the endpoint.
/// Matched class admits and injects. **Not** CurlOnTree / HarmonicTreeReduce
/// (bind-time topology refuse) / ClassNotAuthorized (FlowQuota badge) /
/// SoftNoI fabric-class rehash; no new opcodes; software path only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpKernelClassMismatchReport {
    /// Matched class: `admit_as(Gradient)` + `inject` on Tree+Gradient admit.
    pub matched_ok: bool,
    /// `admit_as(Harmonic)` → `ClassMismatch`, quota untouched.
    pub admit_refused: bool,
    /// `inject_as(Curl)` → `ClassMismatch`, endpoint queue still empty.
    pub inject_refused: bool,
}

impl OpKernelClassMismatchReport {
    pub fn all_ok(&self) -> bool {
        self.matched_ok && self.admit_refused && self.inject_refused
    }
}

/// Tree+Gradient handle: matched class admits/injects; caller-named
/// Harmonic / Curl → [`OpKernelError::ClassMismatch`] before quota or fabric.
pub fn run_opkernel_class_mismatch_demo() -> OpKernelClassMismatchReport {
    let tenant = TenantId(1);
    let Ok(h) =
        OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Gradient)
    else {
        return OpKernelClassMismatchReport {
            matched_ok: false,
            admit_refused: false,
            inject_refused: false,
        };
    };
    let mut caps = CapTable::new(tenant);
    let mut fabric = Fabric::new();
    let (Ok(cptr), Ok(ep)) = (h.mint(&mut caps), fabric.create_endpoint(tenant)) else {
        return OpKernelClassMismatchReport {
            matched_ok: false,
            admit_refused: false,
            inject_refused: false,
        };
    };

    // Refuse first, on a fresh quota: counters must not move.
    let mut q = HodgeQuota::generous();
    let grad0 = q.remain(FlowClass::Gradient);
    let harm0 = q.remain(FlowClass::Harmonic);
    let admit_refused = h.admit_as(&mut q, FlowClass::Harmonic)
        == Err(OpKernelError::ClassMismatch)
        && q.remain(FlowClass::Gradient) == grad0
        && q.remain(FlowClass::Harmonic) == harm0;

    let inject_refused = h.inject_as(
        &caps,
        cptr,
        &mut fabric,
        ep,
        tenant,
        b"wrong-class",
        FlowClass::Curl,
    ) == Err(OpKernelError::ClassMismatch)
        && fabric.pending_as(tenant, ep).ok() == Some(0);

    let matched_ok = h.admit_as(&mut q, FlowClass::Gradient).is_ok()
        && h.inject(&caps, cptr, &mut fabric, ep, tenant, b"allreduce")
            .is_ok()
        && fabric
            .recv_as(tenant, ep)
            .is_ok_and(|m| m.payload() == b"allreduce" && m.header.flow == FlowClass::Gradient);

    OpKernelClassMismatchReport {
        matched_ok,
        admit_refused,
        inject_refused,
    }
}

/// Host red-team report for OperatorKernel inject refused by the fabric.
///
/// Sell line `[redteam] attack=opkernel-fabric` — existing
/// [`OperatorKernelHandle::inject`] only. The handle, cap and class all
/// check out, so the refusal comes from the fabric step and surfaces as the
/// [`OpKernelError::Fabric`] wrapper:
/// - payload past [`crate::fabric::MAX_MSG_BYTES`] → `Message::new` →
///   `Fabric(PayloadTooLarge)`;
/// - destination endpoint owned by another tenant, no Endpoint+WRITE cap →
///   [`Fabric::send_as`] → `Fabric(NoSuchEndpoint)`.
///
/// Both refuse before Hodge admit: the caller's per-tenant quota does not
/// move and nothing is queued. An in-bounds inject to the caller's own
/// endpoint admits. **Not** fabric-queue-full / hodge-quota /
/// opkernel-class-mismatch rehash; no Fabric API change, no CapTable
/// change; software path only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpKernelFabricReport {
    /// In-bounds inject to the caller's own endpoint admits and is received.
    pub own_ok: bool,
    /// Oversized payload → `OpKernelError::Fabric(FabricError::PayloadTooLarge)`.
    pub payload_refused: bool,
    /// Foreign endpoint, no cap → `OpKernelError::Fabric(FabricError::NoSuchEndpoint)`.
    pub foreign_dest_refused: bool,
    /// Refusals left the caller's Hodge quota and both queues untouched.
    pub no_charge: bool,
}

impl OpKernelFabricReport {
    pub fn all_ok(&self) -> bool {
        self.own_ok && self.payload_refused && self.foreign_dest_refused && self.no_charge
    }
}

/// Bound Tree+Gradient handle with a valid cap: fabric refuses are wrapped
/// as [`OpKernelError::Fabric`]; the in-bounds own-endpoint inject admits.
pub fn run_opkernel_fabric_demo() -> OpKernelFabricReport {
    const FAIL: OpKernelFabricReport = OpKernelFabricReport {
        own_ok: false,
        payload_refused: false,
        foreign_dest_refused: false,
        no_charge: false,
    };
    let tenant = TenantId(1);
    let other = TenantId(2);
    let Ok(h) =
        OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Gradient)
    else {
        return FAIL;
    };
    let mut caps = CapTable::new(tenant);
    let mut fabric = Fabric::new();
    let (Ok(cptr), Ok(own), Ok(foreign)) = (
        h.mint(&mut caps),
        fabric.create_endpoint(tenant),
        fabric.create_endpoint(other),
    ) else {
        return FAIL;
    };

    let grad0 = fabric.remain_for(tenant, FlowClass::Gradient);
    let over = [0xA5u8; crate::fabric::MAX_MSG_BYTES + 1];
    let payload_refused = h.inject(&caps, cptr, &mut fabric, own, tenant, &over)
        == Err(OpKernelError::Fabric(FabricError::PayloadTooLarge));
    let foreign_dest_refused = h.inject(&caps, cptr, &mut fabric, foreign, tenant, b"probe")
        == Err(OpKernelError::Fabric(FabricError::NoSuchEndpoint));
    let no_charge = fabric.remain_for(tenant, FlowClass::Gradient) == grad0
        && fabric.pending_as(tenant, own).ok() == Some(0)
        && fabric.pending_as(other, foreign).ok() == Some(0);

    let own_ok = h
        .inject(&caps, cptr, &mut fabric, own, tenant, b"allreduce")
        .is_ok()
        && fabric
            .recv_as(tenant, own)
            .is_ok_and(|m| m.payload() == b"allreduce" && m.header.flow == FlowClass::Gradient);

    OpKernelFabricReport {
        own_ok,
        payload_refused,
        foreign_dest_refused,
        no_charge,
    }
}

/// BIND is required. Without it the handle is inert (same as SpectralCut).
pub fn require_opkernel_bind(tab: &CapTable, cptr: CPtr) -> Result<&Capability, CapError> {
    tab.require(cptr, CapKind::OperatorKernel, CapRights::BIND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::CapTable;
    use crate::types::TenantId;

    fn tab() -> CapTable {
        CapTable::new(TenantId(1))
    }

    #[test]
    fn fabric_class_from_collective_type() {
        assert_eq!(CollectiveKind::Tree.fabric_class(), FlowClass::Gradient);
        assert_eq!(CollectiveKind::Ring.fabric_class(), FlowClass::Curl);
        assert_eq!(CollectiveKind::Torus.fabric_class(), FlowClass::Harmonic);
    }

    #[test]
    fn hodge_harmonic_tree_demo_refuses() {
        let r = run_hodge_harmonic_tree_demo();
        assert!(r.gradient_tree_ok, "Tree+Gradient must bind: {r:?}");
        assert!(r.harmonic_plain_ok, "Torus+Harmonic must bind: {r:?}");
        assert!(
            r.harmonic_tree_refuse,
            "Tree+Harmonic must be HarmonicTreeReduce: {r:?}"
        );
        assert!(r.all_ok(), "{r:?}");
    }

    #[test]
    fn hodge_curl_tree_demo_refuses() {
        let r = run_hodge_curl_tree_demo();
        assert!(r.gradient_tree_ok, "Tree+Gradient must bind: {r:?}");
        assert!(r.curl_plain_ok, "Ring+Curl must bind: {r:?}");
        assert!(r.curl_tree_refuse, "Tree+Curl must be CurlOnTree: {r:?}");
        assert!(r.all_ok(), "{r:?}");
    }

    #[test]
    fn tree_binds_gradient_only() {
        assert!(OperatorKernelHandle::bind(
            OpKernelId(1),
            CollectiveKind::Tree,
            FlowClass::Gradient
        )
        .is_ok());
        assert_eq!(
            OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Curl)
                .unwrap_err(),
            HodgeError::CurlOnTree
        );
        assert_eq!(
            OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Harmonic)
                .unwrap_err(),
            HodgeError::HarmonicTreeReduce
        );
    }

    #[test]
    fn ring_and_torus_accept_all_classes() {
        for kind in [CollectiveKind::Ring, CollectiveKind::Torus] {
            for flow in [FlowClass::Gradient, FlowClass::Curl, FlowClass::Harmonic] {
                OperatorKernelHandle::bind(OpKernelId(2), kind, flow).unwrap();
            }
        }
    }

    #[test]
    fn admit_respects_hodge_tree_policy() {
        let tree =
            OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Gradient)
                .unwrap();
        let mut q = HodgeQuota::generous();
        tree.admit(&mut q).unwrap();
        assert_eq!(q.remain(FlowClass::Gradient), 63);

        let harm = OperatorKernelHandle {
            id: OpKernelId(9),
            topology: CollectiveKind::Tree,
            flow: FlowClass::Harmonic,
        };
        assert_eq!(
            harm.admit(&mut HodgeQuota::generous()).unwrap_err(),
            HodgeError::HarmonicTreeReduce
        );
        let curl = OperatorKernelHandle {
            id: OpKernelId(8),
            topology: CollectiveKind::Tree,
            flow: FlowClass::Curl,
        };
        assert_eq!(
            curl.admit(&mut HodgeQuota::generous()).unwrap_err(),
            HodgeError::CurlOnTree
        );
    }

    #[test]
    fn torus_harmonic_admits_without_tree() {
        let h =
            OperatorKernelHandle::bind(OpKernelId(3), CollectiveKind::Torus, FlowClass::Harmonic)
                .unwrap();
        let mut q = HodgeQuota::generous();
        h.admit(&mut q).unwrap();
        assert!(!h.inject_flags().tree_offload());
        assert_eq!(q.remain(FlowClass::Harmonic), 63);
    }

    #[test]
    fn opkernel_fabric_demo_all_ok() {
        let r = run_opkernel_fabric_demo();
        assert!(r.own_ok, "own-endpoint inject admits: {r:?}");
        assert!(
            r.payload_refused,
            "oversized payload → OpKernelError::Fabric(PayloadTooLarge)"
        );
        assert!(
            r.foreign_dest_refused,
            "foreign endpoint → OpKernelError::Fabric(NoSuchEndpoint)"
        );
        assert!(
            r.no_charge,
            "fabric refuses charge no Hodge quota, queue nothing"
        );
        assert!(r.all_ok());
    }

    #[test]
    fn missing_or_out_of_range_cptr_is_not_bound() {
        // require_opkernel_bind runs before the cap lookup and maps every
        // lookup failure (EmptySlot / InvalidCptr) to NotBound, so the
        // lookup wrapper after it cannot fire on this path.
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let caps = tab();
        let h = OperatorKernelHandle::bind(OpKernelId(8), CollectiveKind::Ring, FlowClass::Curl)
            .unwrap();
        for cptr in [CPtr(0), CPtr(u16::MAX)] {
            assert_eq!(
                h.inject(&caps, cptr, &mut fabric, ep, TenantId(1), b"x")
                    .unwrap_err(),
                OpKernelError::NotBound
            );
        }
        assert_eq!(fabric.pending_unchecked(ep).unwrap(), 0);
    }

    #[test]
    fn opkernel_class_mismatch_demo_all_ok() {
        let r = run_opkernel_class_mismatch_demo();
        assert!(r.matched_ok, "Tree+Gradient matched admit/inject: {r:?}");
        assert!(
            r.admit_refused,
            "admit_as(Harmonic) → ClassMismatch, quota untouched"
        );
        assert!(
            r.inject_refused,
            "inject_as(Curl) → ClassMismatch, nothing queued"
        );
        assert!(r.all_ok());
    }

    #[test]
    fn wrong_class_refused_before_quota() {
        let h =
            OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Gradient)
                .unwrap();
        let mut q = HodgeQuota::generous();
        assert_eq!(
            h.admit_as(&mut q, FlowClass::Harmonic).unwrap_err(),
            OpKernelError::ClassMismatch
        );
        assert_eq!(q.remain(FlowClass::Gradient), 64);
        assert_eq!(q.remain(FlowClass::Harmonic), 64);
    }

    #[test]
    fn inject_tree_gradient_ok_wrong_class_refused() {
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let mut caps = tab();
        let h =
            OperatorKernelHandle::bind(OpKernelId(4), CollectiveKind::Tree, FlowClass::Gradient)
                .unwrap();
        let cptr = h.mint(&mut caps).unwrap();
        h.inject(&caps, cptr, &mut fabric, ep, TenantId(1), b"allreduce")
            .unwrap();
        let got = fabric.recv_unchecked(ep).unwrap();
        assert_eq!(got.payload(), b"allreduce");
        assert_eq!(got.header.flow, FlowClass::Gradient);
        assert!(got.header.flags.tree_offload());

        assert_eq!(
            h.inject_as(
                &caps,
                cptr,
                &mut fabric,
                ep,
                TenantId(1),
                b"nope",
                FlowClass::Harmonic,
            )
            .unwrap_err(),
            OpKernelError::ClassMismatch
        );
        assert_eq!(fabric.pending_unchecked(ep).unwrap(), 0);
    }

    #[test]
    fn inject_ring_curl_and_torus_harmonic() {
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let mut caps = tab();

        let ring = OperatorKernelHandle::bind(OpKernelId(5), CollectiveKind::Ring, FlowClass::Curl)
            .unwrap();
        let rp = ring.mint(&mut caps).unwrap();
        ring.inject(&caps, rp, &mut fabric, ep, TenantId(1), b"ring")
            .unwrap();
        let got = fabric.recv_unchecked(ep).unwrap();
        assert_eq!(got.header.flow, FlowClass::Curl);
        assert!(got.header.flags.ring_reserve());
        assert!(!got.header.flags.tree_offload());

        let torus =
            OperatorKernelHandle::bind(OpKernelId(6), CollectiveKind::Torus, FlowClass::Harmonic)
                .unwrap();
        let tp = torus.mint(&mut caps).unwrap();
        torus
            .inject(&caps, tp, &mut fabric, ep, TenantId(1), b"cycle")
            .unwrap();
        let got = fabric.recv_unchecked(ep).unwrap();
        assert_eq!(got.header.flow, FlowClass::Harmonic);
        assert!(!got.header.flags.tree_offload());
    }

    #[test]
    fn missing_bind_or_foreign_table_refuses() {
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let mut caps = tab();
        let h = OperatorKernelHandle::bind(OpKernelId(7), CollectiveKind::Ring, FlowClass::Curl)
            .unwrap();
        let weak = caps
            .mint(
                Capability::new(
                    CapKind::OperatorKernel,
                    CapRights(CapRights::READ),
                    h.id.0,
                    TenantId(1),
                )
                .with_badge(h.badge()),
            )
            .unwrap();
        assert_eq!(
            h.inject(&caps, weak, &mut fabric, ep, TenantId(1), &[])
                .unwrap_err(),
            OpKernelError::NotBound
        );

        let other = CapTable::new(TenantId(2));
        assert_eq!(
            h.inject(&other, CPtr(0), &mut fabric, ep, TenantId(2), &[])
                .unwrap_err(),
            OpKernelError::NotBound
        );
        assert!(!other.holds(CapKind::OperatorKernel, h.id.0));
    }

    #[test]
    fn mint_derive_revoke_parent_empties_child() {
        let mut caps = tab();
        let h =
            OperatorKernelHandle::bind(OpKernelId(10), CollectiveKind::Tree, FlowClass::Gradient)
                .unwrap();
        let parent = h.mint(&mut caps).unwrap();
        let child = caps
            .derive(parent, CapRights(CapRights::READ | CapRights::BIND))
            .unwrap();
        assert_eq!(caps.lookup(child).unwrap().kind, CapKind::OperatorKernel);
        assert_eq!(
            caps.lookup(child).unwrap().parent,
            Some(caps.lookup(parent).unwrap().cdt())
        );
        caps.revoke(parent).unwrap();
        assert_eq!(caps.lookup(parent).unwrap_err(), CapError::EmptySlot);
        assert_eq!(
            require_opkernel_bind(&caps, child).unwrap_err(),
            CapError::EmptySlot
        );
        assert!(!caps.holds(CapKind::OperatorKernel, 10));
    }

    #[test]
    fn from_u8_roundtrip() {
        assert_eq!(CollectiveKind::from_u8(0), Some(CollectiveKind::Tree));
        assert_eq!(CollectiveKind::from_u8(1), Some(CollectiveKind::Ring));
        assert_eq!(CollectiveKind::from_u8(2), Some(CollectiveKind::Torus));
        assert_eq!(CollectiveKind::from_u8(3), None);
        let h =
            OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Torus, FlowClass::Harmonic)
                .unwrap();
        assert_eq!(
            OperatorKernelHandle::from_badge(OpKernelId(1), h.badge()),
            Some(h)
        );
    }

    const ALL_KINDS: [CollectiveKind; 3] = [
        CollectiveKind::Tree,
        CollectiveKind::Ring,
        CollectiveKind::Torus,
    ];
    const ALL_FLOWS: [FlowClass; 3] = [FlowClass::Gradient, FlowClass::Curl, FlowClass::Harmonic];

    #[test]
    fn badge_packs_topology_low_byte_flow_high_byte_for_every_bindable_pair() {
        let mut bound = 0;
        for kind in ALL_KINDS {
            for flow in ALL_FLOWS {
                let Ok(h) = OperatorKernelHandle::bind(OpKernelId(11), kind, flow) else {
                    continue;
                };
                bound += 1;
                assert_eq!(h.badge(), kind as u64 | ((flow as u64) << 8));
                assert_eq!(h.badge() >> 16, 0, "badge uses bits 0..15 only");
                assert_eq!(
                    OperatorKernelHandle::from_badge(OpKernelId(11), h.badge()),
                    Some(h)
                );
                assert_eq!(CollectiveKind::from_u8(kind as u8), Some(kind));
            }
        }
        // Tree+Gradient plus all three classes on Ring and on Torus.
        assert_eq!(bound, 7);
        assert_eq!(CollectiveKind::Tree.as_str(), "tree");
        assert_eq!(CollectiveKind::Ring.as_str(), "ring");
        assert_eq!(CollectiveKind::Torus.as_str(), "torus");
    }

    #[test]
    fn from_badge_refuses_tree_curl_tree_harmonic_and_unknown_bytes() {
        let id = OpKernelId(1);
        let pack = |t: u64, f: u64| t | (f << 8);
        // Decoding re-runs the bind policy, so a forged Tree+Curl / Tree+Harmonic
        // badge cannot reconstruct a handle that bind would have refused.
        assert_eq!(OperatorKernelHandle::from_badge(id, pack(0, 1)), None);
        assert_eq!(OperatorKernelHandle::from_badge(id, pack(0, 2)), None);
        // Unknown topology / flow bytes.
        assert_eq!(OperatorKernelHandle::from_badge(id, pack(3, 0)), None);
        assert_eq!(OperatorKernelHandle::from_badge(id, pack(0xff, 1)), None);
        assert_eq!(OperatorKernelHandle::from_badge(id, pack(1, 3)), None);
        assert_eq!(OperatorKernelHandle::from_badge(id, pack(2, 0xff)), None);
        for v in [3u8, 0x7f, u8::MAX] {
            assert_eq!(CollectiveKind::from_u8(v), None);
        }
    }

    #[test]
    fn from_cap_requires_operator_kernel_kind_and_takes_id_from_object() {
        let h =
            OperatorKernelHandle::bind(OpKernelId(21), CollectiveKind::Ring, FlowClass::Harmonic)
                .unwrap();
        let ok = Capability::new(
            CapKind::OperatorKernel,
            CapRights::OPKERNEL_FULL,
            21,
            TenantId(1),
        )
        .with_badge(h.badge());
        assert_eq!(OperatorKernelHandle::from_cap(&ok), Ok(h));
        let other_obj = Capability::new(
            CapKind::OperatorKernel,
            CapRights::OPKERNEL_FULL,
            22,
            TenantId(1),
        )
        .with_badge(h.badge());
        assert_eq!(
            OperatorKernelHandle::from_cap(&other_obj).unwrap().id,
            OpKernelId(22)
        );
        // Same badge on a non-OperatorKernel cap is not a handle.
        let mem = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 21, TenantId(1))
            .with_badge(h.badge());
        assert_eq!(
            OperatorKernelHandle::from_cap(&mem),
            Err(OpKernelError::NotBound)
        );
        // Right kind, forged Tree+Curl badge.
        let forged = Capability::new(
            CapKind::OperatorKernel,
            CapRights::OPKERNEL_FULL,
            21,
            TenantId(1),
        )
        .with_badge(1 << 8);
        assert_eq!(
            OperatorKernelHandle::from_cap(&forged),
            Err(OpKernelError::NotBound)
        );
    }

    #[test]
    fn inject_flags_are_async_with_topology_bits_only() {
        let tree =
            OperatorKernelHandle::bind(OpKernelId(1), CollectiveKind::Tree, FlowClass::Gradient)
                .unwrap();
        assert_eq!(
            tree.inject_flags(),
            MsgFlags(MsgFlags::ASYNC | MsgFlags::TREE_OFFLOAD)
        );
        for flow in ALL_FLOWS {
            let ring =
                OperatorKernelHandle::bind(OpKernelId(2), CollectiveKind::Ring, flow).unwrap();
            assert_eq!(
                ring.inject_flags(),
                MsgFlags(MsgFlags::ASYNC | MsgFlags::RING_RESERVE)
            );
            let torus =
                OperatorKernelHandle::bind(OpKernelId(3), CollectiveKind::Torus, flow).unwrap();
            assert_eq!(torus.inject_flags(), MsgFlags(MsgFlags::ASYNC));
            assert!(!torus.inject_flags().is_sync());
            assert!(!torus.inject_flags().is_grant());
        }
    }

    #[test]
    fn inject_with_bind_but_no_submit_is_not_bound_and_queues_nothing() {
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let mut caps = tab();
        let h = OperatorKernelHandle::bind(OpKernelId(12), CollectiveKind::Ring, FlowClass::Curl)
            .unwrap();
        let full = h.mint(&mut caps).unwrap();
        let bind_only = caps
            .derive(full, CapRights(CapRights::READ | CapRights::BIND))
            .unwrap();
        assert!(require_opkernel_bind(&caps, bind_only).is_ok());
        assert_eq!(
            h.inject(&caps, bind_only, &mut fabric, ep, TenantId(1), b"x")
                .unwrap_err(),
            OpKernelError::NotBound
        );
        assert_eq!(fabric.pending_unchecked(ep).unwrap(), 0);
        // The parent with SUBMIT still injects.
        h.inject(&caps, full, &mut fabric, ep, TenantId(1), b"x")
            .unwrap();
        assert_eq!(fabric.pending_unchecked(ep).unwrap(), 1);
    }

    #[test]
    fn inject_through_cap_naming_a_different_handle_is_not_bound() {
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let mut caps = tab();
        let minted =
            OperatorKernelHandle::bind(OpKernelId(5), CollectiveKind::Ring, FlowClass::Curl)
                .unwrap();
        let cptr = minted.mint(&mut caps).unwrap();
        // Same id, different class: the class check passes (self.flow is used),
        // but the cap names Ring+Curl, not Ring+Gradient.
        let other_class =
            OperatorKernelHandle::bind(OpKernelId(5), CollectiveKind::Ring, FlowClass::Gradient)
                .unwrap();
        // Same topology and class, different id.
        let other_id =
            OperatorKernelHandle::bind(OpKernelId(6), CollectiveKind::Ring, FlowClass::Curl)
                .unwrap();
        // Same id and class, different topology.
        let other_topo =
            OperatorKernelHandle::bind(OpKernelId(5), CollectiveKind::Torus, FlowClass::Curl)
                .unwrap();
        for h in [other_class, other_id, other_topo] {
            assert_eq!(
                h.inject(&caps, cptr, &mut fabric, ep, TenantId(1), b"x")
                    .unwrap_err(),
                OpKernelError::NotBound,
                "{h:?}"
            );
        }
        assert_eq!(fabric.pending_unchecked(ep).unwrap(), 0);
    }

    #[test]
    fn injected_header_carries_badge_phase_route_and_sender() {
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let mut caps = tab();
        let h = OperatorKernelHandle::bind(OpKernelId(13), CollectiveKind::Torus, FlowClass::Curl)
            .unwrap();
        let cptr = h.mint(&mut caps).unwrap();
        h.inject(&caps, cptr, &mut fabric, ep, TenantId(1), b"abc")
            .unwrap();
        let got = fabric.recv_unchecked(ep).unwrap();
        assert_eq!(got.header.dest, ep);
        assert_eq!(got.header.badge, h.badge());
        assert_eq!(got.header.flags, h.inject_flags());
        assert_eq!(got.header.route, ChipletRoute::LOCAL);
        assert_eq!(got.header.sender_tenant, TenantId(1));
        assert_eq!(got.header.flow, FlowClass::Curl);
        assert_eq!(got.header.phase, Phase::Exchange);
        assert_eq!(got.header.n_caps, 0);
        assert_eq!(got.payload(), b"abc");
    }

    #[test]
    fn inject_with_forged_sender_tenant_is_refused_by_checked_send() {
        let mut fabric = Fabric::new();
        let ep = fabric.create_endpoint(TenantId(1)).unwrap();
        let mut caps = tab();
        let h =
            OperatorKernelHandle::bind(OpKernelId(14), CollectiveKind::Tree, FlowClass::Gradient)
                .unwrap();
        let cptr = h.mint(&mut caps).unwrap();
        // tab is owned by tenant 1; the message claims tenant 2.
        assert_eq!(
            h.inject(&caps, cptr, &mut fabric, ep, TenantId(2), b"x")
                .unwrap_err(),
            OpKernelError::Fabric(FabricError::NoSuchEndpoint)
        );
        assert_eq!(fabric.pending_unchecked(ep).unwrap(), 0);
    }

    #[test]
    fn admit_as_matched_charges_quota_until_exhausted() {
        let h = OperatorKernelHandle::bind(OpKernelId(15), CollectiveKind::Ring, FlowClass::Curl)
            .unwrap();
        let mut q = HodgeQuota { remain: [5, 2, 5] };
        h.admit_as(&mut q, FlowClass::Curl).unwrap();
        h.admit_as(&mut q, FlowClass::Curl).unwrap();
        assert_eq!(q.remain(FlowClass::Curl), 0);
        assert_eq!(
            h.admit_as(&mut q, FlowClass::Curl).unwrap_err(),
            OpKernelError::Hodge(HodgeError::QuotaExceeded)
        );
        // Mismatch is still ClassMismatch, not QuotaExceeded, on an empty class.
        assert_eq!(
            h.admit_as(&mut q, FlowClass::Gradient).unwrap_err(),
            OpKernelError::ClassMismatch
        );
        assert_eq!(q.remain, [5, 0, 5], "other classes untouched");
    }
}

//! Atomic admission of a workload's DMA buffers to the software SMMU.
//!
//! A failed batch leaves the entire table unchanged, including stream bindings,
//! page tables, address allocation, ATC state and the submit SID. Staging is a
//! bounded copy of [`IommuMap`], with no allocation or undo log. This API needs
//! exclusive access to the table; it is not a hardware transaction. Capabilities
//! must come from the caller's authorized capability lookup, as for `map`.

use crate::caps::Capability;
use crate::iommu::{IommuMap, MapError, MapRequest, MappedRegion, MAX_MAPS};

/// One buffer and the capability authorizing its pin.
#[derive(Clone, Copy, Debug)]
pub struct MappingRequest<'a> {
    pub cap: &'a Capability,
    pub mapping: MapRequest,
}

/// Identifies the first failed request; no successful prefix is published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappingFailure {
    pub request_index: usize,
    pub cause: MapError,
}

/// Committed regions in request order. Unused slots are not exposed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappingBatch {
    regions: [Option<MappedRegion>; MAX_MAPS],
    len: usize,
}

impl MappingBatch {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<&MappedRegion> {
        self.regions.get(index).and_then(Option::as_ref)
    }

    pub fn iter(&self) -> impl Iterator<Item = &MappedRegion> {
        self.regions[..self.len].iter().flatten()
    }
}

impl IommuMap {
    /// Atomic admission using caller-owned staging storage. Every nonempty
    /// bounded call replaces scratch's previous contents before staging, so
    /// scratch can be reused after success or refusal. On failure only scratch
    /// may contain a partial plan; the live table remains unchanged. Empty or
    /// oversized calls do not touch either table.
    ///
    /// The caller controls storage placement (e.g. a preallocated host buffer).
    /// Constructing scratch as a local still consumes a full table on that
    /// caller's stack. This reduces the admission frame's staging requirement;
    /// it is not a bound on the entire call chain or a hardware transaction.
    pub fn map_batch_with_scratch(
        &mut self,
        requests: &[MappingRequest<'_>],
        scratch: &mut Self,
    ) -> Result<MappingBatch, MappingFailure> {
        if requests.len() > MAX_MAPS {
            return Err(MappingFailure {
                request_index: MAX_MAPS,
                cause: MapError::TableFull,
            });
        }
        if requests.is_empty() {
            return Ok(MappingBatch {
                regions: [None; MAX_MAPS],
                len: 0,
            });
        }
        scratch.copy_state_from(self);
        let result = scratch.apply_batch(requests)?;
        self.copy_state_from(scratch);
        Ok(result)
    }

    /// Pin all buffers, publishing the staged table only after every request
    /// passes the existing `map` checks. Returns regions in request order.
    ///
    /// Empty batches are a no-op. More than `MAX_MAPS` requests are rejected
    /// before staging. Other failures identify the offending request. No new
    /// wire format, syscall or hardware driver is introduced. This copies a
    /// full software table; account for that stack/CPU cost before integrating
    /// it into a kernel hot path. Existing single-buffer APIs are unchanged.
    pub fn map_batch(
        &mut self,
        requests: &[MappingRequest<'_>],
    ) -> Result<MappingBatch, MappingFailure> {
        if requests.len() > MAX_MAPS {
            return Err(MappingFailure {
                request_index: MAX_MAPS,
                cause: MapError::TableFull,
            });
        }
        if requests.is_empty() {
            return Ok(MappingBatch {
                regions: [None; MAX_MAPS],
                len: 0,
            });
        }
        let mut staged = self.clone();
        let result = staged.apply_batch(requests)?;
        *self = staged;
        Ok(result)
    }

    fn apply_batch(
        &mut self,
        requests: &[MappingRequest<'_>],
    ) -> Result<MappingBatch, MappingFailure> {
        let mut result = MappingBatch {
            regions: [None; MAX_MAPS],
            len: requests.len(),
        };
        for (index, request) in requests.iter().enumerate() {
            result.regions[index] = Some(self.map(request.cap, request.mapping).map_err(
                |cause| MappingFailure {
                    request_index: index,
                    cause,
                },
            )?);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::iommu::{StreamId, MAX_CDS};
    use crate::types::{ChipletId, PhysAddr, TenantId, TileId};

    fn cap(tenant: u32) -> Capability {
        Capability::new(
            CapKind::Memory,
            CapRights::MEM_FULL,
            tenant,
            TenantId(tenant),
        )
        .with_generation(1)
    }

    fn sid(tile: u16) -> u32 {
        StreamId::accel(ChipletId(0), TileId(tile), 0).raw()
    }

    fn request(cap: &Capability, stream_id: u32, pa: u64) -> MappingRequest<'_> {
        MappingRequest {
            cap,
            mapping: MapRequest::pin_stream(PhysAddr(pa), 4096, stream_id),
        }
    }

    fn snapshot(table: &IommuMap) -> String {
        format!("{table:?}")
    }

    #[test]
    fn foreign_tenant_batch_on_owner_sid_is_cross_tenant_and_leaves_table() {
        let a = cap(1);
        let b = cap(2);
        let mut table = IommuMap::new();
        let live = table.map(&a, request(&a, sid(1), 0x1000).mapping).unwrap();
        table.set_sid(&a, StreamId::from_raw(sid(1))).unwrap();
        table.resolve_ats(live.stream_id, live.iova).unwrap();
        let before = snapshot(&table);
        assert_eq!(
            table.map_batch(&[request(&b, sid(1), 0x9000)]),
            Err(MappingFailure {
                request_index: 0,
                cause: MapError::CrossTenant,
            })
        );
        assert_eq!(snapshot(&table), before);
        assert_eq!(
            table.resolve_submit(live.stream_id, live.iova, Some(a.tenant)),
            Ok(live.guest_pa)
        );
        assert_eq!(
            table.resolve_submit(live.stream_id, live.iova, Some(b.tenant)),
            Err(MapError::CrossTenant)
        );
    }

    #[test]
    fn same_sid_overlap_refuses_and_adjacent_ranges_admit() {
        let a = cap(1);
        let mut table = IommuMap::new();
        let first = table.map_batch(&[request(&a, sid(1), 0x1000)]).unwrap();
        let before = snapshot(&table);
        assert_eq!(
            table.map_batch(&[request(&a, sid(1), 0x1800)]),
            Err(MappingFailure {
                request_index: 0,
                cause: MapError::Overlap,
            })
        );
        assert_eq!(snapshot(&table), before);
        let adjacent = table
            .map_batch(&[request(&a, sid(1), 0x2000), request(&a, sid(1), 0x3000)])
            .unwrap();
        assert_eq!(adjacent.len(), 2);
        assert_eq!(table.len(), 3);
        assert_eq!(
            table.resolve_stream(sid(1), first.get(0).unwrap().iova),
            Some(PhysAddr(0x1000))
        );
        assert_eq!(
            table.resolve_stream(sid(1), adjacent.get(0).unwrap().iova),
            Some(PhysAddr(0x2000))
        );
        assert_eq!(
            table.resolve_stream(sid(1), adjacent.get(1).unwrap().iova),
            Some(PhysAddr(0x3000))
        );
    }

    #[test]
    fn zero_length_and_overflow_identify_the_request_and_publish_nothing() {
        let a = cap(1);
        let mut table = IommuMap::new();
        let before = snapshot(&table);
        let mut zero = request(&a, sid(1), 0x1000);
        zero.mapping.len = 0;
        assert_eq!(
            table.map_batch(&[request(&a, sid(1), 0x2000), zero]),
            Err(MappingFailure {
                request_index: 1,
                cause: MapError::BadRange,
            })
        );
        assert_eq!(snapshot(&table), before);
        assert_eq!(
            table.map_batch(&[request(&a, sid(1), u64::MAX - 8)]),
            Err(MappingFailure {
                request_index: 0,
                cause: MapError::BadRange,
            })
        );
        assert_eq!(snapshot(&table), before);
        assert!(table.is_empty());
        assert_eq!(table.ste_count(), 0);
    }

    #[test]
    fn ssid_out_of_range_after_valid_prefix_rolls_back_stream_capture() {
        let a = cap(1);
        let mut table = IommuMap::new();
        let before = snapshot(&table);
        let bad_sid = StreamId::accel(ChipletId(0), TileId(1), MAX_CDS as u8).raw();
        assert_eq!(
            table.map_batch(&[request(&a, sid(1), 0x1000), request(&a, bad_sid, 0x3000)]),
            Err(MappingFailure {
                request_index: 1,
                cause: MapError::StreamAbort,
            })
        );
        assert_eq!(snapshot(&table), before);
        assert_eq!(
            table.stream_state(StreamId::from_raw(sid(1))),
            crate::iommu::StreamState::Unbound
        );
        let retried = table.map_batch(&[request(&a, sid(1), 0x1000)]).unwrap();
        assert_eq!(retried.len(), 1);
        assert_eq!(
            table.resolve_stream(sid(1), retried.get(0).unwrap().iova),
            Some(PhysAddr(0x1000))
        );
    }

    #[test]
    fn failed_peer_batch_does_not_clear_owner_submit_sid_or_atc() {
        let a = cap(1);
        let b = cap(2);
        let mut table = IommuMap::new();
        let live = table.map(&a, request(&a, sid(1), 0x1000).mapping).unwrap();
        table.set_sid(&a, StreamId::from_raw(sid(1))).unwrap();
        table.resolve_ats(live.stream_id, live.iova).unwrap();
        table.resolve_ats(live.stream_id, live.iova).unwrap();
        assert!(table.atc_hits() > 0);
        let before = snapshot(&table);
        let mut bad = request(&b, sid(2), 0x9000);
        bad.mapping.len = 0;
        assert_eq!(
            table.map_batch(&[request(&b, sid(2), 0x7000), bad]),
            Err(MappingFailure {
                request_index: 1,
                cause: MapError::BadRange,
            })
        );
        assert_eq!(snapshot(&table), before);
        assert_eq!(table.submit_sid(), Some(StreamId::from_raw(sid(1))));
        assert_eq!(
            table.resolve_submit(live.stream_id, live.iova, Some(a.tenant)),
            Ok(live.guest_pa)
        );
        assert_eq!(table.ste_count(), 1);
        assert!(table.translate_stream(sid(2), PhysAddr(0x7000)).is_none());
    }

    #[test]
    fn two_tenant_batch_keeps_foreign_resolve_and_unmap_refused() {
        let a = cap(1);
        let b = cap(2);
        let mut table = IommuMap::new();
        let batch = table
            .map_batch(&[request(&a, sid(1), 0x1000), request(&b, sid(2), 0x9000)])
            .unwrap();
        let ra = *batch.get(0).unwrap();
        let rb = *batch.get(1).unwrap();
        assert_eq!(ra.tenant, a.tenant);
        assert_eq!(rb.tenant, b.tenant);
        assert_ne!(ra.iova, rb.iova);
        table.set_sid(&a, StreamId::from_raw(sid(1))).unwrap();
        assert_eq!(
            table.resolve_submit(ra.stream_id, ra.iova, Some(b.tenant)),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            table.resolve_result(rb.stream_id, rb.iova, Some(a.tenant)),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            table.translate_result(sid(1), PhysAddr(0x9000), Some(a.tenant)),
            Err(MapError::WrongStream)
        );
        let before = snapshot(&table);
        assert_eq!(table.unmap_for(&b, ra.iova), Err(MapError::CrossTenant));
        assert_eq!(table.unmap_for(&a, rb.iova), Err(MapError::CrossTenant));
        assert_eq!(snapshot(&table), before);
        assert_eq!(
            table.resolve_stream(ra.stream_id, ra.iova),
            Some(ra.guest_pa)
        );
        assert_eq!(
            table.resolve_stream(rb.stream_id, rb.iova),
            Some(rb.guest_pa)
        );
    }

    #[test]
    fn scratch_cross_tenant_refusal_does_not_publish_partial_peer_plan() {
        let a = cap(1);
        let b = cap(2);
        let mut table = IommuMap::new();
        let mut scratch = IommuMap::new();
        let live = table.map(&a, request(&a, sid(1), 0x1000).mapping).unwrap();
        scratch
            .map(&b, request(&b, sid(2), 0x5000).mapping)
            .unwrap();
        let before = snapshot(&table);
        assert_eq!(
            table.map_batch_with_scratch(
                &[request(&b, sid(2), 0x9000), request(&b, sid(1), 0xb000)],
                &mut scratch,
            ),
            Err(MappingFailure {
                request_index: 1,
                cause: MapError::CrossTenant,
            })
        );
        assert_eq!(snapshot(&table), before);
        assert_eq!(
            table.resolve_stream(live.stream_id, live.iova),
            Some(live.guest_pa)
        );
        assert!(table.translate_stream(sid(2), PhysAddr(0x9000)).is_none());
        let retry = table
            .map_batch_with_scratch(&[request(&b, sid(2), 0x9000)], &mut scratch)
            .unwrap();
        assert_eq!(retry.len(), 1);
        assert_eq!(
            table.resolve_stream(sid(2), retry.get(0).unwrap().iova),
            Some(PhysAddr(0x9000))
        );
        assert_eq!(
            table.resolve_stream(live.stream_id, live.iova),
            Some(live.guest_pa)
        );
    }

    #[test]
    fn mapping_batch_hides_unused_slots_and_failed_batch_exposes_none() {
        let a = cap(1);
        let mut table = IommuMap::new();
        let empty = table.map_batch(&[]).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.get(0), None);
        assert_eq!(empty.iter().count(), 0);
        let batch = table
            .map_batch(&[request(&a, sid(1), 0x1000), request(&a, sid(1), 0x3000)])
            .unwrap();
        assert_eq!(batch.len(), 2);
        assert!(batch.get(0).is_some());
        assert!(batch.get(1).is_some());
        assert_eq!(batch.get(2), None);
        assert_eq!(batch.get(MAX_MAPS), None);
        assert_eq!(batch.iter().count(), 2);
        let before = snapshot(&table);
        let mut bad = request(&a, sid(1), 0x5000);
        bad.mapping.len = 0;
        assert!(table.map_batch(&[bad]).is_err());
        assert_eq!(snapshot(&table), before);
        assert_eq!(table.len(), 2);
    }
}

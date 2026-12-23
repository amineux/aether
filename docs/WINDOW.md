# Typed memory windows (honest stub)

**Falsifier: CXL.mem window stays killed as a milestone.** This is a
thin software stub. CXL.mem is **inspiration for typed fabric memory**,
not a product claim and not a calendar item.

## What this is

A host/kernel range Soft SMMU / `AccelDevice` can pin with a stream ID
and Memory+MAP rights:

```text
TypedWindow { base, len, kind: Hbm | CxlMemStub | Dram, sid }
```

- `IommuMap::map_window` / `unmap_window` (and `map_window_sid`).
- Wrong SID → `MapError::WrongStream`.
- Foreign-tenant pin → `MapError::CrossTenant`.
- SpectralCut `bind_window` / `allow_window` → `CutError::CrossCut` if
  the window belongs to another tenant.
- Optional `EventRing` lines: `WindowMap`, `WindowRefuse`.
- Host tests (`cargo test -p aether-core window`). QEMU CXL
  (`cxl-type3`, CXL.host) is **not** used.
- Red-team sell line: `[redteam] attack=typed-window-sid result=refused`
  (`run_typed_window_sid_demo` → `WrongStream`; exploration stub only).

`CxlMemStub` maps to the existing typed place `MemorySpace::CxlRegion`.
Coherent remote load is still refused without `UNIFIED`.

`unmap_window(cap, sid, iova)` selects the pin on `sid` before checking
its owning tenant. SVA streams may reuse the same numeric address, including
an address allocated to a typed window on another stream. An interior address
still names the whole selected pin. Removal and ATC invalidation affect that
stream; other streams' mappings remain live. The helper uses the shared
`unmap_stream` path: a foreign pin returns `CrossTenant`, including when the
fallback pin also has the wrong SID; an owned pin on the wrong SID returns
`WrongStream`. Refusals preserve all pins and cached translations.

## What this is not

- Not a CXL.mem Host-managed Device Memory decoder
- Not QEMU `cxl-type3` / CXL.host / `.mem` silicon
- Not cache-coherent fabric memory
- Not a SpecForge Y2H1 “CXL region objects” check-off
- Not a reason to say Aether “has CXL”

See [YEAR2_PLAN.md](YEAR2_PLAN.md) (KILL as milestones) and
[ROADMAP.md](ROADMAP.md). Hardware CXL.mem still requires partner silicon
and a real window decoder; this tree does not pretend it landed.

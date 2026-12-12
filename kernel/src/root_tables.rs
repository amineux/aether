//! Private frame ownership: initial tables, image spans, mmap and COW copies.
//! This is not a complete aspace ledger: borrowed tables,
//! shared COW template references, capabilities and DMA have separate lifetimes.
//! No removal/root-reuse API exists until those lifetimes are accounted for.

#[derive(Clone, Copy)]
struct Entry<const F: usize> {
    root: u64,
    frames: [u64; F],
    len: usize,
    image: Option<(u64, u64)>,
}

#[derive(Clone)]
pub struct RootTables<const R: usize, const F: usize> {
    entries: [Entry<F>; R],
}

impl<const R: usize, const F: usize> RootTables<R, F> {
    pub const fn new() -> Self {
        Self {
            entries: [Entry {
                root: 0,
                frames: [0; F],
                len: 0,
                image: None,
            }; R],
        }
    }

    /// Metadata-only, all-or-nothing transfer of newly allocated private tables.
    /// The caller proves physical ownership and keeps the root unpublished until
    /// success. Never infer ownership from copied page-table pointers.
    pub fn record(&mut self, root: u64, frames: &[u64]) -> bool {
        if root == 0
            || root & 0xFFF != 0
            || frames.is_empty()
            || frames.len() > F
            || !frames.contains(&root)
            || self.frames(root).is_some()
        {
            return false;
        }
        for (i, &pa) in frames.iter().enumerate() {
            if pa == 0
                || pa & 0xFFF != 0
                || frames[..i].contains(&pa)
                || self.entries.iter().any(|e| {
                    e.frames[..e.len].contains(&pa)
                        || e.image.is_some_and(|(lo, hi)| lo <= pa && pa < hi)
                })
            {
                return false;
            }
        }
        let Some(entry) = self.entries.iter_mut().find(|e| e.root == 0) else {
            return false;
        };
        entry.frames[..frames.len()].copy_from_slice(frames);
        entry.len = frames.len();
        entry.root = root;
        true
    }

    /// Retain an exclusively reserved boot-image span with the initial tables.
    /// The caller holds its allocator reservation until the infallible copy and
    /// commit finish. Preflight every alias before publishing either record;
    /// refusal leaves reservation/table rollback to the caller.
    pub fn record_image(&mut self, root: u64, frames: &[u64], image: (u64, u64)) -> bool {
        let (lo, hi) = image;
        let Some(bytes) = hi.checked_sub(lo) else {
            return false;
        };
        if lo == 0
            || lo & 0xFFF != 0
            || hi & 0xFFF != 0
            || bytes == 0
            || bytes > 2 * 1024 * 1024
            || frames.iter().any(|&pa| lo <= pa && pa < hi)
            || self.entries.iter().any(|e| {
                e.frames[..e.len].iter().any(|&pa| lo <= pa && pa < hi)
                    || e.image.is_some_and(|(start, end)| lo < end && start < hi)
            })
        {
            return false;
        }
        if !self.record(root, frames) {
            return false;
        }
        // record succeeded, so this entry exists; no fallible operation follows.
        self.entries
            .iter_mut()
            .find(|e| e.root == root)
            .unwrap()
            .image = Some(image);
        true
    }

    pub fn image(&self, root: u64) -> Option<(u64, u64)> {
        self.entries
            .iter()
            .find(|e| e.root != 0 && e.root == root)?
            .image
    }

    /// Append a whole anonymous transaction before its undo journal is dropped.
    /// Callers serialize page-table updates and prove these frames are newly
    /// owned. Refusal preserves every record and leaves rollback to the caller.
    pub fn append(&mut self, root: u64, frames: &[u64]) -> bool {
        let Some(index) = self
            .entries
            .iter()
            .position(|e| e.root != 0 && e.root == root)
        else {
            return false;
        };
        let len = self.entries[index].len;
        if frames.len() > F - len {
            return false;
        }
        for (i, &pa) in frames.iter().enumerate() {
            if pa == 0
                || pa & 0xFFF != 0
                || frames[..i].contains(&pa)
                || self.entries.iter().any(|e| {
                    e.frames[..e.len].contains(&pa)
                        || e.image.is_some_and(|(lo, hi)| lo <= pa && pa < hi)
                })
            {
                return false;
            }
        }
        let entry = &mut self.entries[index];
        entry.frames[len..len + frames.len()].copy_from_slice(frames);
        entry.len += frames.len();
        true
    }

    /// Atomic two-root table transfer for boot COW setup. Stage metadata only;
    /// a refusal on either root must leave both live records unchanged.
    #[allow(dead_code)] // COW setup is currently x86-only; host tests cover it.
    pub fn append_pair(&mut self, first: (u64, &[u64]), second: Option<(u64, &[u64])>) -> bool {
        if second.is_some_and(|(root, _)| root == first.0) {
            return false;
        }
        let mut staged = self.clone();
        if !staged.append(first.0, first.1) {
            return false;
        }
        if let Some((root, frames)) = second {
            if !staged.append(root, frames) {
                return false;
            }
        }
        *self = staged;
        true
    }

    pub fn frames(&self, root: u64) -> Option<&[u64]> {
        self.entries
            .iter()
            .find(|e| e.root != 0 && e.root == root)
            .map(|e| &e.frames[..e.len])
    }
}

//! Stage frames for a private, unpublished page-table tree. Build must only
//! modify these owned frames, never install/register the new root or mutate
//! borrowed tables. Record ownership atomically before returning a root.
//! The record callback is metadata-only: it must not publish hardware/root state.

pub fn build_private<const N: usize>(
    mut allocate: impl FnMut() -> Option<u64>,
    mut free: impl FnMut(u64),
    build: impl FnOnce([u64; N]) -> Option<u64>,
    record: impl FnOnce(u64, &[u64]) -> bool,
) -> Option<u64> {
    let mut frames = [0; N];
    let mut count = 0;
    while count < N {
        let Some(frame) = allocate() else {
            for frame in frames[..count].iter().rev() {
                free(*frame);
            }
            return None;
        };
        frames[count] = frame;
        count += 1;
    }
    let result = build(frames).filter(|root| record(*root, &frames));
    if result.is_none() {
        for frame in frames.iter().rev() {
            free(*frame);
        }
    }
    result
}

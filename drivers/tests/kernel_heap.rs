//! Exercise the actual optional kernel heap, substituting only the lock.
mod sync {
    pub struct SpinLock<T>(std::sync::Mutex<T>);
    impl<T> SpinLock<T> {
        pub const fn new(value: T) -> Self {
            Self(std::sync::Mutex::new(value))
        }
        pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.0.lock().unwrap()
        }
    }
}
#[path = "../../kernel/src/mm/heap.rs"]
mod heap;

// One test owns this integration binary's heap state. No live pointers at init.
#[test]
fn heap_refuses_invalid_alignment_without_panicking_or_consuming_space() {
    heap::init();
    // SAFETY: this test exclusively owns the static heap. Only non-null,
    // in-capacity results are read/written within their requested sizes;
    // no allocation is accessed after the reset below.
    let first = unsafe { heap::alloc(32, 16) };
    assert!(!first.is_null());
    unsafe { std::ptr::write_bytes(first, 0xa5, 32) };
    let before = heap::remaining();
    assert!(unsafe { heap::alloc(1, usize::MAX) }.is_null());
    assert_eq!(heap::remaining(), before);
    for alignment in [17, 24, 48, 65, usize::MAX - 1] {
        assert!(unsafe { heap::alloc(1, alignment) }.is_null());
        assert_eq!(heap::remaining(), before);
    }
    assert!(unsafe { heap::alloc(usize::MAX, 16) }.is_null());
    assert!(unsafe { heap::alloc(1, 1usize << (usize::BITS - 1)) }.is_null());
    assert_eq!(heap::remaining(), before);
    assert_eq!(unsafe { std::slice::from_raw_parts(first, 32) }, &[0xa5; 32]);
    let next = unsafe { heap::alloc(16, 16) };
    assert_eq!(next as usize, first as usize + 32);

    // Returned ranges have their requested power-of-two alignment, are disjoint,
    // and charge alignment padding as well as payload against capacity.
    let mut last_end = next as usize + 16;
    for align in [0usize, 1, 2, 4, 8, 16, 32, 64, 256, 4096] {
        let before = heap::remaining();
        let ptr = unsafe { heap::alloc(19, align) };
        assert!(!ptr.is_null());
        let addr = ptr as usize;
        assert_eq!(addr % align.max(16), 0);
        assert!(addr >= last_end);
        assert_eq!(before - heap::remaining(), addr - last_end + 19);
        unsafe { std::ptr::write_bytes(ptr, 0x5a, 19) };
        last_end = addr + 19;
    }
    assert_eq!(unsafe { std::slice::from_raw_parts(first, 32) }, &[0xa5; 32]);
    // No pointer is used again after resetting the test heap.
    heap::init();
    let all = unsafe { heap::alloc(heap::HEAP_SIZE, 16) };
    assert_eq!(all, first);
    assert_eq!(heap::remaining(), 0);
    assert!(unsafe { heap::alloc(1, 16) }.is_null());
    assert_eq!(heap::remaining(), 0);
}

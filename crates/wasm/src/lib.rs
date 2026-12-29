//! What the browser app needs from Rust. A few plain functions on shared memory, so that no generated
//! glue code is needed. Hashes are defined in docs/protocol.md §3.

/// Memory for the page to write into. It is reused and never freed.
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    Box::leak(vec![0u8; len].into_boxed_slice()).as_mut_ptr()
}

/// # Safety
/// `data` must hold `len` bytes, and `out` 32.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hash(data: *const u8, len: usize, out: *mut u8) {
    // SAFETY: promised by the caller.
    let (data, out) =
        unsafe { (std::slice::from_raw_parts(data, len), std::slice::from_raw_parts_mut(out, 32)) };
    out.copy_from_slice(blake3::hash(data).as_bytes());
}

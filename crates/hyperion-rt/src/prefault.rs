//! Pre-faulting: touch memory in `prepare` so the first RT block does not take page faults.
//!
//! Fresh allocations (especially zeroed ones: `vec![0.0; n]` maps shared zero pages lazily) are
//! only committed when first written. [`prefault`] writes one byte per page; [`prefault_stack`]
//! commits the top of the current thread's stack. Call both from `prepare` / thread start-up, not
//! per block.

use core::mem::MaybeUninit;

/// Page granularity used for touching. 4 KiB covers every supported platform (larger pages are
/// simply touched more than once).
pub const PAGE_SIZE: usize = 4096;

/// Stack bytes committed by [`prefault_stack`].
pub const STACK_PREFAULT_BYTES: usize = 64 * 1024;

/// Writes one byte per page of `buf` (the byte is rewritten with its own value, so contents are
/// unchanged). Not needed per block; call after allocating or resizing RT buffers.
pub fn prefault<T>(buf: &mut [T]) {
    let len = core::mem::size_of_val(buf);
    let base = buf.as_mut_ptr().cast::<MaybeUninit<u8>>();
    let mut offset = 0;
    while offset < len {
        // SAFETY: `offset < len` stays inside the exclusively borrowed buffer; bytes are accessed
        // as `MaybeUninit<u8>` (any content, including padding, is valid) and written back
        // unchanged; volatile keeps the compiler from eliding the touch.
        unsafe {
            let p = base.add(offset);
            p.write_volatile(p.read_volatile());
        }
        offset += PAGE_SIZE;
    }
    if len > 0 {
        // SAFETY: as above, last byte of the buffer.
        unsafe {
            let p = base.add(len - 1);
            p.write_volatile(p.read_volatile());
        }
    }
}

/// Commits [`STACK_PREFAULT_BYTES`] of the calling thread's stack below the current frame, so RT
/// code that uses deep stack frames does not fault on first use. Call at RT thread start.
#[inline(never)]
pub fn prefault_stack() {
    #[allow(clippy::large_stack_arrays)] // the whole point: occupy and touch stack pages
    let mut area = [MaybeUninit::<u8>::uninit(); STACK_PREFAULT_BYTES];
    let mut offset = STACK_PREFAULT_BYTES;
    while offset > 0 {
        offset = offset.saturating_sub(PAGE_SIZE);
        // SAFETY: in-bounds write of a `MaybeUninit<u8>`; volatile so the touch is kept. Pages are
        // touched from the top (nearest the caller) down, the order stack guard pages expect.
        unsafe {
            area.as_mut_ptr()
                .add(offset)
                .write_volatile(MaybeUninit::new(0))
        };
    }
    core::hint::black_box(&area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefault_keeps_contents() {
        let mut v: Vec<f32> = (0..10_000u16).map(f32::from).collect();
        prefault(&mut v);
        assert!(
            v.iter()
                .enumerate()
                .all(|(i, &x)| x.to_bits() == (i as f32).to_bits())
        );
        let mut zeroed = vec![0u64; 100_000];
        prefault(&mut zeroed);
        assert!(zeroed.iter().all(|&x| x == 0));
        prefault::<u8>(&mut []);
        let mut padded = vec![(1u8, 2u32); 3000];
        prefault(&mut padded);
        assert!(padded.iter().all(|&p| p == (1, 2)));
    }

    #[test]
    fn prefault_stack_runs() {
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(prefault_stack)
            .expect("spawn")
            .join()
            .expect("join");
    }
}

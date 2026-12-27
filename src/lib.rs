//! Slab allocator for `no_std` systems. It uses multiple fixed-size slabs with
//! blocks of different sizes (`64` to `4096` bytes) and a
//! [buddy_system_allocator] for slab refills, blocks larger than `4096` bytes,
//! and requests with alignment greater than `4096` bytes.
//!
//! All slabs start empty and lazily allocate tiered batches from the backing
//! [`buddy_system_allocator::Heap<32>`] on demand (`4 KiB` for `64..=2048 B`
//! slabs and `8 KiB` for `4096 B` slabs). When a full batch cannot be satisfied,
//! the refill size halves repeatedly down to a single `BLK_SIZE` block.
//! [`Heap`] routes slab-sized requests with a branchless `leading_zeros` index
//! calculation into a homogeneous slab array, provides no internal
//! synchronization, and requires `&mut self` for operations.
//!
//! It's based on <https://github.com/weclaw1/slab_allocator>.
//!
//! [buddy_system_allocator]: https://docs.rs/buddy_system_allocator/latest/buddy_system_allocator/

#![no_std]

extern crate alloc;

use alloc::alloc::Layout;
use core::ptr::NonNull;

#[cfg(test)]
mod tests;

mod slab;
use slab::Slab;

/// Minimum initial heap size (32 KiB) and granularity required by [`Heap::new`].
const MIN_HEAP_SIZE: usize = 0x8000;
/// Base-2 logarithm of the smallest slab block size (`64` bytes).
const MIN_SLAB_SHIFT: u32 = 6;
/// Largest request size or alignment served by a slab (`4096` bytes).
const MAX_SLAB_SIZE: usize = 4096;
/// Number of slab tiers (`64`, `128`, `256`, `512`, `1024`, `2048`, `4096` bytes).
const NUM_SLAB_TIERS: usize = 7;

/// Per-tier `(block_size, refill_blocks)` configuration for [`Heap::slabs`].
///
/// Cold startup across all seven tiers totals `6 * 4 KiB + 8 KiB = 32 KiB`,
/// matching [`MIN_HEAP_SIZE`].
const SLAB_TIERS: [(usize, usize); NUM_SLAB_TIERS] = [
    (64, 64),
    (128, 32),
    (256, 16),
    (512, 8),
    (1024, 4),
    (2048, 2),
    (4096, 2),
];

const _: () = {
    let mut i = 0;
    let mut total_cold_bytes = 0;
    while i < NUM_SLAB_TIERS {
        let (block_size, refill_blocks) = SLAB_TIERS[i];
        assert!(block_size == 1usize << (MIN_SLAB_SHIFT + i as u32));
        assert!(block_size >= core::mem::size_of::<usize>());
        assert!(block_size <= MAX_SLAB_SIZE);
        assert!(refill_blocks >= 1);
        assert!(refill_blocks.is_power_of_two());
        let chunk = match refill_blocks.checked_mul(block_size) {
            Some(bytes) => bytes,
            None => panic!("slab refill size overflow"),
        };
        total_cold_bytes += chunk;
        i += 1;
    }
    assert!(1usize << (MIN_SLAB_SHIFT + NUM_SLAB_TIERS as u32 - 1) == MAX_SLAB_SIZE);
    assert!(total_cold_bytes == MIN_HEAP_SIZE);
};

/// Error type returned when an allocation fails (for example, out of memory).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct AllocError;

/// A heap allocator backed by seven fixed-block-size slabs (`64`..=`4096`
/// bytes) and a [`buddy_system_allocator::Heap<32>`].
///
/// Requests with both size and alignment up to `4096` bytes are routed via
/// branchless slab indexing to the smallest slab whose block size accommodates
/// `max(layout.size(), layout.align())`; requests with size or alignment
/// greater than `4096` bytes are forwarded directly to
/// [`buddy_system_allocator::Heap<32>`]. Additional memory regions
/// can be added at runtime via [`Heap::add_memory`].
///
/// `Heap` is not internally synchronized and requires `&mut self` for
/// allocations and deallocations.
pub struct Heap {
    slabs: [Slab; NUM_SLAB_TIERS],
    buddy_allocator: buddy_system_allocator::Heap<32>,
}

impl Heap {
    /// Creates a new heap with the given `heap_start_addr` and `heap_size`.
    ///
    /// All slabs start empty and the initial `[heap_start_addr, heap_start_addr + heap_size)`
    /// range is managed by the backing buddy allocator until requested by slabs or
    /// large allocations.
    ///
    /// # Safety
    ///
    /// - `heap_start_addr` must be valid, writable, and unused by anything else
    ///   for the entire `[heap_start_addr, heap_start_addr + heap_size)` range.
    /// - `heap_start_addr + heap_size` must not overflow `usize`.
    /// - The memory region must outlive the returned `Heap` and any active
    ///   allocations obtained from it.
    ///
    /// # Panics
    ///
    /// Panics if `heap_start_addr` is not `4096`-byte aligned, `heap_size < 0x8000`,
    /// or `heap_size` is not a multiple of `0x8000`.
    pub unsafe fn new(heap_start_addr: usize, heap_size: usize) -> Heap {
        assert!(
            heap_start_addr % 4096 == 0,
            "Start address should be page aligned"
        );
        assert!(
            heap_size >= MIN_HEAP_SIZE,
            "Heap size should be greater or equal to minimum heap size"
        );
        assert!(
            heap_size % MIN_HEAP_SIZE == 0,
            "Heap size should be a multiple of minimum heap size"
        );
        Heap {
            slabs: core::array::from_fn(|_| Slab::new_empty()),
            buddy_allocator: {
                let mut buddy = buddy_system_allocator::Heap::<32>::new();
                buddy.init(heap_start_addr, heap_size);
                buddy
            },
        }
    }

    /// Adds memory to the backing buddy allocator.
    ///
    /// The `[heap_start_addr, heap_start_addr + heap_size)` range may be
    /// non-contiguous with previously registered heap regions.
    ///
    /// # Safety
    ///
    /// - `heap_start_addr` must be valid, writable, unused by anything else,
    ///   and must not overlap with regions already managed by this `Heap`.
    /// - `heap_start_addr + heap_size` must not overflow `usize`.
    /// - The memory region must outlive this `Heap` and any active allocations
    ///   obtained from it.
    ///
    /// # Panics
    ///
    /// Panics if `heap_start_addr` or `heap_size` is not `4096`-byte aligned.
    pub unsafe fn add_memory(&mut self, heap_start_addr: usize, heap_size: usize) {
        assert!(
            heap_start_addr % 4096 == 0,
            "Start address should be page aligned"
        );
        assert!(
            heap_size % 4096 == 0,
            "Add Heap size should be a multiple of page size"
        );
        self.buddy_allocator
            .add_to_heap(heap_start_addr, heap_start_addr + heap_size);
    }

    /// Computes the slab tier index for `key = max(layout.size(), layout.align())`
    /// without branches.
    ///
    /// Callers must ensure `key <= MAX_SLAB_SIZE` so the returned index is in
    /// `0..NUM_SLAB_TIERS`.
    #[inline]
    pub(crate) const fn slab_index(key: usize) -> usize {
        let n = key.saturating_sub(1) | ((1usize << MIN_SLAB_SHIFT) - 1);
        (usize::BITS - MIN_SLAB_SHIFT - n.leading_zeros()) as usize
    }

    /// Cold slow path that refills `self.slabs[idx]` from `self.buddy_allocator`.
    #[cold]
    #[inline(never)]
    fn refill_slab(&mut self, idx: usize) -> Result<usize, AllocError> {
        let (block_size, refill_blocks) = SLAB_TIERS[idx];
        self.slabs[idx].refill(block_size, refill_blocks, &mut self.buddy_allocator)
    }

    /// Allocates a memory block satisfying `layout`, returning its starting
    /// address on success.
    ///
    /// When `max(layout.size(), layout.align()) <= 4096`, selects the smallest
    /// slab whose block size is at least `max(layout.size(), layout.align())`
    /// using branchless `leading_zeros` indexing. Otherwise
    /// (`layout.size() > 4096 || layout.align() > 4096`), delegates to
    /// [`buddy_system_allocator::Heap<32>`].
    ///
    /// Time complexity is `O(1)` when the target slab has a free block, and
    /// bounded `O(1)` on slab refill (tiered `4 KiB` / `8 KiB` batches with
    /// halving fallback down to a single `BLK_SIZE` block) or buddy allocation
    /// (constant `ORDER = 32`).
    ///
    /// # Errors
    ///
    /// Returns `Err(AllocError)` if the heap cannot satisfy the request (including
    /// when a slab refill cannot obtain even a single `BLK_SIZE` block from the
    /// buddy allocator).
    #[inline]
    pub fn allocate(&mut self, layout: Layout) -> Result<usize, AllocError> {
        let key = layout.size().max(layout.align());
        if key <= MAX_SLAB_SIZE {
            let idx = Self::slab_index(key);
            debug_assert!(idx < NUM_SLAB_TIERS);
            // SAFETY: `key <= MAX_SLAB_SIZE` guarantees `idx < NUM_SLAB_TIERS`.
            if let Some(addr) = unsafe { self.slabs.get_unchecked_mut(idx) }.pop() {
                return Ok(addr);
            }
            return self.refill_slab(idx);
        }
        self.buddy_allocator
            .alloc(layout)
            .map(|ptr| ptr.as_ptr() as usize)
            .map_err(|_| AllocError)
    }

    /// Frees a previously allocated block at `ptr`.
    ///
    /// Routes the deallocation strictly according to `layout` using the same
    /// branchless slab index as [`Heap::allocate`]: blocks routed to a slab are
    /// pushed back onto that slab's free list in `O(1)` time (and are not
    /// returned to the buddy allocator), while blocks routed to the buddy
    /// allocator are freed with buddy coalescing (which scans the free list of
    /// the corresponding order, `O(k)` in the number of free blocks of that
    /// order).
    ///
    /// # Safety
    ///
    /// - `ptr` must have been returned by a previous call to [`Heap::allocate`]
    ///   on this same `Heap` and must not have already been deallocated.
    /// - `layout` must match the exact `Layout` passed to [`Heap::allocate`];
    ///   passing a different layout routes the pointer to the wrong allocator
    ///   and causes undefined behavior.
    ///
    /// # Panics
    ///
    /// Panics if `ptr == 0` when `layout` routes to the buddy allocator.
    #[inline]
    pub unsafe fn deallocate(&mut self, ptr: usize, layout: Layout) {
        let key = layout.size().max(layout.align());
        if key <= MAX_SLAB_SIZE {
            let idx = Self::slab_index(key);
            debug_assert!(idx < NUM_SLAB_TIERS);
            // SAFETY: `key <= MAX_SLAB_SIZE` guarantees `idx < NUM_SLAB_TIERS`.
            self.slabs.get_unchecked_mut(idx).deallocate(ptr);
        } else {
            self.buddy_allocator
                .dealloc(NonNull::new(ptr as *mut u8).unwrap(), layout);
        }
    }

    /// Returns bounds `(min, max)` on the usable size of a successful
    /// allocation created with `layout`.
    ///
    /// For slab-routed layouts, returns `(layout.size(), BLK_SIZE)`. For
    /// layouts routed to the buddy allocator (`size > 4096 || align > 4096`),
    /// currently returns `(layout.size(), layout.size())` (even though the
    /// buddy allocator internally rounds block sizes up to a power of two).
    #[inline]
    pub fn usable_size(&self, layout: Layout) -> (usize, usize) {
        let key = layout.size().max(layout.align());
        if key <= MAX_SLAB_SIZE {
            let block_size = 1usize << (MIN_SLAB_SHIFT + Self::slab_index(key) as u32);
            (layout.size(), block_size)
        } else {
            (layout.size(), layout.size())
        }
    }

    /// Returns the total size of memory managed by this heap in bytes.
    pub fn total_bytes(&self) -> usize {
        self.buddy_allocator.stats_total_bytes()
    }

    /// Returns the number of allocated bytes currently in use.
    ///
    /// Slab-routed allocations are counted by their slab block size (`BLK_SIZE`),
    /// while buddy-routed allocations are counted by the power-of-two block size
    /// allocated from `buddy_allocator`. Free blocks cached in slab free lists
    /// are excluded.
    pub fn used_bytes(&self) -> usize {
        let slab_free_bytes: usize = self
            .slabs
            .iter()
            .enumerate()
            .map(|(i, slab)| slab.free_blocks() << (MIN_SLAB_SHIFT + i as u32))
            .sum();
        self.buddy_allocator.stats_alloc_actual() - slab_free_bytes
    }

    /// Returns available memory size in bytes (`self.total_bytes() - self.used_bytes()`),
    /// covering both unallocated buddy pool memory and free blocks cached in
    /// slab free lists.
    pub fn available_bytes(&self) -> usize {
        self.total_bytes() - self.used_bytes()
    }
}

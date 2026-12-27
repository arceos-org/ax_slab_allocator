//! Fixed-block-size slab backed by an intrusive singly-linked free list.

use super::AllocError;

/// A slab managing fixed-size blocks via an intrusive free list.
///
/// The block size and nominal refill count are supplied by the owning [`Heap`]
/// on refill and accounting paths, keeping all slab tiers structurally
/// identical on the `pop`/`deallocate` hot path.
///
/// Callers must ensure `block_size` is at least `size_of::<usize>()` (to store
/// an intrusive [`FreeBlock`] pointer) and a power of two at most `4096`, and
/// that `refill_blocks` is a nonzero power of two whose product with
/// `block_size` does not overflow `usize`.
pub struct Slab {
    free_block_list: FreeBlockList,
}

impl Slab {
    /// Creates an empty [`Slab`] containing zero free blocks.
    pub const fn new_empty() -> Slab {
        Slab {
            free_block_list: FreeBlockList::new_empty(),
        }
    }

    /// Returns the number of free blocks currently cached in this slab.
    #[inline]
    pub fn free_blocks(&self) -> usize {
        self.free_block_list.len()
    }

    /// Pops the head block from the free list, returning its starting address.
    #[inline]
    pub fn pop(&mut self) -> Option<usize> {
        self.free_block_list.pop().map(|block| block.addr())
    }

    /// Splits `[start_addr, start_addr + num_of_blocks * block_size)` into
    /// `num_of_blocks` blocks and pushes them onto the free list in reverse
    /// order so `start_addr` ends up at the head and fresh allocations proceed
    /// in ascending address order.
    ///
    /// # Safety
    ///
    /// - `start_addr + num_of_blocks * block_size` must not overflow `usize`.
    /// - `[start_addr, start_addr + num_of_blocks * block_size)` must be valid,
    ///   writable, unused memory aligned for [`FreeBlock`] and outliving this
    ///   slab.
    pub unsafe fn grow(&mut self, start_addr: usize, block_size: usize, num_of_blocks: usize) {
        let mut head = self.free_block_list.head.take();
        let mut addr = start_addr + num_of_blocks * block_size;
        for _ in 0..num_of_blocks {
            addr -= block_size;
            let new_block = &mut *(addr as *mut FreeBlock);
            new_block.next = head;
            head = Some(new_block);
        }
        self.free_block_list.head = head;
        self.free_block_list.len += num_of_blocks;
    }

    /// Refills this slab from `buddy`, halving the requested block count from
    /// `refill_blocks` down to `1` block on allocation failure.
    ///
    /// When a chunk is obtained, block `0` is returned directly without pushing
    /// or popping it through the free list, and the remaining `blocks - 1`
    /// blocks are pushed in reverse order so subsequent allocations proceed in
    /// ascending address order.
    ///
    /// Chunks are requested with alignment `chunk_size.min(4096)`, preserving
    /// page alignment at or above `4096` bytes while avoiding buddy size
    /// inflation during sub-page fallback.
    #[cold]
    pub fn refill(
        &mut self,
        block_size: usize,
        refill_blocks: usize,
        buddy: &mut buddy_system_allocator::Heap<32>,
    ) -> Result<usize, AllocError> {
        debug_assert!(block_size >= core::mem::size_of::<FreeBlock>());
        debug_assert!(block_size.is_power_of_two());
        debug_assert!(block_size <= 4096);
        debug_assert!(refill_blocks >= 1);
        debug_assert!(refill_blocks.is_power_of_two());
        debug_assert!(refill_blocks.checked_mul(block_size).is_some());

        let mut blocks = refill_blocks;
        while blocks >= 1 {
            let chunk_size = blocks * block_size;
            // Keep page alignment for >= 4 KiB chunks, and drop alignment to
            // `chunk_size` (which is a power of two >= block_size) when falling
            // back below 4 KiB so buddy does not round the allocation back up
            // to 4096 bytes.
            let align = chunk_size.min(4096);
            // SAFETY: `block_size` (<= 4096) and `blocks` are nonzero powers of
            // two whose product does not overflow, so `chunk_size` and `align`
            // are valid nonzero powers of two with `block_size <= align <= chunk_size`.
            let layout =
                unsafe { alloc::alloc::Layout::from_size_align_unchecked(chunk_size, align) };
            if let Ok(ptr) = buddy.alloc(layout) {
                let addr = ptr.as_ptr() as usize;
                if blocks > 1 {
                    // Return block `0` directly and cache blocks `1..blocks` in
                    // ascending order.
                    unsafe {
                        self.grow(addr + block_size, block_size, blocks - 1);
                    }
                }
                return Ok(addr);
            }
            blocks >>= 1;
        }
        Err(AllocError)
    }

    /// Allocates a single block of `block_size` bytes from this slab.
    ///
    /// Pops from the free list on the fast path and falls back to
    /// [`Slab::refill`] when the free list is empty.
    #[cfg(test)]
    pub fn allocate(
        &mut self,
        block_size: usize,
        refill_blocks: usize,
        buddy: &mut buddy_system_allocator::Heap<32>,
    ) -> Result<usize, AllocError> {
        match self.pop() {
            Some(addr) => Ok(addr),
            None => self.refill(block_size, refill_blocks, buddy),
        }
    }

    /// Returns a block at `ptr` back to this slab's free list.
    ///
    /// Blocks are retained by the slab and never returned to the buddy allocator.
    #[inline]
    pub fn deallocate(&mut self, ptr: usize) {
        let ptr = ptr as *mut FreeBlock;
        unsafe {
            self.free_block_list.push(&mut *ptr);
        }
    }
}

/// Intrusive singly-linked LIFO list of free blocks.
struct FreeBlockList {
    len: usize,
    head: Option<&'static mut FreeBlock>,
}

impl FreeBlockList {
    /// Creates an empty free list.
    const fn new_empty() -> FreeBlockList {
        FreeBlockList { len: 0, head: None }
    }

    /// Returns the number of free blocks currently in the list.
    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    /// Pops the head block from the free list.
    #[inline]
    fn pop(&mut self) -> Option<&'static mut FreeBlock> {
        self.head.take().map(|node| {
            self.head = node.next.take();
            self.len -= 1;
            node
        })
    }

    /// Pushes `free_block` onto the head of the free list.
    #[inline]
    fn push(&mut self, free_block: &'static mut FreeBlock) {
        free_block.next = self.head.take();
        self.len += 1;
        self.head = Some(free_block);
    }
}

/// Intrusive free-list node stored in place at the start of an unallocated block.
struct FreeBlock {
    next: Option<&'static mut FreeBlock>,
}

impl FreeBlock {
    /// Returns the starting address of this block.
    #[inline]
    fn addr(&self) -> usize {
        self as *const _ as usize
    }
}

#![allow(dead_code)]

//! Shared benchmark backing memory, allocator trait, adapters, and workload helpers.

pub mod prng;
pub mod stats;
pub mod trace;

use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::hint::black_box;
use std::ptr::NonNull;

pub const PAGE_ALIGN: usize = 4096;
pub const MIN_HEAP_SIZE: usize = 0x8000;
pub const KIB: usize = 1024;
pub const MIB: usize = 1024 * 1024;

/// Page-aligned RAII memory region with pre-touched physical pages.
pub struct BackingBuffer {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl BackingBuffer {
    /// Allocates `size` bytes aligned to `4096` and pre-touches every page.
    pub fn new(size: usize) -> Self {
        assert!(size > 0 && size.is_multiple_of(PAGE_ALIGN));
        let layout = Layout::from_size_align(size, PAGE_ALIGN).unwrap();
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).unwrap_or_else(|| handle_alloc_error(layout));

        // Pre-touch every 4 KiB page so OS lazy page faults do not pollute cold-start timings.
        let mut offset = 0;
        while offset < size {
            unsafe {
                core::ptr::write_volatile(ptr.as_ptr().add(offset), 0);
            }
            offset += PAGE_ALIGN;
        }

        Self { ptr, layout }
    }

    /// Returns the starting address of the backing buffer.
    #[inline]
    pub fn start_addr(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    /// Returns the size in bytes of the backing buffer.
    #[inline]
    pub fn size(&self) -> usize {
        self.layout.size()
    }
}

impl Drop for BackingBuffer {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.ptr.as_ptr(), self.layout);
        }
    }
}

/// Snapshot of allocator capacity and live allocation bytes.
#[derive(Copy, Clone, Debug, Default)]
pub struct MemoryStats {
    pub total_bytes: usize,
    pub used_bytes: usize,
}

/// Common benchmark interface implemented by all compared allocators.
pub trait BenchAllocator {
    const NAME: &'static str;

    /// Initializes the allocator in `[start_addr, start_addr + size)`.
    ///
    /// # Safety
    ///
    /// The memory region must be page-aligned, valid, writable, exclusive, and
    /// outlive the returned allocator instance.
    unsafe fn init_in(start_addr: usize, size: usize) -> Self;

    /// Adds a non-contiguous page-aligned memory region `[start_addr, start_addr + size)`.
    ///
    /// # Safety
    ///
    /// The region must be page-aligned, valid, writable, non-overlapping, and
    /// outlive this allocator instance.
    unsafe fn add_memory(&mut self, start_addr: usize, size: usize);

    /// Allocates a block satisfying `layout`, returning its address on success.
    fn allocate(&mut self, layout: Layout) -> Option<usize>;

    /// Deallocates a block previously allocated with `layout`.
    ///
    /// # Safety
    ///
    /// `ptr` must have been returned by `allocate(layout)` on this instance and
    /// must not have already been freed.
    unsafe fn deallocate(&mut self, ptr: usize, layout: Layout);

    /// Returns current memory usage statistics.
    fn stats(&self) -> MemoryStats;
}

/// Adapter for `ax_slab_allocator::Heap`.
pub struct AxSlab(pub ax_slab_allocator::Heap);

impl BenchAllocator for AxSlab {
    const NAME: &'static str = "ax_slab";

    unsafe fn init_in(start_addr: usize, size: usize) -> Self {
        Self(unsafe { ax_slab_allocator::Heap::new(start_addr, size) })
    }

    unsafe fn add_memory(&mut self, start_addr: usize, size: usize) {
        unsafe { self.0.add_memory(start_addr, size) };
    }

    #[inline]
    fn allocate(&mut self, layout: Layout) -> Option<usize> {
        self.0.allocate(layout).ok()
    }

    #[inline]
    unsafe fn deallocate(&mut self, ptr: usize, layout: Layout) {
        unsafe { self.0.deallocate(ptr, layout) };
    }

    fn stats(&self) -> MemoryStats {
        MemoryStats {
            total_bytes: self.0.total_bytes(),
            used_bytes: self.0.used_bytes(),
        }
    }
}

/// Adapter for `buddy_system_allocator::Heap<32>` baseline.
pub struct Buddy(pub buddy_system_allocator::Heap<32>);

impl BenchAllocator for Buddy {
    const NAME: &'static str = "buddy";

    unsafe fn init_in(start_addr: usize, size: usize) -> Self {
        let mut heap = buddy_system_allocator::Heap::<32>::new();
        unsafe { heap.init(start_addr, size) };
        Self(heap)
    }

    unsafe fn add_memory(&mut self, start_addr: usize, size: usize) {
        unsafe { self.0.add_to_heap(start_addr, start_addr + size) };
    }

    #[inline]
    fn allocate(&mut self, layout: Layout) -> Option<usize> {
        self.0.alloc(layout).ok().map(|p| p.as_ptr() as usize)
    }

    #[inline]
    unsafe fn deallocate(&mut self, ptr: usize, layout: Layout) {
        let nn = NonNull::new(ptr as *mut u8).expect("deallocate null pointer");
        unsafe { self.0.dealloc(nn, layout) };
    }

    fn stats(&self) -> MemoryStats {
        MemoryStats {
            total_bytes: self.0.stats_total_bytes(),
            used_bytes: self.0.stats_alloc_actual(),
        }
    }
}

/// RAII heap container owning the allocator and its backing buffers.
pub struct BenchHeap<A: BenchAllocator> {
    // Declared before `backing` and `extra_backings` so `alloc` drops first.
    alloc: A,
    backing: BackingBuffer,
    extra_backings: Vec<BackingBuffer>,
}

impl<A: BenchAllocator> BenchHeap<A> {
    /// Creates a new heap with `size` bytes of pre-touched backing memory.
    pub fn new(size: usize) -> Self {
        assert!(size >= MIN_HEAP_SIZE && size.is_multiple_of(MIN_HEAP_SIZE));
        let backing = BackingBuffer::new(size);
        let alloc = unsafe { A::init_in(backing.start_addr(), backing.size()) };
        Self {
            alloc,
            backing,
            extra_backings: Vec::new(),
        }
    }

    /// Adds a separate non-contiguous backing region of `size` bytes.
    pub fn add_region(&mut self, size: usize) {
        let extra = BackingBuffer::new(size);
        unsafe {
            self.alloc.add_memory(extra.start_addr(), extra.size());
        }
        self.extra_backings.push(extra);
    }

    /// Re-initializes the allocator over the primary backing buffer without reallocating pages.
    pub fn reset(&mut self) {
        assert!(
            self.extra_backings.is_empty(),
            "reset() only supports single-region heaps"
        );
        self.alloc = unsafe { A::init_in(self.backing.start_addr(), self.backing.size()) };
    }

    /// Returns a mutable reference to the underlying allocator.
    #[inline]
    pub fn alloc_mut(&mut self) -> &mut A {
        &mut self.alloc
    }

    /// Returns current memory usage statistics.
    #[inline]
    pub fn stats(&self) -> MemoryStats {
        self.alloc.stats()
    }

    /// Allocates a block with `layout`.
    #[inline]
    pub fn allocate(&mut self, layout: Layout) -> Option<usize> {
        self.alloc.allocate(layout)
    }

    /// Deallocates a block previously returned by `allocate(layout)`.
    ///
    /// # Safety
    ///
    /// `ptr` must be a live allocation from this heap matching `layout`.
    #[inline]
    pub unsafe fn deallocate(&mut self, ptr: usize, layout: Layout) {
        unsafe { self.alloc.deallocate(ptr, layout) };
    }
}

/// Writes sentinel bytes to the first and last byte of an allocated block to exercise caches.
#[inline]
pub unsafe fn touch_block(addr: usize, size: usize) {
    if size > 0 {
        let p = addr as *mut u8;
        unsafe {
            p.write(0xA5);
            p.add(size - 1).write(0x5A);
        }
        black_box(addr);
    }
}

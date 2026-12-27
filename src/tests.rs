use super::*;
use alloc::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use core::hint::black_box;
use core::mem::{align_of, size_of};
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

const HEAP_SIZE: usize = 16 * 4096;
const BIG_HEAP_SIZE: usize = HEAP_SIZE * 10;
const PAGE_ALIGN: usize = 4096;

struct BackingBuffer {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl BackingBuffer {
    fn new(size: usize) -> Self {
        assert!(size > 0);
        let layout = Layout::from_size_align(size, PAGE_ALIGN).unwrap();
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).unwrap_or_else(|| handle_alloc_error(layout));
        Self { ptr, layout }
    }

    fn start_addr(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    fn size(&self) -> usize {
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

struct TestHeap {
    // Declared before `backing` so `heap` is dropped before its backing memory is freed.
    heap: Heap,
    backing: BackingBuffer,
}

impl TestHeap {
    fn new(size: usize) -> Self {
        let backing = BackingBuffer::new(size);
        let heap = unsafe { Heap::new(backing.start_addr(), backing.size()) };
        Self { heap, backing }
    }

    fn contains(&self, addr: usize, size: usize) -> bool {
        let start = self.backing.start_addr();
        let end = start + self.backing.size();
        addr >= start
            && addr
                .checked_add(size)
                .is_some_and(|block_end| block_end <= end)
    }
}

impl Deref for TestHeap {
    type Target = Heap;

    fn deref(&self) -> &Self::Target {
        &self.heap
    }
}

impl DerefMut for TestHeap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.heap
    }
}

fn new_heap() -> TestHeap {
    TestHeap::new(HEAP_SIZE)
}

fn new_big_heap() -> TestHeap {
    TestHeap::new(BIG_HEAP_SIZE)
}

fn assert_valid_alloc(heap: &TestHeap, addr: usize, layout: Layout) {
    assert!(
        heap.contains(addr, layout.size()),
        "allocated address {addr:#x} (size {}) out of heap bounds",
        layout.size()
    );
    assert_eq!(
        addr & (layout.align() - 1),
        0,
        "allocated address {addr:#x} is not aligned to {}",
        layout.align()
    );
}

#[inline(never)]
fn clobber_stack() -> u8 {
    let mut buf = [0xAAu8; 64 * 1024];
    let slot = black_box(&mut buf);
    slot[0] ^ slot[slot.len() - 1]
}

#[test]
fn oom() {
    let mut heap = new_heap();
    let layout = Layout::from_size_align(HEAP_SIZE + 1, align_of::<usize>()).unwrap();
    let addr = heap.allocate(layout);
    assert!(addr.is_err());
}

#[test]
fn allocate_double_usize() {
    let mut heap = new_heap();
    let size = size_of::<usize>() * 2;
    let layout = Layout::from_size_align(size, align_of::<usize>()).unwrap();
    let addr = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, addr, layout);
    unsafe {
        heap.deallocate(addr, layout);
    }
}

#[test]
fn allocate_and_free_double_usize() {
    let mut heap = new_heap();
    let layout = Layout::from_size_align(size_of::<usize>() * 2, align_of::<usize>()).unwrap();
    let addr = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, addr, layout);
    unsafe {
        *(addr as *mut (usize, usize)) = (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe);
        assert_eq!(
            *(addr as *const (usize, usize)),
            (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe)
        );

        heap.deallocate(addr, layout);
    }
}

#[test]
fn reallocate_double_usize() {
    let mut heap = new_heap();

    let layout = Layout::from_size_align(size_of::<usize>() * 2, align_of::<usize>()).unwrap();

    let x = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, x, layout);
    unsafe {
        heap.deallocate(x, layout);
    }

    let y = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, y, layout);
    unsafe {
        heap.deallocate(y, layout);
    }

    assert_eq!(x, y);
}

#[test]
fn allocate_multiple_sizes() {
    let mut heap = new_heap();
    let base_size = size_of::<usize>();
    let base_align = align_of::<usize>();

    let layout_1 = Layout::from_size_align(base_size * 2, base_align).unwrap();
    let layout_2 = Layout::from_size_align(base_size * 3, base_align).unwrap();
    let layout_3 = Layout::from_size_align(base_size * 3, base_align * 8).unwrap();
    let layout_4 = Layout::from_size_align(base_size * 10, base_align).unwrap();

    let x = heap.allocate(layout_1).unwrap();
    let y = heap.allocate(layout_2).unwrap();
    let z = heap.allocate(layout_3).unwrap();
    assert_valid_alloc(&heap, x, layout_1);
    assert_valid_alloc(&heap, y, layout_2);
    assert_valid_alloc(&heap, z, layout_3);

    unsafe {
        heap.deallocate(x, layout_1);
    }

    let a = heap.allocate(layout_4).unwrap();
    let b = heap.allocate(layout_1).unwrap();
    assert_valid_alloc(&heap, a, layout_4);
    assert_valid_alloc(&heap, b, layout_1);

    unsafe {
        heap.deallocate(y, layout_2);
        heap.deallocate(z, layout_3);
        heap.deallocate(a, layout_4);
        heap.deallocate(b, layout_1);
    }
}

#[test]
fn allocate_one_4096_block() {
    let mut heap = new_big_heap();
    let base_size = size_of::<usize>();
    let base_align = align_of::<usize>();

    let layout = Layout::from_size_align(base_size * 512, base_align).unwrap();

    let x = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, x, layout);

    unsafe {
        heap.deallocate(x, layout);
    }
}

#[test]
fn allocate_multiple_4096_blocks() {
    let mut heap = new_big_heap();
    let base_size = size_of::<usize>();
    let base_align = align_of::<usize>();

    let layout = Layout::from_size_align(base_size * 512, base_align).unwrap();
    let layout_2 = Layout::from_size_align(base_size * 1024, base_align).unwrap();

    let x = heap.allocate(layout).unwrap();
    let y = heap.allocate(layout).unwrap();
    let z = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, x, layout);
    assert_valid_alloc(&heap, y, layout);
    assert_valid_alloc(&heap, z, layout);

    unsafe {
        heap.deallocate(y, layout);
    }

    let a = heap.allocate(layout).unwrap();
    let b = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, a, layout);
    assert_valid_alloc(&heap, b, layout);

    unsafe {
        heap.deallocate(a, layout);
        heap.deallocate(z, layout);
    }
    let c = heap.allocate(layout_2).unwrap();
    let d = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, c, layout_2);
    assert_valid_alloc(&heap, d, layout);
    unsafe {
        *(c as *mut (usize, usize)) = (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe);
        assert_eq!(
            *(c as *const (usize, usize)),
            (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe)
        );
        heap.deallocate(x, layout);
        heap.deallocate(b, layout);
        heap.deallocate(c, layout_2);
        heap.deallocate(d, layout);
    }
}

#[test]
fn heap_backing_survives_stack_clobber() {
    let mut small_heap = new_heap();
    let mut big_heap = new_big_heap();

    let small_layout =
        Layout::from_size_align(size_of::<usize>() * 2, align_of::<usize>()).unwrap();
    let slab_4096_layout = Layout::from_size_align(4096, 4096).unwrap();
    let buddy_8192_layout = Layout::from_size_align(8192, align_of::<usize>()).unwrap();

    let small_ptr_1 = small_heap.allocate(small_layout).unwrap();
    let big_slab_ptr_1 = big_heap.allocate(slab_4096_layout).unwrap();
    let big_buddy_ptr_1 = big_heap.allocate(buddy_8192_layout).unwrap();

    assert_valid_alloc(&small_heap, small_ptr_1, small_layout);
    assert_valid_alloc(&big_heap, big_slab_ptr_1, slab_4096_layout);
    assert_valid_alloc(&big_heap, big_buddy_ptr_1, buddy_8192_layout);

    const SMALL_SENTINEL: (usize, usize) = (0x1122_3344, 0x8877_6655);
    const BIG_SLAB_SENTINEL: (usize, usize) = (0xdead_beef, 0x0123_4567);
    const BIG_BUDDY_SENTINEL: (usize, usize) = (0xfeed_face, 0xabcd_ef01);

    unsafe {
        *(small_ptr_1 as *mut (usize, usize)) = SMALL_SENTINEL;
        *(big_slab_ptr_1 as *mut (usize, usize)) = BIG_SLAB_SENTINEL;
        *(big_buddy_ptr_1 as *mut (usize, usize)) = BIG_BUDDY_SENTINEL;
    }

    assert_eq!(black_box(clobber_stack()), 0);

    unsafe {
        assert_eq!(*(small_ptr_1 as *const (usize, usize)), SMALL_SENTINEL);
        assert_eq!(
            *(big_slab_ptr_1 as *const (usize, usize)),
            BIG_SLAB_SENTINEL
        );
        assert_eq!(
            *(big_buddy_ptr_1 as *const (usize, usize)),
            BIG_BUDDY_SENTINEL
        );
    }

    let small_ptr_2 = small_heap.allocate(small_layout).unwrap();
    let big_slab_ptr_2 = big_heap.allocate(slab_4096_layout).unwrap();
    let big_buddy_ptr_2 = big_heap.allocate(buddy_8192_layout).unwrap();

    assert_valid_alloc(&small_heap, small_ptr_2, small_layout);
    assert_valid_alloc(&big_heap, big_slab_ptr_2, slab_4096_layout);
    assert_valid_alloc(&big_heap, big_buddy_ptr_2, buddy_8192_layout);

    assert!(
        small_ptr_1 + small_layout.size() <= small_ptr_2
            || small_ptr_2 + small_layout.size() <= small_ptr_1
    );
    assert!(
        big_slab_ptr_1 + slab_4096_layout.size() <= big_slab_ptr_2
            || big_slab_ptr_2 + slab_4096_layout.size() <= big_slab_ptr_1
    );
    assert!(
        big_buddy_ptr_1 + buddy_8192_layout.size() <= big_buddy_ptr_2
            || big_buddy_ptr_2 + buddy_8192_layout.size() <= big_buddy_ptr_1
    );

    unsafe {
        small_heap.deallocate(small_ptr_1, small_layout);
        small_heap.deallocate(small_ptr_2, small_layout);
        big_heap.deallocate(big_slab_ptr_1, slab_4096_layout);
        big_heap.deallocate(big_slab_ptr_2, slab_4096_layout);
        big_heap.deallocate(big_buddy_ptr_1, buddy_8192_layout);
        big_heap.deallocate(big_buddy_ptr_2, buddy_8192_layout);
    }
}

#[test]
fn over_aligned_small_allocations_route_to_buddy() {
    let mut heap = new_big_heap();

    let slab_boundary = Layout::from_size_align(64, 4096).unwrap();
    assert_eq!(heap.usable_size(slab_boundary), (64, 4096));

    let layouts = [
        Layout::from_size_align(64, 8192).unwrap(),
        Layout::from_size_align(128, 16384).unwrap(),
        Layout::from_size_align(4096, 8192).unwrap(),
    ];

    for layout in layouts {
        assert_eq!(heap.usable_size(layout), (layout.size(), layout.size()));

        let mut addrs = [0usize; 4];
        for i in 0..addrs.len() {
            let addr = heap.allocate(layout).unwrap();
            assert_valid_alloc(&heap, addr, layout);
            for &prev in &addrs[..i] {
                assert!(
                    prev + layout.size() <= addr || addr + layout.size() <= prev,
                    "blocks {prev:#x} and {addr:#x} overlap"
                );
            }
            unsafe {
                *(addr as *mut usize) = (i + 1) * 0x1010_2020;
                *((addr + layout.size() - 1) as *mut u8) = (i + 1) as u8;
            }
            addrs[i] = addr;
        }

        for (i, &addr) in addrs.iter().enumerate() {
            unsafe {
                assert_eq!(*(addr as *const usize), (i + 1) * 0x1010_2020);
                assert_eq!(*((addr + layout.size() - 1) as *const u8), (i + 1) as u8);
                heap.deallocate(addr, layout);
            }
        }

        let reused = heap.allocate(layout).unwrap();
        assert_valid_alloc(&heap, reused, layout);
        unsafe {
            *(reused as *mut usize) = 0x55aa_55aa;
            assert_eq!(*(reused as *const usize), 0x55aa_55aa);
            heap.deallocate(reused, layout);
        }
    }
}

#[test]
fn over_aligned_edge_cases() {
    let mut heap = new_big_heap();

    let zero_over_aligned = Layout::from_size_align(0, 8192).unwrap();
    assert_eq!(heap.usable_size(zero_over_aligned), (0, 0));
    let ptr = heap.allocate(zero_over_aligned).unwrap();
    assert_valid_alloc(&heap, ptr, zero_over_aligned);
    unsafe {
        heap.deallocate(ptr, zero_over_aligned);
    }

    let too_large_align = Layout::from_size_align(64, BIG_HEAP_SIZE.next_power_of_two()).unwrap();
    assert!(heap.allocate(too_large_align).is_err());

    #[cfg(target_pointer_width = "64")]
    {
        let exceed_order = Layout::from_size_align(64, 1usize << 32).unwrap();
        assert!(heap.allocate(exceed_order).is_err());
    }
}

#[test]
fn heap_memory_stats_and_add_memory() {
    // Declare `extra` before `heap` so `heap` is dropped before `extra` is freed.
    let extra = BackingBuffer::new(HEAP_SIZE);
    let mut heap = new_big_heap();

    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 0);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE);

    let small_layout = Layout::from_size_align(16, 8).unwrap();
    let slab_4096_layout = Layout::from_size_align(4096, 8).unwrap();
    let buddy_large_layout = Layout::from_size_align(6000, 8).unwrap();
    let buddy_aligned_layout = Layout::from_size_align(64, 8192).unwrap();

    let s1 = heap.allocate(small_layout).unwrap();
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 64);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - 64);

    let s2 = heap.allocate(small_layout).unwrap();
    let p4k = heap.allocate(slab_4096_layout).unwrap();
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 128 + 4096);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - (128 + 4096));

    let b1 = heap.allocate(buddy_large_layout).unwrap();
    let b2 = heap.allocate(buddy_aligned_layout).unwrap();
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 128 + 4096 + 8192 + 8192);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - heap.used_bytes());

    unsafe {
        heap.deallocate(s1, small_layout);
    }
    assert_eq!(heap.used_bytes(), 64 + 4096 + 8192 + 8192);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - heap.used_bytes());

    unsafe {
        heap.deallocate(b1, buddy_large_layout);
    }
    assert_eq!(heap.used_bytes(), 64 + 4096 + 8192);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - heap.used_bytes());

    unsafe {
        heap.deallocate(s2, small_layout);
        heap.deallocate(p4k, slab_4096_layout);
        heap.deallocate(b2, buddy_aligned_layout);
    }
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 0);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE);

    unsafe {
        heap.add_memory(extra.start_addr(), extra.size());
    }
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE + HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 0);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE + HEAP_SIZE);
}

#[test]
fn tight_32k_heap_all_seven_tiers() {
    const ASC: [usize; 7] = [64, 128, 256, 512, 1024, 2048, 4096];
    const DESC: [usize; 7] = [4096, 2048, 1024, 512, 256, 128, 64];

    for tiers in [ASC, DESC] {
        let mut heap = TestHeap::new(MIN_HEAP_SIZE);
        let mut live = [(0usize, 0usize, Layout::from_size_align(64, 8).unwrap()); 7];

        for (i, &size) in tiers.iter().enumerate() {
            let layout = Layout::from_size_align(size, size).unwrap();
            let addr = heap.allocate(layout).unwrap();
            assert_valid_alloc(&heap, addr, layout);

            for &(prev_addr, prev_size, _) in &live[..i] {
                assert!(
                    prev_addr + prev_size <= addr || addr + size <= prev_addr,
                    "tier {size} block {addr:#x} overlaps {prev_addr:#x} (size {prev_size})"
                );
            }

            let sentinel = 0xA5A5_0000_0000_0000usize | size;
            unsafe {
                *(addr as *mut usize) = sentinel;
                *((addr + size - 1) as *mut u8) = (i + 1) as u8;
            }
            live[i] = (addr, size, layout);
        }

        assert_eq!(heap.used_bytes(), 64 + 128 + 256 + 512 + 1024 + 2048 + 4096);
        assert_eq!(heap.available_bytes(), MIN_HEAP_SIZE - heap.used_bytes());

        for (i, &(addr, size, layout)) in live.iter().enumerate() {
            let sentinel = 0xA5A5_0000_0000_0000usize | size;
            unsafe {
                assert_eq!(*(addr as *const usize), sentinel);
                assert_eq!(*((addr + size - 1) as *const u8), (i + 1) as u8);
                heap.deallocate(addr, layout);
            }
        }
        assert_eq!(heap.used_bytes(), 0);
        assert_eq!(heap.available_bytes(), MIN_HEAP_SIZE);
    }
}

#[test]
fn slab_4096_refill_fallback_on_tight_heap() {
    let mut heap = TestHeap::new(MIN_HEAP_SIZE);

    let l_16k = Layout::from_size_align(16384, 8).unwrap();
    let l_8k = Layout::from_size_align(8192, 8).unwrap();
    let l_64 = Layout::from_size_align(64, 8).unwrap();
    let l_4k = Layout::from_size_align(4096, 4096).unwrap();

    let p_16k = heap.allocate(l_16k).unwrap();
    let p_8k = heap.allocate(l_8k).unwrap();
    // Slab<64, 64> reserves 4 KiB, leaving exactly 4 KiB free in buddy.
    let p_64 = heap.allocate(l_64).unwrap();

    // Slab<4096, 2> tries 8 KiB, fails, and falls back to a single 4 KiB block.
    let p_4k = heap.allocate(l_4k).unwrap();
    assert_valid_alloc(&heap, p_4k, l_4k);
    unsafe {
        *(p_4k as *mut usize) = 0xCAFE_BABE_1234_5678;
        assert_eq!(*(p_4k as *const usize), 0xCAFE_BABE_1234_5678);
    }
    assert_eq!(heap.used_bytes(), 16384 + 8192 + 64 + 4096);

    // No buddy memory or cached 4096 B slab blocks remain.
    assert_eq!(heap.allocate(l_4k), Err(AllocError));

    unsafe {
        heap.deallocate(p_4k, l_4k);
        heap.deallocate(p_64, l_64);
        heap.deallocate(p_8k, l_8k);
        heap.deallocate(p_16k, l_16k);
    }
    assert_eq!(heap.used_bytes(), 0);
    assert_eq!(heap.available_bytes(), MIN_HEAP_SIZE);
}

#[test]
fn slab_halving_fallback_down_to_single_block() {
    let backing = BackingBuffer::new(PAGE_ALIGN);
    let start = backing.start_addr();
    let end = start + backing.size();
    let mut buddy = buddy_system_allocator::Heap::<32>::new();
    let mut slab = Slab::new_empty();
    let layout_block_size = 64;
    let refill_blocks = 64;

    let mut live = [0usize; 64];
    let mut live_count = 0usize;

    let check_and_record = |addr: usize,
                            slab: &Slab,
                            buddy: &buddy_system_allocator::Heap<32>,
                            live: &mut [usize; 64],
                            live_count: &mut usize| {
        assert!(addr >= start && addr + 64 <= end);
        assert_eq!(addr & 63, 0);
        for &prev in &live[..*live_count] {
            assert!(
                prev + 64 <= addr || addr + 64 <= prev,
                "block {addr:#x} overlaps {prev:#x}"
            );
        }
        live[*live_count] = addr;
        *live_count += 1;
        assert_eq!(
            buddy.stats_alloc_actual() - slab.free_blocks() * 64,
            *live_count * 64
        );
    };

    // Phase 1: 2048 B available -> halves 4096 -> 2048 (32 blocks).
    unsafe { buddy.add_to_heap(start, start + 2048) };
    let first = slab
        .allocate(layout_block_size, refill_blocks, &mut buddy)
        .unwrap();
    assert_eq!(slab.free_blocks(), 31);
    check_and_record(first, &slab, &buddy, &mut live, &mut live_count);
    for _ in 0..31 {
        let addr = slab
            .allocate(layout_block_size, refill_blocks, &mut buddy)
            .unwrap();
        check_and_record(addr, &slab, &buddy, &mut live, &mut live_count);
    }
    assert_eq!(slab.free_blocks(), 0);
    assert_eq!(
        slab.allocate(layout_block_size, refill_blocks, &mut buddy),
        Err(AllocError)
    );

    // Phase 2: 512 B available -> halves 4096 -> 2048 -> 1024 -> 512 (8 blocks).
    unsafe { buddy.add_to_heap(start + 2048, start + 2560) };
    let next = slab
        .allocate(layout_block_size, refill_blocks, &mut buddy)
        .unwrap();
    assert_eq!(slab.free_blocks(), 7);
    check_and_record(next, &slab, &buddy, &mut live, &mut live_count);
    for _ in 0..7 {
        let addr = slab
            .allocate(layout_block_size, refill_blocks, &mut buddy)
            .unwrap();
        check_and_record(addr, &slab, &buddy, &mut live, &mut live_count);
    }
    assert_eq!(slab.free_blocks(), 0);
    assert_eq!(
        slab.allocate(layout_block_size, refill_blocks, &mut buddy),
        Err(AllocError)
    );

    // Phase 3: 64 B available -> halves all the way down to blocks == 1 (64 B).
    unsafe { buddy.add_to_heap(start + 2560, start + 2624) };
    let single = slab
        .allocate(layout_block_size, refill_blocks, &mut buddy)
        .unwrap();
    assert_eq!(slab.free_blocks(), 0);
    check_and_record(single, &slab, &buddy, &mut live, &mut live_count);

    // Exhausted: even single-block fallback fails.
    assert_eq!(
        slab.allocate(layout_block_size, refill_blocks, &mut buddy),
        Err(AllocError)
    );
    assert_eq!(live_count, 41);

    for &addr in &live[..live_count] {
        slab.deallocate(addr);
    }
    assert_eq!(slab.free_blocks(), 41);
    assert_eq!(buddy.stats_alloc_actual() - slab.free_blocks() * 64, 0);
}

#[test]
fn slab_index_matches_all_boundaries() {
    for key in 0..=MAX_SLAB_SIZE {
        let expected = match key {
            0..=64 => 0,
            65..=128 => 1,
            129..=256 => 2,
            257..=512 => 3,
            513..=1024 => 4,
            1025..=2048 => 5,
            2049..=4096 => 6,
            _ => unreachable!(),
        };
        assert_eq!(
            Heap::slab_index(key),
            expected,
            "unexpected slab index for key {key}"
        );
    }

    let heap = new_heap();
    let boundaries = [
        (0, 1, 64),
        (64, 1, 64),
        (65, 1, 128),
        (128, 1, 128),
        (129, 1, 256),
        (256, 1, 256),
        (257, 1, 512),
        (512, 1, 512),
        (513, 1, 1024),
        (1024, 1, 1024),
        (1025, 1, 2048),
        (2048, 1, 2048),
        (2049, 1, 4096),
        (4096, 1, 4096),
        (16, 4096, 4096),
        (16, 8192, 16),
        (4097, 8, 4097),
    ];
    for (size, align, expected_max) in boundaries {
        let layout = Layout::from_size_align(size, align).unwrap();
        assert_eq!(heap.usable_size(layout), (size, expected_max));
    }
}

#[test]
fn slab_refill_allocates_in_ascending_address_order() {
    let mut heap = new_heap();

    let l_64 = Layout::from_size_align(64, 64).unwrap();
    let mut addrs_64 = [0usize; 64];
    for slot in &mut addrs_64 {
        *slot = heap.allocate(l_64).unwrap();
        assert_valid_alloc(&heap, *slot, l_64);
    }
    for (i, &addr) in addrs_64.iter().enumerate() {
        assert_eq!(addr, addrs_64[0] + i * 64);
    }

    let l_512 = Layout::from_size_align(512, 512).unwrap();
    let mut addrs_512 = [0usize; 8];
    for slot in &mut addrs_512 {
        *slot = heap.allocate(l_512).unwrap();
        assert_valid_alloc(&heap, *slot, l_512);
    }
    for (i, &addr) in addrs_512.iter().enumerate() {
        assert_eq!(addr, addrs_512[0] + i * 512);
    }

    let l_4096 = Layout::from_size_align(4096, 4096).unwrap();
    let mut addrs_4096 = [0usize; 2];
    for slot in &mut addrs_4096 {
        *slot = heap.allocate(l_4096).unwrap();
        assert_valid_alloc(&heap, *slot, l_4096);
    }
    for (i, &addr) in addrs_4096.iter().enumerate() {
        assert_eq!(addr, addrs_4096[0] + i * 4096);
    }

    unsafe {
        for addr in addrs_64 {
            heap.deallocate(addr, l_64);
        }
        for addr in addrs_512 {
            heap.deallocate(addr, l_512);
        }
        for addr in addrs_4096 {
            heap.deallocate(addr, l_4096);
        }
    }
    assert_eq!(heap.used_bytes(), 0);
}

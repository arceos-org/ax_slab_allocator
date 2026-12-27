//! Criterion microbenchmarks comparing `ax_slab_allocator` and `buddy_system_allocator`.

mod common;

use std::alloc::Layout;
use std::cell::RefCell;
use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};

use common::prng::SplitMix64;
use common::{AxSlab, BenchAllocator, BenchHeap, Buddy, MIB};

fn bench_warm_single_for<A: BenchAllocator>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    const SIZES: [usize; 11] = [16, 64, 128, 256, 512, 1024, 2048, 4096, 4097, 8192, 65536];
    let mut heap = BenchHeap::<A>::new(16 * MIB);

    for &size in &SIZES {
        let layout = Layout::from_size_align(size, 8).unwrap();
        // Pre-warm target slab/buddy free list.
        let warm = heap.allocate(layout).expect("warmup OOM");
        unsafe { heap.deallocate(warm, layout) };

        group.throughput(Throughput::Elements(1));
        group.bench_with_input(BenchmarkId::new(A::NAME, size), &size, |b, _| {
            b.iter(|| {
                let ptr = heap.allocate(layout).expect("warm single OOM");
                black_box(ptr);
                unsafe { heap.deallocate(ptr, layout) };
            });
        });
    }
}

fn bench_warm_single(c: &mut Criterion) {
    let mut group = c.benchmark_group("slab_warm_single");
    bench_warm_single_for::<AxSlab>(&mut group);
    bench_warm_single_for::<Buddy>(&mut group);
    group.finish();
}

#[derive(Copy, Clone)]
enum FreeOrder {
    Lifo,
    Fifo,
    Random,
}

impl FreeOrder {
    fn label(self) -> &'static str {
        match self {
            FreeOrder::Lifo => "lifo",
            FreeOrder::Fifo => "fifo",
            FreeOrder::Random => "random",
        }
    }
}

fn bench_batch_order_for<A: BenchAllocator>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    const BATCH_COUNT: usize = 512;
    const SIZES: [usize; 2] = [64, 1024];

    let mut rng = SplitMix64::new(0xB47C_0001);
    let mut rand_order: Vec<usize> = (0..BATCH_COUNT).collect();
    rng.shuffle(&mut rand_order);

    let mut heap = BenchHeap::<A>::new(16 * MIB);
    let mut ptrs = vec![0usize; BATCH_COUNT];

    for &size in &SIZES {
        let layout = Layout::from_size_align(size, 8).unwrap();
        // Pre-warm so slabs hold enough cached blocks for the entire batch.
        for slot in ptrs.iter_mut() {
            *slot = heap.allocate(layout).expect("batch warmup OOM");
        }
        for &ptr in ptrs.iter().rev() {
            unsafe { heap.deallocate(ptr, layout) };
        }

        for order in [FreeOrder::Lifo, FreeOrder::Fifo, FreeOrder::Random] {
            let id = BenchmarkId::new(A::NAME, format!("{size}_{}", order.label()));
            group.throughput(Throughput::Elements(BATCH_COUNT as u64));
            group.bench_function(id, |b| {
                b.iter(|| {
                    for slot in ptrs.iter_mut() {
                        *slot = heap.allocate(layout).expect("batch OOM");
                    }
                    black_box(ptrs.as_slice());
                    match order {
                        FreeOrder::Lifo => {
                            for &ptr in ptrs.iter().rev() {
                                unsafe { heap.deallocate(ptr, layout) };
                            }
                        }
                        FreeOrder::Fifo => {
                            for &ptr in ptrs.iter() {
                                unsafe { heap.deallocate(ptr, layout) };
                            }
                        }
                        FreeOrder::Random => {
                            for &idx in &rand_order {
                                unsafe { heap.deallocate(ptrs[idx], layout) };
                            }
                        }
                    }
                });
            });
        }
    }
}

fn bench_batch_order(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch_order");
    bench_batch_order_for::<AxSlab>(&mut group);
    bench_batch_order_for::<Buddy>(&mut group);
    group.finish();
}

fn bench_cold_refill_for<A: BenchAllocator>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    const CASES: [(&str, usize, usize); 4] = [
        ("64B_x64_1refill", 64, 64),
        ("64B_x512_8refills", 64, 512),
        ("512B_x256_4refills", 512, 256),
        ("4096B_x256_4refills", 4096, 256),
    ];

    let heap = RefCell::new(BenchHeap::<A>::new(8 * MIB));

    for &(label, size, count) in &CASES {
        let layout = Layout::from_size_align(size, 8).unwrap();
        group.throughput(Throughput::Elements(count as u64));
        group.bench_function(BenchmarkId::new(A::NAME, label), |b| {
            b.iter_batched_ref(
                || {
                    let mut guard = heap.borrow_mut();
                    guard.reset();
                    guard
                },
                |guard| {
                    let mut checksum = 0usize;
                    for _ in 0..count {
                        let ptr = guard.allocate(layout).expect("cold refill OOM");
                        checksum ^= ptr;
                    }
                    black_box(checksum)
                },
                BatchSize::PerIteration,
            );
        });
    }
}

fn bench_cold_refill(c: &mut Criterion) {
    let mut group = c.benchmark_group("slab_cold_refill");
    group.sample_size(50);
    group.measurement_time(Duration::from_secs(2));
    bench_cold_refill_for::<AxSlab>(&mut group);
    bench_cold_refill_for::<Buddy>(&mut group);
    group.finish();
}

fn bench_routing_boundary_for<A: BenchAllocator>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    const CASES: [(&str, usize, usize); 4] = [
        ("size_4096_align_8", 4096, 8),
        ("size_4097_align_8", 4097, 8),
        ("size_64_align_4096", 64, 4096),
        ("size_64_align_8192", 64, 8192),
    ];

    let mut heap = BenchHeap::<A>::new(16 * MIB);

    for &(label, size, align) in &CASES {
        let layout = Layout::from_size_align(size, align).unwrap();
        let warm = heap.allocate(layout).expect("boundary warmup OOM");
        unsafe { heap.deallocate(warm, layout) };

        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new(A::NAME, label), |b| {
            b.iter(|| {
                let ptr = heap.allocate(layout).expect("boundary OOM");
                black_box(ptr);
                unsafe { heap.deallocate(ptr, layout) };
            });
        });
    }
}

fn bench_routing_boundary(c: &mut Criterion) {
    let mut group = c.benchmark_group("routing_boundary");
    bench_routing_boundary_for::<AxSlab>(&mut group);
    bench_routing_boundary_for::<Buddy>(&mut group);
    group.finish();
}

fn bench_buddy_fragmented_free_for<A: BenchAllocator>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    const TOTAL_BLOCKS: usize = 1024;
    const ODD_BLOCKS: usize = TOTAL_BLOCKS / 2;
    const SIZES: [usize; 2] = [4096, 8192];

    let state = RefCell::new((
        BenchHeap::<A>::new(32 * MIB),
        Vec::<usize>::with_capacity(ODD_BLOCKS),
    ));
    let mut all_ptrs = vec![0usize; TOTAL_BLOCKS];

    for &size in &SIZES {
        let layout = Layout::from_size_align(size, 8).unwrap();
        group.throughput(Throughput::Elements(ODD_BLOCKS as u64));
        group.bench_function(BenchmarkId::new(A::NAME, size), |b| {
            b.iter_batched_ref(
                || {
                    let mut guard = state.borrow_mut();
                    let (heap, odd_ptrs) = &mut *guard;
                    heap.reset();
                    odd_ptrs.clear();

                    for slot in all_ptrs.iter_mut() {
                        *slot = heap.allocate(layout).expect("fragment setup OOM");
                    }
                    // Free even indices first to scatter 512 uncoalesced blocks across the heap.
                    for (idx, &ptr) in all_ptrs.iter().enumerate() {
                        if idx.is_multiple_of(2) {
                            unsafe { heap.deallocate(ptr, layout) };
                        } else {
                            odd_ptrs.push(ptr);
                        }
                    }
                    guard
                },
                |guard| {
                    let (heap, odd_ptrs) = &mut **guard;
                    for &ptr in odd_ptrs.iter() {
                        unsafe { heap.deallocate(ptr, layout) };
                    }
                },
                BatchSize::PerIteration,
            );
        });
    }
}

fn bench_buddy_fragmented_free(c: &mut Criterion) {
    let mut group = c.benchmark_group("buddy_fragmented_free");
    group.sample_size(20);
    group.warm_up_time(Duration::from_millis(200));
    group.measurement_time(Duration::from_millis(300));
    bench_buddy_fragmented_free_for::<AxSlab>(&mut group);
    bench_buddy_fragmented_free_for::<Buddy>(&mut group);
    group.finish();
}

criterion_group!(
    benches,
    bench_warm_single,
    bench_batch_order,
    bench_cold_refill,
    bench_routing_boundary,
    bench_buddy_fragmented_free,
);
criterion_main!(benches);

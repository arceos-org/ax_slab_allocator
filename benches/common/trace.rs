//! Deterministic offline workload trace generator and replayer.

use std::alloc::Layout;
use std::hint::black_box;

use super::prng::SplitMix64;
use super::{touch_block, BenchAllocator, BenchHeap};

/// Single recorded allocation or deallocation operation referencing a pre-allocated slot.
#[derive(Copy, Clone, Debug)]
pub enum TraceOp {
    Alloc { slot: usize, layout: Layout },
    Dealloc { slot: usize, layout: Layout },
}

/// Pre-generated, strictly net-balanced sequence of allocator operations.
pub struct Trace {
    pub name: &'static str,
    pub num_slots: usize,
    pub ops: Vec<TraceOp>,
    pub alloc_count: usize,
    pub dealloc_count: usize,
}

/// Supported workload profiles modeling kernel allocation patterns.
#[derive(Copy, Clone, Debug)]
pub enum WorkloadProfile {
    /// Mixed object sizes maintaining an approximately steady live-object window.
    KernelSteady { target_live: usize, steps: usize },
    /// Repeated bursts of medium-size allocations followed by shuffled frees.
    BurstWavefront { waves: usize, wave_size: usize },
    /// 100% slab-routed small objects (`16..=512 B`) under steady churn.
    SmallOnlyChurn { target_live: usize, steps: usize },
    /// Mix of slab-routed and buddy-routed alignment requests (`64..=16384 B`).
    OverAlignedMix { target_live: usize, steps: usize },
}

/// Samples a layout following the `KernelSteady` OS object distribution.
pub fn sample_kernel_layout(rng: &mut SplitMix64) -> Layout {
    let bucket = rng.next_usize(100);
    let (size, align) = if bucket < 40 {
        (rng.next_range(16, 64), 8)
    } else if bucket < 70 {
        let align = if rng.next_usize(2) == 0 { 8 } else { 16 };
        (rng.next_range(65, 256), align)
    } else if bucket < 95 {
        let size = rng.next_range(257, 4096);
        let align = match rng.next_usize(3) {
            0 => 8,
            1 => 64,
            _ if size >= 4096 => 4096,
            _ => 64,
        };
        (size, align)
    } else {
        let size = rng.next_range(4097, 32768);
        let align = if rng.next_usize(4) == 0 { 4096 } else { 8 };
        (size, align)
    };
    Layout::from_size_align(size, align).unwrap()
}

fn sample_small_layout(rng: &mut SplitMix64) -> Layout {
    let size = rng.next_range(16, 512);
    let align = match rng.next_usize(3) {
        0 => 8,
        1 => 16,
        _ => 64,
    };
    Layout::from_size_align(size, align).unwrap()
}

fn sample_over_aligned_layout(rng: &mut SplitMix64) -> Layout {
    let size = rng.next_range(16, 4096);
    let align = if rng.next_usize(2) == 0 {
        match rng.next_usize(3) {
            0 => 64,
            1 => 512,
            _ => 4096,
        }
    } else if rng.next_usize(2) == 0 {
        8192
    } else {
        16384
    };
    Layout::from_size_align(size, align).unwrap()
}

fn generate_steady_trace<F>(
    name: &'static str,
    target_live: usize,
    steps: usize,
    rng: &mut SplitMix64,
    mut sample_layout: F,
) -> Trace
where
    F: FnMut(&mut SplitMix64) -> Layout,
{
    let num_slots = target_live * 2;
    let mut free_slots: Vec<usize> = (0..num_slots).rev().collect();
    let mut live: Vec<(usize, Layout)> = Vec::with_capacity(num_slots);
    let mut ops = Vec::with_capacity(steps + target_live);
    let mut alloc_count = 0;
    let mut dealloc_count = 0;

    for _ in 0..steps {
        let do_alloc = if live.is_empty() {
            true
        } else if free_slots.is_empty() {
            false
        } else if live.len() < target_live {
            rng.next_usize(100) < 70
        } else {
            rng.next_usize(100) < 30
        };

        if do_alloc {
            let slot = free_slots.pop().unwrap();
            let layout = sample_layout(rng);
            live.push((slot, layout));
            ops.push(TraceOp::Alloc { slot, layout });
            alloc_count += 1;
        } else {
            let idx = rng.next_usize(live.len());
            let (slot, layout) = live.swap_remove(idx);
            free_slots.push(slot);
            ops.push(TraceOp::Dealloc { slot, layout });
            dealloc_count += 1;
        }
    }

    rng.shuffle(&mut live);
    for (slot, layout) in live {
        ops.push(TraceOp::Dealloc { slot, layout });
        dealloc_count += 1;
    }

    debug_assert_eq!(alloc_count, dealloc_count);
    Trace {
        name,
        num_slots,
        ops,
        alloc_count,
        dealloc_count,
    }
}

fn generate_burst_trace(
    name: &'static str,
    waves: usize,
    wave_size: usize,
    rng: &mut SplitMix64,
) -> Trace {
    let mut ops = Vec::with_capacity(waves * wave_size * 2);
    let mut layouts = Vec::with_capacity(wave_size);
    let mut indices: Vec<usize> = (0..wave_size).collect();
    let mut alloc_count = 0;
    let mut dealloc_count = 0;

    for _ in 0..waves {
        layouts.clear();
        for (slot, idx) in indices.iter_mut().enumerate() {
            *idx = slot;
            let size = rng.next_range(128, 2048);
            let align = if rng.next_usize(4) == 0 { 64 } else { 8 };
            let layout = Layout::from_size_align(size, align).unwrap();
            layouts.push(layout);
            ops.push(TraceOp::Alloc { slot, layout });
            alloc_count += 1;
        }
        rng.shuffle(&mut indices);
        for &slot in &indices {
            ops.push(TraceOp::Dealloc {
                slot,
                layout: layouts[slot],
            });
            dealloc_count += 1;
        }
    }

    debug_assert_eq!(alloc_count, dealloc_count);
    Trace {
        name,
        num_slots: wave_size,
        ops,
        alloc_count,
        dealloc_count,
    }
}

/// Generates a deterministic, net-balanced operation trace for `profile`.
pub fn generate_trace(name: &'static str, profile: WorkloadProfile, seed: u64) -> Trace {
    let mut rng = SplitMix64::new(seed);
    match profile {
        WorkloadProfile::KernelSteady { target_live, steps } => {
            generate_steady_trace(name, target_live, steps, &mut rng, sample_kernel_layout)
        }
        WorkloadProfile::BurstWavefront { waves, wave_size } => {
            generate_burst_trace(name, waves, wave_size, &mut rng)
        }
        WorkloadProfile::SmallOnlyChurn { target_live, steps } => {
            generate_steady_trace(name, target_live, steps, &mut rng, sample_small_layout)
        }
        WorkloadProfile::OverAlignedMix { target_live, steps } => generate_steady_trace(
            name,
            target_live,
            steps,
            &mut rng,
            sample_over_aligned_layout,
        ),
    }
}

/// Replays `trace` against `heap` using pre-allocated `slots`, returning an address checksum.
pub fn replay_trace<A: BenchAllocator>(
    heap: &mut BenchHeap<A>,
    trace: &Trace,
    slots: &mut [usize],
    touch: bool,
) -> usize {
    assert!(slots.len() >= trace.num_slots);
    let mut checksum = 0usize;
    for &op in &trace.ops {
        match op {
            TraceOp::Alloc { slot, layout } => {
                let ptr = heap.allocate(layout).unwrap_or_else(|| {
                    panic!(
                        "{} OOM during trace '{}' (layout={layout:?})",
                        A::NAME,
                        trace.name
                    )
                });
                if touch {
                    unsafe { touch_block(ptr, layout.size()) };
                }
                slots[slot] = ptr;
                checksum ^= ptr;
            }
            TraceOp::Dealloc { slot, layout } => {
                let ptr = slots[slot];
                unsafe { heap.deallocate(ptr, layout) };
            }
        }
    }
    black_box(checksum)
}

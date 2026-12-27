//! Custom harness reporting tail latency, internal fragmentation, phase-shift
//! slab retention, and OOM effective memory utilization as Markdown tables.

mod common;

use std::alloc::Layout;
use std::hint::black_box;
use std::time::Instant;

use common::prng::SplitMix64;
use common::stats::{calibrate_instant_overhead_ns, summarize_ns, LatencySummary};
use common::trace::{
    generate_trace, replay_trace, sample_kernel_layout, Trace, TraceOp, WorkloadProfile,
};
use common::{AxSlab, BenchAllocator, BenchHeap, Buddy, KIB, MIB};

fn measure_trace_latencies<A: BenchAllocator>(
    heap_size: usize,
    trace: &Trace,
    warmup: bool,
) -> (LatencySummary, LatencySummary) {
    let mut heap = BenchHeap::<A>::new(heap_size);
    let mut slots = vec![0usize; trace.num_slots];

    if warmup {
        replay_trace(&mut heap, trace, &mut slots, false);
    }

    let mut alloc_ns = Vec::with_capacity(trace.alloc_count);
    let mut dealloc_ns = Vec::with_capacity(trace.dealloc_count);

    for &op in &trace.ops {
        match op {
            TraceOp::Alloc { slot, layout } => {
                let t0 = Instant::now();
                let ptr = heap.allocate(layout).expect("latency trace alloc OOM");
                let dt = t0.elapsed().as_nanos() as u64;
                black_box(ptr);
                slots[slot] = ptr;
                alloc_ns.push(dt);
            }
            TraceOp::Dealloc { slot, layout } => {
                let ptr = slots[slot];
                let t0 = Instant::now();
                unsafe { heap.deallocate(ptr, layout) };
                let dt = t0.elapsed().as_nanos() as u64;
                dealloc_ns.push(dt);
            }
        }
    }

    (summarize_ns(&mut alloc_ns), summarize_ns(&mut dealloc_ns))
}

fn measure_fragmented_4096_free<A: BenchAllocator>() -> LatencySummary {
    const TOTAL_BLOCKS: usize = 1024;
    const ROUNDS: usize = 4;

    let mut heap = BenchHeap::<A>::new(32 * MIB);
    let mut all_ptrs = vec![0usize; TOTAL_BLOCKS];
    let mut dealloc_ns = Vec::with_capacity((TOTAL_BLOCKS / 2) * ROUNDS);
    let layout = Layout::from_size_align(4096, 8).unwrap();

    for round in 0..ROUNDS {
        if round > 0 {
            heap.reset();
        }
        for slot in all_ptrs.iter_mut() {
            *slot = heap.allocate(layout).expect("fragmented 4096 setup OOM");
        }
        for (idx, &ptr) in all_ptrs.iter().enumerate() {
            if idx.is_multiple_of(2) {
                unsafe { heap.deallocate(ptr, layout) };
            }
        }
        for (idx, &ptr) in all_ptrs.iter().enumerate() {
            if !idx.is_multiple_of(2) {
                let t0 = Instant::now();
                unsafe { heap.deallocate(ptr, layout) };
                let dt = t0.elapsed().as_nanos() as u64;
                dealloc_ns.push(dt);
            }
        }
    }

    summarize_ns(&mut dealloc_ns)
}

fn print_latency_row(scenario: &str, alloc_name: &str, op: &str, s: LatencySummary) {
    println!(
        "| {scenario} | `{alloc_name}` | {op} | {} | {:.1} | {} | {} | {} | {} | {} |",
        s.count, s.mean_ns, s.p50_ns, s.p95_ns, s.p99_ns, s.p999_ns, s.max_ns
    );
}

fn run_section_1_tail_latency() {
    println!("## 1. Tail Latency Distribution (ns)\n");
    println!("| Scenario | Allocator | Op | Samples | Mean (ns) | p50 | p95 | p99 | p99.9 | Max |");
    println!("| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");

    let cold_kernel = generate_trace(
        "cold_kernel_steady",
        WorkloadProfile::KernelSteady {
            target_live: 1024,
            steps: 20_000,
        },
        0xC01D_0001,
    );
    let (ax_a, ax_d) = measure_trace_latencies::<AxSlab>(32 * MIB, &cold_kernel, false);
    let (bu_a, bu_d) = measure_trace_latencies::<Buddy>(32 * MIB, &cold_kernel, false);
    print_latency_row("cold_kernel_steady", AxSlab::NAME, "alloc", ax_a);
    print_latency_row("cold_kernel_steady", Buddy::NAME, "alloc", bu_a);
    print_latency_row("cold_kernel_steady", AxSlab::NAME, "dealloc", ax_d);
    print_latency_row("cold_kernel_steady", Buddy::NAME, "dealloc", bu_d);

    let warm_small = generate_trace(
        "warm_small_churn",
        WorkloadProfile::SmallOnlyChurn {
            target_live: 1024,
            steps: 20_000,
        },
        0xC01D_0002,
    );
    let (ax_a, ax_d) = measure_trace_latencies::<AxSlab>(16 * MIB, &warm_small, true);
    let (bu_a, bu_d) = measure_trace_latencies::<Buddy>(16 * MIB, &warm_small, true);
    print_latency_row("warm_small_churn", AxSlab::NAME, "alloc", ax_a);
    print_latency_row("warm_small_churn", Buddy::NAME, "alloc", bu_a);
    print_latency_row("warm_small_churn", AxSlab::NAME, "dealloc", ax_d);
    print_latency_row("warm_small_churn", Buddy::NAME, "dealloc", bu_d);

    let ax_frag = measure_fragmented_4096_free::<AxSlab>();
    let bu_frag = measure_fragmented_4096_free::<Buddy>();
    print_latency_row("fragmented_4096_free", AxSlab::NAME, "dealloc", ax_frag);
    print_latency_row("fragmented_4096_free", Buddy::NAME, "dealloc", bu_frag);
    println!();
}

struct FragmentationSummary {
    peak_requested: usize,
    peak_used: usize,
    peak_ratio: f64,
    avg_ratio: f64,
}

fn measure_fragmentation<A: BenchAllocator>(
    heap_size: usize,
    trace: &Trace,
) -> FragmentationSummary {
    let mut heap = BenchHeap::<A>::new(heap_size);
    let mut slots = vec![0usize; trace.num_slots];
    let mut requested: usize = 0;
    let mut peak_requested: usize = 0;
    let mut peak_used: usize = 0;
    let mut peak_ratio: f64 = 0.0;
    let mut ratio_sum: f64 = 0.0;
    let mut ratio_samples: usize = 0;

    for &op in &trace.ops {
        match op {
            TraceOp::Alloc { slot, layout } => {
                let ptr = heap.allocate(layout).expect("fragmentation trace OOM");
                slots[slot] = ptr;
                requested += layout.size();
            }
            TraceOp::Dealloc { slot, layout } => {
                let ptr = slots[slot];
                unsafe { heap.deallocate(ptr, layout) };
                requested -= layout.size();
            }
        }

        let used = heap.stats().used_bytes;
        peak_requested = peak_requested.max(requested);
        peak_used = peak_used.max(used);

        if requested > 0 {
            let ratio = used as f64 / requested as f64;
            if ratio > peak_ratio {
                peak_ratio = ratio;
            }
            ratio_sum += ratio;
            ratio_samples += 1;
        }
    }

    assert_eq!(
        requested, 0,
        "trace must end with zero live requested bytes"
    );
    assert_eq!(
        heap.stats().used_bytes,
        0,
        "{} leaked used_bytes after balanced trace '{}'",
        A::NAME,
        trace.name
    );

    FragmentationSummary {
        peak_requested,
        peak_used,
        peak_ratio,
        avg_ratio: if ratio_samples > 0 {
            ratio_sum / ratio_samples as f64
        } else {
            1.0
        },
    }
}

fn run_section_2_fragmentation() {
    println!("## 2. Memory Efficiency & Internal Fragmentation (32 MiB Heap)\n");
    println!(
        "| Trace | Allocator | Peak Requested (B) | Peak Used (B) | Peak Used/Req | Avg Used/Req |"
    );
    println!("| --- | --- | ---: | ---: | ---: | ---: |");

    let traces = [
        generate_trace(
            "KernelSteady",
            WorkloadProfile::KernelSteady {
                target_live: 1024,
                steps: 20_000,
            },
            0xA51A_B001,
        ),
        generate_trace(
            "SmallOnlyChurn",
            WorkloadProfile::SmallOnlyChurn {
                target_live: 2048,
                steps: 20_000,
            },
            0xA51A_B003,
        ),
        generate_trace(
            "BurstWavefront",
            WorkloadProfile::BurstWavefront {
                waves: 16,
                wave_size: 512,
            },
            0xA51A_B002,
        ),
        generate_trace(
            "OverAlignedMix",
            WorkloadProfile::OverAlignedMix {
                target_live: 256,
                steps: 8_000,
            },
            0xA51A_B004,
        ),
    ];

    for trace in &traces {
        let ax = measure_fragmentation::<AxSlab>(32 * MIB, trace);
        let bu = measure_fragmentation::<Buddy>(32 * MIB, trace);
        println!(
            "| {} | `{}` | {} | {} | {:.3}x | {:.3}x |",
            trace.name,
            AxSlab::NAME,
            ax.peak_requested,
            ax.peak_used,
            ax.peak_ratio,
            ax.avg_ratio
        );
        println!(
            "| {} | `{}` | {} | {} | {:.3}x | {:.3}x |",
            trace.name,
            Buddy::NAME,
            bu.peak_requested,
            bu.peak_used,
            bu.peak_ratio,
            bu.avg_ratio
        );
    }
    println!();
}

struct PhaseShiftResult {
    large_blocks: usize,
    large_bytes: usize,
    effective_capacity_pct: f64,
}

fn run_phase_shift<A: BenchAllocator>(
    heap_size: usize,
    small_sizes: &[usize],
    target_small_bytes: usize,
    large_size: usize,
) -> PhaseShiftResult {
    let mut heap = BenchHeap::<A>::new(heap_size);
    let mut allocated: Vec<(usize, Layout)> = Vec::new();
    let mut live_requested = 0usize;
    let mut idx = 0usize;

    while live_requested < target_small_bytes {
        let sz = small_sizes[idx % small_sizes.len()];
        idx += 1;
        let layout = Layout::from_size_align(sz, 8).unwrap();
        match heap.allocate(layout) {
            Some(ptr) => {
                allocated.push((ptr, layout));
                live_requested += sz;
            }
            None => break,
        }
    }

    for (ptr, layout) in allocated.drain(..) {
        unsafe { heap.deallocate(ptr, layout) };
    }
    assert_eq!(
        heap.stats().used_bytes,
        0,
        "{} used_bytes must return to 0 after freeing all small blocks",
        A::NAME
    );

    let large_layout = Layout::from_size_align(large_size, 8).unwrap();
    let mut large_ptrs = Vec::new();
    while let Some(ptr) = heap.allocate(large_layout) {
        large_ptrs.push(ptr);
    }

    let large_blocks = large_ptrs.len();
    let large_bytes = large_blocks * large_size;
    let effective_capacity_pct = (large_bytes as f64 / heap_size as f64) * 100.0;

    for ptr in large_ptrs {
        unsafe { heap.deallocate(ptr, large_layout) };
    }

    PhaseShiftResult {
        large_blocks,
        large_bytes,
        effective_capacity_pct,
    }
}

struct TierCoverageResult {
    tiers_succeeded: usize,
    first_oom_tier: Option<usize>,
    used_bytes: usize,
}

fn run_tight_heap_tiers<A: BenchAllocator>(heap_size: usize) -> TierCoverageResult {
    const TIERS: [usize; 7] = [64, 128, 256, 512, 1024, 2048, 4096];
    let mut heap = BenchHeap::<A>::new(heap_size);
    let mut live: Vec<(usize, Layout)> = Vec::new();
    let mut first_oom_tier = None;

    for &tier in &TIERS {
        let layout = Layout::from_size_align(tier, 8).unwrap();
        match heap.allocate(layout) {
            Some(ptr) => live.push((ptr, layout)),
            None => {
                if first_oom_tier.is_none() {
                    first_oom_tier = Some(tier);
                }
            }
        }
    }

    let tiers_succeeded = live.len();
    let used_bytes = heap.stats().used_bytes;

    for (ptr, layout) in live {
        unsafe { heap.deallocate(ptr, layout) };
    }

    TierCoverageResult {
        tiers_succeeded,
        first_oom_tier,
        used_bytes,
    }
}

fn run_section_3_phase_shift_and_tight_heaps() {
    println!("## 3. Phase-Shift Retention & Tight-Heap OOM Behavior\n");
    println!("### 3.1 Phase Shift (Small Alloc -> Free All -> Large Alloc Until OOM)\n");
    println!("| Scenario | Allocator | Large Blocks | Large Bytes | Effective Capacity (%) |");
    println!("| --- | --- | ---: | ---: | ---: |");

    let heap_4m = 4 * MIB;
    let target_60 = (heap_4m * 60) / 100;
    let ax_a = run_phase_shift::<AxSlab>(heap_4m, &[64], target_60, 8 * KIB);
    let bu_a = run_phase_shift::<Buddy>(heap_4m, &[64], target_60, 8 * KIB);
    println!(
        "| 4 MiB: 64B (60%) -> Free -> 8 KiB | `{}` | {} | {} | {:.2}% |",
        AxSlab::NAME,
        ax_a.large_blocks,
        ax_a.large_bytes,
        ax_a.effective_capacity_pct
    );
    println!(
        "| 4 MiB: 64B (60%) -> Free -> 8 KiB | `{}` | {} | {} | {:.2}% |",
        Buddy::NAME,
        bu_a.large_blocks,
        bu_a.large_bytes,
        bu_a.effective_capacity_pct
    );

    let ax_b = run_phase_shift::<AxSlab>(heap_4m, &[64, 128, 256, 512, 1024], 2 * MIB, 64 * KIB);
    let bu_b = run_phase_shift::<Buddy>(heap_4m, &[64, 128, 256, 512, 1024], 2 * MIB, 64 * KIB);
    println!(
        "| 4 MiB: 64..1024B (50%) -> Free -> 64 KiB | `{}` | {} | {} | {:.2}% |",
        AxSlab::NAME,
        ax_b.large_blocks,
        ax_b.large_bytes,
        ax_b.effective_capacity_pct
    );
    println!(
        "| 4 MiB: 64..1024B (50%) -> Free -> 64 KiB | `{}` | {} | {} | {:.2}% |",
        Buddy::NAME,
        bu_b.large_blocks,
        bu_b.large_bytes,
        bu_b.effective_capacity_pct
    );

    println!("\n### 3.2 Tight-Heap 7-Tier Coverage (64..=4096 B Ascending)\n");
    println!("| Heap Size | Allocator | Tiers Succeeded | First OOM Tier | Used Bytes |");
    println!("| --- | --- | ---: | --- | ---: |");

    for &(label, size) in &[
        ("32 KiB", 32 * KIB),
        ("64 KiB", 64 * KIB),
        ("256 KiB", 256 * KIB),
        ("512 KiB", 512 * KIB),
        ("1 MiB", MIB),
    ] {
        let ax = run_tight_heap_tiers::<AxSlab>(size);
        let bu = run_tight_heap_tiers::<Buddy>(size);
        let ax_oom = ax
            .first_oom_tier
            .map_or_else(|| "None".to_string(), |t| format!("{t} B"));
        let bu_oom = bu
            .first_oom_tier
            .map_or_else(|| "None".to_string(), |t| format!("{t} B"));
        println!(
            "| {label} | `{}` | {}/7 | {ax_oom} | {} |",
            AxSlab::NAME,
            ax.tiers_succeeded,
            ax.used_bytes
        );
        println!(
            "| {label} | `{}` | {}/7 | {bu_oom} | {} |",
            Buddy::NAME,
            bu.tiers_succeeded,
            bu.used_bytes
        );
    }
    println!();
}

struct OomUtilResult {
    allocs_before_oom: usize,
    requested_bytes: usize,
    used_bytes: usize,
    total_bytes: usize,
}

fn measure_oom_utilization<A: BenchAllocator>(heap_size: usize, seed: u64) -> OomUtilResult {
    let mut heap = BenchHeap::<A>::new(heap_size);
    let mut rng = SplitMix64::new(seed);
    let mut live: Vec<(usize, Layout)> = Vec::new();
    let mut requested_bytes = 0usize;

    loop {
        let layout = sample_kernel_layout(&mut rng);
        match heap.allocate(layout) {
            Some(ptr) => {
                live.push((ptr, layout));
                requested_bytes += layout.size();
            }
            None => break,
        }
    }

    let stats = heap.stats();
    let allocs_before_oom = live.len();
    for (ptr, layout) in live {
        unsafe { heap.deallocate(ptr, layout) };
    }

    OomUtilResult {
        allocs_before_oom,
        requested_bytes,
        used_bytes: stats.used_bytes,
        total_bytes: stats.total_bytes,
    }
}

fn run_section_4_oom_utilization() {
    println!("## 4. OOM Effective Utilization Under Continuous Kernel Allocation\n");
    println!(
        "| Heap Size | Allocator | Allocs Before OOM | Requested (B) | Used (B) | Effective Util (Req/Total) | Allocated Util (Used/Total) |"
    );
    println!("| --- | --- | ---: | ---: | ---: | ---: | ---: |");

    for &(label, size) in &[("1 MiB", MIB), ("4 MiB", 4 * MIB)] {
        let ax = measure_oom_utilization::<AxSlab>(size, 0x0000_F00D_1234);
        let bu = measure_oom_utilization::<Buddy>(size, 0x0000_F00D_1234);

        println!(
            "| {label} | `{}` | {} | {} | {} | {:.2}% | {:.2}% |",
            AxSlab::NAME,
            ax.allocs_before_oom,
            ax.requested_bytes,
            ax.used_bytes,
            (ax.requested_bytes as f64 / ax.total_bytes as f64) * 100.0,
            (ax.used_bytes as f64 / ax.total_bytes as f64) * 100.0
        );
        println!(
            "| {label} | `{}` | {} | {} | {} | {:.2}% | {:.2}% |",
            Buddy::NAME,
            bu.allocs_before_oom,
            bu.requested_bytes,
            bu.used_bytes,
            (bu.requested_bytes as f64 / bu.total_bytes as f64) * 100.0,
            (bu.used_bytes as f64 / bu.total_bytes as f64) * 100.0
        );
    }
    println!();
}

fn main() {
    let overhead_ns = calibrate_instant_overhead_ns(10_000);
    println!("# ax_slab_allocator Performance & Memory Report\n");
    println!(
        "- Environment: `{}-{}` ({}-bit)",
        std::env::consts::OS,
        std::env::consts::ARCH,
        usize::BITS
    );
    println!("- Calibrated `Instant::now()` measurement floor: `{overhead_ns} ns`\n");

    run_section_1_tail_latency();
    run_section_2_fragmentation();
    run_section_3_phase_shift_and_tight_heaps();
    run_section_4_oom_utilization();
}

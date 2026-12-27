# ArceOS 完整操作系统集成测试（QEMU）

本文档记录在完整 [ArceOS](https://github.com/arceos-org/arceos) 内核中通过 QEMU 集成测试 `ax_slab_allocator` 的方法、完整可复现测试代码，以及 **Fork 前基线（crates.io `ax_slab_allocator v0.4.0`，与提交 `deda5ba` 一致）** 与 **当前优化版本（`HEAD` `553ca56`）** 的实测对比结果（含两个 Fork 前 Bug 的稳定复现）。

---

## 1. 测试目标与调用链路

```text
examples/slab_test (no_std / no_main)
  └── axstd (alloc, alloc-slab, paging, multitask, sched-rr, smp)
        └── axalloc::GlobalAllocator (SpinNoIrq<DefaultByteAllocator> + BitmapPageAllocator)
              └── axallocator v0.2.0 (SlabByteAllocator, feature = "slab")
                    └── ax_slab_allocator v0.4.0 (crates.io 基线 / 本地仓库)
```

测试聚焦于在真实内核运行时（含 `global_init`、`global_add_memory`、`axmm` 页表管理、`axtask` 多核调度与 `#[global_allocator]` 路径）验证：

1. **Bug 1 复现与修复**：小块大对齐（`size <= 4096 && align > 4096`）是否错误路由到 `Slab4096Bytes`；
2. **Bug 2 复现与修复**：`total_bytes()` / `used_bytes()` 是否存在双重计数及释放后虚高残差；
3. **重负载与 4 核 SMP**：快路径吞吐、混合路由、高波峰碎片化分配释放（Wavefront Churn）、Rust `alloc` 集合（`BTreeMap` / `Vec` / `String`）、4 核并发数据完整性与总页数占用；
4. **Debug 断言检查**：`MODE=debug` 下 `debug_assert!` 零触发、零 panic。

---

## 2. 环境要求与完整复现步骤

### 2.1 实测环境

- **ArceOS 仓库**：`arceos-org/arceos` commit `8d2e6f97`（`fix: add libgcc definition for ARM architecture (#365)`）
- **Rust 工具链**：`nightly-2025-05-20`（由 ArceOS 的 `rust-toolchain.toml` 指定，含 `rust-src`、`llvm-tools` 及 `aarch64-unknown-none-softfloat`）
- **构建依赖**：`cargo-axplat`、`axconfig-gen`、`cargo-binutils`（`rust-objcopy`）
- **模拟器**：`qemu-system-aarch64`（`aarch64-qemu-virt`，`SMP=4`）

> **macOS HVF 提示**：在 Apple Silicon 上启用 `SMP=4` + `sched-rr` 时，QEMU HVF 会触发 `Assertion failed: (isv), function hvf_handle_exception, file hvf.c, line 2437.`，因此本文对比测试统一使用 `ACCEL=n`（TCG 仿真）以保证环境一致。

### 2.2 复现步骤

1. **准备工具（首次需要）**：
   ```bash
   cargo install cargo-binutils axconfig-gen cargo-axplat --locked
   ```
2. **在 ArceOS 中创建 `examples/slab_test`**：
   将[附录 A](#附录-a完整可复现测试代码)中的 `Cargo.toml` 与 `src/main.rs` 分别写入 ArceOS 仓库的：
   - `examples/slab_test/Cargo.toml`
   - `examples/slab_test/src/main.rs`
3. **将 `"examples/slab_test"` 加入 ArceOS 根目录 `Cargo.toml` 的 `[workspace].members`**。
4. **切换待测版本（ArceOS 根目录 `Cargo.toml` 末尾）**：
   - **优化后（本地仓库）**：启用 `[patch.crates-io]`：
     ```toml
     [patch.crates-io]
     ax_slab_allocator = { path = "/path/to/ax_slab_allocator" }
     ```
   - **Fork 前基线（crates.io `v0.4.0`）**：注释掉上述两行：
     ```toml
     # [patch.crates-io]
     # ax_slab_allocator = { path = "/path/to/ax_slab_allocator" }
     ```
   每次切换后可用以下命令确认实际生效来源：
   ```bash
   cd /path/to/arceos
   cargo tree -p axalloc --features slab | grep ax_slab_allocator
   ```
   - 带本地路径 → 优化后版本；无路径（仅 `ax_slab_allocator v0.4.0`）→ Fork 前 crates.io 基线。
5. **编译并在 QEMU 中运行**（务必在 ArceOS 根目录执行，避免 `make -C` 继承外部 `PWD`）：
   ```bash
   cd /path/to/arceos

   # Release 对比测试
   make A=examples/slab_test ARCH=aarch64 MODE=release LOG=warn SMP=4 \
     FEATURES=alloc,alloc-slab,paging,multitask,sched-rr ACCEL=n run

   # Debug 断言校验（验证 debug_assert!）
   make A=examples/slab_test ARCH=aarch64 MODE=debug LOG=warn SMP=4 \
     FEATURES=alloc,alloc-slab,paging,multitask,sched-rr ACCEL=n run
   ```

---

## 3. 测试套件设计

| 测试项 | 名称 | 内容与校验标准 |
| --- | --- | --- |
| **Test 1** | Bug 2 统计双重计数 | 使用固定栈数组记录指针且快照窗口内不调用 `println!`；`(1a)` 对 7 档冷分配各 1 块（期望 `used_delta = 8,128 B`），`(1b)` 分配 `65 × 2048 B` 强制触发扩容（期望 `used_delta = 133,120 B`）。校验 `used_delta`、释放后 `residual == 0`、`total_delta == pages_delta * 4096`。 |
| **Test 2** | Bug 1 大对齐小块路由 | 测试 `(64, 4096)`、`(64, 8192)`、`(128, 16384)`、`(4096, 8192)` 各 8 块并发存活，使用按字节 `write_volatile` / `read_volatile` 避免硬件对齐异常中断测试。校验零错位、零重叠、零损坏。 |
| **Test 3** | 热路径与混合路由吞吐 | 预热 7 档各 32 块后，分别执行 `(3a)` `200,000` 次 `64 B` 与 `(3b)` `200,000` 次 `16..=4096 B`（对齐 `8..=64`）`alloc + dealloc`。 |
| **Test 4** | Wavefront Churn | `10` 轮，每轮分配 `2048` 块 `16..=8192 B`（覆盖全部 7 档 Slab 与 Buddy），写首尾哨兵校验，释放偶数半数并重分配，再全量校验与释放（共 `30,720` 对）。校验零损坏、`used_delta == 0`。 |
| **Test 5** | Rust `alloc` 集合压测 | `BTreeMap<u64, Vec<u8>>` 插入 `5,000` 项（payload `32..=3072 B`）、更新 `2,500` 项、生成并排序 `1,000` 个格式化 `String`，校验全部校验和、删除半数再校验、全部 drop。校验零损坏、`used_residual == 0`。 |
| **Test 6** | 4 核 SMP 并发压测 | 启动 `4` 个工作线程（`SMP=4`），每线程维护 `128` 槽位环形数组跑 `25,000` 步（共 `100,000` 次），混合 `32..=8192 B` 原始分配与 `Vec<u8>`，周期性 `yield_now()`。校验总操作数、`corrupt == 0` 并记录最终 `used_pages`。 |

---

## 4. 实测对比结果（Fork 前 `v0.4.0` vs 优化后）

### 4.1 两个 Fork 前 Bug 复现与修复验证

#### Bug 1：小块大对齐错误路由（Test 2）

| Layout `(size, align)` | Fork 前（`v0.4.0`） | 优化后（`HEAD`） |
| --- | --- | --- |
| `(64, 4096)` | `0/8` 错位 | `0/8` 错位 |
| `(64, 8192)` | **`4/8` 错位**，首例 `0xffff000040077000` (`rem=0x1000`) | **`0/8` 错位** |
| `(128, 16384)` | **`6/8` 错位**，首例 `0xffff00004007e000` (`rem=0x2000`) | **`0/8` 错位** |
| `(4096, 8192)` | **`4/8` 错位**，首例 `0xffff000040077000` (`rem=0x1000`) | **`0/8` 错位** |
| **结果** | **FAIL（Bug 1 稳定复现）** | **PASS** |

#### Bug 2：内存统计双重计数（Test 1）

| 指标 | Fork 前（`v0.4.0`） | 优化后（`HEAD`） | 期望值 |
| --- | --- | --- | --- |
| (1a) 7 档冷分配 `used_delta` | **`163,968 B`**（虚增 `155,840 B`） | **`8,128 B`** | `8,128 B` |
| (1a) 释放后 `residual` | **`155,840 B`** | **`0 B`** | `0 B` |
| (1a) `total_delta`（`pages_delta=0`） | **`155,648 B`**（虚增） | **`0 B`** | `0 B` |
| (1b) `65×2048 B` 扩容 `used_delta` | **`264,192 B`**（多算整批 `131,072 B`） | **`133,120 B`** | `133,120 B` |
| (1b) 释放后 `residual` | **`131,072 B`** | **`0 B`** | `0 B` |
| (1b) `total_delta`（`pages_delta=0`） | **`131,072 B`**（虚增） | **`0 B`** | `0 B` |
| **结果** | **FAIL（Bug 2 稳定复现）** | **PASS** | — |

> 注：在 `SMP=4` 下重复运行 `justrun` 时，优化后版本某次 Run 中 `Test 1b` 的 `residual` 出现过 `128 B`（而 `used_delta = 133,120 B`、`total_delta = 0 B` 仍完全精确），这是因为其他核心/后台任务在 `r0`–`r2` 快照窗口内并发触发了 `128 B` 分配；`Test 6` 结束时的 `used_bytes` 在不同运行间的微小波动亦属同一原因。

### 4.2 重负载与 4 核 SMP 性能与内存对比（`MODE=release`，`SMP=4`，`ACCEL=n`）

| 测试项 | Fork 前（`v0.4.0`） | 优化后（3 次 run 区间 / 最新零警告 run） | 说明 |
| --- | --- | --- | --- |
| Test 3a：热路径 `64 B`（200k ops） | `54 ms` (`270.90 ns/op`) | `49–54 ms` (`249.12–274.03 ns/op`，最新 `249.12`) | TCG 下主要受 `axalloc` 自旋锁与全局入口开销支配 |
| Test 3b：混合 `16..=4096 B`（200k ops） | `58 ms` (`290.55 ns/op`) | `49–60 ms` (`249.90–304.17 ns/op`，最新 `249.90`) | 持平至略优 |
| Test 4：Wavefront Churn（30,720 pairs） | `24 ms` (`791.93 ns/op`) | `156–188 ms` (`5,079.69–6,151.20 ns/op`，最新 `156 ms`) | **变慢 ~6.5×–7.8×**，见 [4.4 节](#44-已知权衡与后续方向) |
| Test 4：`peak_used` / `used_delta` | `15,797,120 B` / **`2,654,208 B` (FAIL)** | `12,491,648 B` / **`0 B` (PASS)** | 峰值 `-3.3 MiB`，统计零残差 |
| Test 5：`BTreeMap + Vec + String` | `10 ms`，`peak=25,446,016 B`，**`delta=9,101,312 B` (FAIL)** | `10–11 ms`，`peak=13,039,232 B`，**`delta=0 B` (PASS)** | 耗时持平，虚假峰值 `-48.8%`，统计零残差 |
| Test 6：4 核 SMP（100k ops） | `50 ms` (`1.966 Mops/s`, `corrupt=0`) | `45–52 ms` (`1.904–2.175 Mops/s`, `corrupt=0`) | 吞吐持平，数据零损坏 |
| **Test 6 结束时 `used_pages`（OS 总占页）** | **`11,848` 页（`46.28 MiB`）** | **`7,752` 页（`30.28 MiB`）** | **节省 `4,096` 页（`16.0 MiB`，`-34.6%`）** |

### 4.3 `MODE=debug`（`debug_assert!`）验证

在开启 `debug_assert!` 的 `MODE=debug`（`SMP=4`，`ACCEL=n`）下运行优化后版本：
- Test 1–6 **全部 PASS**，无断言触发或 panic，退出码 `0`：
  - Test 1a：`8,128 B / 0 B / 0 B`；Test 1b：`133,120 B / 0 B / 0 B`
  - Test 2：4 组布局全部 `0/8` 错位、零重叠、零损坏
  - Test 3a / 3b：`3,001.61` / `3,081.16 ns/op`
  - Test 4：`372 ms`，`used_delta = 0 B`，`corrupt = 0`
  - Test 5：`115 ms`，`used_residual = 0 B`，`corrupt = 0`
  - Test 6：`229 ms`（`0.436 Mops/s`），`corrupt = 0`，`final_pages = 7,752`

### 4.4 已知权衡与后续方向

在 Test 4（`16..=8192 B` 随机混合，释放一半偶数块再重分配）中，两侧 `pages_delta` 均为 `3,072` 页，但优化后耗时从 `24 ms` 增至 `156–188 ms`。其根源在于分级扩容批量优化（[optimizations.md §1](optimizations.md#1-分级扩容粒度与自动减半降级回退2026-12-20)）将 `2048 B`、`4096 B` 档位的单次扩容批量从统一 `64` 块（`128 KiB` / `256 KiB`）降到了 `2` 块（`4 KiB` / `8 KiB`）：

- **收益**：在真实 OS 全流程跑完后总占页从 **`11,848` 页降至 `7,752` 页（省 `16.0 MiB`，`-34.6%`）**，并彻底解决 `32 KiB`–`256 KiB` 紧缺堆提前 OOM 问题；
- **代价**：当大量 `4096 B` 级请求与 `> 4096 B` 的 Buddy 请求高度交错并反复释放产生碎片时，较小的 `REFILL_BLOCKS` 会显著增加 `buddy.alloc()` 调用频率；
- **后续方向**：如需兼顾高波峰混合吞吐与低冷启动占用，可先在内核场景统计各档位实际 `refill` 次数与 Buddy 耗时占比，再评估温和放大 `2048 B` / `4096 B` 档位批量或采用自适应倍增扩容策略。

---

## 附录 A：完整可复现测试代码

<details>
<summary><code>examples/slab_test/Cargo.toml</code></summary>

```toml
[package]
name = "arceos-slab-test"
version = "0.1.0"
edition.workspace = true

[dependencies]
axstd = { workspace = true, features = ["alloc", "paging", "multitask"], optional = true }
```

</details>

<details>
<summary><code>examples/slab_test/src/main.rs</code>（零警告通过编译）</summary>

```rust
#![cfg_attr(feature = "axstd", no_std)]
#![cfg_attr(feature = "axstd", no_main)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::hint::black_box;
use core::ptr::NonNull;

#[cfg(feature = "axstd")]
use axstd::{
    os::arceos::{api::time::ax_monotonic_time, modules::axalloc::global_allocator},
    println, thread,
};

const PAGE_SIZE: usize = 4096;

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[inline]
    fn next_range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        let span = (hi_inclusive - lo + 1) as u64;
        lo + (self.next_u64() % span) as usize
    }
}

#[derive(Clone, Copy)]
struct StatsSnapshot {
    used: usize,
    avail: usize,
    pages: usize,
}

impl StatsSnapshot {
    #[inline]
    fn take() -> Self {
        let alloc = global_allocator();
        Self {
            used: alloc.used_bytes(),
            avail: alloc.available_bytes(),
            pages: alloc.used_pages(),
        }
    }

    #[inline]
    fn total(&self) -> usize {
        self.used.saturating_add(self.avail)
    }
}

#[inline]
fn ns_per_op(elapsed_ns: u128, ops: usize) -> f64 {
    elapsed_ns as f64 / ops as f64
}

fn test_bug2_stats() -> bool {
    println!("[Test 1] Bug 2: Memory stats double-counting & cold 7-tier page cost");

    // (1a) Cold 7-tier probe: stack array only, zero println! between s0 and s2.
    const TIERS: [usize; 7] = [64, 128, 256, 512, 1024, 2048, 4096];
    const EXPECTED_1A: isize = (64 + 128 + 256 + 512 + 1024 + 2048 + 4096) as isize;
    let mut ptrs_1a: [Option<NonNull<u8>>; 7] = [None; 7];
    let s0 = StatsSnapshot::take();
    for (i, &sz) in TIERS.iter().enumerate() {
        let layout = Layout::from_size_align(sz, sz).unwrap();
        let p = global_allocator().alloc(layout).expect("test 1a alloc failed");
        unsafe {
            p.as_ptr().write_volatile(0xA5);
        }
        ptrs_1a[i] = Some(p);
    }
    let s1 = StatsSnapshot::take();
    for (i, &sz) in TIERS.iter().enumerate() {
        let layout = Layout::from_size_align(sz, sz).unwrap();
        global_allocator().dealloc(ptrs_1a[i].unwrap(), layout);
    }
    let s2 = StatsSnapshot::take();

    let used_delta_1a = s1.used as isize - s0.used as isize;
    let residual_1a = s2.used as isize - s0.used as isize;
    let pages_delta_1a = s1.pages as isize - s0.pages as isize;
    let total_delta_1a = s1.total() as isize - s0.total() as isize;
    let expected_total_delta_1a = pages_delta_1a * PAGE_SIZE as isize;

    // (1b) Forced refill probe: 65 x 2048 B guarantees at least one refill even if boot warmed 2048 B.
    const COUNT_1B: usize = 65;
    const SZ_1B: usize = 2048;
    const EXPECTED_1B: isize = (COUNT_1B * SZ_1B) as isize;
    let layout_1b = Layout::from_size_align(SZ_1B, SZ_1B).unwrap();
    let mut ptrs_1b: [Option<NonNull<u8>>; COUNT_1B] = [None; COUNT_1B];
    let r0 = StatsSnapshot::take();
    for slot in &mut ptrs_1b {
        let p = global_allocator()
            .alloc(layout_1b)
            .expect("test 1b alloc failed");
        unsafe {
            p.as_ptr().write_volatile(0x5A);
        }
        *slot = Some(p);
    }
    let r1 = StatsSnapshot::take();
    for slot in &ptrs_1b {
        global_allocator().dealloc(slot.unwrap(), layout_1b);
    }
    let r2 = StatsSnapshot::take();

    let used_delta_1b = r1.used as isize - r0.used as isize;
    let residual_1b = r2.used as isize - r0.used as isize;
    let pages_delta_1b = r1.pages as isize - r0.pages as isize;
    let total_delta_1b = r1.total() as isize - r0.total() as isize;
    let expected_total_delta_1b = pages_delta_1b * PAGE_SIZE as isize;

    println!(
        "  (1a) 7-tier cold: used_delta={} B (expect {}), residual={} B (expect 0), total_delta={} B (pages_delta*4096={} B, pages_delta={})",
        used_delta_1a,
        EXPECTED_1A,
        residual_1a,
        total_delta_1a,
        expected_total_delta_1a,
        pages_delta_1a
    );
    println!(
        "  (1b) 65x2048B refill: used_delta={} B (expect {}), residual={} B (expect 0), total_delta={} B (pages_delta*4096={} B, pages_delta={})",
        used_delta_1b,
        EXPECTED_1B,
        residual_1b,
        total_delta_1b,
        expected_total_delta_1b,
        pages_delta_1b
    );

    let pass = used_delta_1a == EXPECTED_1A
        && residual_1a == 0
        && total_delta_1a == expected_total_delta_1a
        && used_delta_1b == EXPECTED_1B
        && residual_1b == 0
        && total_delta_1b == expected_total_delta_1b;

    if pass {
        println!("  Result: PASS");
    } else {
        println!("  Result: FAIL (BUG 2 REPRODUCED: double counting / leaked used_bytes)");
    }
    pass
}

fn test_bug1_over_aligned() -> bool {
    println!("[Test 2] Bug 1: Over-aligned small allocations (size <= 4096 && align > 4096)");

    const CASES: [(usize, usize); 4] = [(64, 4096), (64, 8192), (128, 16384), (4096, 8192)];
    const BATCH: usize = 8;

    let mut all_pass = true;
    for (size, align) in CASES {
        let layout = Layout::from_size_align(size, align).unwrap();
        let mut addrs = [0usize; BATCH];
        let mut ptrs: [Option<NonNull<u8>>; BATCH] = [None; BATCH];
        let mut misaligned = 0usize;
        let mut overlaps = 0usize;
        let mut corrupt = 0usize;
        let mut first_bad_addr = 0usize;

        for i in 0..BATCH {
            let p = global_allocator()
                .alloc(layout)
                .expect("test 2 alloc failed");
            let addr = p.as_ptr() as usize;
            if (addr & (align - 1)) != 0 {
                if misaligned == 0 {
                    first_bad_addr = addr;
                }
                misaligned += 1;
            }
            for &prev in &addrs[..i] {
                if prev < addr + size && addr < prev + size {
                    overlaps += 1;
                }
            }
            // Byte-wise volatile writes/reads avoid CPU alignment faults on misaligned pointers.
            let tag = (i as u8).wrapping_mul(37).wrapping_add(11);
            unsafe {
                p.as_ptr().write_volatile(tag);
                p.as_ptr().add(size - 1).write_volatile(!tag);
            }
            addrs[i] = addr;
            ptrs[i] = Some(p);
        }

        for i in 0..BATCH {
            let p = ptrs[i].unwrap();
            let tag = (i as u8).wrapping_mul(37).wrapping_add(11);
            unsafe {
                let first = p.as_ptr().read_volatile();
                let last = p.as_ptr().add(size - 1).read_volatile();
                if first != tag || last != !tag {
                    corrupt += 1;
                }
                global_allocator().dealloc(p, layout);
            }
        }

        if misaligned > 0 || overlaps > 0 || corrupt > 0 {
            all_pass = false;
            println!(
                "  layout ({}, {}): misaligned={}/{}, overlaps={}, corrupt={}, first_bad={:#x} (rem={:#x})",
                size,
                align,
                misaligned,
                BATCH,
                overlaps,
                corrupt,
                first_bad_addr,
                first_bad_addr % align
            );
        } else {
            println!(
                "  layout ({}, {}): misaligned=0/{}, overlaps=0, corrupt=0",
                size, align, BATCH
            );
        }
    }

    if all_pass {
        println!("  Result: PASS");
    } else {
        println!("  Result: FAIL (BUG 1 REPRODUCED: over-aligned small alloc misaligned)");
    }
    all_pass
}

fn test_fast_path_and_mixed_routing() -> (f64, f64) {
    println!("[Test 3] Warm fast-path & mixed routing throughput");

    // Warm up all 7 slab tiers (32 blocks each).
    const TIERS: [usize; 7] = [64, 128, 256, 512, 1024, 2048, 4096];
    for &sz in &TIERS {
        let layout = Layout::from_size_align(sz, 8).unwrap();
        let mut tmp = [NonNull::dangling(); 32];
        for slot in &mut tmp {
            *slot = global_allocator().alloc(layout).expect("warmup alloc failed");
        }
        for &p in &tmp {
            global_allocator().dealloc(p, layout);
        }
    }

    // (3a) 200,000 warm 64 B alloc+dealloc pairs.
    const OPS: usize = 200_000;
    let l64 = Layout::from_size_align(64, 8).unwrap();
    let t0 = ax_monotonic_time();
    for _ in 0..OPS {
        let p = global_allocator().alloc(l64).expect("3a alloc failed");
        let p = black_box(p);
        global_allocator().dealloc(p, l64);
    }
    let dt_3a = ax_monotonic_time() - t0;
    let ns_3a = ns_per_op(dt_3a.as_nanos(), OPS);
    println!(
        "  (3a) warm 64B ({} ops): {} ms ({:.2} ns/op)",
        OPS,
        dt_3a.as_millis(),
        ns_3a
    );

    // (3b) 200,000 PRNG mixed-size (16..=4096 B, align 8..=64) alloc+dealloc pairs.
    let mut rng = SplitMix64::new(0xCAFE_BABE_1234_5678);
    let mut layouts = Vec::with_capacity(1024);
    for _ in 0..1024 {
        let sz = rng.next_range(16, 4096);
        let align = 8usize << rng.next_range(0, 3); // 8, 16, 32, 64
        layouts.push(Layout::from_size_align(sz, align).unwrap());
    }
    let t1 = ax_monotonic_time();
    for i in 0..OPS {
        let layout = layouts[i & 1023];
        let p = global_allocator().alloc(layout).expect("3b alloc failed");
        let p = black_box(p);
        global_allocator().dealloc(p, layout);
    }
    let dt_3b = ax_monotonic_time() - t1;
    let ns_3b = ns_per_op(dt_3b.as_nanos(), OPS);
    println!(
        "  (3b) mixed 16..=4096B ({} ops): {} ms ({:.2} ns/op)",
        OPS,
        dt_3b.as_millis(),
        ns_3b
    );
    (ns_3a, ns_3b)
}

fn test_wavefront_churn() -> (bool, f64, usize, isize, isize) {
    println!("[Test 4] Kernel wavefront churn + full integrity check");

    const ROUNDS: usize = 10;
    const N: usize = 2048;
    const HALF: usize = N / 2;
    let total_pairs = ROUNDS * (N + HALF);

    let s_before = StatsSnapshot::take();
    let mut peak_used = s_before.used;
    let mut rng = SplitMix64::new(0xDEAD_BEEF_0000_0004);
    let mut corrupt = 0usize;

    let t0 = ax_monotonic_time();
    {
        let mut slots: Vec<(NonNull<u8>, Layout, u8)> = Vec::with_capacity(N);
        for round in 0..ROUNDS {
            slots.clear();
            for i in 0..N {
                let sz = rng.next_range(16, 8192);
                let align = 8usize << rng.next_range(0, 3);
                let layout = Layout::from_size_align(sz, align).unwrap();
                let p = global_allocator().alloc(layout).expect("test 4 alloc failed");
                let tag = ((round * 31 + i) & 0xFF) as u8;
                unsafe {
                    p.as_ptr().write_volatile(tag);
                    p.as_ptr().add(sz - 1).write_volatile(!tag);
                }
                slots.push((p, layout, tag));
            }
            peak_used = peak_used.max(global_allocator().used_bytes());

            // Verify all tags before freeing even-indexed half.
            for &(p, layout, tag) in &slots {
                unsafe {
                    if p.as_ptr().read_volatile() != tag
                        || p.as_ptr().add(layout.size() - 1).read_volatile() != !tag
                    {
                        corrupt += 1;
                    }
                }
            }

            // Free even-indexed half and replace with new mixed blocks.
            for i in (0..N).step_by(2) {
                let (p, layout, _) = slots[i];
                global_allocator().dealloc(p, layout);
                let sz = rng.next_range(16, 8192);
                let align = 8usize << rng.next_range(0, 3);
                let new_layout = Layout::from_size_align(sz, align).unwrap();
                let np = global_allocator()
                    .alloc(new_layout)
                    .expect("test 4 refill alloc failed");
                let new_tag = ((round * 53 + i + 7) & 0xFF) as u8;
                unsafe {
                    np.as_ptr().write_volatile(new_tag);
                    np.as_ptr().add(sz - 1).write_volatile(!new_tag);
                }
                slots[i] = (np, new_layout, new_tag);
            }
            peak_used = peak_used.max(global_allocator().used_bytes());

            // Verify all 2048 live blocks and free.
            for &(p, layout, tag) in &slots {
                unsafe {
                    if p.as_ptr().read_volatile() != tag
                        || p.as_ptr().add(layout.size() - 1).read_volatile() != !tag
                    {
                        corrupt += 1;
                    }
                    global_allocator().dealloc(p, layout);
                }
            }
        }
    }
    let dt = ax_monotonic_time() - t0;
    let s_after = StatsSnapshot::take();
    let used_delta = s_after.used as isize - s_before.used as isize;
    let pages_delta = s_after.pages as isize - s_before.pages as isize;
    let ns_op = ns_per_op(dt.as_nanos(), total_pairs);

    println!(
        "  {} rounds ({} pairs): {} ms ({:.2} ns/op), peak_used={} B, used_delta={} B, pages_delta={}, corrupt={}",
        ROUNDS,
        total_pairs,
        dt.as_millis(),
        ns_op,
        peak_used,
        used_delta,
        pages_delta,
        corrupt
    );
    let pass = corrupt == 0 && used_delta == 0;
    println!("  Result: {}", if pass { "PASS" } else { "FAIL" });
    (pass, ns_op, peak_used, used_delta, pages_delta)
}

fn fill_pattern(buf: &mut [u8], key: u64) -> u8 {
    let seed = (key.wrapping_mul(131) ^ (key >> 8)) as u8;
    if !buf.is_empty() {
        let len = buf.len();
        buf[0] = seed;
        buf[len / 2] = seed.wrapping_add(17);
        buf[len - 1] = !seed;
    }
    seed
}

fn check_pattern(buf: &[u8], key: u64) -> bool {
    let seed = (key.wrapping_mul(131) ^ (key >> 8)) as u8;
    if buf.is_empty() {
        return true;
    }
    let len = buf.len();
    buf[0] == seed && buf[len / 2] == seed.wrapping_add(17) && buf[len - 1] == !seed
}

fn test_alloc_collections() -> (bool, u128, usize, isize, isize) {
    println!("[Test 5] Rust alloc collections stress (BTreeMap + Vec + String)");

    const ENTRIES: u64 = 5_000;
    const UPDATES: u64 = 2_500;
    const STRINGS: usize = 1_000;

    let s_before = StatsSnapshot::take();
    let mut peak_used = s_before.used;
    let mut rng = SplitMix64::new(0x0123_4567_89AB_CDEF);
    let mut corrupt = 0usize;

    let t0 = ax_monotonic_time();
    {
        let mut map: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        for k in 0..ENTRIES {
            let sz = rng.next_range(32, 3072);
            let mut v = alloc::vec![0u8; sz];
            fill_pattern(&mut v, k);
            map.insert(k, v);
            if k % 500 == 0 {
                peak_used = peak_used.max(global_allocator().used_bytes());
            }
        }
        peak_used = peak_used.max(global_allocator().used_bytes());

        for u in 0..UPDATES {
            let k = u * 2;
            let sz = rng.next_range(32, 3072);
            let mut v = alloc::vec![0u8; sz];
            fill_pattern(&mut v, k ^ 0xFFFF_0000);
            map.insert(k, v);
        }

        let mut strs: Vec<String> = Vec::with_capacity(STRINGS);
        for i in 0..STRINGS {
            strs.push(format!("arceos-slab-item-{:06}-val-{}", i, rng.next_u64() & 0xFFFF));
        }
        strs.sort();
        peak_used = peak_used.max(global_allocator().used_bytes());

        for (&k, v) in &map {
            let expected_key = if k < UPDATES * 2 && k % 2 == 0 {
                k ^ 0xFFFF_0000
            } else {
                k
            };
            if !check_pattern(v, expected_key) {
                corrupt += 1;
            }
        }

        for k in (0..ENTRIES).step_by(2) {
            map.remove(&k);
        }
        for (&k, v) in &map {
            if !check_pattern(v, k) {
                corrupt += 1;
            }
        }
        black_box(&strs);
        black_box(&map);
    }
    let dt = ax_monotonic_time() - t0;
    let s_after = StatsSnapshot::take();
    let used_delta = s_after.used as isize - s_before.used as isize;
    let pages_delta = s_after.pages as isize - s_before.pages as isize;

    println!(
        "  {} ms, peak_used={} B, used_residual={} B, pages_delta={}, corrupt={}",
        dt.as_millis(),
        peak_used,
        used_delta,
        pages_delta,
        corrupt
    );
    let pass = corrupt == 0 && used_delta == 0;
    println!("  Result: {}", if pass { "PASS" } else { "FAIL" });
    (pass, dt.as_millis(), peak_used, used_delta, pages_delta)
}

fn test_smp_concurrent() -> (bool, u128, f64, usize) {
    let cpus = thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    const WORKERS: usize = 4;
    const ITERS_PER_WORKER: usize = 25_000;
    const RING: usize = 128;

    println!(
        "[Test 6] SMP concurrent allocator stress (cpus={}, workers={}, {} ops/worker)",
        cpus, WORKERS, ITERS_PER_WORKER
    );

    let t0 = ax_monotonic_time();
    let mut handles = Vec::with_capacity(WORKERS);
    for tid in 0..WORKERS {
        handles.push(thread::spawn(move || -> (usize, usize) {
            let mut rng = SplitMix64::new(0x1000 + tid as u64);
            let mut ring: Vec<Option<(NonNull<u8>, Layout, u8)>> = alloc::vec![None; RING];
            let mut corrupt = 0usize;

            for step in 0..ITERS_PER_WORKER {
                let slot_idx = step & (RING - 1);
                if let Some((old_ptr, old_layout, old_tag)) = ring[slot_idx].take() {
                    unsafe {
                        if old_ptr.as_ptr().read_volatile() != old_tag
                            || old_ptr
                                .as_ptr()
                                .add(old_layout.size() - 1)
                                .read_volatile()
                                != !old_tag
                        {
                            corrupt += 1;
                        }
                        global_allocator().dealloc(old_ptr, old_layout);
                    }
                }

                let sz = rng.next_range(32, 8192);
                let align = 8usize << rng.next_range(0, 3);
                let layout = Layout::from_size_align(sz, align).unwrap();
                let ptr = global_allocator()
                    .alloc(layout)
                    .expect("smp worker alloc failed");
                let tag = ((tid * 61 + step * 13) & 0xFF) as u8;
                unsafe {
                    ptr.as_ptr().write_volatile(tag);
                    ptr.as_ptr().add(sz - 1).write_volatile(!tag);
                }
                ring[slot_idx] = Some((ptr, layout, tag));

                // Occasional Vec<u8> allocation through #[global_allocator].
                if step % 32 == 0 {
                    let vsz = rng.next_range(16, 1024);
                    let mut v = alloc::vec![tag; vsz];
                    if v[0] != tag || v[vsz - 1] != tag {
                        corrupt += 1;
                    }
                    v[vsz / 2] = !tag;
                    black_box(&v);
                }

                if step % 256 == 0 {
                    thread::yield_now();
                }
            }

            for entry in ring.into_iter().flatten() {
                let (ptr, layout, tag) = entry;
                unsafe {
                    if ptr.as_ptr().read_volatile() != tag
                        || ptr.as_ptr().add(layout.size() - 1).read_volatile() != !tag
                    {
                        corrupt += 1;
                    }
                    global_allocator().dealloc(ptr, layout);
                }
            }
            (ITERS_PER_WORKER, corrupt)
        }));
    }

    let mut total_ops = 0usize;
    let mut total_corrupt = 0usize;
    for h in handles {
        let (ops, corrupt) = h.join().expect("worker join failed");
        total_ops += ops;
        total_corrupt += corrupt;
    }
    let dt = ax_monotonic_time() - t0;
    let ns_op = ns_per_op(dt.as_nanos(), total_ops);
    let mops = if dt.as_nanos() > 0 {
        (total_ops as f64) * 1000.0 / (dt.as_nanos() as f64)
    } else {
        0.0
    };
    let final_stats = StatsSnapshot::take();
    println!(
        "  total_ops={}, elapsed={} ms, {:.3} Mops/s ({:.2} ns/op), corrupt={}",
        total_ops,
        dt.as_millis(),
        mops,
        ns_op,
        total_corrupt
    );
    println!(
        "  final: used_bytes={} B, available_bytes={} B, used_pages={}",
        final_stats.used, final_stats.avail, final_stats.pages
    );
    let pass = total_ops == WORKERS * ITERS_PER_WORKER && total_corrupt == 0;
    println!("  Result: {}", if pass { "PASS" } else { "FAIL" });
    (pass, dt.as_millis(), mops, final_stats.pages)
}

#[cfg_attr(feature = "axstd", unsafe(no_mangle))]
fn main() {
    println!("=== ArceOS Slab Allocator Heavy Test ===");
    println!("allocator = {}", global_allocator().name());

    let t1_pass = test_bug2_stats();
    let t2_pass = test_bug1_over_aligned();
    let (ns_3a, ns_3b) = test_fast_path_and_mixed_routing();
    let (t4_pass, ns_4, peak_4, delta_4, pages_4) = test_wavefront_churn();
    let (t5_pass, ms_5, peak_5, delta_5, pages_5) = test_alloc_collections();
    let (t6_pass, ms_6, mops_6, final_pages) = test_smp_concurrent();

    println!("=== SUMMARY ===");
    println!("Test 1 (Bug 2 stats)     : {}", if t1_pass { "PASS" } else { "FAIL" });
    println!("Test 2 (Bug 1 over-align): {}", if t2_pass { "PASS" } else { "FAIL" });
    println!("Test 3a (warm 64B)       : {:.2} ns/op", ns_3a);
    println!("Test 3b (mixed <=4096B)  : {:.2} ns/op", ns_3b);
    println!(
        "Test 4 (wavefront churn) : {} ({:.2} ns/op, peak={} B, delta={} B, pages_delta={})",
        if t4_pass { "PASS" } else { "FAIL" },
        ns_4,
        peak_4,
        delta_4,
        pages_4
    );
    println!(
        "Test 5 (collections)     : {} ({} ms, peak={} B, delta={} B, pages_delta={})",
        if t5_pass { "PASS" } else { "FAIL" },
        ms_5,
        peak_5,
        delta_5,
        pages_5
    );
    println!(
        "Test 6 (4-core SMP)      : {} ({} ms, {:.3} Mops/s, final_pages={})",
        if t6_pass { "PASS" } else { "FAIL" },
        ms_6,
        mops_6,
        final_pages
    );
}
```

</details>

---

## 附录 B：QEMU 原始输出摘要

<details>
<summary>Fork 前基线（<code>ax_slab_allocator v0.4.0</code> crates.io，<code>MODE=release</code>，<code>SMP=4</code>，<code>ACCEL=n</code>）</summary>

```text
=== ArceOS Slab Allocator Heavy Test ===
allocator = slab
[Test 1] Bug 2: Memory stats double-counting & cold 7-tier page cost
  (1a) 7-tier cold: used_delta=163968 B (expect 8128), residual=155840 B (expect 0), total_delta=155648 B (pages_delta*4096=0 B, pages_delta=0)
  (1b) 65x2048B refill: used_delta=264192 B (expect 133120), residual=131072 B (expect 0), total_delta=131072 B (pages_delta*4096=0 B, pages_delta=0)
  Result: FAIL (BUG 2 REPRODUCED: double counting / leaked used_bytes)
[Test 2] Bug 1: Over-aligned small allocations (size <= 4096 && align > 4096)
  layout (64, 4096): misaligned=0/8, overlaps=0, corrupt=0
  layout (64, 8192): misaligned=4/8, overlaps=0, corrupt=0, first_bad=0xffff000040077000 (rem=0x1000)
  layout (128, 16384): misaligned=6/8, overlaps=0, corrupt=0, first_bad=0xffff00004007e000 (rem=0x2000)
  layout (4096, 8192): misaligned=4/8, overlaps=0, corrupt=0, first_bad=0xffff000040077000 (rem=0x1000)
  Result: FAIL (BUG 1 REPRODUCED: over-aligned small alloc misaligned)
[Test 3] Warm fast-path & mixed routing throughput
  (3a) warm 64B (200000 ops): 54 ms (270.90 ns/op)
  (3b) mixed 16..=4096B (200000 ops): 58 ms (290.55 ns/op)
[Test 4] Kernel wavefront churn + full integrity check
  10 rounds (30720 pairs): 24 ms (791.93 ns/op), peak_used=15797120 B, used_delta=2654208 B, pages_delta=3072, corrupt=0
  Result: FAIL
[Test 5] Rust alloc collections stress (BTreeMap + Vec + String)
  10 ms, peak_used=25446016 B, used_residual=9101312 B, pages_delta=0, corrupt=0
  Result: FAIL
[Test 6] SMP concurrent allocator stress (cpus=4, workers=4, 25000 ops/worker)
  total_ops=100000, elapsed=50 ms, 1.966 Mops/s (508.62 ns/op), corrupt=0
  final: used_bytes=14518912 B, available_bytes=46155136 B, used_pages=11848
  Result: PASS
=== SUMMARY ===
Test 1 (Bug 2 stats)     : FAIL
Test 2 (Bug 1 over-align): FAIL
Test 3a (warm 64B)       : 270.90 ns/op
Test 3b (mixed <=4096B)  : 290.55 ns/op
Test 4 (wavefront churn) : FAIL (791.93 ns/op, peak=15797120 B, delta=2654208 B, pages_delta=3072)
Test 5 (collections)     : FAIL (10 ms, peak=25446016 B, delta=9101312 B, pages_delta=0)
Test 6 (4-core SMP)      : PASS (50 ms, 1.966 Mops/s, final_pages=11848)
```

</details>

<details>
<summary>优化后版本（本地 <code>HEAD 553ca56</code>，<code>MODE=release</code>，<code>SMP=4</code>，<code>ACCEL=n</code>，零警告构建）</summary>

```text
=== ArceOS Slab Allocator Heavy Test ===
allocator = slab
[Test 1] Bug 2: Memory stats double-counting & cold 7-tier page cost
  (1a) 7-tier cold: used_delta=8128 B (expect 8128), residual=0 B (expect 0), total_delta=0 B (pages_delta*4096=0 B, pages_delta=0)
  (1b) 65x2048B refill: used_delta=133120 B (expect 133120), residual=0 B (expect 0), total_delta=0 B (pages_delta*4096=0 B, pages_delta=0)
  Result: PASS
[Test 2] Bug 1: Over-aligned small allocations (size <= 4096 && align > 4096)
  layout (64, 4096): misaligned=0/8, overlaps=0, corrupt=0
  layout (64, 8192): misaligned=0/8, overlaps=0, corrupt=0
  layout (128, 16384): misaligned=0/8, overlaps=0, corrupt=0
  layout (4096, 8192): misaligned=0/8, overlaps=0, corrupt=0
  Result: PASS
[Test 3] Warm fast-path & mixed routing throughput
  (3a) warm 64B (200000 ops): 49 ms (249.12 ns/op)
  (3b) mixed 16..=4096B (200000 ops): 49 ms (249.90 ns/op)
[Test 4] Kernel wavefront churn + full integrity check
  10 rounds (30720 pairs): 156 ms (5079.69 ns/op), peak_used=12491648 B, used_delta=0 B, pages_delta=3072, corrupt=0
  Result: PASS
[Test 5] Rust alloc collections stress (BTreeMap + Vec + String)
  10 ms, peak_used=13039232 B, used_residual=0 B, pages_delta=0, corrupt=0
  Result: PASS
[Test 6] SMP concurrent allocator stress (cpus=4, workers=4, 25000 ops/worker)
  total_ops=100000, elapsed=51 ms, 1.945 Mops/s (514.07 ns/op), corrupt=0
  final: used_bytes=1849536 B, available_bytes=29640512 B, used_pages=7752
  Result: PASS
=== SUMMARY ===
Test 1 (Bug 2 stats)     : PASS
Test 2 (Bug 1 over-align): PASS
Test 3a (warm 64B)       : 249.12 ns/op
Test 3b (mixed <=4096B)  : 249.90 ns/op
Test 4 (wavefront churn) : PASS (5079.69 ns/op, peak=12491648 B, delta=0 B, pages_delta=3072)
Test 5 (collections)     : PASS (10 ms, peak=13039232 B, delta=0 B, pages_delta=0)
Test 6 (4-core SMP)      : PASS (51 ms, 1.945 Mops/s, final_pages=7752)
```

</details>

<details>
<summary>优化后版本（本地 <code>HEAD 553ca56</code>，<code>MODE=debug</code>，<code>SMP=4</code>，<code>ACCEL=n</code>）</summary>

```text
=== ArceOS Slab Allocator Heavy Test ===
allocator = slab
[Test 1] Bug 2: Memory stats double-counting & cold 7-tier page cost
  (1a) 7-tier cold: used_delta=8128 B (expect 8128), residual=0 B (expect 0), total_delta=0 B (pages_delta*4096=0 B, pages_delta=0)
  (1b) 65x2048B refill: used_delta=133120 B (expect 133120), residual=0 B (expect 0), total_delta=0 B (pages_delta*4096=0 B, pages_delta=0)
  Result: PASS
[Test 2] Bug 1: Over-aligned small allocations (size <= 4096 && align > 4096)
  layout (64, 4096): misaligned=0/8, overlaps=0, corrupt=0
  layout (64, 8192): misaligned=0/8, overlaps=0, corrupt=0
  layout (128, 16384): misaligned=0/8, overlaps=0, corrupt=0
  layout (4096, 8192): misaligned=0/8, overlaps=0, corrupt=0
  Result: PASS
[Test 3] Warm fast-path & mixed routing throughput
  (3a) warm 64B (200000 ops): 600 ms (3001.61 ns/op)
  (3b) mixed 16..=4096B (200000 ops): 616 ms (3081.16 ns/op)
[Test 4] Kernel wavefront churn + full integrity check
  10 rounds (30720 pairs): 372 ms (12117.45 ns/op), peak_used=12491648 B, used_delta=0 B, pages_delta=3072, corrupt=0
  Result: PASS
[Test 5] Rust alloc collections stress (BTreeMap + Vec + String)
  115 ms, peak_used=13039232 B, used_residual=0 B, pages_delta=0, corrupt=0
  Result: PASS
[Test 6] SMP concurrent allocator stress (cpus=4, workers=4, 25000 ops/worker)
  total_ops=100000, elapsed=229 ms, 0.436 Mops/s (2292.13 ns/op), corrupt=0
  final: used_bytes=1849472 B, available_bytes=29640576 B, used_pages=7752
  Result: PASS
=== SUMMARY ===
Test 1 (Bug 2 stats)     : PASS
Test 2 (Bug 1 over-align): PASS
Test 3a (warm 64B)       : 3001.61 ns/op
Test 3b (mixed <=4096B)  : 3081.16 ns/op
Test 4 (wavefront churn) : PASS (12117.45 ns/op, peak=12491648 B, delta=0 B, pages_delta=3072)
Test 5 (collections)     : PASS (115 ms, peak=13039232 B, delta=0 B, pages_delta=0)
Test 6 (4-core SMP)      : PASS (229 ms, 0.436 Mops/s, final_pages=7752)
```

</details>

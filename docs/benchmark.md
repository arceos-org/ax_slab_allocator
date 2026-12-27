# ax_slab_allocator 性能测试基准（Benchmarks）

本文档说明 `ax_slab_allocator` 自建性能基准套件（Phase 1 Criterion 吞吐基准 + Phase 2 自定义尾延迟、碎片与阶段切换报告）的设计目标、目录结构、运行方式以及实测基线数据。

---

## 1. 基准设计目标与套件架构

围绕本项目“面向 `no_std` 系统与内核的两级混合分配器（`64..=4096 B` 7 档 Slab + `buddy_system_allocator::Heap<32>` 后端）”的定位，基准测试对比 `ax_slab_allocator::Heap`（`ax_slab`）与纯基线 `buddy_system_allocator::Heap<32>`（`buddy`），重点覆盖 4 类问题：

1. **快路径增益**：预热后的 `O(1)` 侵入式 LIFO 链表相对于 Buddy 拆块与合并的吞吐提升；
2. **慢路径与扩容毛刺**：冷启动触发分级批量扩容、降级回退与顺地址挂链（`Slab::refill` / `Slab::grow`）、无分支路由与边界（`4096` vs `4097` B、`align = 4096` vs `8192` B）以及同阶碎片下 Buddy `O(k)` 合并退化导致的尾延迟；
3. **空间效率与已知权衡**：`64 B` 最小块带来的内部碎片、Slab 空闲块永不归还 Buddy 引起的**阶段切换内存滞留**，以及小堆下的提前 OOM 边界；
4. **内核典型宏负载**：确定性 PRNG 预生成的稳态混合流、突发波浪脉冲、大对齐混合流及 `add_memory` 多区域非连续扩容。

### 目录结构

| 文件 | 职责 |
| --- | --- |
| [benches/common/mod.rs](../benches/common/mod.rs) | 页对齐 `BackingBuffer`（预触摸物理页消除缺页干扰）、统一 `BenchAllocator` trait、`AxSlab` / `Buddy` 适配器与 `BenchHeap` RAII 容器 |
| [benches/common/prng.rs](../benches/common/prng.rs) | 零依赖确定性 `SplitMix64` PRNG 与 Fisher-Yates 洗牌 |
| [benches/common/trace.rs](../benches/common/trace.rs) | 离线预生成净平衡操作序列（`KernelSteady`、`BurstWavefront`、`SmallOnlyChurn`、`OverAlignedMix`）与回放器 |
| [benches/common/stats.rs](../benches/common/stats.rs) | 精确百分位数（`p50 / p95 / p99 / p99.9 / max`）与 `Instant::now()` 计时器底噪标定 |
| [benches/micro.rs](../benches/micro.rs) | Criterion 微基准：`slab_warm_single`、`batch_order`、`slab_cold_refill`、`routing_boundary`、`buddy_fragmented_free` |
| [benches/workloads.rs](../benches/workloads.rs) | Criterion 宏负载：`kernel_steady_churn`、`burst_wavefront`、`small_only_churn`、`over_aligned_mix`、`add_memory_multi_region` |
| [benches/report.rs](../benches/report.rs) | 自定义非 Criterion 报告（`harness = false`）：输出尾延迟分位数、稳态碎片率、阶段切换滞留与 OOM 有效利用率 Markdown 表 |

---

## 2. 运行方式

```bash
# 1. 运行自定义尾延迟与空间碎片 Markdown 报告（几秒内完成）
cargo bench --bench report

# 2. 运行 Criterion 微基准与内核宏负载（会在 target/criterion/ 下生成 HTML 报告）
cargo bench --bench micro
cargo bench --bench workloads

# 3. 按组名/用例名过滤运行（示例）
cargo bench --bench micro -- "slab_warm_single/(ax_slab|buddy)/64$"
cargo bench --bench workloads -- "kernel_steady_churn/(ax_slab|buddy)/no_touch$"

# 4. 仅校验全部 Criterion 基准能否无 panic/OOM 跑通（CI/回归冒烟）
cargo bench --bench micro -- --test
cargo bench --bench workloads -- --test

# 5. 保存与对比优化前后基线
cargo bench --bench workloads -- --save-baseline before
# ... 修改代码后 ...
cargo bench --bench workloads -- --baseline before
```

---

## 3. 最新实测快照

以下数据采集自 `rustc 1.99.0`（`macos-aarch64`，64-bit），为完成分级扩容与降级回退、同构数组无分支路由以及顺地址扩容优化后的最新实测结果（与历次优化前的详细对比请参阅 [优化日志](optimizations.md)）：

### 3.1 `cargo bench --bench report` 完整输出

- Environment: `macos-aarch64` (64-bit)
- Calibrated `Instant::now()` measurement floor: `0 ns`

#### Tail Latency Distribution (ns)

| Scenario | Allocator | Op | Samples | Mean (ns) | p50 | p95 | p99 | p99.9 | Max |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| cold_kernel_steady | `ax_slab` | alloc | 10511 | 23.5 | 41 | 42 | 83 | 208 | 917 |
| cold_kernel_steady | `buddy` | alloc | 10511 | 23.4 | 41 | 42 | 42 | 84 | 166 |
| cold_kernel_steady | `ax_slab` | dealloc | 10511 | 23.4 | 41 | 42 | 83 | 208 | 375 |
| cold_kernel_steady | `buddy` | dealloc | 10511 | 47.3 | 42 | 125 | 417 | 1083 | 1625 |
| warm_small_churn | `ax_slab` | alloc | 10512 | 22.4 | 41 | 42 | 83 | 84 | 167 |
| warm_small_churn | `buddy` | alloc | 10512 | 21.5 | 41 | 42 | 42 | 42 | 166 |
| warm_small_churn | `ax_slab` | dealloc | 10512 | 20.8 | 0 | 42 | 42 | 42 | 84 |
| warm_small_churn | `buddy` | dealloc | 10512 | 66.6 | 41 | 333 | 1000 | 1375 | 1583 |
| fragmented_4096_free | `ax_slab` | dealloc | 2048 | 36.0 | 42 | 42 | 42 | 83 | 125 |
| fragmented_4096_free | `buddy` | dealloc | 2048 | 1976.6 | 1166 | 5791 | 7083 | 7750 | 8125 |

#### Memory Efficiency & Internal Fragmentation (32 MiB Heap)

| Trace | Allocator | Peak Requested (B) | Peak Used (B) | Peak Used/Req | Avg Used/Req |
| --- | --- | ---: | ---: | ---: | ---: |
| KernelSteady | `ax_slab` | 1895519 | 2487360 | 1.939x | 1.330x |
| KernelSteady | `buddy` | 1895519 | 2481728 | 1.939x | 1.327x |
| SmallOnlyChurn | `ax_slab` | 552031 | 731776 | 1.502x | 1.332x |
| SmallOnlyChurn | `buddy` | 552031 | 730304 | 1.437x | 1.329x |
| BurstWavefront | `ax_slab` | 578549 | 771072 | 1.905x | 1.339x |
| BurstWavefront | `buddy` | 578549 | 771072 | 1.905x | 1.339x |
| OverAlignedMix | `ax_slab` | 568280 | 2218560 | 11.040x | 3.888x |
| OverAlignedMix | `buddy` | 568280 | 2218560 | 11.040x | 3.888x |

#### Phase-Shift Retention & Tight-Heap OOM Behavior

| Scenario | Allocator | Large Blocks | Large Bytes | Effective Capacity (%) |
| --- | --- | ---: | ---: | ---: |
| 4 MiB: 64B (60%) -> Free -> 8 KiB | `ax_slab` | 204 | 1671168 | 39.84% |
| 4 MiB: 64B (60%) -> Free -> 8 KiB | `buddy` | 512 | 4194304 | 100.00% |
| 4 MiB: 64..1024B (50%) -> Free -> 64 KiB | `ax_slab` | 31 | 2031616 | 48.44% |
| 4 MiB: 64..1024B (50%) -> Free -> 64 KiB | `buddy` | 64 | 4194304 | 100.00% |

| Heap Size | Allocator | Tiers Succeeded | First OOM Tier | Used Bytes |
| --- | --- | ---: | --- | ---: |
| 32 KiB | `ax_slab` | 7/7 | None | 8128 |
| 32 KiB | `buddy` | 7/7 | None | 8128 |
| 64 KiB | `ax_slab` | 7/7 | None | 8128 |
| 64 KiB | `buddy` | 7/7 | None | 8128 |
| 256 KiB | `ax_slab` | 7/7 | None | 8128 |
| 256 KiB | `buddy` | 7/7 | None | 8128 |
| 512 KiB | `ax_slab` | 7/7 | None | 8128 |
| 512 KiB | `buddy` | 7/7 | None | 8128 |
| 1 MiB | `ax_slab` | 7/7 | None | 8128 |
| 1 MiB | `buddy` | 7/7 | None | 8128 |

#### OOM Effective Utilization Under Continuous Kernel Allocation

| Heap Size | Allocator | Allocs Before OOM | Requested (B) | Used (B) | Effective Util (Req/Total) | Allocated Util (Used/Total) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 MiB | `ax_slab` | 561 | 780622 | 1036480 | 74.45% | 98.85% |
| 1 MiB | `buddy` | 586 | 788637 | 1044608 | 75.21% | 99.62% |
| 4 MiB | `ax_slab` | 2052 | 3046924 | 4169088 | 72.64% | 99.40% |
| 4 MiB | `buddy` | 2070 | 3066232 | 4186096 | 73.10% | 99.80% |

### 3.2 Criterion 代表性吞吐抽样

| Criterion 用例 | `ax_slab` | `buddy` | 对比 |
| --- | ---: | ---: | --- |
| `slab_warm_single/64`（单次 `alloc + dealloc`） | `1.07 ns`（`935.6 Melem/s`） | `41.65 ns`（`24.0 Melem/s`） | **~39.0x** 更快 |
| `kernel_steady_churn/no_touch`（20k 步混合流） | `26.20 µs`（`802.3 Melem/s`） | `134.49 µs`（`156.3 Melem/s`） | **~5.13x** 更快 |

---

## 4. 关键结论

- **明显优势场景**：经同构数组、无分支 `leading_zeros` 路由、热路径 `#[inline]` 与顺地址扩容优化后，`ax_slab` 单次快路径延迟压至约 `1.07 ns`（`935.6 Melem/s`），`kernel_steady_churn/no_touch` 混合负载达 `26.20 µs`（`802.3 Melem/s`，约 **`5.13x`** 快于纯 Buddy）；并在 `fragmented_4096_free` 场景下彻底消除了 Buddy 释放合并时的 `O(k)` 尾延迟毛刺（`p99` `42 ns` vs `7083 ns`）。
- **紧缺堆与冷扩容大幅改善**：引入分级扩容批量（`4 KiB` / `8 KiB`）与自动减半降级回退后，`32 KiB` 最小堆已可 `7/7` 全档位通过；`1 MiB` 连续内核分配至 OOM 的已分配利用率达到 `98.85%`（逼近纯 Buddy 的 `99.62%`）；结合顺地址发放与无乘法 `Slab::grow`，`cold_kernel_steady/alloc` `Max` 尾刺已从最初的 `17583 ns` 压低至 **`917 ns`**。
- **当前主要权衡**：由于 Slab 空闲块目前仍永不归还给 Buddy，在“先大量分配小块后全部释放、再转大块分配”的阶段切换场景下，有效可分配容量（`39.84%` / `48.44%`）仍显著低于纯 Buddy。这与 [架构分析文档](architecture.md#61-容量与碎片权衡阶段切换内存滞留) 中的分析一致。

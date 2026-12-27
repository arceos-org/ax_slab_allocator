# ax_slab_allocator 优化日志

本文档按时间顺序记录 `ax_slab_allocator` 的性能优化与修复变更，包含问题根源、实现内容与基准测试前后对比数据。最新完整架构说明、基准快照与 ArceOS 完整 OS 集成测试请分别参阅 [architecture.md](architecture.md)、[benchmark.md](benchmark.md) 与 [arceos-integration-test.md](arceos-integration-test.md)。

---

## 1. 分级扩容粒度与自动减半降级回退（2026-12-20）

### 1.1 问题根源

优化前 `src/lib.rs` 中所有 7 个档位统一使用写死的 `const SET_SIZE: usize = 64;`：

- `Slab<4096>` 单次扩容就向 Buddy 批发 `64 × 4096 B = 256 KiB`，7 档各分配 1 块即可锁死 `508 KiB` 内存；
- **表 3.2（紧缺堆 7 档覆盖）**：`32 KiB`（`3/7`）、`64 KiB`（`4/7`）、`256 KiB`（`6/7`）堆均提前 OOM；
- **表 4（连续内核分配至 OOM 利用率）**：`1 MiB` 堆仅分配到 `80.51%`（有效请求 `59.55%`）即因无法凑齐整批而 OOM；
- **表 1（尾延迟）**：`cold_kernel_steady` / `ax_slab` / `alloc` 的 `Max` 扩容毛刺高达 `17583 ns`。

### 1.2 实现内容

涉及文件：[src/lib.rs](../src/lib.rs)、[src/slab.rs](../src/slab.rs)、[src/tests.rs](../src/tests.rs)。

#### （1）按档位分级设置 `REFILL_BLOCKS`（`src/lib.rs`、`src/slab.rs`）

移除全局常量 `SET_SIZE = 64`，将 `Slab<const BLK_SIZE: usize>` 参数化为 `Slab<const BLK_SIZE: usize, const REFILL_BLOCKS: usize>`，并在 `Slab::new` / `Slab::refill` 中加入编译期 `const { assert!(...) }` 校验（要求 `BLK_SIZE`、`REFILL_BLOCKS` 均为合法 2 的幂且乘积不溢出）。

| 档位 | `BLK_SIZE` | `REFILL_BLOCKS` | 默认扩容批量 | 优化前（`SET_SIZE = 64`） |
| --- | ---: | ---: | ---: | ---: |
| `slab_64_bytes` | 64 B | 64 | 4 KiB | 4 KiB |
| `slab_128_bytes` | 128 B | 32 | 4 KiB | 8 KiB |
| `slab_256_bytes` | 256 B | 16 | 4 KiB | 16 KiB |
| `slab_512_bytes` | 512 B | 8 | 4 KiB | 32 KiB |
| `slab_1024_bytes` | 1024 B | 4 | 4 KiB | 64 KiB |
| `slab_2048_bytes` | 2048 B | 2 | 4 KiB | 128 KiB |
| `slab_4096_bytes` | 4096 B | 2 | 8 KiB | 256 KiB |
| **7 档合计** | — | — | **32 KiB** | **508 KiB** |

- 7 档冷启动总需求 `6 × 4 KiB + 8 KiB = 32 KiB == MIN_HEAP_SIZE`，保证任意档位申请顺序在 `32 KiB` 最小堆下都能 `7/7` 全通过；
- 各分配 1 块后滞留在空闲链表中的最坏空间上限从约 `500 KiB`（`508 KiB - 8128 B`）降至约 `24 KiB`（`32 KiB - 8128 B`）。

#### （2）自动减半降级回退（`src/slab.rs`）

保持 `Slab::allocate` 快路径精简（仅 `self.free_block_list.pop()`），将扩容慢路径抽离至 `#[cold] #[inline(never)] fn refill`：

- 从 `blocks = REFILL_BLOCKS` 开始向 Buddy 申请 `chunk_size = blocks * BLK_SIZE`；失败时执行 `blocks >>= 1` 自动减半重试，最低退至单块 `blocks == 1`（`BLK_SIZE`）；
- 对齐参数使用 `align = chunk_size.min(4096)`：
  - `chunk_size >= 4096` 时维持页对齐 `4096`；
  - `chunk_size < 4096` 时下调至 `chunk_size`（仍是 `>= BLK_SIZE` 的 2 的幂），避免 Buddy 按 `max(size, align)` 把小批次请求重新向上取整回 `4096 B`，防止回退失效以及 `buddy.stats_alloc_actual()` 大于 `chunk_size` 破坏 `used_bytes()` 统计精度；
- 当 `blocks == 1` 时直接返回首地址，省去无意义的 `grow` 与 `pop`。

#### （3）`Slab::grow` 单遍头插优化（`src/slab.rs`）

移除临时 `FreeBlockList` 的两遍构建与搬运，改为按 `i in 0..num_of_blocks` 直接单遍头插至 `self.free_block_list`。在保持原有 LIFO 地址顺序（最高地址块位于链表头）的同时，每个块只写入一次链表指针。

#### （4）单元测试补充（`src/tests.rs`）

新增 3 个针对性单元测试（总数从 `11` 增至 `14`）：

- `tight_32k_heap_all_seven_tiers`：验证 `32 KiB` 堆在升序与降序下均能 `7/7` 通过、无重叠、哨兵值完好且 `used_bytes() == 8128`；
- `slab_4096_refill_fallback_on_tight_heap`：构造 Buddy 仅剩 `4 KiB` 的紧缺场景，验证 `Slab<4096, 2>` 从 `8 KiB` 降级回退至单块 `4 KiB` 成功，耗尽后返回 `Err(AllocError)` 且释放后统计归零；
- `slab_halving_fallback_down_to_single_block`：直接向 `Slab<64, 64>` 依次供给 `2048 B`、`512 B`、`64 B` 内存，验证多级减半回退直至单块以及最终 OOM，全程校验 `buddy.stats_alloc_actual() - slab.free_blocks() * 64` 精确等于存活字节数。

### 1.3 Bench 提升效果

测试环境：`rustc 1.99.0`（`macos-aarch64`，64-bit）。优化前数据取自原 `docs/benchmark.md` 的 `SET_SIZE = 64` 基线快照。

#### （1）表 1：`cold_kernel_steady` / `ax_slab` / `alloc` 尾延迟（ns）

| 指标 | 优化前 | 优化后（无并行编译） | 变化 |
| --- | ---: | ---: | --- |
| `Mean (ns)` | 30.2 | 14.7 | 下降 ~51%（受计时粒度下限影响） |
| `p99.9` | 292 | 83 | 下降 **~3.5x** |
| `Max` | 17583 | 4417 | 下降 **~4.0x** |

#### （2）表 3.2：紧缺堆 7 档覆盖（`64..=4096 B` 升序）

| Heap Size | 优化前（`Tiers / First OOM / Used`） | 优化后（`Tiers / First OOM / Used`） |
| --- | --- | --- |
| 32 KiB | 3/7 / `512 B` / 448 B | **7/7** / `None` / **8128 B** |
| 64 KiB | 4/7 / `1024 B` / 960 B | **7/7** / `None` / **8128 B** |
| 256 KiB | 6/7 / `4096 B` / 4032 B | **7/7** / `None` / **8128 B** |
| 512 KiB | 7/7 / `None` / 8128 B | **7/7** / `None` / **8128 B** |
| 1 MiB | 7/7 / `None` / 8128 B | **7/7** / `None` / **8128 B** |

#### （3）表 4：连续内核分配至 OOM 有效利用率

| Heap Size | 指标 | 优化前 | 优化后 | 变化 | 同场 `buddy` 参考 |
| --- | --- | ---: | ---: | ---: | ---: |
| 1 MiB | Allocs Before OOM | 424 | **561** | +137（+32.3%） | 586 |
| 1 MiB | Effective Util (Req/Total) | 59.55% | **74.45%** | **+14.90 pp** | 75.21% |
| 1 MiB | Allocated Util (Used/Total) | 80.51% | **98.85%** | **+18.34 pp** | 99.62% |
| 4 MiB | Allocs Before OOM | 1970 | **2052** | +82（+4.2%） | 2070 |
| 4 MiB | Effective Util (Req/Total) | 67.37% | **72.64%** | **+5.27 pp** | 73.10% |
| 4 MiB | Allocated Util (Used/Total) | 92.58% | **99.40%** | **+6.82 pp** | 99.80% |

#### （4）Criterion 吞吐与快路径验证

| Criterion 用例 | 优化前（`ax_slab`） | 优化后（`ax_slab`） | 变化 | 同场 `buddy` 参考 |
| --- | ---: | ---: | --- | ---: |
| `slab_warm_single/64`（单次 `alloc + dealloc`） | `1.85 ns`（`539.9 Melem/s`） | **`1.65 ns`**（`604.5 Melem/s`） | 延迟 **-11.9%**（`p < 0.05`） | `41.65 ns`（**~25.2x** 更快） |
| `kernel_steady_churn/no_touch`（20k 步混合流） | `54.99 µs`（`382.3 Melem/s`） | **`54.20 µs`**（`387.9 Melem/s`） | 无回归（`-1.59%`, `p = 0.21`） | `134.49 µs`（**~2.48x** 更快） |

> 注：`slab_warm_single/64` 的 `11.9%` 提升主要受益于将冷路径 `refill` 标记为 `#[cold] #[inline(never)]`，使快路径指令布局更紧凑。

### 1.4 未变项与后续方向

- **表 2（稳态内存效率与内部碎片）**：各负载 `Peak Used` 与 `Avg Used/Req` 与优化前完全一致；
- **表 3.1（阶段切换内存滞留）**：`4 MiB: 64B (60%) -> Free -> 8 KiB` 仍为 `39.84%`，`64..1024B (50%) -> Free -> 64 KiB` 仍为 `48.44%`。这是由于 Slab 空闲块目前永不归还给 Buddy，后续如需改善阶段切换场景，需引入按页/按批次回收机制。

---

## 2. 同构 Slab 数组、无分支路由与顺地址扩容（2026-12-20）

### 2.1 问题根源

- 原 7 档 `Slab<BLK_SIZE, REFILL_BLOCKS>` 因常量泛型产生 7 份独立单态化类型，每次分配/释放需走 8 分支 `match`（`layout_to_allocator`），在随机混合尺寸负载下分支预测失败率高且代码体积偏大；
- 跨 crate 调用 `Heap::allocate` / `Heap::deallocate` 未标注 `#[inline]`，静态布局调用方无法在编译期常量折叠路由索引；
- `Slab::grow` 按升序头插导致首次连续分配按**高地址 → 低地址**逆序发放；扩容路径仍对即将返回的第 `0` 块多做一次 `push + pop`；循环内将 `usize` 强转为 `*mut FreeBlock` 阻碍 LLVM 别名分析，导致 `self.free_block_list.{head, len}` 反复重载并伴随 `i * block_size` 乘法开销。

### 2.2 实现内容

涉及文件：[src/lib.rs](../src/lib.rs)、[src/slab.rs](../src/slab.rs)、[src/tests.rs](../src/tests.rs)。

#### （1）同构 `Slab` 数组与静态配置表（`src/lib.rs`、`src/slab.rs`）

- 移除 `Slab` 与 `FreeBlockList` 的常量泛型参数，收敛为同构结构体（热路径 `pop` / `deallocate` 零档位元数据依赖）；
- 移除私有 `HeapAllocator` 枚举、`layout_to_allocator` 以及死代码 `Heap::_grow`、`FreeBlockList::{new, is_empty}`；
- `Heap` 改为 `slabs: [Slab; 7]` + 静态表 `const SLAB_TIERS: [(usize, usize); 7]`，配合 `const _: ()` 在编译期校验全部档位的 `block_size`、`refill_blocks` 合法性以及 7 档冷启动总计 `32 KiB == MIN_HEAP_SIZE`。

#### （2）无分支 `leading_zeros` 路由与热路径 `#[inline]`（`src/lib.rs`）

- 新增无分支档位索引函数（仅在 `key = layout.size().max(layout.align()) <= 4096` 时调用）：

  ```rust
  #[inline]
  pub(crate) const fn slab_index(key: usize) -> usize {
      let n = key.saturating_sub(1) | ((1usize << MIN_SLAB_SHIFT) - 1);
      (usize::BITS - MIN_SLAB_SHIFT - n.leading_zeros()) as usize
  }
  ```

- 在 `Heap::allocate`、`Heap::deallocate`、`Heap::usable_size` 上标注 `#[inline]`，使用 `get_unchecked_mut(idx)`（由 `key <= MAX_SLAB_SIZE` 保证 `idx < 7`）访问目标 `Slab`，同时保持冷路径 `refill_slab(idx)` 为 `#[cold] #[inline(never)]`，使固定尺寸调用方可在编译期常量折叠路由索引且不膨胀热路径指令缓存。

#### （3）顺地址发放、直返第 0 块与寄存器本地 `Slab::grow`（`src/slab.rs`）

- `Slab::refill` 在拿到 Buddy 块后直接返回块 `0`（`addr`），仅在 `blocks > 1` 时调用 `self.grow(addr + block_size, block_size, blocks - 1)`，省去第 `0` 块的 `FreeBlock` 写入与一次 `push + pop`；
- `Slab::grow` 改为本地寄存器 `head` + `addr -= block_size` 倒序挂链，并在循环结束后一次性写回 `self.free_block_list.head` 与 `len`：既消除循环内乘法与别名重载，又令首次连续分配按**低地址 → 高地址**顺地址发放。

#### （4）单元测试补充（`src/tests.rs`）

- 适配 `slab_halving_fallback_down_to_single_block` 至同构 `Slab::new_empty()` / `allocate(...)` 接口；
- 新增 `slab_index_matches_all_boundaries`：穷举校验 `0..=4096` 全部边界及 `usable_size`（含 `align = 4096` / `8192`）；
- 新增 `slab_refill_allocates_in_ascending_address_order`：验证 `64 B`、`512 B`、`4096 B` 扩容后的连续分配均按顺地址递增（单测总数增至 `16`）。

### 2.3 Bench 提升效果

对比基线：Criterion `--baseline before_3b_2`（即完成优化 #1 后的状态，`rustc 1.99.0`，`macos-aarch64` 64-bit），以下全部 Criterion 用例均为 `p = 0.00 < 0.05`。

#### （1）`workloads` 宏负载

| 用例 | 优化前（`before_3b_2`） | 优化后 | 延迟变化 | 吞吐变化 |
| --- | ---: | ---: | ---: | ---: |
| `kernel_steady_churn/ax_slab/no_touch` | `52.54 µs` | **`26.20 µs`**（`802.3 Melem/s`） | **-52.7%** | **+111.6%** |
| `kernel_steady_churn/ax_slab/with_touch` | `59.71 µs` | **`30.38 µs`**（`691.9 Melem/s`） | **-55.4%** | **+124.2%** |
| `small_only_churn/ax_slab/no_touch` | `43.64 µs` | **`34.77 µs`**（`634.1 Melem/s`） | **-19.9%** | **+24.8%** |
| `burst_wavefront/ax_slab/with_touch` | `40.71 µs` | **`36.52 µs`**（`448.6 Melem/s`） | **-14.7%** | **+17.2%** |

#### （2）`micro` 微基准

| 用例 | 优化前（`before_3b_2`） | 优化后 | 延迟变化 | 吞吐变化 |
| --- | ---: | ---: | ---: | ---: |
| `slab_warm_single/ax_slab/64` | `1.585 ns` | **`1.069 ns`**（`935.6 Melem/s`） | **-33.2%** | **+49.7%** |
| `slab_cold_refill/ax_slab/64B_x64_1refill` | `168.15 ns` | **`164.10 ns`**（`390.0 Melem/s`） | **-2.5%** | **+2.6%** |
| `slab_cold_refill/ax_slab/64B_x512_8refills` | `1.338 µs` | **`1.277 µs`**（`401.1 Melem/s`） | **-5.3%** | **+5.6%** |
| `slab_cold_refill/ax_slab/512B_x256_4refills` | `546.73 ns` | **`357.29 ns`**（`716.5 Melem/s`） | **-35.5%** | **+55.1%** |
| `slab_cold_refill/ax_slab/4096B_x256_4refills` | `792.23 ns` | **`588.76 ns`**（`434.8 Melem/s`） | **-24.6%** | **+32.6%** |

#### （3）`report` 关键变化

- **表 1**：`cold_kernel_steady/ax_slab/alloc` `Max` 从 `4417 ns` 进一步降至 **`917 ns`**（`p99.9` 为 `208 ns`）；
- **表 2 / 3.1 / 3.2 / 4**：与优化 #1 完全一致（`32 KiB`–`1 MiB` 均 `7/7`，`1 MiB` OOM 已分配利用率 `98.85%`，`4 MiB` 为 `99.40%`）。

# ax_slab_allocator 架构与源码深度分析

本文档基于 `ax_slab_allocator` `0.4.0` 当前仓库代码编写，涵盖仓库结构、两级分配架构、核心数据结构与算法流程、统计模型与时间复杂度分析，以及代码评审中发现的隐患与改进建议。

---

## 1. 仓库结构与演进背景

### 1.1 文件清单

| 文件 | 行数 | 职责说明 |
| --- | --- | --- |
| [Cargo.toml](../Cargo.toml) | 31 | 包元信息、依赖与基准配置声明：`edition = "2021"`，仅依赖 `buddy_system_allocator = "0.12"`（`default-features = false`），dev-dependency 为 `criterion = "0.8"`，并注册 `micro`、`workloads`、`report` 三个 benchmark。 |
| [src/lib.rs](../src/lib.rs) | 303 | Crate 根模块：`#![no_std]` 声明、错误类型 `AllocError`、档位表 `SLAB_TIERS`、无分支路由 `Heap::slab_index`、核心分配器 `Heap`（同构 `slabs: [Slab; 7]`）及对外公开 API。 |
| [src/slab.rs](../src/slab.rs) | 194 | 内部 Slab 模块：同构 `Slab`（含分级扩容、自动减半降级回退、直返第 0 块与寄存器本地顺地址 `grow`）、侵入式空闲链表 `FreeBlockList` 与链表节点 `FreeBlock`。 |
| [src/tests.rs](../src/tests.rs) | 738 | 单元测试模块（仅 `#[cfg(test)]` 编译）：包含 16 个测试用例，基于堆分配 RAII 容器 `TestHeap`，覆盖小块分配/释放/复用、多尺寸混合、OOM、4096/8192 字节分配、栈覆写回归、大对齐小块路由、内存统计与 `add_memory`、紧缺堆 7 档覆盖与降级回退，以及无分支路由边界与顺地址发放验证。 |
| [.github/workflows/ci.yml](../.github/workflows/ci.yml) | 55 | GitHub Actions CI：多目标检查（`x86_64-unknown-linux-gnu`、`x86_64-unknown-none`、`riscv64gc-unknown-none-elf`、`aarch64-unknown-none-softfloat`），含 `fmt`、`clippy`、`test` 与严格 `rustdoc` 构建。 |

### 1.2 版本演进（`0.3.1` → `0.4.0`）

通过提交历史可见：
1. **初始提交（`v0.3.1`）**：引入自上游 `weclaw1/slab_allocator`，在 ArceOS 改造中已将原先的 `linked_list_allocator` 替换为 `buddy_system_allocator`（`0.10`），但当时仍保留 `#![feature(allocator_api)]` 并直接复用 `alloc::alloc::AllocError`。
2. **发布提交（`0.4.0`）**：
   - 更名为 `ax_slab_allocator`，仓库指向 `arceos-org/ax_slab_allocator`；
   - 移除 `#![feature(allocator_api)]`，新增独立公开结构体 `pub struct AllocError;`，从而去除对不稳定 `allocator_api` 特性的依赖；
   - 将 `buddy_system_allocator` 升级至 `0.12`。
3. **后续加固与修复（`0.4.0` 之后）**：
   - 统一修正 `src/lib.rs`、`src/slab.rs` 中的 Rustdoc 注释；
   - 将 `src/tests.rs` 中的测试堆从局部栈数组重构为堆分配 RAII `TestHeap`，消除栈悬垂指针 UB；
   - 修复 `Heap::layout_to_allocator` 对 `size <= 4096 && align > 4096` 请求的路由漏洞，改按 `size.max(align)` 分档并转交 `BuddyAllocator`；
   - 修复 `Heap::total_bytes()` 与 `Heap::used_bytes()` 的双重计数问题，移除冗余 `Slab::total_blocks` 字段并改由 `Slab::free_blocks()` 计算；
   - 将统一的 `SET_SIZE = 64` 替换为按档位分级的 `REFILL_BLOCKS`（`64..=2048 B` 为 `4 KiB`，`4096 B` 为 `8 KiB`），并引入 `#[cold] #[inline(never)] fn refill` 自动减半降级回退（最低单块 `BLK_SIZE`）与单遍 `Slab::grow`，详见 [优化日志 §1](optimizations.md#1-分级扩容粒度与自动减半降级回退2026-12-20)；
   - 重构为同构数组 `slabs: [Slab; 7]` + `SLAB_TIERS` 静态表，改用无分支 `leading_zeros` 路由 `Heap::slab_index` 并为热路径入口标注 `#[inline]`；同时将 `Slab::grow` 改为寄存器本地无乘法倒序挂链、`Slab::refill` 直返第 `0` 块（实现顺地址发放），并清理 `HeapAllocator` / `Heap::_grow` / `FreeBlockList::{new, is_empty}`，详见 [优化日志 §2](optimizations.md#2-同构-slab-数组无分支路由与顺地址扩容2026-12-20)。

---

## 2. 总体架构设计

`ax_slab_allocator` 采用**“多档位 Slab 前端 + Buddy 系统后端”**的两级混合架构。

```mermaid
flowchart LR
    subgraph Client["调用方 (Kernel / GlobalAlloc Wrapper)"]
        A["allocate(layout)"]
        D["deallocate(ptr, layout)"]
        M["add_memory(start, size)"]
    end

    subgraph Heap["ax_slab_allocator::Heap"]
        R["slab_index(max(size, align))"]
        S64["slabs[0] (64 B)"]
        S128["slabs[1] (128 B)"]
        S256["slabs[2] (256 B)"]
        S512["slabs[3] (512 B)"]
        S1024["slabs[4] (1024 B)"]
        S2048["slabs[5] (2048 B)"]
        S4096["slabs[6] (4096 B)"]
        Buddy["buddy_system_allocator::Heap<32>"]
    end

    A --> R
    D --> R
    R -->|"<= 64"| S64
    R -->|"<= 128"| S128
    R -->|"<= 256"| S256
    R -->|"<= 512"| S512
    R -->|"<= 1024"| S1024
    R -->|"<= 2048"| S2048
    R -->|"max(size, align) <= 4096"| S4096
    R -->|"size > 4096 || align > 4096"| Buddy

    S64 -.->|"按需申请 4 KiB (失败减半)"| Buddy
    S128 -.->|"按需申请 4 KiB (失败减半)"| Buddy
    S256 -.->|"按需申请 4 KiB (失败减半)"| Buddy
    S512 -.->|"按需申请 4 KiB (失败减半)"| Buddy
    S1024 -.->|"按需申请 4 KiB (失败减半)"| Buddy
    S2048 -.->|"按需申请 4 KiB (失败减半)"| Buddy
    S4096 -.->|"按需申请 8 KiB (失败减半)"| Buddy
    M --> Buddy
```

### 设计要点

1. **所有初始内存统一托管给 Buddy 池**：
   - `Heap::new` 创建的 7 个 `Slab` 实例全部通过 `Slab::<BLK_SIZE>::new(0, 0)` 初始化，即初始时**没有任何预先保留给小对象的内存**。
   - 传入的整段初始内存通过 `buddy_allocator.init(heap_start_addr, heap_size)` 交给 `buddy_system_allocator::Heap<32>` 管理。
2. **分级扩容与全局常量约束**：
   - `Heap` 维护同构数组 `slabs: [Slab; 7]`，各档位规格由静态表 `SLAB_TIERS: [(usize, usize); 7]` 定义并经 `const _: ()` 在编译期校验：`64..=2048 B` 档位默认申请 `4 KiB`（1 页），`4096 B` 档位默认申请 `8 KiB`（2 页）；7 档冷启动总需求恰好为 `6 × 4 KiB + 8 KiB = 32 KiB == MIN_HEAP_SIZE`。
   - 当整批向 `buddy_allocator` 申请失败时，自动按 `blocks >>= 1` 逐次减半降级回退，最低退至单块 `BLK_SIZE`（对齐设为 `chunk_size.min(4096)`）。
   - `MIN_HEAP_SIZE: usize = 0x8000`（32 KiB，即 8 个 4 KiB 页）：`Heap::new` 强制要求初始 `heap_size >= 0x8000` 且为 `0x8000` 的整数倍；`heap_start_addr` 必须按 `4096` 字节对齐。
   - `Heap::add_memory` 对追加内存放宽为起始地址和大小均为 `4096` 字节的整数倍。

---

## 3. 逐模块与核心路径解析

### 3.1 分配路由策略：无分支 `Heap::slab_index`

`Heap::allocate`、`Heap::deallocate` 与 `Heap::usable_size` 均先计算 `key = layout.size().max(layout.align())`：
- 若 `key <= MAX_SLAB_SIZE`（`4096`），调用无分支位运算 `Heap::slab_index(key)` 直接得出 `0..=6` 索引，并通过 `self.slabs.get_unchecked_mut(idx)` 访问对应档位（由 `key <= 4096` 保证边界）：
  ```rust
  let n = key.saturating_sub(1) | ((1usize << MIN_SLAB_SHIFT) - 1); // MIN_SLAB_SHIFT = 6
  (usize::BITS - MIN_SLAB_SHIFT - n.leading_zeros()) as usize
  ```
- 否则（`size > 4096 || align > 4096`），直接转交 `self.buddy_allocator`。

各档位规格及默认向 Buddy 扩容的申请量如下（申请失败时自动减半回退至最低单块 `block_size`）：

| `slabs[idx]` | 适用条件（`key = max(size, align)`） | `SLAB_TIERS[idx]` | 默认扩容批量 |
| --- | --- | --- | --- |
| `slabs[0]` | `0..=64` | `(64, 64)` | 4 KiB（`64 × 64 B`，1 页） |
| `slabs[1]` | `65..=128` | `(128, 32)` | 4 KiB（`32 × 128 B`，1 页） |
| `slabs[2]` | `129..=256` | `(256, 16)` | 4 KiB（`16 × 256 B`，1 页） |
| `slabs[3]` | `257..=512` | `(512, 8)` | 4 KiB（`8 × 512 B`，1 页） |
| `slabs[4]` | `513..=1024` | `(1024, 4)` | 4 KiB（`4 × 1024 B`，1 页） |
| `slabs[5]` | `1025..=2048` | `(2048, 2)` | 4 KiB（`2 × 2048 B`，1 页） |
| `slabs[6]` | `2049..=4096` | `(4096, 2)` | 8 KiB（`2 × 4096 B`，2 页） |
| `buddy_allocator` | `> 4096` | — | 由 Buddy 池直接拆分 |

**路由逻辑的隐含契约**：
- 对于 `size <= 4096` 且 `align <= 4096` 的情况，路由出的 `slabs[idx]` 对应 `block_size >= max(size, align)`。由于 `block_size` 为 2 的幂次且整除 `4096`，扩容请求的对齐设为 `align = chunk_size.min(4096)`，对任意回退批次均满足 `block_size <= align <= chunk_size`：
  - 当 `chunk_size >= 4096` 时保持 `4096` 页对齐；
  - 当回退到 `chunk_size < 4096` 时下调至 `chunk_size` 对齐，既保证切分出的第 `i` 个块地址 `start_addr + i * block_size` 满足 `block_size` 对齐，又防止 Buddy 按 `max(size, align)` 将小批次重新向上取整回 `4096 B`。
- **大对齐小块路由**：当 `size <= 4096 && align > 4096` 时，`size.max(align) > 4096` 会直接命中 `_ => BuddyAllocator` 分支，由 `buddy_system_allocator` 分配按 `align` 对齐的 2 的幂次块，保证对齐语义不被破坏。
- **零大小分配（ZST）**：若传入 `size == 0, align <= 64`，会落入 `Slab64Bytes` 并消耗一个 64 字节块；若 `size == 0, align > 4096`，则路由至 `BuddyAllocator` 并按对齐要求分配块。

### 3.2 `Slab` 与侵入式空闲链表

`src/slab.rs` 定义了三个非泛型同构类型：

1. **`FreeBlock`**：
   ```rust
   struct FreeBlock {
       next: Option<&'static mut FreeBlock>,
   }
   ```
   每个空闲块被直接视作一个 `FreeBlock`，在其首部写入指向下一个空闲块的静态可变引用（在 64 位架构上占 8 字节，在 32 位架构上占 4 字节；因为最小 `block_size = 64`，完全容纳得下，无额外外部节点分配）。

2. **`FreeBlockList`**：
   - 维护链表长度 `len: usize` 与头指针 `head: Option<&'static mut FreeBlock>`。
   - `push` 与 `pop` 均为经典头插/头出（LIFO）操作，复杂度 `O(1)`（`pop` 保留 `.map(...)`，因为 `Option::inspect` 传入 `&T` 无法可变借用 `node.next`）。
   - **地址顺序特性**：
     - `Slab::grow(start_addr, block_size, num_of_blocks)` 使用本地寄存器 `head` 与 `addr -= block_size` 从高地址向低地址倒序挂链，并在循环外一次性写回 `self.free_block_list.head` 与 `len`（消除循环内乘法与别名重载）。
     - **最终结果**：`Slab::refill` 直接返回第 `0` 块（`addr`），剩余 `1..blocks` 按升序排列在空闲链表头部，因此首次连续分配按**低地址 → 高地址**顺地址发放；而释放后再分配则按 LIFO 优先复用最近释放的地址（单元测试 `reallocate_double_usize` 验证了紧邻释放后的二次分配返回同一地址）。

3. **`Heap::allocate`、`Slab::refill` 与 `Slab::deallocate`**：
   - **快路径分配（`#[inline] Heap::allocate` → `Slab::pop`）**：经 `slab_index(key)` 直接在 `self.slabs.get_unchecked_mut(idx)` 上调用 `pop()`；仅当空闲链表为空时转入 `#[cold] #[inline(never)] fn Heap::refill_slab(idx)`。`deallocate` 与 `usable_size` 同样标注 `#[inline]`，便于静态布局调用方在编译期常量折叠路由索引。
   - **冷路径扩容与减半回退（`#[cold] Slab::refill`）**：参数合法性由 `src/lib.rs` 中 `const _: ()` 与函数内 `debug_assert!` 双重保证。运行时从 `blocks = refill_blocks` 开始构造 `Layout::from_size_align_unchecked(chunk_size, chunk_size.min(4096))` 向 `buddy` 申请；失败时 `blocks >>= 1` 逐次减半直至 `blocks == 1`。成功后直接返回块 `0`（`addr`），若 `blocks > 1` 则调用 `self.grow(addr + block_size, block_size, blocks - 1)` 挂入剩余块。
   - **释放（`Slab::deallocate`）**：直接将 `ptr as *mut FreeBlock` 强转后 `push` 回 `self.free_block_list`。**Slab 永远不会将全空的批次内存归还给 `buddy_allocator`**。

### 3.3 大块分配与 `buddy_system_allocator::Heap<32>`

`ax_slab_allocator::Heap` 内部持有 `buddy_system_allocator::Heap<32>`（版本 `0.12.0`），其关键内部行为如下：

- **最大块阶数**：泛型参数 `ORDER = 32` 表示最大支持阶数为 `ORDER - 1 = 31`，即单个可分配块上限为 $2^{31}$ 字节（2 GiB）。若加入超过 2 GiB 的连续区域，`add_to_heap` 会将其拆分为多个不超过 2 GiB 的幂次块，因此单次分配请求无法超过 2 GiB。
- **区间入堆裁剪**：`add_to_heap(start, end)` 会将 `start` 向上对齐、`end` 向下对齐至 `size_of::<usize>()`，然后利用 `min(lowbit, prev_power_of_two(end - current_start))` 将区间拆分成若干地址与其自身大小对齐的 2 的幂次空闲块并放入 `free_list[order]`，同时累加到 `self.total`。
- **分配逻辑 (`alloc`)**：将请求尺寸向上取整至 `size = max(layout.size().next_power_of_two(), max(layout.align(), size_of::<usize>()))`，从对应 `class = size.trailing_zeros()` 开始向上查找第一个非空 `free_list[i]`，逐级二分拆块（buddy split），并更新统计量 `user += layout.size()` 与 `allocated += size`。
- **释放逻辑 (`dealloc`)**：将块插回 `free_list[class]` 后进入合并循环：通过 `buddy = current_ptr ^ (1 << current_class)` 计算伙伴地址，**线性遍历** `free_list[current_class]` 查找伙伴节点，找到则弹出并合并升级到 `current_class + 1`，直至找不到空闲伙伴或到达最大阶数；最后扣除 `user` 和 `allocated`。

### 3.4 状态流转示意

```mermaid
sequenceDiagram
    participant Caller as 调用方
    participant Heap as Heap
    participant Slab as slabs[0] (64 B)
    participant Buddy as Buddy Heap<32>

    Note over Heap,Buddy: Heap::new(start, size): 所有 Slab 为空, 内存全在 Buddy 中
    Caller->>Heap: allocate(Layout(16, 8))
    Heap->>Slab: pop() == None
    Heap->>Slab: refill(64, 64, buddy)
    Slab->>Buddy: alloc(4096, align=4096)
    Buddy-->>Slab: Ok(chunk_ptr)
    Slab->>Slab: grow(chunk_ptr + 64, 64, 63) -> free_blocks += 63
    Slab-->>Heap: Ok(block_0_addr)
    Heap-->>Caller: Ok(block_0_addr)

    Caller->>Heap: deallocate(block_0_addr, Layout(16, 8))
    Heap->>Slab: deallocate(block_0_addr)
    Slab->>Slab: free_block_list.push(block_0)

    Caller->>Heap: allocate(Layout(8192, 8))
    Heap->>Buddy: alloc(8192, 8)
    Buddy-->>Heap: Ok(large_ptr)
    Heap-->>Caller: Ok(large_ptr)
```

---

## 4. 内存统计模型与复杂度分析

### 4.1 统计函数语义剖析

`Heap` 提供了三个只读统计方法（均直接读取内存字段，不做链表遍历）：

1. **`total_bytes(&self)`**：
   $$\text{total\_bytes} = \text{buddy}.\text{stats\_total\_bytes}()$$
   直接返回底层 `buddy_allocator` 管理的全部内存字节数（等于通过 `Heap::new` 与 `Heap::add_memory` 累计传入的有效字节总数，不会随 Slab 扩容而重复计算）。

2. **`used_bytes(&self)`**：
   $$\text{used\_bytes} = \text{buddy}.\text{stats\_alloc\_actual}() - \sum_{i=0}^{6} (\text{slabs}[i].\text{free\_blocks}() \times 2^{6+i})$$
   `buddy.stats_alloc_actual()` 包含直接经由 Buddy 分配的块（按 2 的幂向上对齐）以及划拨给各 Slab 的扩容块；扣除各 Slab 空闲链表中尚未借出的空闲块字节后，即为当前实际已借出的总字节数（Slab 分配按对应 `block_size` 计入，Buddy 分配按实际 2 的幂块大小计入，无双重计数）。由于降级回退使用 `align = chunk_size.min(4096)` 且 `chunk_size` 为 2 的幂，Buddy 实际划拨字节严格等于 `chunk_size`（不会因对齐膨胀多算）；同时无论 `blocks == 1` 还是 `blocks > 1`，均直返第 `0` 块且仅将 `blocks - 1` 块入链表，因此 `used_bytes()` 在所有路径下均保持严格精确。

3. **`available_bytes(&self)`**：
   $$\text{available\_bytes} = \text{total\_bytes} - \text{used\_bytes} = \sum_{k \in \{64..4096\}} (\text{slab}_k.\text{free\_blocks}() \times k) + (\text{buddy\_total} - \text{buddy\_allocated})$$
   真实等于“各 Slab 链表中尚未借出的空闲字节 + Buddy 池中尚未分配的空闲字节”。

### 4.2 时间复杂度对比

| 操作 | 路径 | 实际时间复杂度 | 说明 |
| --- | --- | --- | --- |
| `allocate` | Slab 命中 | `O(1)` | 单次链表 `pop`。 |
| `allocate` | Slab 扩容 | `O(refill_blocks + ORDER)` = `O(1)` | `refill_blocks <= 64`，失败时最多尝试 `log2(refill_blocks) + 1 <= 7` 次 Buddy 分配（每次最多拆分 `31` 次），成功后直返第 `0` 块并单遍无乘法倒序挂入剩余 `blocks - 1` 块。 |
| `allocate` | Buddy (`size > 4096 \|\| align > 4096`) | `O(ORDER)` = `O(1)` | `ORDER = 32` 为编译期常量，最多扫描与拆分 `31` 级链表。 |
| `deallocate` | Slab (`size <= 4096 && align <= 4096`) | `O(1)` | 单次链表 `push`。 |
| `deallocate` | Buddy (`size > 4096 \|\| align > 4096`) | `O(k)` / 最坏 `O(n)` | 合并伙伴时需线性遍历对应阶数 `free_list[class]` 中的空闲块，其中 `k` 为同阶空闲块数量。 |
| `total/used/available_bytes` | 统计 | `O(1)` | 直接加减 7 个整型计数器与 Buddy 统计字段。 |

---

## 5. 单元测试与 CI 配置分析

### 5.1 单元测试覆盖现状（`src/tests.rs`）

当前共有 16 个单元测试，使用基于堆分配的 RAII 容器 `TestHeap`（`new_heap()` 为 64 KiB、`new_big_heap()` 为 640 KiB），64 位平台上运行语义如下：

| 测试用例 | 测试布局（64 位） | 命中分配器 | 验证内容 |
| --- | --- | --- | --- |
| `oom` | `HEAP_SIZE + 1`（65537 B） | `buddy_allocator` | 超出堆容量时返回 `Err(AllocError)`。 |
| `allocate_double_usize` | `16 B, align 8` | `slabs[0]` (64 B) | 验证基本小块分配、边界与对齐后释放。 |
| `allocate_and_free_double_usize` | `16 B, align 8` | `slabs[0]` (64 B) | 验证写入魔数 `0xdeafdeadbeafbabe` 并回读后释放。 |
| `reallocate_double_usize` | `16 B, align 8` | `slabs[0]` (64 B) | 验证释放后立即再次分配返回同一地址（LIFO）。 |
| `allocate_multiple_sizes` | `16B/8`, `24B/8`, `24B/64`, `80B/8` | `slabs[0]` (64 B), `slabs[1]` (128 B) | 验证对齐影响分档（`24B, align 64` 仍入 `slabs[0]`）及多档位交错分配释放。 |
| `allocate_one_4096_block` | `4096 B, align 8` | `slabs[6]` (4096 B) | 使用 640 KiB 的 `new_big_heap()`，验证 4096 字节块分配、对齐与释放。 |
| `allocate_multiple_4096_blocks` | `4096 B` 与 `8192 B` | `slabs[6]` (4096 B), `buddy_allocator` | 验证多次 4096 字节分配释放与 8192 字节大块写入、回读及清理。 |
| `heap_backing_survives_stack_clobber` | `16 B`、`4096 B`、`8192 B` | `slabs[0]`, `slabs[6]`, `buddy_allocator` | 写入哨兵并覆写 64 KiB 栈帧后验证数据完好及后续分配非重叠。 |
| `over_aligned_small_allocations_route_to_buddy` | `64B/4096`, `64B/8192`, `128B/16384`, `4096B/8192` | `slabs[6]` (4096 B), `buddy_allocator` | 校验 `4096` 对齐边界与 `align > 4096` 连续多块分配的对齐、非重叠及 `usable_size`。 |
| `over_aligned_edge_cases` | `0B/8192`, `64B/1MiB`, `64B/4GiB` | `buddy_allocator` | 验证 ZST 大对齐分配释放，以及超出堆容量或 Buddy 最大阶数时安全返回 `Err(AllocError)`。 |
| `heap_memory_stats_and_add_memory` | `16B/8`, `4096B/8`, `6000B/8`, `64B/8192` | `slabs[0]`, `slabs[6]`, `buddy_allocator` | 验证分配/释放全过程中 `total_bytes`/`used_bytes`/`available_bytes` 精确性，以及 `add_memory` 扩容统计。 |
| `tight_32k_heap_all_seven_tiers` | `64..=4096 B`（升序/降序） | 全部 7 档 `slabs` | 验证 `32 KiB` 最小堆在升序与降序下均能 `7/7` 通过、无重叠、哨兵值完好且 `used_bytes() == 8128`。 |
| `slab_4096_refill_fallback_on_tight_heap` | `16384B`, `8192B`, `64B`, `4096B` | `slabs[0]`, `slabs[6]`, `buddy_allocator` | 验证 Buddy 仅剩 `4 KiB` 时 `slabs[6]` 从 `8 KiB` 降级至单块 `4 KiB` 成功，耗尽后返回 `Err(AllocError)`。 |
| `slab_halving_fallback_down_to_single_block` | `64B/64`（依次供给 `2048/512/64 B`） | `Slab`（直测） | 直接验证多级减半回退直至单块及最终 OOM，并逐次校验统计精确性。 |
| `slab_index_matches_all_boundaries` | `key = 0..=4096` 及边界 `Layout` | `Heap::slab_index` / `usable_size` | 穷举验证无分支路由索引与各档位边界及大对齐 `usable_size` 一致。 |
| `slab_refill_allocates_in_ascending_address_order` | `64B × 64`、`512B × 8`、`4096B × 2` | `slabs[0]`, `slabs[3]`, `slabs[6]` | 验证冷扩容后的连续分配严格按低地址 → 高地址递增，释放后统计归零。 |

**测试覆盖缺口**：
- 未专门测试大块 `buddy_allocator` 释放后的伙伴合并行为；
- 在 32 位目标上，`base_size = 4`，`allocate_one_4096_block` 实际只测试 `2048` 字节（`slabs[5]`），`allocate_multiple_4096_blocks` 实际只测试 `4096` 字节（`slabs[6]`），未能覆盖 `buddy_allocator` 大块分配路径。

### 5.2 CI 流水线要求（`.github/workflows/ci.yml`）

- 使用 `nightly` 工具链，覆盖 4 个目标三元组：
  - `x86_64-unknown-linux-gnu`（唯一执行 `cargo test` 的目标）
  - `x86_64-unknown-none`
  - `riscv64gc-unknown-none-elf`
  - `aarch64-unknown-none-softfloat`
- 检查项包括：`cargo fmt --all -- --check`、`cargo clippy --all-features -- -A clippy::new_without_default`、`cargo build --all-features`。
- 独立的 `doc` 任务设置 `RUSTDOCFLAGS: -D rustdoc::broken_intra_doc_links -D missing-docs`，并将生成文档自动部署到 `gh-pages`。

---

## 6. 代码评审发现：已知问题、潜在隐患与改进建议

### 6.1 【容量与碎片权衡】阶段切换内存滞留

- ~~最小堆大小与 Slab 扩容粒度不匹配~~：**已解决**。通过按档位分级配置 `SLAB_TIERS`（7 档合计 `32 KiB == MIN_HEAP_SIZE`）与自动减半降级回退，最小 `32 KiB` 堆现已可在任意顺序下 `7/7` 通过，详见 [优化日志 §1](optimizations.md#1-分级扩容粒度与自动减半降级回退2026-12-20)。
- **阶段切换滞留**：由于 Slab 不会向 Buddy 归还全空的空闲批次，在先大量分配小对象后全部释放、再分配大对象的场景下，内存仍会长期滞留在对应档位的 `FreeBlockList` 中（`4 MiB` 场景下大块可用容量约为 `39.84%` / `48.44%`）。

### 6.2 【代码清理与杂项】

- **过时描述**：`src/lib.rs`、`src/slab.rs` 的注释均已随后续修复同步更新，目前仅 `Cargo.toml` 的 `description` 字段仍遗留 `"linked list for blocks larger than 4096 bytes"` 的早期表述（保留待后续版本发布时统一更新）。
- **`usable_size` 精度差异**：对于走 Buddy 的请求（`size > 4096 || align > 4096`），`usable_size` 返回 `(layout.size(), layout.size())`，但 `buddy_system_allocator` 内部实际分配的是 `max(layout.size().next_power_of_two(), max(layout.align(), size_of::<usize>()))` 字节。
- **`AllocError` Trait 缺失**：当前 `AllocError` 仅派生了 `Copy, Clone, PartialEq, Eq, Debug`，未实现 `core::fmt::Display` 或 `core::error::Error`（在 Rust `1.81+` `core::error::Error` 已稳定）。
- **Clippy 提示**：在较新 Rust 工具链（如 `rustc 1.99.0`）下运行 `cargo clippy` 会提示 `manual_is_multiple_of`（`src/lib.rs` 中多处 `% 4096 == 0` / `% MIN_HEAP_SIZE == 0`）与 `manual_inspect`（`src/slab.rs` `FreeBlockList::pop` 中的 `.take().map(...)`）；`src/tests.rs` 已保持零 Clippy 警告。

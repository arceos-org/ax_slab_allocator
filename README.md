# ax_slab_allocator

[![Crates.io](https://img.shields.io/crates/v/ax_slab_allocator.svg)](https://crates.io/crates/ax_slab_allocator)
[![Docs.rs](https://docs.rs/ax_slab_allocator/badge.svg)](https://docs.rs/ax_slab_allocator)
[![CI](https://github.com/arceos-org/ax_slab_allocator/actions/workflows/ci.yml/badge.svg)](https://github.com/arceos-org/ax_slab_allocator/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/ax_slab_allocator.svg)](Cargo.toml)

面向 `no_std` 系统的两级混合 Slab 内存分配器，维护 `64` 至 `4096` 字节共 7 个固定块大小的 Slab，并使用 [`buddy_system_allocator`](https://crates.io/crates/buddy_system_allocator) 作为按需供页池与大块（`> 4096` 字节）分配后端。

本项目基于 [`weclaw1/slab_allocator`](https://github.com/weclaw1/slab_allocator) 改造并由 [arceos-org](https://github.com/arceos-org/ax_slab_allocator) 维护（`0.4.0` 版本移除了 `#![feature(allocator_api)]` 依赖，新增独立 [`AllocError`](src/lib.rs)，并升级至 `buddy_system_allocator = "0.12"`）。

## 核心特性

- **`no_std` 支持**：仅依赖 `core` 与 `alloc::alloc::Layout`，适用于内核与裸机嵌入式环境。
- **两级混合分配**：不超过 `4096` 字节的请求按尺寸与对齐路由到 `64 / 128 / 256 / 512 / 1024 / 2048 / 4096` 字节 Slab（`O(1)` 侵入式空闲链表）；超过 `4096` 字节的请求直接由 `buddy_system_allocator::Heap<32>` 处理。
- **按需延迟切分**：初始化时所有 Slab 为空，耗尽时按分级批量（`64..=2048 B` 为 `4 KiB`，`4096 B` 为 `8 KiB`）从底层 Buddy 池申请并切分；整批申请失败时自动减半降级回退，最低退至单块 `BLK_SIZE`。
- **动态扩容与无锁设计**：支持通过 `Heap::add_memory` 追加不连续的页对齐内存区域；`Heap` 不内置锁，方便上层按需封装同步原语。

## 使用方法

在 `Cargo.toml` 中添加依赖：

```toml
[dependencies]
ax_slab_allocator = "0.4"
```

初始化并分配/释放内存示例（要求初始地址按 `4096` 字节对齐，初始容量为 `0x8000`（32 KiB）的整数倍）：

```rust
use core::alloc::Layout;
use ax_slab_allocator::Heap;

#[repr(align(4096))]
struct HeapMemory([u8; 0x80000]); // 512 KiB

static mut HEAP_MEM: HeapMemory = HeapMemory([0; 0x80000]);

fn main() {
    let start = core::ptr::addr_of_mut!(HEAP_MEM.0) as usize;
    let size = core::mem::size_of::<HeapMemory>();

    // Safety: 内存区域满足对齐与长度要求，且在 Heap 使用期间保持独占有效。
    let mut heap = unsafe { Heap::new(start, size) };

    let layout = Layout::from_size_align(64, 8).unwrap();
    let addr = heap.allocate(layout).expect("out of memory");

    unsafe {
        (addr as *mut u64).write(0x1234_5678);
        heap.deallocate(addr, layout);
    }
}
```

## 文档与开发检查

- **架构原理、统计模型与已知问题/隐患分析**：请参阅 [docs/architecture.md](docs/architecture.md)。
- **性能测试基准（Criterion 与尾延迟/碎片报告）**：请参阅 [docs/benchmark.md](docs/benchmark.md)。
- **优化日志与前后对比数据**：请参阅 [docs/optimizations.md](docs/optimizations.md)。
- **ArceOS 完整 OS 集成测试（QEMU 复现与前后对比）**：请参阅 [docs/arceos-integration-test.md](docs/arceos-integration-test.md)。
- **API 文档**：可访问 [docs.rs/ax_slab_allocator](https://docs.rs/ax_slab_allocator) 或在本地构建：

```bash
cargo test
cargo bench --bench report
cargo bench --bench micro
cargo bench --bench workloads
RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links -D missing-docs" cargo doc --no-deps --all-features
```

## License

本项目基于 [MIT License](Cargo.toml) 开源，衍生自 [`weclaw1/slab_allocator`](https://github.com/weclaw1/slab_allocator)。

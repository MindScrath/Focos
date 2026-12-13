//! 内核全局堆（基于 buddy_system_allocator）。

#[cfg(target_os = "none")]
use buddy_system_allocator::LockedHeap;

/// 早期内核静态堆大小：总容量 32 MiB（保持 4 KiB 对齐，位于 .bss，不增加镜像体积）。
pub const KERNEL_HEAP_SIZE: usize = 32 * 1024 * 1024;

#[cfg(target_os = "none")]
#[global_allocator]
static HEAP_ALLOCATOR: LockedHeap<32> = LockedHeap::empty();

#[cfg(target_os = "none")]
#[repr(align(4096))]
struct HeapSpace([u8; KERNEL_HEAP_SIZE]);

#[cfg(target_os = "none")]
static mut HEAP_SPACE: HeapSpace = HeapSpace([0; KERNEL_HEAP_SIZE]);

/// 初始化内核全局堆；必须在任何 `alloc` 分配之前调用一次。
///
/// # Safety
/// 仅在单核早期启动阶段调用一次。
#[cfg(target_os = "none")]
pub unsafe fn init_heap() {
    unsafe {
        let start = (&raw mut HEAP_SPACE.0).cast::<u8>() as usize;
        HEAP_ALLOCATOR.lock().init(start, KERNEL_HEAP_SIZE);
    }
}

/// Host 测试目标下无需初始化自定义堆。
///
/// # Safety
/// 空操作，仅用于与裸机签名保持一致。
#[cfg(not(target_os = "none"))]
pub unsafe fn init_heap() {}

/// 返回内核全局堆当前估算可用字节数（总容量扣除已分配块字节）。
#[cfg(target_os = "none")]
pub fn available_heap_bytes() -> usize {
    let heap = HEAP_ALLOCATOR.lock();
    heap.stats_total_bytes()
        .saturating_sub(heap.stats_alloc_actual())
}

/// Host 测试目标下返回名义静态堆容量。
#[cfg(not(target_os = "none"))]
pub fn available_heap_bytes() -> usize {
    KERNEL_HEAP_SIZE
}

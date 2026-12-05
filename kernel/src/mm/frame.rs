//! O(1) 物理页帧分配器与 RAII 页帧句柄。

use alloc::vec::Vec;
use spin::Mutex;

use super::address::{PhysAddr, PhysPageNum};

/// 基于水位线 + 回收栈的 O(1) 物理页帧分配器。
pub struct StackFrameAllocator {
    start: usize,
    current: usize,
    end: usize,
    recycled: Vec<usize>,
}

impl StackFrameAllocator {
    pub const fn empty() -> Self {
        Self {
            start: 0,
            current: 0,
            end: 0,
            recycled: Vec::new(),
        }
    }

    /// 初始化可分配物理页号区间 `[start, end)`。
    pub fn init(&mut self, start: PhysPageNum, end: PhysPageNum) {
        self.start = start.0;
        self.current = start.0;
        self.end = end.0;
        self.recycled.clear();
    }

    /// O(1) 分配单个物理页。
    pub fn alloc(&mut self) -> Option<PhysPageNum> {
        if let Some(ppn) = self.recycled.pop() {
            Some(PhysPageNum(ppn))
        } else if self.current < self.end {
            let ppn = self.current;
            self.current += 1;
            Some(PhysPageNum(ppn))
        } else {
            None
        }
    }

    /// O(1) 分配 `count` 个物理连续页（用于 DMA / VirtIO 队列等）。
    pub fn alloc_contiguous(&mut self, count: usize) -> Option<PhysPageNum> {
        if count == 0 {
            return None;
        }
        let next = self.current.checked_add(count)?;
        if next <= self.end {
            let start = self.current;
            self.current = next;
            Some(PhysPageNum(start))
        } else {
            None
        }
    }

    /// O(1) 归还单个物理页。
    pub fn dealloc(&mut self, ppn: PhysPageNum) {
        debug_assert!(ppn.0 < self.current, "frame {:#x} was not allocated", ppn.0);
        self.recycled.push(ppn.0);
    }

    /// 当前剩余可分配页数。
    pub fn available_pages(&self) -> usize {
        self.end.saturating_sub(self.current) + self.recycled.len()
    }

    /// 初始化时托管的总物理页数。
    pub fn total_pages(&self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

/// 拥有单个物理页所有权的 RAII 句柄；Drop 时自动归还全局分配器。
#[derive(Debug)]
pub struct FrameTracker {
    pub ppn: PhysPageNum,
}

impl FrameTracker {
    fn new(ppn: PhysPageNum) -> Self {
        #[cfg(target_arch = "riscv64")]
        // SAFETY: 新分配的物理页由本句柄独占，清零避免信息泄漏。
        unsafe {
            ppn.clear();
        }
        Self { ppn }
    }
}

impl Drop for FrameTracker {
    fn drop(&mut self) {
        dealloc_frame(self.ppn);
    }
}

static FRAME_ALLOCATOR: Mutex<StackFrameAllocator> = Mutex::new(StackFrameAllocator::empty());

/// 初始化全局物理页帧分配器，管理 `[start, end)` 物理地址内的完整页。
pub fn init_frame_allocator(start: PhysAddr, end: PhysAddr) {
    let start_ppn = start.ceil();
    let end_ppn = end.floor();
    assert!(start_ppn < end_ppn, "no usable physical frames");
    FRAME_ALLOCATOR.lock().init(start_ppn, end_ppn);
}

/// 分配一个已清零的物理页（RAII 自动回收）。
pub fn alloc_frame() -> Option<FrameTracker> {
    FRAME_ALLOCATOR.lock().alloc().map(FrameTracker::new)
}

/// 分配 `count` 个连续已清零的物理页（供 DMA 等场景使用）。
pub fn alloc_frames(count: usize) -> Option<Vec<FrameTracker>> {
    let base = FRAME_ALLOCATOR.lock().alloc_contiguous(count)?;
    let mut frames = Vec::with_capacity(count);
    for i in 0..count {
        frames.push(FrameTracker::new(PhysPageNum(base.0 + i)));
    }
    Some(frames)
}

/// 归还一个物理页给全局分配器。
pub fn dealloc_frame(ppn: PhysPageNum) {
    FRAME_ALLOCATOR.lock().dealloc(ppn);
}

/// 分配 `count` 个连续已清零的原始物理页（供 DMA 手动配对释放使用）。
pub fn alloc_raw_frames(count: usize) -> Option<PhysPageNum> {
    let base = FRAME_ALLOCATOR.lock().alloc_contiguous(count)?;
    #[cfg(target_arch = "riscv64")]
    for i in 0..count {
        // SAFETY: 新分配的连续物理页由调用者独占，清零避免信息泄漏。
        unsafe {
            PhysPageNum(base.0 + i).clear();
        }
    }
    Some(base)
}

/// 归还由 `alloc_raw_frames` 分配的 `count` 个连续物理页。
pub fn dealloc_raw_frames(base: PhysPageNum, count: usize) {
    let mut alloc = FRAME_ALLOCATOR.lock();
    for i in 0..count {
        alloc.dealloc(PhysPageNum(base.0 + i));
    }
}

/// 查询全局分配器剩余可用页数。
pub fn available_frames() -> usize {
    FRAME_ALLOCATOR.lock().available_pages()
}

/// 查询全局分配器初始化时托管的总物理页数。
pub fn total_frames() -> usize {
    FRAME_ALLOCATOR.lock().total_pages()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_allocator_alloc_recycle_and_exhaust() {
        let mut alloc = StackFrameAllocator::empty();
        alloc.init(PhysPageNum(0x100), PhysPageNum(0x103));
        assert_eq!(alloc.available_pages(), 3);
        assert_eq!(alloc.total_pages(), 3);

        let a = alloc.alloc().unwrap();
        let b = alloc.alloc().unwrap();
        let c = alloc.alloc().unwrap();
        assert_eq!((a.0, b.0, c.0), (0x100, 0x101, 0x102));
        assert_eq!(alloc.alloc(), None);
        assert_eq!(alloc.total_pages(), 3);

        alloc.dealloc(b);
        assert_eq!(alloc.available_pages(), 1);
        assert_eq!(alloc.alloc(), Some(b));
        assert_eq!(alloc.alloc(), None);
    }

    #[test]
    fn stack_allocator_contiguous() {
        let mut alloc = StackFrameAllocator::empty();
        alloc.init(PhysPageNum(0x200), PhysPageNum(0x208));
        let base = alloc.alloc_contiguous(4).unwrap();
        assert_eq!(base.0, 0x200);
        assert_eq!(alloc.available_pages(), 4);
        assert_eq!(alloc.alloc_contiguous(5), None);
        assert_eq!(alloc.alloc_contiguous(0), None);
    }
}

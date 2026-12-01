use super::{
    ArcBlockDevice, BLOCK_SIZE, BlockDevice, BlockError, MemoryDisk, MutexBlockDevice,
    PartitionBlockDevice, SharedBlockDevice, SparseBlockDevice, probe_mbr_partition,
};
use alloc::sync::Arc;

#[test]
fn preserves_existing_data_and_byte_order() {
    let original: [u8; BLOCK_SIZE] = core::array::from_fn(|i| (i ^ (i >> 8)) as u8);
    let replacement: [u8; BLOCK_SIZE] = core::array::from_fn(|i| (i.wrapping_mul(17) >> 1) as u8);
    let mut storage = original;
    let mut disk = MemoryDisk::new(&mut storage).unwrap();
    let mut buffer = [0; BLOCK_SIZE];
    disk.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, original);
    disk.write_block(0, &replacement).unwrap();
    disk.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, replacement);
}

#[test]
fn writes_first_and_last_blocks_without_changing_neighbors() {
    let mut storage = [0x33; BLOCK_SIZE * 3];
    let mut disk = MemoryDisk::new(&mut storage).unwrap();
    let device: &mut dyn BlockDevice = &mut disk;
    assert_eq!(device.block_count(), 3);
    device.write_block(0, &[0x11; BLOCK_SIZE]).unwrap();
    device.write_block(2, &[0x22; BLOCK_SIZE]).unwrap();
    let mut buffer = [0; BLOCK_SIZE];
    for (block, expected) in [(0, 0x11), (1, 0x33), (2, 0x22)] {
        device.read_block(block, &mut buffer).unwrap();
        assert_eq!(buffer, [expected; BLOCK_SIZE]);
    }
}

#[test]
fn rejects_out_of_bounds_and_huge_indices_without_changes() {
    let mut storage = [0x33; BLOCK_SIZE * 2];
    {
        let mut disk = MemoryDisk::new(&mut storage).unwrap();
        for block in [2, u64::MAX] {
            let mut buffer = [0x77; BLOCK_SIZE];
            assert_eq!(
                disk.read_block(block, &mut buffer),
                Err(BlockError::OutOfBounds)
            );
            assert_eq!(buffer, [0x77; BLOCK_SIZE]);
            assert_eq!(
                disk.write_block(block, &[0x99; BLOCK_SIZE]),
                Err(BlockError::OutOfBounds)
            );
        }
    }
    assert_eq!(storage, [0x33; BLOCK_SIZE * 2]);
}

#[test]
fn rejects_short_long_and_empty_buffers_without_changes() {
    let mut storage = [0x33; BLOCK_SIZE];
    {
        let mut disk = MemoryDisk::new(&mut storage).unwrap();
        for length in [0, BLOCK_SIZE - 1, BLOCK_SIZE + 1] {
            let mut buffer = [0x77; BLOCK_SIZE + 1];
            assert_eq!(
                disk.read_block(0, &mut buffer[..length]),
                Err(BlockError::InvalidBufferLength)
            );
            assert_eq!(buffer, [0x77; BLOCK_SIZE + 1]);
            assert_eq!(
                disk.write_block(0, &buffer[..length]),
                Err(BlockError::InvalidBufferLength)
            );
        }
        assert_eq!(
            disk.write_block(u64::MAX, &[]),
            Err(BlockError::InvalidBufferLength)
        );
    }
    assert_eq!(storage, [0x33; BLOCK_SIZE]);
}

#[test]
fn rejects_unaligned_capacity_without_modifying_storage() {
    for length in [1, BLOCK_SIZE - 1, BLOCK_SIZE + 1] {
        let mut storage = [0x33; BLOCK_SIZE + 1];
        assert!(matches!(
            MemoryDisk::new(&mut storage[..length]),
            Err(BlockError::InvalidCapacity)
        ));
        assert_eq!(storage, [0x33; BLOCK_SIZE + 1]);
    }
}

#[test]
fn empty_disk_has_no_valid_blocks() {
    let mut storage = [];
    let mut disk = MemoryDisk::new(&mut storage).unwrap();
    assert_eq!(disk.block_count(), 0);
    let mut buffer = [0x77; BLOCK_SIZE];
    assert_eq!(
        disk.read_block(0, &mut buffer),
        Err(BlockError::OutOfBounds)
    );
    assert_eq!(buffer, [0x77; BLOCK_SIZE]);
    assert_eq!(disk.write_block(0, &buffer), Err(BlockError::OutOfBounds));
    assert_eq!(disk.flush(), Ok(()));
}

#[test]
fn memory_flush_preserves_data_and_releasing_disk_returns_storage() {
    let mut storage = [0x33; BLOCK_SIZE];
    {
        let mut disk = MemoryDisk::new(&mut storage).unwrap();
        disk.write_block(0, &[0x55; BLOCK_SIZE]).unwrap();
        disk.flush().unwrap();
        let mut buffer = [0; BLOCK_SIZE];
        disk.read_block(0, &mut buffer).unwrap();
        assert_eq!(buffer, [0x55; BLOCK_SIZE]);
    }
    assert_eq!(storage, [0x55; BLOCK_SIZE]);
}

/// 仅提供读写，刻意不覆盖默认 flush。
struct NoSyncDisk<'a>(MemoryDisk<'a>);

impl BlockDevice for NoSyncDisk<'_> {
    fn block_count(&self) -> u64 {
        self.0.block_count()
    }
    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_block(block, buffer)
    }
    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        self.0.write_block(block, buffer)
    }
}

#[test]
fn unsupported_sync_reaches_caller() {
    let mut storage = [0; BLOCK_SIZE];
    let mut disk = NoSyncDisk(MemoryDisk::new(&mut storage).unwrap());
    let device: &mut dyn BlockDevice = &mut disk;
    device.write_block(0, &[0x55; BLOCK_SIZE]).unwrap();
    assert_eq!(device.flush(), Err(BlockError::Unsupported));
}

/// 故障只用于验证接口调用者能观察到错误，不模拟真实硬件持久化。
struct FaultDisk<'a> {
    inner: MemoryDisk<'a>,
    fail_read: bool,
    fail_write: bool,
    fail_sync: bool,
}

impl BlockDevice for FaultDisk<'_> {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }
    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if self.fail_read {
            return Err(BlockError::Io);
        }
        self.inner.read_block(block, buffer)
    }
    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if self.fail_write {
            return Err(BlockError::Io);
        }
        self.inner.write_block(block, buffer)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        if self.fail_sync {
            return Err(BlockError::Io);
        }
        self.inner.flush()
    }
}

#[test]
fn read_and_write_failures_reach_caller() {
    let mut storage = [0x33; BLOCK_SIZE];
    let mut disk = FaultDisk {
        inner: MemoryDisk::new(&mut storage).unwrap(),
        fail_read: true,
        fail_write: true,
        fail_sync: false,
    };
    let device: &mut dyn BlockDevice = &mut disk;
    let mut buffer = [0x77; BLOCK_SIZE];
    assert_eq!(device.read_block(0, &mut buffer), Err(BlockError::Io));
    assert_eq!(buffer, [0x77; BLOCK_SIZE]);
    assert_eq!(
        device.write_block(0, &[0x55; BLOCK_SIZE]),
        Err(BlockError::Io)
    );
    disk.fail_read = false;
    disk.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, [0x33; BLOCK_SIZE]);
}

#[test]
fn failed_sync_reaches_caller_and_can_be_retried() {
    let mut storage = [0; BLOCK_SIZE];
    let mut disk = FaultDisk {
        inner: MemoryDisk::new(&mut storage).unwrap(),
        fail_read: false,
        fail_write: false,
        fail_sync: true,
    };
    let device: &mut dyn BlockDevice = &mut disk;
    device.write_block(0, &[0x55; BLOCK_SIZE]).unwrap();
    assert_eq!(device.flush(), Err(BlockError::Io));
    disk.fail_sync = false;
    let device: &mut dyn BlockDevice = &mut disk;
    device.flush().unwrap();
    let mut buffer = [0; BLOCK_SIZE];
    device.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, [0x55; BLOCK_SIZE]);
}

#[test]
fn sparse_and_partition_block_devices_enforce_bounds_and_sharing() {
    let mut sparse = SparseBlockDevice::new(64, 2);
    let mut sector = [0u8; BLOCK_SIZE];
    sector[0] = 0xAA;
    sparse.write_block(10, &sector).unwrap();
    sparse.write_block(20, &[0xBB; BLOCK_SIZE]).unwrap();
    assert_eq!(sparse.resident_blocks(), 2);
    assert_eq!(
        sparse.write_block(30, &[0xCC; BLOCK_SIZE]),
        Err(BlockError::Io)
    );
    // 写全零块会回收驻留槽位，允许写入新块 30；再释放块 20 以腾出 MBR 槽位。
    sparse.write_block(10, &[0u8; BLOCK_SIZE]).unwrap();
    assert_eq!(sparse.resident_blocks(), 1);
    sparse.write_block(30, &[0xCC; BLOCK_SIZE]).unwrap();
    sparse.write_block(20, &[0u8; BLOCK_SIZE]).unwrap();

    // 构造 MBR 第 2 分区（下标 1）：LBA 10..20。
    let mut mbr = [0u8; BLOCK_SIZE];
    mbr[510..512].copy_from_slice(&[0x55, 0xAA]);
    let entry = 446 + 16;
    mbr[entry + 4] = 0x0c; // FAT32 LBA
    mbr[entry + 8..entry + 12].copy_from_slice(&10u32.to_le_bytes());
    mbr[entry + 12..entry + 16].copy_from_slice(&10u32.to_le_bytes());
    sparse.write_block(0, &mbr).unwrap();

    let shared: Arc<dyn SharedBlockDevice> = Arc::new(MutexBlockDevice::new(sparse, false));
    assert!(probe_mbr_partition(&shared, 0).unwrap().is_none());
    let part = probe_mbr_partition(&shared, 1).unwrap().unwrap();
    assert_eq!(part.block_count(), 10);
    let mut adapter = ArcBlockDevice(part.clone());
    let mut buf = [0u8; BLOCK_SIZE];
    adapter.read_block(9, &mut buf).unwrap();
    assert_eq!(buf, [0u8; BLOCK_SIZE]);
    assert_eq!(
        adapter.read_block(10, &mut buf),
        Err(BlockError::OutOfBounds)
    );
    assert!(PartitionBlockDevice::new(shared, 60, 10).is_err());

    // 单分区 MBR（仅第 1 分区 part_index=0 有效）应返回 None on 1、Some on 0。
    let mut single_mbr = [0u8; BLOCK_SIZE];
    single_mbr[510..512].copy_from_slice(&[0x55, 0xAA]);
    single_mbr[446 + 4] = 0x0c;
    single_mbr[446 + 8..446 + 12].copy_from_slice(&4u32.to_le_bytes());
    single_mbr[446 + 12..446 + 16].copy_from_slice(&12u32.to_le_bytes());
    let mut single_disk = SparseBlockDevice::new(32, 4);
    single_disk.write_block(0, &single_mbr).unwrap();
    let single_shared: Arc<dyn SharedBlockDevice> =
        Arc::new(MutexBlockDevice::new(single_disk, false));
    assert!(probe_mbr_partition(&single_shared, 1).unwrap().is_none());
    assert_eq!(
        probe_mbr_partition(&single_shared, 0)
            .unwrap()
            .unwrap()
            .block_count(),
        12
    );
}

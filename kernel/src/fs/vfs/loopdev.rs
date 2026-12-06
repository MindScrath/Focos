//! 架构无关的 `/dev/loop-control` 与 `/dev/loop*` 回环块设备实现（无 `unsafe`）。

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::block::{BLOCK_SIZE, BlockError, SharedBlockDevice};
use crate::fs::error::FsError;
use crate::fs::vfs::OpenFileDescription;

/// 默认预创建的回环设备数量（`/dev/loop0`..`/dev/loop7`）。
pub const DEFAULT_LOOP_DEVS: u32 = 8;
/// 允许动态扩展的最大回环设备编号上限。
pub const MAX_LOOP_DEVS: u32 = 16;

pub const LO_FLAGS_READ_ONLY: u32 = 1;
pub const LO_FLAGS_AUTOCLEAR: u32 = 4;
pub const LO_FLAGS_PARTSCAN: u32 = 8;
pub const LO_FLAGS_DIRECT_IO: u32 = 16;

struct LoopInner {
    backing: Option<Arc<OpenFileDescription>>,
    offset: u64,
    sizelimit: u64,
    flags: u32,
    block_size: u32,
    file_name: [u8; 64],
}

/// 单个回环块设备（`/dev/loop<n>`），绑定任意普通文件后作为 `SharedBlockDevice` 读写与挂载。
pub struct LoopDevice {
    number: u32,
    inner: Mutex<LoopInner>,
}

impl LoopDevice {
    pub fn new(number: u32) -> Self {
        Self {
            number,
            inner: Mutex::new(LoopInner {
                backing: None,
                offset: 0,
                sizelimit: 0,
                flags: 0,
                block_size: BLOCK_SIZE as u32,
                file_name: [0u8; 64],
            }),
        }
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn dev_key(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self) as *const () as usize
    }

    pub fn is_bound(&self) -> bool {
        self.inner.lock().backing.is_some()
    }

    pub fn autoclear_enabled(&self) -> bool {
        let st = self.inner.lock();
        st.backing.is_some() && st.flags & LO_FLAGS_AUTOCLEAR != 0
    }

    pub fn block_size(&self) -> u32 {
        self.inner.lock().block_size
    }

    pub fn set_fd(
        &self,
        backing: Arc<OpenFileDescription>,
        read_only: bool,
        name: &str,
    ) -> Result<(), FsError> {
        let mut st = self.inner.lock();
        if st.backing.is_some() {
            return Err(FsError::Busy);
        }
        st.backing = Some(backing);
        st.offset = 0;
        st.sizelimit = 0;
        st.flags = if read_only { LO_FLAGS_READ_ONLY } else { 0 };
        st.block_size = BLOCK_SIZE as u32;
        st.file_name = encode_name64(name);
        Ok(())
    }

    pub fn clear_fd(&self) -> Result<(), FsError> {
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        st.backing = None;
        st.offset = 0;
        st.sizelimit = 0;
        st.flags = 0;
        st.block_size = BLOCK_SIZE as u32;
        st.file_name = [0u8; 64];
        Ok(())
    }

    pub fn set_block_size(&self, block_size: u32) -> Result<(), FsError> {
        if !(512..=4096).contains(&block_size) || !block_size.is_power_of_two() {
            return Err(FsError::InvalidInput);
        }
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        st.block_size = block_size;
        Ok(())
    }

    pub fn set_direct_io(&self, enable: bool) -> Result<(), FsError> {
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        if enable {
            st.flags |= LO_FLAGS_DIRECT_IO;
        } else {
            st.flags &= !LO_FLAGS_DIRECT_IO;
        }
        Ok(())
    }

    pub fn get_status64(&self) -> Result<[u8; 232], FsError> {
        let st = self.inner.lock();
        let Some(ref backing) = st.backing else {
            return Err(FsError::NoDevice);
        };
        let meta = backing.stat()?;
        let mut raw = [0u8; 232];
        raw[0..8].copy_from_slice(&meta.dev.to_le_bytes());
        raw[8..16].copy_from_slice(&meta.ino.to_le_bytes());
        let rdev: u64 = (7u64 << 8) | u64::from(self.number);
        raw[16..24].copy_from_slice(&rdev.to_le_bytes());
        raw[24..32].copy_from_slice(&st.offset.to_le_bytes());
        raw[32..40].copy_from_slice(&st.sizelimit.to_le_bytes());
        raw[40..44].copy_from_slice(&self.number.to_le_bytes());
        raw[52..56].copy_from_slice(&st.flags.to_le_bytes());
        raw[56..120].copy_from_slice(&st.file_name);
        Ok(raw)
    }

    pub fn set_status64(&self, raw: &[u8; 232]) -> Result<(), FsError> {
        let encrypt_type = u32::from_le_bytes(raw[44..48].try_into().unwrap());
        if encrypt_type != 0 {
            return Err(FsError::InvalidInput);
        }
        let offset = u64::from_le_bytes(raw[24..32].try_into().unwrap());
        let sizelimit = u64::from_le_bytes(raw[32..40].try_into().unwrap());
        let req_flags = u32::from_le_bytes(raw[52..56].try_into().unwrap());
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        st.offset = offset;
        st.sizelimit = sizelimit;
        // 只读底层不可解除只读标志；允许用户置位只读、AUTOCLEAR、PARTSCAN 与 DIRECT_IO。
        let keep_ro = st.flags & LO_FLAGS_READ_ONLY;
        let allowed =
            LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN | LO_FLAGS_DIRECT_IO;
        st.flags = (req_flags & allowed) | keep_ro;
        if raw[56] != 0 {
            st.file_name.copy_from_slice(&raw[56..120]);
            st.file_name[63] = 0;
        }
        Ok(())
    }

    pub fn get_status32(&self) -> Result<[u8; 160], FsError> {
        let st = self.inner.lock();
        let Some(ref backing) = st.backing else {
            return Err(FsError::NoDevice);
        };
        let meta = backing.stat()?;
        let mut raw = [0u8; 160];
        // RV64 asm-generic struct loop_info (160 bytes, __kernel_old_dev_t = u32):
        // lo_number(0..4), lo_device(4..8), lo_inode(8..16), lo_rdevice(16..20),
        // lo_offset(20..24), lo_encrypt_type(24..28), lo_encrypt_key_size(28..32),
        // lo_flags(32..36), lo_name(36..100)
        raw[0..4].copy_from_slice(&(self.number as i32).to_le_bytes());
        raw[4..8].copy_from_slice(&(meta.dev as u32).to_le_bytes());
        raw[8..16].copy_from_slice(&meta.ino.to_le_bytes());
        let rdev: u32 = (7u32 << 8) | self.number;
        raw[16..20].copy_from_slice(&rdev.to_le_bytes());
        raw[20..24].copy_from_slice(&(st.offset as i32).to_le_bytes());
        raw[32..36].copy_from_slice(&(st.flags as i32).to_le_bytes());
        raw[36..100].copy_from_slice(&st.file_name);
        Ok(raw)
    }

    pub fn set_status32(&self, raw: &[u8; 160]) -> Result<(), FsError> {
        let encrypt_type = i32::from_le_bytes(raw[24..28].try_into().unwrap());
        if encrypt_type != 0 {
            return Err(FsError::InvalidInput);
        }
        let offset = i32::from_le_bytes(raw[20..24].try_into().unwrap());
        if offset < 0 {
            return Err(FsError::InvalidInput);
        }
        let req_flags = i32::from_le_bytes(raw[32..36].try_into().unwrap()) as u32;
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        st.offset = offset as u64;
        let keep_ro = st.flags & LO_FLAGS_READ_ONLY;
        let allowed =
            LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN | LO_FLAGS_DIRECT_IO;
        st.flags = (req_flags & allowed) | keep_ro;
        if raw[36] != 0 {
            st.file_name.copy_from_slice(&raw[36..100]);
            st.file_name[63] = 0;
        }
        Ok(())
    }

    pub fn configure(
        &self,
        backing: Arc<OpenFileDescription>,
        read_only: bool,
        name: &str,
        block_size: u32,
        info64: &[u8; 232],
    ) -> Result<(), FsError> {
        if block_size != 0 && (!(512..=4096).contains(&block_size) || !block_size.is_power_of_two())
        {
            return Err(FsError::InvalidInput);
        }
        let encrypt_type = u32::from_le_bytes(info64[44..48].try_into().unwrap());
        if encrypt_type != 0 {
            return Err(FsError::InvalidInput);
        }
        self.set_fd(backing, read_only, name)?;
        if block_size != 0
            && let Err(e) = self.set_block_size(block_size)
        {
            let _ = self.clear_fd();
            return Err(e);
        }
        if let Err(e) = self.set_status64(info64) {
            let _ = self.clear_fd();
            return Err(e);
        }
        Ok(())
    }

    fn effective_bytes(backing: &Arc<OpenFileDescription>, offset: u64, sizelimit: u64) -> u64 {
        let Ok(meta) = backing.stat() else {
            return 0;
        };
        let avail = meta.size.saturating_sub(offset);
        if sizelimit > 0 {
            avail.min(sizelimit)
        } else {
            avail
        }
    }
}

impl SharedBlockDevice for LoopDevice {
    fn read_only(&self) -> bool {
        self.inner.lock().flags & LO_FLAGS_READ_ONLY != 0
    }

    fn block_count(&self) -> u64 {
        let st = self.inner.lock();
        let Some(ref backing) = st.backing else {
            return 0;
        };
        Self::effective_bytes(backing, st.offset, st.sizelimit) / BLOCK_SIZE as u64
    }

    fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        let (backing, offset, sizelimit) = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(BlockError::OutOfBounds);
            };
            (b.clone(), st.offset, st.sizelimit)
        };
        let total_blocks = Self::effective_bytes(&backing, offset, sizelimit) / BLOCK_SIZE as u64;
        if block >= total_blocks {
            return Err(BlockError::OutOfBounds);
        }
        let base = offset
            .checked_add(
                block
                    .checked_mul(BLOCK_SIZE as u64)
                    .ok_or(BlockError::OutOfBounds)?,
            )
            .ok_or(BlockError::OutOfBounds)?;
        buffer.fill(0);
        let mut done = 0usize;
        while done < BLOCK_SIZE {
            let n = backing
                .read_at(base + done as u64, &mut buffer[done..])
                .map_err(|_| BlockError::Io)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(())
    }

    fn write_block(&self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        let (backing, offset, sizelimit, read_only) = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(BlockError::OutOfBounds);
            };
            (
                b.clone(),
                st.offset,
                st.sizelimit,
                st.flags & LO_FLAGS_READ_ONLY != 0,
            )
        };
        if read_only {
            return Err(BlockError::Io);
        }
        let total_blocks = Self::effective_bytes(&backing, offset, sizelimit) / BLOCK_SIZE as u64;
        if block >= total_blocks {
            return Err(BlockError::OutOfBounds);
        }
        let base = offset
            .checked_add(
                block
                    .checked_mul(BLOCK_SIZE as u64)
                    .ok_or(BlockError::OutOfBounds)?,
            )
            .ok_or(BlockError::OutOfBounds)?;
        let mut done = 0usize;
        while done < BLOCK_SIZE {
            let n = backing
                .write_at(base + done as u64, &buffer[done..])
                .map_err(|_| BlockError::Io)?;
            if n == 0 {
                return Err(BlockError::Io);
            }
            done += n;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        let backing = self.inner.lock().backing.clone();
        if let Some(b) = backing {
            match b.sync() {
                Ok(()) | Err(FsError::Unsupported) => Ok(()),
                Err(_) => Err(BlockError::Io),
            }
        } else {
            Ok(())
        }
    }
}

/// `/dev/loop-control` 控制器：管理已注册的 `/dev/loop<n>` 实例表。
pub struct LoopControl {
    devices: Mutex<BTreeMap<u32, Arc<LoopDevice>>>,
}

impl LoopControl {
    pub fn new() -> Self {
        let mut map = BTreeMap::new();
        for nr in 0..DEFAULT_LOOP_DEVS {
            map.insert(nr, Arc::new(LoopDevice::new(nr)));
        }
        Self {
            devices: Mutex::new(map),
        }
    }

    pub fn get(&self, nr: u32) -> Option<Arc<LoopDevice>> {
        self.devices.lock().get(&nr).cloned()
    }

    pub fn list(&self) -> Vec<u32> {
        self.devices.lock().keys().copied().collect()
    }

    pub fn ctl_add(&self, nr: u32) -> Result<u32, FsError> {
        if nr >= MAX_LOOP_DEVS {
            return Err(FsError::InvalidInput);
        }
        let mut map = self.devices.lock();
        match map.entry(nr) {
            alloc::collections::btree_map::Entry::Occupied(_) => Err(FsError::AlreadyExists),
            alloc::collections::btree_map::Entry::Vacant(e) => {
                e.insert(Arc::new(LoopDevice::new(nr)));
                Ok(nr)
            }
        }
    }

    pub fn ctl_remove(&self, nr: u32, is_mounted: impl Fn(usize) -> bool) -> Result<(), FsError> {
        let mut map = self.devices.lock();
        let dev = map.get(&nr).ok_or(FsError::NoDevice)?;
        if dev.is_bound() || is_mounted(dev.dev_key()) {
            return Err(FsError::Busy);
        }
        map.remove(&nr);
        Ok(())
    }

    pub fn ctl_get_free(&self, is_mounted: impl Fn(usize) -> bool) -> Result<u32, FsError> {
        let mut map = self.devices.lock();
        for (&nr, dev) in map.iter() {
            if !dev.is_bound() && !is_mounted(dev.dev_key()) {
                return Ok(nr);
            }
        }
        for nr in 0..MAX_LOOP_DEVS {
            if let alloc::collections::btree_map::Entry::Vacant(e) = map.entry(nr) {
                e.insert(Arc::new(LoopDevice::new(nr)));
                return Ok(nr);
            }
        }
        Err(FsError::NoSpace)
    }
}

impl Default for LoopControl {
    fn default() -> Self {
        Self::new()
    }
}

fn encode_name64(name: &str) -> [u8; 64] {
    let mut out = [0u8; 64];
    let bytes = name.as_bytes();
    let len = bytes.len().min(63);
    out[..len].copy_from_slice(&bytes[..len]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ArcBlockDevice;
    use crate::fs::{Ext4Fs, FsClock, OpenFlags, TmpFs, Vfs};

    #[test]
    fn loop_device_backing_offset_ro_and_ext4_mount_roundtrip() {
        let clock = FsClock::new(|| (1_700_000_000, 0));
        let vfs = Vfs::new(Arc::new(TmpFs::with_clock(1, clock)));
        let backing = vfs
            .open("/", "/disk.img", OpenFlags::RDWR | OpenFlags::CREAT, 0o600)
            .unwrap();
        // 预分配 32 MiB 稀疏镜像文件供 Ext4 格式化与挂载。
        backing.truncate(32 * 1024 * 1024).unwrap();

        let ctl = LoopControl::new();
        let nr = ctl.ctl_get_free(|_| false).unwrap();
        assert_eq!(nr, 0);
        let loop0 = ctl.get(nr).unwrap();
        assert_eq!(loop0.block_count(), 0);
        assert_eq!(loop0.clear_fd(), Err(FsError::NoDevice));

        loop0.set_fd(backing.clone(), false, "/disk.img").unwrap();
        assert_eq!(loop0.block_count(), 32 * 1024 * 1024 / BLOCK_SIZE as u64);
        assert_eq!(
            loop0.set_fd(backing.clone(), false, "/disk.img"),
            Err(FsError::Busy)
        );
        // 移除已绑定的 loop 设备应返回 Busy。
        assert_eq!(ctl.ctl_remove(0, |_| false), Err(FsError::Busy));

        // 格式化、写入、卸载并通过同一回环设备重挂载读回。
        let shared: Arc<dyn SharedBlockDevice> = loop0.clone();
        let dev = Ext4Fs::format(ArcBlockDevice(shared.clone())).unwrap();
        let mut ext4 = Ext4Fs::mount_with_clock(dev, clock, false).unwrap();
        ext4.write_file_all("/hello.txt", b"loop-ext4-ok").unwrap();
        ext4.unmount().unwrap();

        let mut ext4_ro = Ext4Fs::mount_readonly(ArcBlockDevice(shared)).unwrap();
        assert_eq!(
            ext4_ro.read_file_all("/hello.txt").unwrap(),
            b"loop-ext4-ok"
        );
        ext4_ro.unmount().unwrap();

        // 测试 offset / sizelimit / LO_FLAGS_READ_ONLY 生效。
        let mut info = loop0.get_status64().unwrap();
        info[24..32].copy_from_slice(&4096u64.to_le_bytes()); // offset = 4096
        info[32..40].copy_from_slice(&8192u64.to_le_bytes()); // sizelimit = 8192
        info[52..56].copy_from_slice(&LO_FLAGS_READ_ONLY.to_le_bytes());
        loop0.set_status64(&info).unwrap();
        assert!(loop0.read_only());
        assert_eq!(loop0.block_count(), 8192 / BLOCK_SIZE as u64);
        assert_eq!(
            loop0.write_block(0, &[0u8; BLOCK_SIZE]),
            Err(BlockError::Io)
        );

        loop0.clear_fd().unwrap();
        assert_eq!(loop0.block_count(), 0);
        ctl.ctl_remove(0, |_| false).unwrap();
        assert!(ctl.get(0).is_none());
        assert_eq!(ctl.ctl_add(0).unwrap(), 0);
    }
}

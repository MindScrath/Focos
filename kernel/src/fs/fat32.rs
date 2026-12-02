//! FS-001：架构无关的自研 FAT32 文件系统核心（无 unsafe，仅依赖统一 `BlockDevice`）。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::block::{BLOCK_SIZE, BlockDevice, BlockError};
use crate::fs::error::FsError;
use crate::fs::ext4::FsClock;
use crate::fs::vfs::{FileTime, FsStats, NodeKind};

const ROOT_INO: u64 = 1;
const MIN_FAT32_CLUSTERS: u32 = 65_525;
const MAX_FAT32_CLUSTER_COUNT: u32 = 0x0FFF_FFF4;
const FAT_EOC_THRESHOLD: u32 = 0x0FFF_FFF8;
const FAT_EOC_VALUE: u32 = 0x0FFF_FFFF;
const FAT_BAD_CLUSTER: u32 = 0x0FFF_FFF7;
const FAT_MASK: u32 = 0x0FFF_FFFF;

const ATTR_READ_ONLY: u8 = 0x01;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LONG_NAME: u8 = 0x0F;
const ATTR_LONG_NAME_MASK: u8 = 0x3F;

const DIR_ENTRY_SIZE: usize = 32;
const LFN_CHARS_PER_ENTRY: usize = 13;
const MAX_LFN_UTF16_LEN: usize = 255;

/// FAT32 节点元数据快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fat32Stat {
    pub ino: u64,
    pub kind: NodeKind,
    pub mode: u16,
    pub nlink: u16,
    pub size: u64,
    pub blocks: u64,
    pub atime: u32,
    pub mtime: u32,
    pub ctime: u32,
}

/// FAT32 目录项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fat32DirEntry {
    pub ino: u64,
    pub kind: NodeKind,
    pub name: String,
}

#[derive(Clone)]
struct FatNode {
    ino: u64,
    kind: NodeKind,
    attr: u8,
    first_cluster: u32,
    size: u64,
    mode: u16,
    atime: u32,
    mtime: u32,
    ctime: u32,
    parent_ino: u64,
    sfn_slot: Option<usize>,
    slot_span: Option<(usize, usize)>,
    sfn_raw: [u8; 11],
    unlinked: bool,
}

impl FatNode {
    fn to_stat(&self, bytes_per_clus: usize) -> Fat32Stat {
        let blocks = if self.kind == NodeKind::Directory {
            (bytes_per_clus as u64) / 512
        } else {
            self.size.div_ceil(512)
        };
        Fat32Stat {
            ino: self.ino,
            kind: self.kind,
            mode: self.mode,
            nlink: if self.kind == NodeKind::Directory {
                2
            } else {
                1
            },
            size: self.size,
            blocks,
            atime: self.atime,
            mtime: self.mtime,
            ctime: self.ctime,
        }
    }
}

struct ScannedEntry {
    ino: u64,
    kind: NodeKind,
    name: String,
    short_name: String,
    sfn_raw: [u8; 11],
}

impl ScannedEntry {
    fn matches(&self, target: &str) -> bool {
        names_match(&self.name, target) || names_match(&self.short_name, target)
    }
}

#[derive(Clone, Copy)]
struct FatGeometry {
    sec_per_clus: u32,
    bytes_per_clus: usize,
    rsvd_sec_cnt: u16,
    num_fats: u8,
    fatsz32: u32,
    first_data_sector: u32,
    count_of_clusters: u32,
    fs_info_sector: u16,
    active_fat: Option<u8>,
}

impl FatGeometry {
    fn max_cluster_excl(self) -> u32 {
        2 + self.count_of_clusters
    }

    fn cluster_first_sector(self, cluster: u32) -> u64 {
        u64::from(self.first_data_sector) + u64::from(cluster - 2) * u64::from(self.sec_per_clus)
    }
}

/// 自研 FAT32 文件系统实例（不依赖架构特性，仅通过 `BlockDevice` 读写扇区）。
pub struct Fat32Fs<D: BlockDevice> {
    device: D,
    clock: FsClock,
    read_only: bool,
    geo: FatGeometry,
    free_clusters: u32,
    next_free_hint: u32,
    sectors_read: u64,
    sectors_written: u64,
    nodes: BTreeMap<u64, FatNode>,
    slot_to_ino: BTreeMap<(u64, usize), u64>,
    next_ino: u64,
}

impl<D: BlockDevice> Fat32Fs<D> {
    /// 将空白块设备格式化为标准 FAT32 卷（簇数 >= 65525）并返回设备所有权。
    pub fn format(mut device: D) -> Result<D, FsError> {
        let total_blocks = device.block_count();
        let tot_sec32 = u32::try_from(total_blocks).map_err(|_| FsError::InvalidInput)?;
        let rsvd_sec_cnt: u16 = 32;
        let num_fats: u8 = 2;

        let mut chosen = None;
        for sec_per_clus in [1u32, 2, 4, 8, 16, 32, 64] {
            if tot_sec32 <= u32::from(rsvd_sec_cnt) + sec_per_clus * MIN_FAT32_CLUSTERS {
                continue;
            }
            let avail = tot_sec32 - u32::from(rsvd_sec_cnt);
            // 每簇 4 字节 FAT 表项，单扇区 128 项；解: fatsz >= (avail + 2*sec_per_clus) / (128*sec_per_clus + 2)
            let denom = 128 * sec_per_clus + u32::from(num_fats);
            let fatsz32 = (avail + 2 * sec_per_clus).div_ceil(denom);
            let first_data = u32::from(rsvd_sec_cnt) + u32::from(num_fats) * fatsz32;
            if first_data >= tot_sec32 {
                continue;
            }
            let clusters = (tot_sec32 - first_data) / sec_per_clus;
            if (MIN_FAT32_CLUSTERS..=MAX_FAT32_CLUSTER_COUNT).contains(&clusters) {
                chosen = Some((sec_per_clus, fatsz32, clusters));
                break;
            }
        }
        let (sec_per_clus, fatsz32, count_of_clusters) = chosen.ok_or(FsError::InvalidInput)?;

        // 写 BPB（扇区 0）及备份 BPB（扇区 6）。
        let mut bpb = [0u8; BLOCK_SIZE];
        bpb[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        bpb[3..11].copy_from_slice(b"FOCOS1.0");
        bpb[11..13].copy_from_slice(&(BLOCK_SIZE as u16).to_le_bytes());
        bpb[13] = sec_per_clus as u8;
        bpb[14..16].copy_from_slice(&rsvd_sec_cnt.to_le_bytes());
        bpb[16] = num_fats;
        bpb[21] = 0xF8;
        bpb[24..26].copy_from_slice(&63u16.to_le_bytes());
        bpb[26..28].copy_from_slice(&255u16.to_le_bytes());
        bpb[32..36].copy_from_slice(&tot_sec32.to_le_bytes());
        bpb[36..40].copy_from_slice(&fatsz32.to_le_bytes());
        bpb[44..48].copy_from_slice(&2u32.to_le_bytes()); // root_clus = 2
        bpb[48..50].copy_from_slice(&1u16.to_le_bytes()); // fs_info = 1
        bpb[50..52].copy_from_slice(&6u16.to_le_bytes()); // bk_boot_sec = 6
        bpb[64] = 0x80;
        bpb[66] = 0x29;
        bpb[67..71].copy_from_slice(&0x2026_1201u32.to_le_bytes());
        bpb[71..82].copy_from_slice(b"FOCOS_FAT32");
        bpb[82..90].copy_from_slice(b"FAT32   ");
        bpb[510..512].copy_from_slice(&[0x55, 0xAA]);
        device.write_block(0, &bpb)?;
        device.write_block(6, &bpb)?;

        // 写 FSInfo（扇区 1）及备份（扇区 7）。
        let mut fsinfo = [0u8; BLOCK_SIZE];
        fsinfo[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        fsinfo[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        fsinfo[488..492].copy_from_slice(&(count_of_clusters - 1).to_le_bytes());
        fsinfo[492..496].copy_from_slice(&3u32.to_le_bytes());
        fsinfo[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
        device.write_block(1, &fsinfo)?;
        device.write_block(7, &fsinfo)?;

        // 初始化 FAT1、FAT2 与根目录簇 2。
        let zero = [0u8; BLOCK_SIZE];
        let mut fat0 = [0u8; BLOCK_SIZE];
        fat0[0..4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes());
        fat0[4..8].copy_from_slice(&FAT_EOC_VALUE.to_le_bytes());
        fat0[8..12].copy_from_slice(&FAT_EOC_VALUE.to_le_bytes());
        for fat_idx in 0..u64::from(num_fats) {
            let base = u64::from(rsvd_sec_cnt) + fat_idx * u64::from(fatsz32);
            device.write_block(base, &fat0)?;
            for s in 1..u64::from(fatsz32) {
                device.write_block(base + s, &zero)?;
            }
        }
        let data_start = u64::from(rsvd_sec_cnt) + u64::from(num_fats) * u64::from(fatsz32);
        for s in 0..u64::from(sec_per_clus) {
            device.write_block(data_start + s, &zero)?;
        }
        match device.flush() {
            Ok(()) | Err(BlockError::Unsupported) => {}
            Err(err) => return Err(err.into()),
        }
        Ok(device)
    }

    pub fn mount(device: D) -> Result<Self, FsError> {
        Self::mount_with_clock(device, FsClock::default(), false)
    }

    pub fn mount_readonly(device: D) -> Result<Self, FsError> {
        Self::mount_with_clock(device, FsClock::default(), true)
    }

    pub fn mount_with_clock(
        mut device: D,
        clock: FsClock,
        read_only: bool,
    ) -> Result<Self, FsError> {
        if device.block_count() < 2 {
            return Err(FsError::Corrupted);
        }
        let mut bpb = [0u8; BLOCK_SIZE];
        device.read_block(0, &mut bpb)?;
        if bpb[510..512] != [0x55, 0xAA] {
            return Err(FsError::Corrupted);
        }
        let bytes_per_sec = u16::from_le_bytes([bpb[11], bpb[12]]);
        let sec_per_clus = u32::from(bpb[13]);
        let rsvd_sec_cnt = u16::from_le_bytes([bpb[14], bpb[15]]);
        let num_fats = bpb[16];
        let root_ent_cnt = u16::from_le_bytes([bpb[17], bpb[18]]);
        let tot_sec16 = u16::from_le_bytes([bpb[19], bpb[20]]);
        let fatsz16 = u16::from_le_bytes([bpb[22], bpb[23]]);
        let tot_sec32 = u32::from_le_bytes([bpb[32], bpb[33], bpb[34], bpb[35]]);
        let fatsz32 = u32::from_le_bytes([bpb[36], bpb[37], bpb[38], bpb[39]]);
        let ext_flags = u16::from_le_bytes([bpb[40], bpb[41]]);
        let fs_ver = u16::from_le_bytes([bpb[42], bpb[43]]);
        let root_clus = u32::from_le_bytes([bpb[44], bpb[45], bpb[46], bpb[47]]);
        let fs_info_sector = u16::from_le_bytes([bpb[48], bpb[49]]);

        if usize::from(bytes_per_sec) != BLOCK_SIZE
            || sec_per_clus == 0
            || !sec_per_clus.is_power_of_two()
            || rsvd_sec_cnt == 0
            || num_fats == 0
            || root_ent_cnt != 0
            || tot_sec16 != 0
            || fatsz16 != 0
            || tot_sec32 == 0
            || u64::from(tot_sec32) > device.block_count()
            || fatsz32 == 0
        {
            return Err(FsError::Corrupted);
        }
        if fs_ver != 0 {
            return Err(FsError::Unsupported);
        }
        let active_fat = if ext_flags & 0x0080 != 0 {
            let active = (ext_flags & 0x000F) as u8;
            if active >= num_fats {
                return Err(FsError::Corrupted);
            }
            Some(active)
        } else {
            None
        };

        let fat_sectors = u64::from(num_fats)
            .checked_mul(u64::from(fatsz32))
            .ok_or(FsError::Corrupted)?;
        let first_data_sector_u64 = u64::from(rsvd_sec_cnt)
            .checked_add(fat_sectors)
            .ok_or(FsError::Corrupted)?;
        if first_data_sector_u64 >= u64::from(tot_sec32) {
            return Err(FsError::Corrupted);
        }
        let first_data_sector = first_data_sector_u64 as u32;
        let data_sectors = tot_sec32 - first_data_sector;
        let count_of_clusters = data_sectors / sec_per_clus;
        if !(MIN_FAT32_CLUSTERS..=MAX_FAT32_CLUSTER_COUNT).contains(&count_of_clusters) {
            return Err(FsError::Corrupted);
        }
        if u64::from(fatsz32) * 128 < u64::from(count_of_clusters) + 2 {
            return Err(FsError::Corrupted);
        }
        if root_clus < 2 || root_clus >= 2 + count_of_clusters {
            return Err(FsError::Corrupted);
        }

        let geo = FatGeometry {
            sec_per_clus,
            bytes_per_clus: (sec_per_clus as usize) * BLOCK_SIZE,
            rsvd_sec_cnt,
            num_fats,
            fatsz32,
            first_data_sector,
            count_of_clusters,
            fs_info_sector,
            active_fat,
        };

        let mut nodes = BTreeMap::new();
        nodes.insert(
            ROOT_INO,
            FatNode {
                ino: ROOT_INO,
                kind: NodeKind::Directory,
                attr: ATTR_DIRECTORY,
                first_cluster: root_clus,
                size: 0,
                mode: 0o040755,
                atime: 0,
                mtime: 0,
                ctime: 0,
                parent_ino: ROOT_INO,
                sfn_slot: None,
                slot_span: None,
                sfn_raw: *b"           ",
                unlinked: false,
            },
        );

        let mut fs = Self {
            device,
            clock,
            read_only,
            geo,
            free_clusters: 0,
            next_free_hint: 2,
            sectors_read: 1,
            sectors_written: 0,
            nodes,
            slot_to_ino: BTreeMap::new(),
            next_ino: ROOT_INO + 1,
        };

        // 校验根目录簇链没有坏块/环/未分配。
        fs.collect_dir_chain(root_clus)?;
        // 统计真实空闲簇数并参考 FSInfo 的 next_free 提示。
        fs.init_free_counts()?;
        Ok(fs)
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn sectors_read(&self) -> u64 {
        self.sectors_read
    }

    pub fn sectors_written(&self) -> u64 {
        self.sectors_written
    }

    pub fn root_inode(&self) -> u64 {
        ROOT_INO
    }

    pub fn stats(&self, dev_id: u64) -> FsStats {
        FsStats {
            magic: 0x4d44, // MSDOS_SUPER_MAGIC
            block_size: self.geo.bytes_per_clus as u64,
            blocks: u64::from(self.geo.count_of_clusters),
            free: u64::from(self.free_clusters),
            available: u64::from(self.free_clusters),
            inodes: 0,
            free_inodes: 0,
            id: dev_id,
            read_only: self.read_only,
        }
    }

    fn now_sec(&self) -> u32 {
        let (sec, _) = self.clock.now_sec_ns();
        u32::try_from(sec.max(0)).unwrap_or(u32::MAX)
    }

    fn read_sector(&mut self, sector: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), FsError> {
        self.device.read_block(sector, buf)?;
        self.sectors_read = self.sectors_read.saturating_add(1);
        Ok(())
    }

    fn write_sector(&mut self, sector: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        self.device.write_block(sector, buf)?;
        self.sectors_written = self.sectors_written.saturating_add(1);
        Ok(())
    }

    fn init_free_counts(&mut self) -> Result<(), FsError> {
        let fat_base = u64::from(self.geo.rsvd_sec_cnt)
            + u64::from(self.geo.active_fat.unwrap_or(0)) * u64::from(self.geo.fatsz32);
        let mut free = 0u32;
        let mut first_free = None;
        let max_clus = self.geo.max_cluster_excl();
        let mut buf = [0u8; BLOCK_SIZE];
        let mut clus = 2u32;
        for sec_idx in 0..u64::from(self.geo.fatsz32) {
            if clus >= max_clus {
                break;
            }
            self.read_sector(fat_base + sec_idx, &mut buf)?;
            let start_entry = usize::from(sec_idx == 0) * 2;
            for entry_idx in start_entry..128 {
                if clus >= max_clus {
                    break;
                }
                let off = entry_idx * 4;
                let val = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
                    & FAT_MASK;
                if val == 0 {
                    free += 1;
                    if first_free.is_none() {
                        first_free = Some(clus);
                    }
                }
                clus += 1;
            }
        }
        self.free_clusters = free;
        self.next_free_hint = first_free.unwrap_or(2);
        Ok(())
    }

    fn write_fat_entry(&mut self, cluster: u32, value: u32) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        if cluster < 2 || cluster >= self.geo.max_cluster_excl() {
            return Err(FsError::InvalidInput);
        }
        let byte_off = u64::from(cluster) * 4;
        let sec_rel = byte_off / BLOCK_SIZE as u64;
        let off = (byte_off % BLOCK_SIZE as u64) as usize;
        let range = match self.geo.active_fat {
            Some(idx) => idx..=idx,
            None => 0..=(self.geo.num_fats - 1),
        };
        let mut buf = [0u8; BLOCK_SIZE];
        for fat_idx in range {
            let sector = u64::from(self.geo.rsvd_sec_cnt)
                + u64::from(fat_idx) * u64::from(self.geo.fatsz32)
                + sec_rel;
            self.read_sector(sector, &mut buf)?;
            let old = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            let next = (old & !FAT_MASK) | (value & FAT_MASK);
            buf[off..off + 4].copy_from_slice(&next.to_le_bytes());
            self.write_sector(sector, &buf)?;
        }
        Ok(())
    }

    fn validate_dir_cluster(&self, cluster: u32) -> Result<(), FsError> {
        if cluster < 2 || cluster >= self.geo.max_cluster_excl() {
            return Err(FsError::Corrupted);
        }
        Ok(())
    }

    fn collect_dir_chain(&mut self, first_cluster: u32) -> Result<Vec<u32>, FsError> {
        self.validate_dir_cluster(first_cluster)?;
        self.collect_chain(first_cluster)
    }

    fn collect_chain(&mut self, first_cluster: u32) -> Result<Vec<u32>, FsError> {
        if first_cluster == 0 {
            return Ok(Vec::new());
        }
        let max_clus = self.geo.max_cluster_excl();
        let fat_base = u64::from(self.geo.rsvd_sec_cnt)
            + u64::from(self.geo.active_fat.unwrap_or(0)) * u64::from(self.geo.fatsz32);
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cur = first_cluster;
        let mut cached_sec: Option<u64> = None;
        let mut fat_buf = [0u8; BLOCK_SIZE];
        loop {
            if cur < 2 || cur >= max_clus || !seen.insert(cur) {
                return Err(FsError::Corrupted);
            }
            chain.push(cur);
            let byte_off = u64::from(cur) * 4;
            let sector = fat_base + (byte_off / BLOCK_SIZE as u64);
            let off = (byte_off % BLOCK_SIZE as u64) as usize;
            if cached_sec != Some(sector) {
                self.read_sector(sector, &mut fat_buf)?;
                cached_sec = Some(sector);
            }
            let next = u32::from_le_bytes([
                fat_buf[off],
                fat_buf[off + 1],
                fat_buf[off + 2],
                fat_buf[off + 3],
            ]) & FAT_MASK;
            if next >= FAT_EOC_THRESHOLD {
                break;
            }
            if next == 0 || next == 1 || next == FAT_BAD_CLUSTER || next >= max_clus {
                return Err(FsError::Corrupted);
            }
            cur = next;
        }
        Ok(chain)
    }

    fn zero_cluster_range(
        &mut self,
        cluster: u32,
        offset_in_clus: usize,
        len: usize,
    ) -> Result<(), FsError> {
        if len == 0 {
            return Ok(());
        }
        let zero = [0u8; BLOCK_SIZE];
        let mut done = 0usize;
        while done < len {
            let take = BLOCK_SIZE.min(len - done);
            self.write_cluster_slice(cluster, offset_in_clus + done, &zero[..take])?;
            done += take;
        }
        Ok(())
    }

    fn zero_existing_gap(
        &mut self,
        chain: &[u32],
        from_byte: u64,
        to_byte: u64,
    ) -> Result<(), FsError> {
        if from_byte >= to_byte {
            return Ok(());
        }
        let clus_bytes = self.geo.bytes_per_clus;
        let existing_cap = (chain.len() as u64) * (clus_bytes as u64);
        let limit = to_byte.min(existing_cap);
        let mut pos = from_byte;
        while pos < limit {
            let clus_idx = (pos as usize) / clus_bytes;
            let clus_off = (pos as usize) % clus_bytes;
            let take = ((clus_bytes - clus_off) as u64).min(limit - pos) as usize;
            self.zero_cluster_range(chain[clus_idx], clus_off, take)?;
            pos += take as u64;
        }
        Ok(())
    }

    fn zero_cluster(&mut self, cluster: u32) -> Result<(), FsError> {
        let zero = [0u8; BLOCK_SIZE];
        let base = self.geo.cluster_first_sector(cluster);
        for s in 0..u64::from(self.geo.sec_per_clus) {
            self.write_sector(base + s, &zero)?;
        }
        Ok(())
    }

    fn alloc_clusters(&mut self, count: usize) -> Result<Vec<u32>, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        if count > self.free_clusters as usize {
            return Err(FsError::NoSpace);
        }
        let max_clus = self.geo.max_cluster_excl();
        let total = max_clus - 2;
        let fat_base = u64::from(self.geo.rsvd_sec_cnt)
            + u64::from(self.geo.active_fat.unwrap_or(0)) * u64::from(self.geo.fatsz32);
        let mut picked = Vec::with_capacity(count);
        let mut cur = self.next_free_hint.clamp(2, max_clus - 1);
        let mut cached_sec: Option<u64> = None;
        let mut fat_buf = [0u8; BLOCK_SIZE];
        for _ in 0..total {
            let byte_off = u64::from(cur) * 4;
            let sector = fat_base + (byte_off / BLOCK_SIZE as u64);
            let off = (byte_off % BLOCK_SIZE as u64) as usize;
            if cached_sec != Some(sector) {
                self.read_sector(sector, &mut fat_buf)?;
                cached_sec = Some(sector);
            }
            let val = u32::from_le_bytes([
                fat_buf[off],
                fat_buf[off + 1],
                fat_buf[off + 2],
                fat_buf[off + 3],
            ]) & FAT_MASK;
            if val == 0 {
                picked.push(cur);
                if picked.len() == count {
                    break;
                }
            }
            cur += 1;
            if cur >= max_clus {
                cur = 2;
            }
        }
        if picked.len() < count {
            return Err(FsError::NoSpace);
        }

        let mut written_count = 0usize;
        let res = (|| -> Result<(), FsError> {
            for (idx, &clus) in picked.iter().enumerate() {
                self.zero_cluster(clus)?;
                let val = if idx + 1 < picked.len() {
                    picked[idx + 1]
                } else {
                    FAT_EOC_VALUE
                };
                self.write_fat_entry(clus, val)?;
                written_count += 1;
            }
            Ok(())
        })();

        if let Err(err) = res {
            for &clus in &picked[..written_count] {
                let _ = self.write_fat_entry(clus, 0);
            }
            return Err(err);
        }

        self.free_clusters = self.free_clusters.saturating_sub(count as u32);
        let mut next_hint = picked[picked.len() - 1] + 1;
        if next_hint >= max_clus {
            next_hint = 2;
        }
        self.next_free_hint = next_hint;
        Ok(picked)
    }

    fn free_chain(&mut self, first_cluster: u32) -> Result<(), FsError> {
        if first_cluster == 0 {
            return Ok(());
        }
        let chain = self.collect_chain(first_cluster)?;
        for &clus in &chain {
            self.write_fat_entry(clus, 0)?;
            self.free_clusters = self.free_clusters.saturating_add(1);
            if clus < self.next_free_hint {
                self.next_free_hint = clus;
            }
        }
        Ok(())
    }

    fn read_cluster_slice(
        &mut self,
        cluster: u32,
        offset_in_clus: usize,
        out: &mut [u8],
    ) -> Result<(), FsError> {
        let mut sec_buf = [0u8; BLOCK_SIZE];
        let base = self.geo.cluster_first_sector(cluster);
        let mut done = 0;
        while done < out.len() {
            let pos = offset_in_clus + done;
            let sec_idx = (pos / BLOCK_SIZE) as u64;
            let sec_off = pos % BLOCK_SIZE;
            let take = (BLOCK_SIZE - sec_off).min(out.len() - done);
            self.read_sector(base + sec_idx, &mut sec_buf)?;
            out[done..done + take].copy_from_slice(&sec_buf[sec_off..sec_off + take]);
            done += take;
        }
        Ok(())
    }

    fn write_cluster_slice_partial(
        &mut self,
        cluster: u32,
        offset_in_clus: usize,
        data: &[u8],
    ) -> (usize, Option<FsError>) {
        let mut sec_buf = [0u8; BLOCK_SIZE];
        let base = self.geo.cluster_first_sector(cluster);
        let mut done = 0;
        while done < data.len() {
            let pos = offset_in_clus + done;
            let sec_idx = (pos / BLOCK_SIZE) as u64;
            let sec_off = pos % BLOCK_SIZE;
            let put = (BLOCK_SIZE - sec_off).min(data.len() - done);
            if (sec_off != 0 || put != BLOCK_SIZE)
                && let Err(err) = self.read_sector(base + sec_idx, &mut sec_buf)
            {
                return (done, Some(err));
            }
            sec_buf[sec_off..sec_off + put].copy_from_slice(&data[done..done + put]);
            if let Err(err) = self.write_sector(base + sec_idx, &sec_buf) {
                return (done, Some(err));
            }
            done += put;
        }
        (done, None)
    }

    fn write_cluster_slice(
        &mut self,
        cluster: u32,
        offset_in_clus: usize,
        data: &[u8],
    ) -> Result<(), FsError> {
        match self.write_cluster_slice_partial(cluster, offset_in_clus, data) {
            (_, Some(err)) => Err(err),
            (_, None) => Ok(()),
        }
    }

    fn truncate_chain_to_best_effort(&mut self, chain: &mut Vec<u32>, keep_len: usize) {
        if keep_len >= chain.len() {
            return;
        }
        if keep_len == 0 {
            if let Some(&first) = chain.first() {
                let _ = self.free_chain(first);
            }
            chain.clear();
        } else {
            let keep_last = chain[keep_len - 1];
            let drop_first = chain[keep_len];
            let _ = self.write_fat_entry(keep_last, FAT_EOC_VALUE);
            let _ = self.free_chain(drop_first);
            chain.truncate(keep_len);
        }
    }

    fn read_dir_slot(
        &mut self,
        chain: &[u32],
        slot: usize,
    ) -> Result<[u8; DIR_ENTRY_SIZE], FsError> {
        let entries_per_clus = self.geo.bytes_per_clus / DIR_ENTRY_SIZE;
        let clus = *chain
            .get(slot / entries_per_clus)
            .ok_or(FsError::Corrupted)?;
        let off = (slot % entries_per_clus) * DIR_ENTRY_SIZE;
        let mut entry = [0u8; DIR_ENTRY_SIZE];
        self.read_cluster_slice(clus, off, &mut entry)?;
        Ok(entry)
    }

    fn write_dir_slot(
        &mut self,
        chain: &[u32],
        slot: usize,
        entry: &[u8; DIR_ENTRY_SIZE],
    ) -> Result<(), FsError> {
        let entries_per_clus = self.geo.bytes_per_clus / DIR_ENTRY_SIZE;
        let clus = *chain
            .get(slot / entries_per_clus)
            .ok_or(FsError::Corrupted)?;
        let off = (slot % entries_per_clus) * DIR_ENTRY_SIZE;
        self.write_cluster_slice(clus, off, entry)
    }

    fn node(&self, ino: u64) -> Result<&FatNode, FsError> {
        self.nodes.get(&ino).ok_or(FsError::NotFound)
    }

    fn scan_dir(&mut self, dir_ino: u64) -> Result<Vec<ScannedEntry>, FsError> {
        let dir = self.node(dir_ino)?.clone();
        if dir.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        let chain = self.collect_dir_chain(dir.first_cluster)?;
        let sec_per_clus = self.geo.sec_per_clus as usize;
        let entries_per_sec = BLOCK_SIZE / DIR_ENTRY_SIZE;

        let mut out = Vec::new();
        let mut lfn_parts: Vec<(u8, u8, [u16; LFN_CHARS_PER_ENTRY], usize)> = Vec::new();
        let mut sec_buf = [0u8; BLOCK_SIZE];

        'scan: for (clus_idx, &clus) in chain.iter().enumerate() {
            let base = self.geo.cluster_first_sector(clus);
            for sec_off in 0..sec_per_clus {
                self.read_sector(base + sec_off as u64, &mut sec_buf)?;
                for ent_idx in 0..entries_per_sec {
                    let slot = (clus_idx * sec_per_clus + sec_off) * entries_per_sec + ent_idx;
                    let start_off = ent_idx * DIR_ENTRY_SIZE;
                    let mut buf = [0u8; DIR_ENTRY_SIZE];
                    buf.copy_from_slice(&sec_buf[start_off..start_off + DIR_ENTRY_SIZE]);

                    let first = buf[0];
                    if first == 0x00 {
                        break 'scan;
                    }
                    if first == 0xE5 {
                        lfn_parts.clear();
                        continue;
                    }
                    let attr = buf[11];
                    if (attr & ATTR_LONG_NAME_MASK) == ATTR_LONG_NAME {
                        let seq = first & 0x1F;
                        let is_last = (first & 0x40) != 0;
                        if seq == 0 || seq > 20 || buf[12] != 0 || (buf[26] != 0 || buf[27] != 0) {
                            lfn_parts.clear();
                            continue;
                        }
                        if is_last {
                            lfn_parts.clear();
                        }
                        let chars = decode_lfn_chars(&buf);
                        lfn_parts.push((seq, buf[13], chars, slot));
                        continue;
                    }
                    if (attr & ATTR_VOLUME_ID) != 0 {
                        lfn_parts.clear();
                        continue;
                    }

                    let mut sfn_raw = [0u8; 11];
                    sfn_raw.copy_from_slice(&buf[0..11]);
                    let short_name = decode_sfn(&sfn_raw, buf[12]);
                    let checksum = sfn_checksum(&sfn_raw);
                    let (name, span_start) = if let Some(lfn) = assemble_lfn(&lfn_parts, checksum) {
                        let start = lfn_parts.iter().map(|p| p.3).min().unwrap_or(slot);
                        (lfn, start)
                    } else {
                        (short_name.clone(), slot)
                    };
                    lfn_parts.clear();

                    if name == "." || name == ".." {
                        continue;
                    }

                    let kind = if (attr & ATTR_DIRECTORY) != 0 {
                        NodeKind::Directory
                    } else {
                        NodeKind::RegularFile
                    };
                    let fst_clus = (u32::from(u16::from_le_bytes([buf[20], buf[21]])) << 16)
                        | u32::from(u16::from_le_bytes([buf[26], buf[27]]));
                    let size = if kind == NodeKind::Directory {
                        0
                    } else {
                        u64::from(u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]))
                    };
                    let ctime = dos_to_unix(
                        u16::from_le_bytes([buf[16], buf[17]]),
                        u16::from_le_bytes([buf[14], buf[15]]),
                    );
                    let atime = dos_to_unix(u16::from_le_bytes([buf[18], buf[19]]), 0);
                    let mtime = dos_to_unix(
                        u16::from_le_bytes([buf[24], buf[25]]),
                        u16::from_le_bytes([buf[22], buf[23]]),
                    );
                    let ro = (attr & ATTR_READ_ONLY) != 0;
                    let mode = match (kind, ro) {
                        (NodeKind::Directory, _) => 0o040755,
                        (_, true) => 0o100444,
                        (_, false) => 0o100644,
                    };

                    let ino = if let Some(&existing) = self.slot_to_ino.get(&(dir_ino, slot)) {
                        existing
                    } else {
                        let id = self.next_ino;
                        self.next_ino += 1;
                        self.slot_to_ino.insert((dir_ino, slot), id);
                        self.nodes.insert(
                            id,
                            FatNode {
                                ino: id,
                                kind,
                                attr,
                                first_cluster: fst_clus,
                                size,
                                mode,
                                atime,
                                mtime,
                                ctime,
                                parent_ino: dir_ino,
                                sfn_slot: Some(slot),
                                slot_span: Some((span_start, slot)),
                                sfn_raw,
                                unlinked: false,
                            },
                        );
                        id
                    };

                    out.push(ScannedEntry {
                        ino,
                        kind,
                        name,
                        short_name,
                        sfn_raw,
                    });
                }
            }
        }
        Ok(out)
    }

    pub fn stat(&self, ino: u64) -> Result<Fat32Stat, FsError> {
        Ok(self.node(ino)?.to_stat(self.geo.bytes_per_clus))
    }

    pub fn lookup(&mut self, parent: u64, name: &str) -> Result<Option<Fat32Stat>, FsError> {
        let parent_node = self.node(parent)?.clone();
        if parent_node.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        if name == "." {
            return Ok(Some(parent_node.to_stat(self.geo.bytes_per_clus)));
        }
        if name == ".." {
            return Ok(Some(self.stat(parent_node.parent_ino)?));
        }
        let entries = self.scan_dir(parent)?;
        for entry in entries {
            if entry.matches(name) {
                return Ok(Some(self.stat(entry.ino)?));
            }
        }
        Ok(None)
    }

    pub fn read_dir(&mut self, dir_ino: u64) -> Result<Vec<Fat32DirEntry>, FsError> {
        let dir_node = self.node(dir_ino)?.clone();
        if dir_node.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        let mut out = vec![
            Fat32DirEntry {
                ino: dir_ino,
                kind: NodeKind::Directory,
                name: ".".to_string(),
            },
            Fat32DirEntry {
                ino: dir_node.parent_ino,
                kind: NodeKind::Directory,
                name: "..".to_string(),
            },
        ];
        for entry in self.scan_dir(dir_ino)? {
            out.push(Fat32DirEntry {
                ino: entry.ino,
                kind: entry.kind,
                name: entry.name,
            });
        }
        Ok(out)
    }

    pub fn read_at(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let node = self.node(ino)?.clone();
        if node.kind == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        if buf.is_empty() || offset >= node.size {
            return Ok(0);
        }
        let to_read = (node.size - offset).min(buf.len() as u64) as usize;
        if to_read == 0 {
            return Ok(0);
        }
        let chain = self.collect_chain(node.first_cluster)?;
        let clus_bytes = self.geo.bytes_per_clus;
        if (chain.len() as u64) * (clus_bytes as u64) < offset + to_read as u64 {
            return Err(FsError::Corrupted);
        }
        let mut done = 0;
        while done < to_read {
            let pos = offset as usize + done;
            let clus = chain[pos / clus_bytes];
            let clus_off = pos % clus_bytes;
            let take = (clus_bytes - clus_off).min(to_read - done);
            self.read_cluster_slice(clus, clus_off, &mut buf[done..done + take])?;
            done += take;
        }
        Ok(to_read)
    }

    pub fn write_at(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let node = self.node(ino)?.clone();
        if node.kind == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(FsError::FileTooLarge)?;
        if end > u64::from(u32::MAX) {
            return Err(FsError::FileTooLarge);
        }

        let mut chain = self.collect_chain(node.first_cluster)?;
        let clus_bytes = self.geo.bytes_per_clus;
        let clus_bytes_u64 = clus_bytes as u64;
        let old_size = node.size;
        let old_len = chain.len();
        let expected_old_len = if old_size == 0 {
            0
        } else {
            old_size.div_ceil(clus_bytes_u64) as usize
        };
        if old_len < expected_old_len {
            return Err(FsError::Corrupted);
        }

        if end > old_size {
            let needed = end.div_ceil(clus_bytes_u64) as usize;
            if offset > old_size {
                self.zero_existing_gap(&chain, old_size, offset)?;
            }
            if needed > old_len {
                let extra = self.alloc_clusters(needed - old_len)?;
                if let Some(&last) = chain.last()
                    && let Err(err) = self.write_fat_entry(last, extra[0])
                {
                    for &c in &extra {
                        let _ = self.write_fat_entry(c, 0);
                        self.free_clusters = self.free_clusters.saturating_add(1);
                    }
                    return Err(err);
                }
                chain.extend_from_slice(&extra);
            }
        }

        if (chain.len() as u64) * clus_bytes_u64 < end {
            return Err(FsError::Corrupted);
        }

        let mut done = 0usize;
        let mut write_err = None;
        while done < data.len() {
            let pos = offset as usize + done;
            let clus = chain[pos / clus_bytes];
            let clus_off = pos % clus_bytes;
            let put = (clus_bytes - clus_off).min(data.len() - done);
            let (wrote, err) =
                self.write_cluster_slice_partial(clus, clus_off, &data[done..done + put]);
            done += wrote;
            if let Some(e) = err {
                write_err = Some(e);
                break;
            }
        }

        if done == 0 {
            self.truncate_chain_to_best_effort(&mut chain, old_len);
            return Err(write_err.unwrap_or(FsError::Io));
        }

        let committed_size = old_size.max(offset + done as u64);
        let committed_clusters = if committed_size == 0 {
            0
        } else {
            committed_size.div_ceil(clus_bytes_u64) as usize
        };
        let keep_len = old_len.max(committed_clusters);
        if chain.len() > keep_len {
            self.truncate_chain_to_best_effort(&mut chain, keep_len);
        }

        let now = self.now_sec();
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.first_cluster = chain.first().copied().unwrap_or(0);
            n.size = committed_size;
            n.mtime = now;
            n.atime = now;
        }
        if let Err(sync_err) = self.sync_node_dirent(ino) {
            self.truncate_chain_to_best_effort(&mut chain, old_len);
            if let Some(n) = self.nodes.get_mut(&ino) {
                n.first_cluster = node.first_cluster;
                n.size = old_size;
                n.mtime = node.mtime;
                n.atime = node.atime;
            }
            return Err(sync_err);
        }
        Ok(done)
    }

    pub fn truncate(&mut self, ino: u64, size: u64) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let node = self.node(ino)?.clone();
        if node.kind == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        if size > u64::from(u32::MAX) {
            return Err(FsError::FileTooLarge);
        }
        let clus_bytes = self.geo.bytes_per_clus;
        let clus_bytes_u64 = clus_bytes as u64;
        let old_size = node.size;
        let expected_old_len = if old_size == 0 {
            0
        } else {
            old_size.div_ceil(clus_bytes_u64) as usize
        };
        let needed = if size == 0 {
            0
        } else {
            size.div_ceil(clus_bytes_u64) as usize
        };
        let mut chain = self.collect_chain(node.first_cluster)?;
        let old_len = chain.len();
        if old_len < expected_old_len {
            return Err(FsError::Corrupted);
        }

        let now = self.now_sec();
        if size == old_size {
            if let Some(n) = self.nodes.get_mut(&ino) {
                n.mtime = now;
            }
            if let Err(err) = self.sync_node_dirent(ino) {
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.mtime = node.mtime;
                }
                return Err(err);
            }
            return Ok(());
        }

        if size > old_size {
            self.zero_existing_gap(&chain, old_size, size)?;
            if needed > old_len {
                let extra = self.alloc_clusters(needed - old_len)?;
                if let Some(&last) = chain.last()
                    && let Err(err) = self.write_fat_entry(last, extra[0])
                {
                    for &c in &extra {
                        let _ = self.write_fat_entry(c, 0);
                        self.free_clusters = self.free_clusters.saturating_add(1);
                    }
                    return Err(err);
                }
                chain.extend_from_slice(&extra);
            }
            if let Some(n) = self.nodes.get_mut(&ino) {
                n.first_cluster = chain.first().copied().unwrap_or(0);
                n.size = size;
                n.mtime = now;
            }
            if let Err(err) = self.sync_node_dirent(ino) {
                self.truncate_chain_to_best_effort(&mut chain, old_len);
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.first_cluster = node.first_cluster;
                    n.size = old_size;
                    n.mtime = node.mtime;
                }
                return Err(err);
            }
            return Ok(());
        }

        // 缩容顺序：先更新并落盘目录项，再清零新尾簇余部并释放多余尾簇，避免目录项与 FAT 表不一致引发交叉链接。
        let new_first = if needed == 0 {
            0
        } else {
            chain.first().copied().unwrap_or(0)
        };
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.first_cluster = new_first;
            n.size = size;
            n.mtime = now;
        }
        if let Err(err) = self.sync_node_dirent(ino) {
            if let Some(n) = self.nodes.get_mut(&ino) {
                n.first_cluster = node.first_cluster;
                n.size = old_size;
                n.mtime = node.mtime;
            }
            return Err(err);
        }

        if needed > 0 {
            let rem = (size % clus_bytes_u64) as usize;
            if rem != 0 {
                self.zero_cluster_range(chain[needed - 1], rem, clus_bytes - rem)?;
            }
        }
        if needed < old_len {
            if needed == 0 {
                self.free_chain(node.first_cluster)?;
            } else {
                self.write_fat_entry(chain[needed - 1], FAT_EOC_VALUE)?;
                self.free_chain(chain[needed])?;
            }
        }
        Ok(())
    }

    fn sync_node_dirent(&mut self, ino: u64) -> Result<(), FsError> {
        let node = self.node(ino)?.clone();
        if node.unlinked {
            return Ok(());
        }
        let Some(slot) = node.sfn_slot else {
            return Ok(());
        };
        let parent_clus = self.node(node.parent_ino)?.first_cluster;
        let chain = self.collect_dir_chain(parent_clus)?;
        let mut entry = self.read_dir_slot(&chain, slot)?;
        entry[20..22].copy_from_slice(&((node.first_cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(node.first_cluster as u16).to_le_bytes());
        let sz = if node.kind == NodeKind::Directory {
            0u32
        } else {
            node.size as u32
        };
        entry[28..32].copy_from_slice(&sz.to_le_bytes());
        let (acc_d, _) = unix_to_dos(node.atime);
        let (mod_d, mod_t) = unix_to_dos(node.mtime);
        let (crt_d, crt_t) = unix_to_dos(node.ctime);
        entry[14..16].copy_from_slice(&crt_t.to_le_bytes());
        entry[16..18].copy_from_slice(&crt_d.to_le_bytes());
        entry[18..20].copy_from_slice(&acc_d.to_le_bytes());
        entry[22..24].copy_from_slice(&mod_t.to_le_bytes());
        entry[24..26].copy_from_slice(&mod_d.to_le_bytes());
        self.write_dir_slot(&chain, slot, &entry)
    }

    pub fn set_times(&mut self, ino: u64, times: [FileTime; 2]) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let now = self.now_sec();
        let new_atime = match times[0] {
            FileTime::Set(t) => Some(u32::try_from(t).map_err(|_| FsError::Overflow)?),
            FileTime::Now => Some(now),
            FileTime::Omit => None,
        };
        let new_mtime = match times[1] {
            FileTime::Set(t) => Some(u32::try_from(t).map_err(|_| FsError::Overflow)?),
            FileTime::Now => Some(now),
            FileTime::Omit => None,
        };
        let (old_atime, old_mtime) = {
            let node = self.nodes.get_mut(&ino).ok_or(FsError::NotFound)?;
            let prev = (node.atime, node.mtime);
            if let Some(t) = new_atime {
                node.atime = t;
            }
            if let Some(t) = new_mtime {
                node.mtime = t;
            }
            prev
        };
        if let Err(err) = self.sync_node_dirent(ino) {
            if let Some(node) = self.nodes.get_mut(&ino) {
                node.atime = old_atime;
                node.mtime = old_mtime;
            }
            return Err(err);
        }
        Ok(())
    }

    fn alloc_dir_slots(
        &mut self,
        dir_ino: u64,
        needed_slots: usize,
    ) -> Result<(Vec<u32>, usize), FsError> {
        let dir_clus = self.node(dir_ino)?.first_cluster;
        let mut chain = self.collect_dir_chain(dir_clus)?;
        let entries_per_clus = self.geo.bytes_per_clus / DIR_ENTRY_SIZE;
        let sec_per_clus = self.geo.sec_per_clus as usize;
        let entries_per_sec = BLOCK_SIZE / DIR_ENTRY_SIZE;
        let mut sec_buf = [0u8; BLOCK_SIZE];
        let mut run_start = None;
        let mut run_len = 0usize;
        let total = chain.len() * entries_per_clus;
        'scan: for (clus_idx, &clus) in chain.iter().enumerate() {
            let base = self.geo.cluster_first_sector(clus);
            for sec_off in 0..sec_per_clus {
                self.read_sector(base + sec_off as u64, &mut sec_buf)?;
                for ent_idx in 0..entries_per_sec {
                    let slot = (clus_idx * sec_per_clus + sec_off) * entries_per_sec + ent_idx;
                    let first = sec_buf[ent_idx * DIR_ENTRY_SIZE];
                    if first == 0x00 {
                        let start = run_start.unwrap_or(slot);
                        let tail_avail = total - slot;
                        if run_len + tail_avail >= needed_slots {
                            if start + needed_slots < total {
                                self.write_dir_slot(
                                    &chain,
                                    start + needed_slots,
                                    &[0u8; DIR_ENTRY_SIZE],
                                )?;
                            }
                            return Ok((chain, start));
                        }
                        run_len += tail_avail;
                        break 'scan;
                    } else if first == 0xE5 {
                        if run_start.is_none() {
                            run_start = Some(slot);
                        }
                        run_len += 1;
                        if run_len == needed_slots {
                            return Ok((chain, run_start.unwrap()));
                        }
                    } else {
                        run_start = None;
                        run_len = 0;
                    }
                }
            }
        }
        let extra_clus = needed_slots.div_ceil(entries_per_clus);
        let new_clusters = self.alloc_clusters(extra_clus)?;
        let Some(&last) = chain.last() else {
            for &c in &new_clusters {
                let _ = self.write_fat_entry(c, 0);
                self.free_clusters = self.free_clusters.saturating_add(1);
            }
            return Err(FsError::Corrupted);
        };
        if let Err(err) = self.write_fat_entry(last, new_clusters[0]) {
            for &c in &new_clusters {
                let _ = self.write_fat_entry(c, 0);
                self.free_clusters = self.free_clusters.saturating_add(1);
            }
            return Err(err);
        }
        let start_slot = total.saturating_sub(run_len);
        chain.extend_from_slice(&new_clusters);
        Ok((chain, start_slot))
    }

    fn write_dir_entries(
        &mut self,
        dir_ino: u64,
        name: &str,
        attr: u8,
        first_cluster: u32,
        size: u32,
        timestamps: (u32, u32, u32),
    ) -> Result<(usize, usize, [u8; 11]), FsError> {
        validate_name(name)?;
        let existing = self.scan_dir(dir_ino)?;
        if existing.iter().any(|e| e.matches(name)) {
            return Err(FsError::AlreadyExists);
        }
        let used_sfns: BTreeSet<[u8; 11]> = existing.iter().map(|e| e.sfn_raw).collect();
        let (sfn_raw, ntres, needs_lfn) = generate_sfn(name, &used_sfns, &existing);
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let lfn_count = if needs_lfn {
            utf16.len().div_ceil(LFN_CHARS_PER_ENTRY)
        } else {
            0
        };
        let total_slots = lfn_count + 1;
        let (chain, start_slot) = self.alloc_dir_slots(dir_ino, total_slots)?;

        let checksum = sfn_checksum(&sfn_raw);
        for i in 0..lfn_count {
            let ord = (lfn_count - i) as u8;
            let is_last = i == 0;
            let chunk_start = (ord as usize - 1) * LFN_CHARS_PER_ENTRY;
            let entry = encode_lfn_entry(ord, is_last, checksum, &utf16[chunk_start..]);
            self.write_dir_slot(&chain, start_slot + i, &entry)?;
        }

        let sfn_slot = start_slot + lfn_count;
        let mut sfn = [0u8; DIR_ENTRY_SIZE];
        sfn[0..11].copy_from_slice(&sfn_raw);
        sfn[11] = attr;
        sfn[12] = ntres;
        let (crt_d, crt_t) = unix_to_dos(timestamps.2);
        let (acc_d, _) = unix_to_dos(timestamps.0);
        let (mod_d, mod_t) = unix_to_dos(timestamps.1);
        sfn[14..16].copy_from_slice(&crt_t.to_le_bytes());
        sfn[16..18].copy_from_slice(&crt_d.to_le_bytes());
        sfn[18..20].copy_from_slice(&acc_d.to_le_bytes());
        sfn[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        sfn[22..24].copy_from_slice(&mod_t.to_le_bytes());
        sfn[24..26].copy_from_slice(&mod_d.to_le_bytes());
        sfn[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
        sfn[28..32].copy_from_slice(&size.to_le_bytes());
        self.write_dir_slot(&chain, sfn_slot, &sfn)?;

        Ok((start_slot, sfn_slot, sfn_raw))
    }

    fn clear_dir_span(&mut self, dir_ino: u64, span: (usize, usize)) -> Result<(), FsError> {
        let dir_clus = self.node(dir_ino)?.first_cluster;
        let chain = self.collect_dir_chain(dir_clus)?;
        for slot in span.0..=span.1 {
            let mut entry = self.read_dir_slot(&chain, slot)?;
            entry[0] = 0xE5;
            self.write_dir_slot(&chain, slot, &entry)?;
        }
        Ok(())
    }

    pub fn create_file(
        &mut self,
        parent: u64,
        name: &str,
        _mode: u16,
    ) -> Result<Fat32Stat, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        if self.node(parent)?.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        let now = self.now_sec();
        let (start_slot, sfn_slot, sfn_raw) =
            self.write_dir_entries(parent, name, ATTR_ARCHIVE, 0, 0, (now, now, now))?;
        let ino = self.next_ino;
        self.next_ino += 1;
        self.slot_to_ino.insert((parent, sfn_slot), ino);
        let node = FatNode {
            ino,
            kind: NodeKind::RegularFile,
            attr: ATTR_ARCHIVE,
            first_cluster: 0,
            size: 0,
            mode: 0o100644,
            atime: now,
            mtime: now,
            ctime: now,
            parent_ino: parent,
            sfn_slot: Some(sfn_slot),
            slot_span: Some((start_slot, sfn_slot)),
            sfn_raw,
            unlinked: false,
        };
        self.nodes.insert(ino, node.clone());
        Ok(node.to_stat(self.geo.bytes_per_clus))
    }

    pub fn create_dir(
        &mut self,
        parent: u64,
        name: &str,
        _mode: u16,
    ) -> Result<Fat32Stat, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let parent_clus = {
            let p = self.node(parent)?;
            if p.kind != NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }
            if parent == ROOT_INO {
                0
            } else {
                p.first_cluster
            }
        };
        let now = self.now_sec();
        let new_clus = self.alloc_clusters(1)?[0];
        if let Err(err) = self.write_dot_entries(new_clus, new_clus, parent_clus, now) {
            let _ = self.free_chain(new_clus);
            return Err(err);
        }
        let (start_slot, sfn_slot, sfn_raw) = match self.write_dir_entries(
            parent,
            name,
            ATTR_DIRECTORY,
            new_clus,
            0,
            (now, now, now),
        ) {
            Ok(res) => res,
            Err(err) => {
                let _ = self.free_chain(new_clus);
                return Err(err);
            }
        };
        let ino = self.next_ino;
        self.next_ino += 1;
        self.slot_to_ino.insert((parent, sfn_slot), ino);
        let node = FatNode {
            ino,
            kind: NodeKind::Directory,
            attr: ATTR_DIRECTORY,
            first_cluster: new_clus,
            size: 0,
            mode: 0o040755,
            atime: now,
            mtime: now,
            ctime: now,
            parent_ino: parent,
            sfn_slot: Some(sfn_slot),
            slot_span: Some((start_slot, sfn_slot)),
            sfn_raw,
            unlinked: false,
        };
        self.nodes.insert(ino, node.clone());
        Ok(node.to_stat(self.geo.bytes_per_clus))
    }

    fn write_dot_entries(
        &mut self,
        dir_clus: u32,
        self_clus: u32,
        parent_clus: u32,
        now: u32,
    ) -> Result<(), FsError> {
        let (d, t) = unix_to_dos(now);
        let mut dot = [0u8; DIR_ENTRY_SIZE];
        dot[0..11].copy_from_slice(b".          ");
        dot[11] = ATTR_DIRECTORY;
        dot[14..16].copy_from_slice(&t.to_le_bytes());
        dot[16..18].copy_from_slice(&d.to_le_bytes());
        dot[18..20].copy_from_slice(&d.to_le_bytes());
        dot[20..22].copy_from_slice(&((self_clus >> 16) as u16).to_le_bytes());
        dot[22..24].copy_from_slice(&t.to_le_bytes());
        dot[24..26].copy_from_slice(&d.to_le_bytes());
        dot[26..28].copy_from_slice(&(self_clus as u16).to_le_bytes());
        self.write_cluster_slice(dir_clus, 0, &dot)?;

        let mut dotdot = dot;
        dotdot[0..11].copy_from_slice(b"..         ");
        dotdot[20..22].copy_from_slice(&((parent_clus >> 16) as u16).to_le_bytes());
        dotdot[26..28].copy_from_slice(&(parent_clus as u16).to_le_bytes());
        self.write_cluster_slice(dir_clus, DIR_ENTRY_SIZE, &dotdot)
    }

    pub fn unlink(&mut self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let target = self.lookup(parent, name)?.ok_or(FsError::NotFound)?;
        if target.kind == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        let node = self.node(target.ino)?.clone();
        if let Some(span) = node.slot_span {
            self.clear_dir_span(parent, span)?;
        }
        if let Some(slot) = node.sfn_slot {
            self.slot_to_ino.remove(&(parent, slot));
        }
        if let Some(n) = self.nodes.get_mut(&target.ino) {
            n.unlinked = true;
            n.sfn_slot = None;
            n.slot_span = None;
        }
        Ok((target.ino, true))
    }

    pub fn rmdir(&mut self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let target = self.lookup(parent, name)?.ok_or(FsError::NotFound)?;
        if target.ino == ROOT_INO {
            return Err(FsError::Busy);
        }
        if target.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        if !self.scan_dir(target.ino)?.is_empty() {
            return Err(FsError::NotEmpty);
        }
        let node = self.node(target.ino)?.clone();
        if let Some(span) = node.slot_span {
            self.clear_dir_span(parent, span)?;
        }
        if let Some(slot) = node.sfn_slot {
            self.slot_to_ino.remove(&(parent, slot));
        }
        if let Some(n) = self.nodes.get_mut(&target.ino) {
            n.unlinked = true;
            n.sfn_slot = None;
            n.slot_span = None;
        }
        Ok((target.ino, true))
    }

    pub fn reap_unlinked(&mut self, ino: u64) -> Result<(), FsError> {
        let Some(node) = self.nodes.get(&ino).cloned() else {
            return Ok(());
        };
        if !node.unlinked {
            return Ok(());
        }
        self.free_chain(node.first_cluster)?;
        self.nodes.remove(&ino);
        Ok(())
    }

    pub fn rename(
        &mut self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(old_name)?;
        validate_name(new_name)?;
        let src_stat = self
            .lookup(old_parent, old_name)?
            .ok_or(FsError::NotFound)?;
        let dst_stat = self.lookup(new_parent, new_name)?;

        if let Some(dst) = dst_stat
            && dst.ino == src_stat.ino
        {
            if old_parent == new_parent && old_name == new_name {
                return Ok(None);
            }
            // 同 inode 仅改大小写：新分配目录项后清理旧目录项，绝不回收自身 inode。
            let src_node = self.node(src_stat.ino)?.clone();
            let attr = src_node.attr;
            let ignore: &[u64] = if old_parent == new_parent {
                &[src_stat.ino]
            } else {
                &[]
            };
            let (new_start, new_sfn_slot, new_sfn_raw) = self.write_dir_entries_raw_allow_dup(
                new_parent,
                new_name,
                attr,
                src_node.first_cluster,
                src_node.size as u32,
                (src_node.atime, src_node.mtime, src_node.ctime),
                ignore,
            )?;
            if let Some(span) = src_node.slot_span {
                self.clear_dir_span(old_parent, span)?;
            }
            if let Some(slot) = src_node.sfn_slot {
                self.slot_to_ino.remove(&(old_parent, slot));
            }
            self.slot_to_ino
                .insert((new_parent, new_sfn_slot), src_stat.ino);
            if let Some(n) = self.nodes.get_mut(&src_stat.ino) {
                n.sfn_slot = Some(new_sfn_slot);
                n.slot_span = Some((new_start, new_sfn_slot));
                n.sfn_raw = new_sfn_raw;
            }
            return Ok(None);
        }

        if src_stat.kind == NodeKind::Directory {
            let mut cur = new_parent;
            loop {
                if cur == src_stat.ino {
                    return Err(FsError::InvalidInput);
                }
                if cur == ROOT_INO {
                    break;
                }
                cur = self.node(cur)?.parent_ino;
            }
            if let Some(dst) = dst_stat {
                if dst.kind != NodeKind::Directory {
                    return Err(FsError::NotADirectory);
                }
                if !self.scan_dir(dst.ino)?.is_empty() {
                    return Err(FsError::NotEmpty);
                }
            }
        } else if let Some(dst) = dst_stat
            && dst.kind == NodeKind::Directory
        {
            return Err(FsError::IsADirectory);
        }

        let src_node = self.node(src_stat.ino)?.clone();
        if src_node.kind == NodeKind::Directory {
            self.validate_dir_cluster(src_node.first_cluster)?;
            if new_parent != old_parent && new_parent != ROOT_INO {
                self.validate_dir_cluster(self.node(new_parent)?.first_cluster)?;
            }
        }
        let attr = src_node.attr;
        let mut ignore = Vec::new();
        if old_parent == new_parent {
            ignore.push(src_stat.ino);
        }
        if let Some(dst) = dst_stat {
            ignore.push(dst.ino);
        }
        let (new_start, new_sfn_slot, new_sfn_raw) = self.write_dir_entries_raw_allow_dup(
            new_parent,
            new_name,
            attr,
            src_node.first_cluster,
            src_node.size as u32,
            (src_node.atime, src_node.mtime, src_node.ctime),
            &ignore,
        )?;

        if let Some(dst) = dst_stat {
            let dst_node = self.node(dst.ino)?.clone();
            if let Some(span) = dst_node.slot_span {
                self.clear_dir_span(new_parent, span)?;
            }
            if let Some(slot) = dst_node.sfn_slot {
                self.slot_to_ino.remove(&(new_parent, slot));
            }
            if let Some(n) = self.nodes.get_mut(&dst.ino) {
                n.unlinked = true;
                n.sfn_slot = None;
                n.slot_span = None;
            }
        }

        if let Some(span) = src_node.slot_span {
            self.clear_dir_span(old_parent, span)?;
        }
        if let Some(slot) = src_node.sfn_slot {
            self.slot_to_ino.remove(&(old_parent, slot));
        }
        self.slot_to_ino
            .insert((new_parent, new_sfn_slot), src_stat.ino);
        if let Some(n) = self.nodes.get_mut(&src_stat.ino) {
            n.parent_ino = new_parent;
            n.sfn_slot = Some(new_sfn_slot);
            n.slot_span = Some((new_start, new_sfn_slot));
            n.sfn_raw = new_sfn_raw;
        }
        if src_node.kind == NodeKind::Directory && new_parent != old_parent {
            let new_parent_clus = if new_parent == ROOT_INO {
                0
            } else {
                self.node(new_parent)?.first_cluster
            };
            self.update_dotdot_cluster(src_node.first_cluster, new_parent_clus)?;
        }
        Ok(dst_stat.map(|d| (d.ino, true)))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_dir_entries_raw_allow_dup(
        &mut self,
        dir_ino: u64,
        name: &str,
        attr: u8,
        first_cluster: u32,
        size: u32,
        timestamps: (u32, u32, u32),
        ignore_inos: &[u64],
    ) -> Result<(usize, usize, [u8; 11]), FsError> {
        let existing: Vec<ScannedEntry> = self
            .scan_dir(dir_ino)?
            .into_iter()
            .filter(|e| !ignore_inos.contains(&e.ino))
            .collect();
        let used_sfns: BTreeSet<[u8; 11]> = existing.iter().map(|e| e.sfn_raw).collect();
        let (sfn_raw, ntres, needs_lfn) = generate_sfn(name, &used_sfns, &existing);
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let lfn_count = if needs_lfn {
            utf16.len().div_ceil(LFN_CHARS_PER_ENTRY)
        } else {
            0
        };
        let total_slots = lfn_count + 1;
        let (chain, start_slot) = self.alloc_dir_slots(dir_ino, total_slots)?;
        let checksum = sfn_checksum(&sfn_raw);
        for i in 0..lfn_count {
            let ord = (lfn_count - i) as u8;
            let is_last = i == 0;
            let chunk_start = (ord as usize - 1) * LFN_CHARS_PER_ENTRY;
            let entry = encode_lfn_entry(ord, is_last, checksum, &utf16[chunk_start..]);
            self.write_dir_slot(&chain, start_slot + i, &entry)?;
        }
        let sfn_slot = start_slot + lfn_count;
        let mut sfn = [0u8; DIR_ENTRY_SIZE];
        sfn[0..11].copy_from_slice(&sfn_raw);
        sfn[11] = attr;
        sfn[12] = ntres;
        let (crt_d, crt_t) = unix_to_dos(timestamps.2);
        let (acc_d, _) = unix_to_dos(timestamps.0);
        let (mod_d, mod_t) = unix_to_dos(timestamps.1);
        sfn[14..16].copy_from_slice(&crt_t.to_le_bytes());
        sfn[16..18].copy_from_slice(&crt_d.to_le_bytes());
        sfn[18..20].copy_from_slice(&acc_d.to_le_bytes());
        sfn[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        sfn[22..24].copy_from_slice(&mod_t.to_le_bytes());
        sfn[24..26].copy_from_slice(&mod_d.to_le_bytes());
        sfn[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
        sfn[28..32].copy_from_slice(&size.to_le_bytes());
        self.write_dir_slot(&chain, sfn_slot, &sfn)?;
        Ok((start_slot, sfn_slot, sfn_raw))
    }

    fn update_dotdot_cluster(
        &mut self,
        dir_clus: u32,
        new_parent_clus: u32,
    ) -> Result<(), FsError> {
        self.validate_dir_cluster(dir_clus)?;
        if new_parent_clus != 0 {
            self.validate_dir_cluster(new_parent_clus)?;
        }
        let mut dotdot = [0u8; DIR_ENTRY_SIZE];
        self.read_cluster_slice(dir_clus, DIR_ENTRY_SIZE, &mut dotdot)?;
        if &dotdot[0..11] == b"..         " {
            dotdot[20..22].copy_from_slice(&((new_parent_clus >> 16) as u16).to_le_bytes());
            dotdot[26..28].copy_from_slice(&(new_parent_clus as u16).to_le_bytes());
            self.write_cluster_slice(dir_clus, DIR_ENTRY_SIZE, &dotdot)?;
        }
        Ok(())
    }

    fn update_fsinfo(&mut self) -> Result<(), FsError> {
        let sec = self.geo.fs_info_sector;
        if sec == 0 || sec >= self.geo.rsvd_sec_cnt {
            return Ok(());
        }
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_sector(u64::from(sec), &mut buf)?;
        if u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) != 0x4161_5252
            || u32::from_le_bytes([buf[484], buf[485], buf[486], buf[487]]) != 0x6141_7272
            || u32::from_le_bytes([buf[508], buf[509], buf[510], buf[511]]) != 0xAA55_0000
        {
            return Ok(());
        }
        buf[488..492].copy_from_slice(&self.free_clusters.to_le_bytes());
        buf[492..496].copy_from_slice(&self.next_free_hint.to_le_bytes());
        self.write_sector(u64::from(sec), &buf)
    }

    pub fn sync(&mut self) -> Result<(), FsError> {
        if self.read_only {
            return Ok(());
        }
        self.update_fsinfo()?;
        match self.device.flush() {
            Ok(()) | Err(BlockError::Unsupported) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    pub fn unmount(&mut self) -> Result<(), FsError> {
        if !self.read_only {
            self.sync()?;
        }
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(FsError::InvalidInput);
    }
    if name.encode_utf16().count() > MAX_LFN_UTF16_LEN {
        return Err(FsError::NameTooLong);
    }
    Ok(())
}

fn names_match(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn sfn_checksum(sfn: &[u8; 11]) -> u8 {
    let mut sum = 0u8;
    for &b in sfn {
        sum = ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(b);
    }
    sum
}

fn decode_lfn_chars(entry: &[u8; DIR_ENTRY_SIZE]) -> [u16; LFN_CHARS_PER_ENTRY] {
    let mut out = [0u16; LFN_CHARS_PER_ENTRY];
    let offsets = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    for (i, &off) in offsets.iter().enumerate() {
        out[i] = u16::from_le_bytes([entry[off], entry[off + 1]]);
    }
    out
}

fn encode_lfn_entry(ord: u8, is_last: bool, checksum: u8, slice: &[u16]) -> [u8; DIR_ENTRY_SIZE] {
    let mut entry = [0u8; DIR_ENTRY_SIZE];
    entry[0] = if is_last { ord | 0x40 } else { ord };
    entry[11] = ATTR_LONG_NAME;
    entry[13] = checksum;
    let offsets = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    for (i, &off) in offsets.iter().enumerate() {
        let ch = if i < slice.len() {
            slice[i]
        } else if i == slice.len() {
            0x0000
        } else {
            0xFFFF
        };
        entry[off..off + 2].copy_from_slice(&ch.to_le_bytes());
    }
    entry
}

fn assemble_lfn(
    parts: &[(u8, u8, [u16; LFN_CHARS_PER_ENTRY], usize)],
    checksum: u8,
) -> Option<String> {
    if parts.is_empty() {
        return None;
    }
    let count = parts.len();
    let mut utf16 = Vec::with_capacity(count * LFN_CHARS_PER_ENTRY);
    for expected_ord in 1..=count {
        let found = parts
            .iter()
            .find(|(ord, csum, _, _)| usize::from(*ord) == expected_ord && *csum == checksum)?;
        for &ch in &found.2 {
            if ch == 0x0000 {
                return String::from_utf16(&utf16).ok();
            }
            if ch != 0xFFFF {
                utf16.push(ch);
            }
        }
    }
    String::from_utf16(&utf16).ok()
}

fn decode_sfn(sfn: &[u8; 11], ntres: u8) -> String {
    let mut base_bytes = [0u8; 8];
    base_bytes.copy_from_slice(&sfn[0..8]);
    if base_bytes[0] == 0x05 {
        base_bytes[0] = 0xE5;
    }
    let base_len = base_bytes
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    let ext_len = sfn[8..11]
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);

    let mut out = String::new();
    for &b in &base_bytes[..base_len] {
        let ch = if (ntres & 0x08) != 0 {
            (b as char).to_ascii_lowercase()
        } else {
            b as char
        };
        out.push(ch);
    }
    if ext_len > 0 {
        out.push('.');
        for &b in &sfn[8..8 + ext_len] {
            let ch = if (ntres & 0x10) != 0 {
                (b as char).to_ascii_lowercase()
            } else {
                b as char
            };
            out.push(ch);
        }
    }
    out
}

fn is_valid_sfn_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'$' | b'%'
                | b'\''
                | b'-'
                | b'_'
                | b'@'
                | b'~'
                | b'`'
                | b'!'
                | b'('
                | b')'
                | b'{'
                | b'}'
                | b'^'
                | b'#'
                | b'&'
        )
}

fn generate_sfn(
    name: &str,
    used: &BTreeSet<[u8; 11]>,
    existing: &[ScannedEntry],
) -> ([u8; 11], u8, bool) {
    // 尝试无损 8.3。
    if name.is_ascii() && !name.starts_with('.') && !name.ends_with('.') && !name.contains(' ') {
        let mut parts = name.split('.');
        let base = parts.next().unwrap_or("");
        let ext = parts.next();
        if parts.next().is_none()
            && !base.is_empty()
            && base.len() <= 8
            && ext.is_none_or(|e| !e.is_empty() && e.len() <= 3)
            && base.bytes().all(is_valid_sfn_char)
            && ext.is_none_or(|e| e.bytes().all(is_valid_sfn_char))
        {
            let mut sfn = [b' '; 11];
            for (i, b) in base.bytes().enumerate() {
                sfn[i] = b.to_ascii_uppercase();
            }
            if let Some(ext) = ext {
                for (i, b) in ext.bytes().enumerate() {
                    sfn[8 + i] = b.to_ascii_uppercase();
                }
            }
            let same_case_base = base.bytes().all(|b| !b.is_ascii_lowercase())
                || base.bytes().all(|b| !b.is_ascii_uppercase());
            let same_case_ext = ext.is_none_or(|e| {
                e.bytes().all(|b| !b.is_ascii_lowercase())
                    || e.bytes().all(|b| !b.is_ascii_uppercase())
            });
            if same_case_base && same_case_ext && !used.contains(&sfn) {
                let mut ntres = 0u8;
                if base.bytes().any(|b| b.is_ascii_lowercase()) {
                    ntres |= 0x08;
                }
                if ext.is_some_and(|e| e.bytes().any(|b| b.is_ascii_lowercase())) {
                    ntres |= 0x10;
                }
                return (sfn, ntres, false);
            }
        }
    }

    // 生成唯一的 `BASE~N.EXT` 短名并配合 LFN。
    let trimmed = name.trim_start_matches('.');
    let (raw_base, raw_ext) = match trimmed.rsplit_once('.') {
        Some((b, e)) if !b.is_empty() => (b, e),
        _ => (trimmed, ""),
    };
    let clean_base: Vec<u8> = raw_base
        .bytes()
        .filter(|&b| is_valid_sfn_char(b))
        .map(|b| b.to_ascii_uppercase())
        .collect();
    let clean_ext: Vec<u8> = raw_ext
        .bytes()
        .filter(|&b| is_valid_sfn_char(b))
        .map(|b| b.to_ascii_uppercase())
        .take(3)
        .collect();

    for n in 1..=999_999u32 {
        let mut sfn = [b' '; 11];
        let mut suffix_buf = [0u8; 8];
        let suffix_len = format_tilde_suffix(n, &mut suffix_buf);
        let prefix_len = (8 - suffix_len).min(clean_base.len());
        if prefix_len == 0 && clean_base.is_empty() {
            sfn[0] = b'F';
            sfn[1..1 + suffix_len].copy_from_slice(&suffix_buf[..suffix_len]);
        } else {
            sfn[..prefix_len].copy_from_slice(&clean_base[..prefix_len]);
            sfn[prefix_len..prefix_len + suffix_len].copy_from_slice(&suffix_buf[..suffix_len]);
        }
        for (i, &b) in clean_ext.iter().enumerate() {
            sfn[8 + i] = b;
        }
        if !used.contains(&sfn) {
            let candidate = decode_sfn(&sfn, 0);
            if !existing.iter().any(|e| names_match(&e.name, &candidate)) {
                return (sfn, 0, true);
            }
        }
    }
    (*b"FAT~1      ", 0, true)
}

fn format_tilde_suffix(mut n: u32, out: &mut [u8; 8]) -> usize {
    let mut digits = [0u8; 7];
    let mut len = 0;
    while n > 0 && len < digits.len() {
        digits[len] = b'0' + (n % 10) as u8;
        n /= 10;
        len += 1;
    }
    out[0] = b'~';
    for i in 0..len {
        out[1 + i] = digits[len - 1 - i];
    }
    1 + len
}

fn is_leap_year(y: u32) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

const UNIX_1980: u32 = 315_532_800;

fn unix_to_dos(unix: u32) -> (u16, u16) {
    let secs = unix.saturating_sub(UNIX_1980);
    let mut days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = (rem / 3600) as u16;
    let min = ((rem % 3600) / 60) as u16;
    let sec2 = ((rem % 60) / 2) as u16;
    let mut year = 1980u32;
    loop {
        let yd = if is_leap_year(year) { 366 } else { 365 };
        if days < yd || year >= 2107 {
            break;
        }
        days -= yd;
        year += 1;
    }
    let mut month = 1u32;
    while month < 12 {
        let md = days_in_month(year, month);
        if days < md {
            break;
        }
        days -= md;
        month += 1;
    }
    let day = (days + 1).min(31);
    let dos_date = (((year - 1980) as u16) << 9) | ((month as u16) << 5) | (day as u16);
    let dos_time = (hour << 11) | (min << 5) | sec2;
    (dos_date, dos_time)
}

fn dos_to_unix(date: u16, time: u16) -> u32 {
    if date == 0 {
        return 0;
    }
    let year = 1980 + u32::from((date >> 9) & 0x7F);
    let month = u32::from((date >> 5) & 0x0F).clamp(1, 12);
    let day = u32::from(date & 0x1F).clamp(1, 31);
    let mut days = 0u32;
    for y in 1980..year {
        days += if is_leap_year(y) { 366 } else { 365 };
    }
    for m in 1..month {
        days += days_in_month(year, m);
    }
    days += day - 1;
    let hour = u32::from((time >> 11) & 0x1F).min(23);
    let min = u32::from((time >> 5) & 0x3F).min(59);
    let sec = u32::from(time & 0x1F).min(29) * 2;
    let total = u64::from(UNIX_1980)
        + u64::from(days) * 86_400
        + u64::from(hour) * 3600
        + u64::from(min) * 60
        + u64::from(sec);
    total.min(u64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::SparseBlockDevice;

    struct FaultSparseDisk {
        inner: SparseBlockDevice,
        fail_io: bool,
        unsupported_flush: bool,
    }

    impl FaultSparseDisk {
        fn new(blocks: u64) -> Self {
            Self {
                inner: SparseBlockDevice::new(blocks, 8192),
                fail_io: false,
                unsupported_flush: false,
            }
        }
    }

    impl BlockDevice for FaultSparseDisk {
        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }
        fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            if self.fail_io {
                return Err(BlockError::Io);
            }
            self.inner.read_block(block, buffer)
        }
        fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
            if self.fail_io {
                return Err(BlockError::Io);
            }
            self.inner.write_block(block, buffer)
        }
        fn flush(&mut self) -> Result<(), BlockError> {
            if self.fail_io {
                return Err(BlockError::Io);
            }
            if self.unsupported_flush {
                return Err(BlockError::Unsupported);
            }
            self.inner.flush()
        }
    }

    #[test]
    fn fat32_rw_lfn_cross_cluster_rename_unlink_open_and_remount() {
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let clock = FsClock::new(|| (1_700_000_000, 0));
        let mut fs = Fat32Fs::mount_with_clock(disk, clock, false).unwrap();
        let root = fs.root_inode();
        let initial_free = fs.stats(100).free;

        let dir_a = fs.create_dir(root, "LongDirAlpha", 0o755).unwrap();
        let dir_b = fs.create_dir(root, "SubDirBeta", 0o755).unwrap();
        let file = fs
            .create_file(dir_a.ino, "long_file_name_v1.txt", 0o644)
            .unwrap();

        // 跨簇写入（> 4 KiB），校验稀疏定位补零与读回。
        let payload: Vec<u8> = (0..5000usize)
            .map(|i| ((i * 13 + 7) & 0xff) as u8)
            .collect();
        assert_eq!(fs.write_at(file.ino, 0, &payload).unwrap(), payload.len());
        assert_eq!(fs.write_at(file.ino, 6000, b"TAIL").unwrap(), 4);
        let mut check = vec![0u8; 6004];
        assert_eq!(fs.read_at(file.ino, 0, &mut check).unwrap(), 6004);
        assert_eq!(&check[..5000], &payload[..]);
        assert!(check[5000..6000].iter().all(|&b| b == 0));
        assert_eq!(&check[6000..], b"TAIL");

        // 同路径/同 inode rename 不应丢数据；移动目录到自身后代返回 InvalidInput；非空目录不可被覆盖。
        assert_eq!(
            fs.rename(
                dir_a.ino,
                "long_file_name_v1.txt",
                dir_a.ino,
                "long_file_name_v1.txt"
            )
            .unwrap(),
            None
        );
        assert_eq!(
            fs.rename(root, "LongDirAlpha", dir_a.ino, "cycle"),
            Err(FsError::InvalidInput)
        );
        assert_eq!(
            fs.rename(root, "SubDirBeta", root, "LongDirAlpha"),
            Err(FsError::NotEmpty)
        );
        fs.rename(
            dir_a.ino,
            "long_file_name_v1.txt",
            dir_b.ino,
            "moved_long_name.txt",
        )
        .unwrap();
        assert!(
            fs.lookup(dir_a.ino, "long_file_name_v1.txt")
                .unwrap()
                .is_none()
        );
        let moved = fs
            .lookup(dir_b.ino, "moved_long_name.txt")
            .unwrap()
            .unwrap();
        assert_eq!(moved.size, 6004);

        // unlink 后未回收前仍可读，reap_unlinked 后归还簇。
        let orphan = fs.create_file(dir_a.ino, "orphan.bin", 0o644).unwrap();
        fs.write_at(orphan.ino, 0, &[0x5a; 2048]).unwrap();
        let (uino, reap) = fs.unlink(dir_a.ino, "orphan.bin").unwrap();
        assert!(reap);
        let mut obuf = [0u8; 8];
        assert_eq!(fs.read_at(uino, 0, &mut obuf).unwrap(), 8);
        assert_eq!(obuf, [0x5a; 8]);
        fs.reap_unlinked(uino).unwrap();

        fs.set_times(
            moved.ino,
            [FileTime::Set(1_600_000_000), FileTime::Set(1_700_000_100)],
        )
        .unwrap();
        fs.unmount().unwrap();

        let disk = fs.device;
        let mut fs2 = Fat32Fs::mount_readonly(disk).unwrap();
        let r_root = fs2.root_inode();
        let r_b = fs2.lookup(r_root, "SubDirBeta").unwrap().unwrap();
        let r_moved = fs2.lookup(r_b.ino, "moved_long_name.txt").unwrap().unwrap();
        assert_eq!(r_moved.size, 6004);
        assert_eq!(r_moved.mtime, 1_700_000_100);
        assert!(fs2.stats(100).free < initial_free);
        let mut tail = [0u8; 4];
        assert_eq!(fs2.read_at(r_moved.ino, 6000, &mut tail).unwrap(), 4);
        assert_eq!(&tail, b"TAIL");
    }

    #[test]
    fn fat32_rejects_corrupt_bpb_and_detects_cluster_cycle() {
        // 空盘 / 坏签名 / 非零 root_ent_cnt / 簇数不足。
        let blank = SparseBlockDevice::new(67_072, 256);
        assert_eq!(Fat32Fs::mount(blank).err(), Some(FsError::Corrupted));

        let mut disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let mut bpb = [0u8; BLOCK_SIZE];
        disk.read_block(0, &mut bpb).unwrap();
        bpb[17] = 1; // root_ent_cnt != 0
        disk.write_block(0, &bpb).unwrap();
        assert_eq!(Fat32Fs::mount(disk).err(), Some(FsError::Corrupted));

        // 人造簇链环：3 -> 4 -> 3。
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let f = fs.create_file(root, "loop.bin", 0o644).unwrap();
        fs.write_at(f.ino, 0, &[1u8; 1024]).unwrap();
        let chain = fs
            .collect_chain(fs.node(f.ino).unwrap().first_cluster)
            .unwrap();
        assert_eq!(chain.len(), 2);
        fs.write_fat_entry(chain[1], chain[0]).unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(fs.read_at(f.ino, 0, &mut buf), Err(FsError::Corrupted));
    }

    #[test]
    fn fat32_handles_nospace_and_propagates_io_and_flush_errors() {
        let formatted = Fat32Fs::format(FaultSparseDisk::new(67_072)).unwrap();
        let mut fs = Fat32Fs::mount(formatted).unwrap();
        let root = fs.root_inode();
        let f = fs.create_file(root, "tiny.bin", 0o644).unwrap();
        fs.write_at(f.ino, 0, b"keep").unwrap();

        // 模拟磁盘空间耗尽（free_clusters = 0）。
        fs.free_clusters = 0;
        assert_eq!(fs.write_at(f.ino, 0, &[0x11; 2048]), Err(FsError::NoSpace));
        let mut verify = [0u8; 4];
        assert_eq!(fs.read_at(f.ino, 0, &mut verify).unwrap(), 4);
        assert_eq!(&verify, b"keep");

        fs.device.unsupported_flush = true;
        assert_eq!(fs.sync(), Ok(()));
        assert_eq!(fs.unmount(), Ok(()));

        fs.device.unsupported_flush = false;
        fs.device.fail_io = true;
        assert_eq!(fs.sync(), Err(FsError::Io));
        assert_eq!(fs.read_at(f.ino, 0, &mut verify), Err(FsError::Io));

        // 只读挂载 sync() 应直接返回 Ok(())，不触发设备 flush。
        let formatted_ro = Fat32Fs::format(FaultSparseDisk::new(67_072)).unwrap();
        let mut ro_fs = Fat32Fs::mount_readonly(formatted_ro).unwrap();
        ro_fs.device.fail_io = true;
        assert_eq!(ro_fs.sync(), Ok(()));
        assert_eq!(ro_fs.unmount(), Ok(()));
    }

    #[test]
    fn fat32_failed_expanding_write_rolls_back_size_and_clusters() {
        // Case 1: write fails at byte 0 -> size stays 0 and allocated clusters are reclaimed.
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 7)).unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let f = fs.create_file(root, "fail0.bin", 0o644).unwrap();
        let free_before = fs.stats(100).free;
        assert_eq!(fs.write_at(f.ino, 0, &[0xAB; 8192]), Err(FsError::Io));
        assert_eq!(fs.stat(f.ino).unwrap().size, 0);
        assert_eq!(fs.stats(100).free, free_before);
        let disk = fs.device;
        let mut fs_ro = Fat32Fs::mount_readonly(disk).unwrap();
        let r_root = fs_ro.root_inode();
        let r_f = fs_ro.lookup(r_root, "fail0.bin").unwrap().unwrap();
        assert_eq!(r_f.size, 0);

        // Case 2: partial write (3 sectors = 1536 B) commits 1536 B and frees unused trailing clusters.
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 10)).unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let f = fs.create_file(root, "partial.bin", 0o644).unwrap();
        let free_before = fs.stats(100).free;
        assert_eq!(fs.write_at(f.ino, 0, &[0xAB; 8192]).unwrap(), 1536);
        assert_eq!(fs.stat(f.ino).unwrap().size, 1536);
        assert_eq!(free_before - fs.stats(100).free, 3);
        assert_eq!(fs.write_at(f.ino, 1536, &[0xCD; 4096]), Err(FsError::Io));
        assert_eq!(fs.stat(f.ino).unwrap().size, 1536);
        let disk = fs.device;
        let mut fs_ro = Fat32Fs::mount_readonly(disk).unwrap();
        let r_root = fs_ro.root_inode();
        let r_f = fs_ro.lookup(r_root, "partial.bin").unwrap().unwrap();
        assert_eq!(r_f.size, 1536);
        let mut got = vec![0u8; 1536];
        assert_eq!(fs_ro.read_at(r_f.ino, 0, &mut got).unwrap(), 1536);
        assert!(got.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn fat32_corrupt_short_cluster_chain_returns_corrupted_without_panic() {
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let f = fs.create_file(root, "CORRUPT.BIN", 0o644).unwrap();
        assert_eq!(fs.write_at(f.ino, 0, &[0x11; 512]).unwrap(), 512);
        let sfn_slot = fs.node(f.ino).unwrap().sfn_slot.unwrap();
        let root_clus = fs.node(root).unwrap().first_cluster;
        let dir_chain = fs.collect_chain(root_clus).unwrap();
        let mut raw_entry = fs.read_dir_slot(&dir_chain, sfn_slot).unwrap();
        raw_entry[28..32].copy_from_slice(&4096u32.to_le_bytes());
        fs.write_dir_slot(&dir_chain, sfn_slot, &raw_entry).unwrap();
        fs.unmount().unwrap();

        let mut fs = Fat32Fs::mount(fs.device).unwrap();
        let root = fs.root_inode();
        let bad = fs.lookup(root, "CORRUPT.BIN").unwrap().unwrap();
        assert_eq!(bad.size, 4096);
        assert_eq!(fs.write_at(bad.ino, 0, b"boom"), Err(FsError::Corrupted));
        assert_eq!(fs.write_at(bad.ino, 600, b"boom"), Err(FsError::Corrupted));
        assert_eq!(fs.truncate(bad.ino, 2048), Err(FsError::Corrupted));
    }

    #[test]
    fn fat32_expanding_file_zeroes_stale_tail_bytes_after_eof() {
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let f1 = fs.create_file(root, "TAIL1.BIN", 0o644).unwrap();
        let f2 = fs.create_file(root, "TAIL2.BIN", 0o644).unwrap();
        assert_eq!(fs.write_at(f1.ino, 0, b"0123456789").unwrap(), 10);
        assert_eq!(fs.write_at(f2.ino, 0, b"abcdefghij").unwrap(), 10);
        let sec1 = fs
            .geo
            .cluster_first_sector(fs.node(f1.ino).unwrap().first_cluster);
        let sec2 = fs
            .geo
            .cluster_first_sector(fs.node(f2.ino).unwrap().first_cluster);
        fs.unmount().unwrap();

        let mut disk = fs.device;
        for sec in [sec1, sec2] {
            let mut raw = [0u8; BLOCK_SIZE];
            disk.read_block(sec, &mut raw).unwrap();
            raw[10..].fill(0xDE);
            disk.write_block(sec, &raw).unwrap();
        }

        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let f1 = fs.lookup(root, "TAIL1.BIN").unwrap().unwrap();
        let f2 = fs.lookup(root, "TAIL2.BIN").unwrap().unwrap();
        fs.truncate(f1.ino, 300).unwrap();
        assert_eq!(fs.write_at(f2.ino, 600, b"END").unwrap(), 3);

        let mut buf1 = vec![0xFFu8; 300];
        assert_eq!(fs.read_at(f1.ino, 0, &mut buf1).unwrap(), 300);
        assert_eq!(&buf1[..10], b"0123456789");
        assert!(buf1[10..300].iter().all(|&b| b == 0));

        let mut buf2 = vec![0xFFu8; 603];
        assert_eq!(fs.read_at(f2.ino, 0, &mut buf2).unwrap(), 603);
        assert_eq!(&buf2[..10], b"abcdefghij");
        assert!(buf2[10..600].iter().all(|&b| b == 0));
        assert_eq!(&buf2[600..603], b"END");
    }

    #[test]
    fn fat32_lfn_accessible_and_collision_checked_by_short_name() {
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let created = fs.create_file(root, "longfilename.txt", 0o644).unwrap();
        let via_upper = fs.lookup(root, "LONGFI~1.TXT").unwrap().unwrap();
        let via_lower = fs.lookup(root, "longfi~1.txt").unwrap().unwrap();
        assert_eq!(via_upper.ino, created.ino);
        assert_eq!(via_lower.ino, created.ino);
        assert_eq!(
            fs.create_file(root, "LONGFI~1.TXT", 0o644),
            Err(FsError::AlreadyExists)
        );
        assert_eq!(
            fs.create_file(root, "longfi~1.txt", 0o644),
            Err(FsError::AlreadyExists)
        );
        fs.rename(root, "longfilename.txt", root, "LONGFI~1.TXT")
            .unwrap();
        let renamed = fs.lookup(root, "LONGFI~1.TXT").unwrap().unwrap();
        assert_eq!(renamed.ino, created.ino);
    }

    #[test]
    fn fat32_corrupt_dir_cluster_and_post_2106_dos_date_do_not_panic() {
        let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let dir0 = fs.create_dir(root, "BAD0", 0o755).unwrap();
        let dir_hi = fs.create_dir(root, "BADHI", 0o755).unwrap();
        let target_parent = fs.create_dir(root, "DST", 0o755).unwrap();

        let root_clus = fs.node(root).unwrap().first_cluster;
        let dir_chain = fs.collect_chain(root_clus).unwrap();
        for (ino, bad_clus) in [(dir0.ino, 0u32), (dir_hi.ino, 0x0FFF_FFF0u32)] {
            let slot = fs.node(ino).unwrap().sfn_slot.unwrap();
            let mut raw = fs.read_dir_slot(&dir_chain, slot).unwrap();
            raw[20..22].copy_from_slice(&((bad_clus >> 16) as u16).to_le_bytes());
            raw[26..28].copy_from_slice(&(bad_clus as u16).to_le_bytes());
            // DOS 日期 0xFFFF（2107 年，超出 u32 Unix 秒数）应钳位到 u32::MAX，绝不溢出 panic。
            raw[22..24].copy_from_slice(&0xFFFFu16.to_le_bytes());
            raw[24..26].copy_from_slice(&0xFFFFu16.to_le_bytes());
            fs.write_dir_slot(&dir_chain, slot, &raw).unwrap();
        }
        fs.unmount().unwrap();

        let mut fs = Fat32Fs::mount(fs.device).unwrap();
        let root = fs.root_inode();
        let b0 = fs.lookup(root, "BAD0").unwrap().unwrap();
        let bhi = fs.lookup(root, "BADHI").unwrap().unwrap();
        assert_eq!(b0.mtime, u32::MAX);
        assert_eq!(bhi.mtime, u32::MAX);
        let free_before = fs.stats(100).free;
        assert_eq!(fs.read_dir(b0.ino), Err(FsError::Corrupted));
        assert_eq!(fs.read_dir(bhi.ino), Err(FsError::Corrupted));
        assert_eq!(
            fs.create_file(b0.ino, "x.txt", 0o644),
            Err(FsError::Corrupted)
        );
        assert_eq!(fs.stats(100).free, free_before);
        assert_eq!(
            fs.rename(root, "BAD0", target_parent.ino, "MOVED0"),
            Err(FsError::Corrupted)
        );
        assert!(fs.lookup(target_parent.ino, "MOVED0").unwrap().is_none());
    }

    #[test]
    fn fat32_truncate_shrink_dirent_fail_and_sequential_append_io_counts() {
        struct RootDirWriteFailDisk {
            inner: SparseBlockDevice,
            fail_write_block: Option<u64>,
        }

        impl BlockDevice for RootDirWriteFailDisk {
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
                self.inner.read_block(block, buffer)
            }
            fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
                if self.fail_write_block == Some(block) {
                    return Err(BlockError::Io);
                }
                self.inner.write_block(block, buffer)
            }
            fn flush(&mut self) -> Result<(), BlockError> {
                self.inner.flush()
            }
        }

        let disk = Fat32Fs::format(RootDirWriteFailDisk {
            inner: SparseBlockDevice::new(67_072, 8192),
            fail_write_block: None,
        })
        .unwrap();
        let mut fs = Fat32Fs::mount(disk).unwrap();
        let root = fs.root_inode();
        let f = fs.create_file(root, "SHRINK.BIN", 0o644).unwrap();
        assert_eq!(fs.write_at(f.ino, 0, &[0x5Cu8; 1024]).unwrap(), 1024);

        let root_sec = fs
            .geo
            .cluster_first_sector(fs.node(root).unwrap().first_cluster);
        let free_before = fs.stats(100).free;
        fs.device.fail_write_block = Some(root_sec);
        assert_eq!(fs.truncate(f.ino, 0), Err(FsError::Io));
        fs.device.fail_write_block = None;

        // 目录项未成功更新时，内存大小与 FAT 簇链都必须保持原状，绝不能提前释放簇。
        assert_eq!(fs.stat(f.ino).unwrap().size, 1024);
        assert_eq!(fs.stats(100).free, free_before);
        let mut check = [0u8; 1024];
        assert_eq!(fs.read_at(f.ino, 0, &mut check).unwrap(), 1024);
        assert!(check.iter().all(|&b| b == 0x5C));

        // 连续小块追加写不应触发冗余整簇清零写放大，且 scan_dir 按扇区缓冲读。
        let seq = fs.create_file(root, "SEQ.BIN", 0o644).unwrap();
        let writes_before = fs.sectors_written();
        for i in 0..8usize {
            assert_eq!(
                fs.write_at(seq.ino, (i * 32) as u64, &[i as u8; 32])
                    .unwrap(),
                32
            );
        }
        // 每次写 1 个数据扇区 + 1 个目录项扇区，第 1 次多写 1 次新簇清零 + FAT1/FAT2（无额外 tail zeroing 放大）。
        assert!(fs.sectors_written() - writes_before <= 24);
        for i in 0..8usize {
            let name = alloc::format!("F{i}.TXT");
            fs.create_file(root, &name, 0o644).unwrap();
        }
        let reads_before = fs.sectors_read();
        let _ = fs.read_dir(root).unwrap();
        // 1 次 FAT 扇区 + 1 次目录扇区（而非逐槽位读取 10+ 次）。
        assert!(fs.sectors_read() - reads_before <= 2);
    }

    #[test]
    fn fat32_dir_slot_oob_set_times_rollback_and_rename_preserves_attr() {
        struct RootWriteFailDisk {
            inner: SparseBlockDevice,
            fail_write_block: Option<u64>,
        }

        impl BlockDevice for RootWriteFailDisk {
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
                self.inner.read_block(block, buffer)
            }
            fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
                if self.fail_write_block == Some(block) {
                    return Err(BlockError::Io);
                }
                self.inner.write_block(block, buffer)
            }
            fn flush(&mut self) -> Result<(), BlockError> {
                self.inner.flush()
            }
        }

        // 1. set_times 在 sync_node_dirent 失败时应回滚内存 atime/mtime；rename 保留 ATTR_READ_ONLY。
        let disk = Fat32Fs::format(RootWriteFailDisk {
            inner: SparseBlockDevice::new(67_072, 8192),
            fail_write_block: None,
        })
        .unwrap();
        let mut fs =
            Fat32Fs::mount_with_clock(disk, FsClock::new(|| (1_700_000_000, 0)), false).unwrap();
        let root = fs.root_inode();
        let f = fs.create_file(root, "ro.txt", 0o644).unwrap();
        let root_sec = fs
            .geo
            .cluster_first_sector(fs.node(root).unwrap().first_cluster);
        fs.device.fail_write_block = Some(root_sec);
        assert_eq!(
            fs.set_times(
                f.ino,
                [FileTime::Set(2_000_000_000), FileTime::Set(2_000_000_100)]
            ),
            Err(FsError::Io)
        );
        fs.device.fail_write_block = None;
        let after_fail = fs.stat(f.ino).unwrap();
        assert_eq!(after_fail.atime, f.atime);
        assert_eq!(after_fail.mtime, f.mtime);

        // 给 ro.txt 的磁盘 SFN 打上 ATTR_READ_ONLY 后重挂载并执行同 inode 改大小写 + 跨名 rename。
        let slot = fs.node(f.ino).unwrap().sfn_slot.unwrap();
        let root_clus = fs.node(root).unwrap().first_cluster;
        let dir_chain = fs.collect_chain(root_clus).unwrap();
        let mut raw_entry = fs.read_dir_slot(&dir_chain, slot).unwrap();
        raw_entry[11] |= ATTR_READ_ONLY;
        fs.write_dir_slot(&dir_chain, slot, &raw_entry).unwrap();
        fs.unmount().unwrap();

        let mut fs = Fat32Fs::mount(fs.device).unwrap();
        let root = fs.root_inode();
        let ro_stat = fs.lookup(root, "ro.txt").unwrap().unwrap();
        assert_eq!(ro_stat.mode, 0o100444);
        fs.rename(root, "ro.txt", root, "RO.TXT").unwrap();
        fs.rename(root, "RO.TXT", root, "RO_MOVED.TXT").unwrap();
        fs.unmount().unwrap();

        let mut fs_ro = Fat32Fs::mount_readonly(fs.device).unwrap();
        let moved = fs_ro
            .lookup(fs_ro.root_inode(), "RO_MOVED.TXT")
            .unwrap()
            .unwrap();
        assert_eq!(moved.mode, 0o100444);

        // 2. 父目录簇链被截断后，已缓存槽位位于第 2 簇的节点调 set_times / unlink 返回 Corrupted 而非越界 panic。
        let disk2 = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
        let mut fs2 = Fat32Fs::mount(disk2).unwrap();
        let r2 = fs2.root_inode();
        let entries_per_clus = fs2.geo.bytes_per_clus / DIR_ENTRY_SIZE;
        let mut last_ino = 0u64;
        for i in 0..=entries_per_clus {
            let name = alloc::format!("F{i}.TXT");
            last_ino = fs2.create_file(r2, &name, 0o644).unwrap().ino;
        }
        let r2_clus = fs2.node(r2).unwrap().first_cluster;
        let r2_chain = fs2.collect_chain(r2_clus).unwrap();
        assert!(r2_chain.len() >= 2);
        fs2.write_fat_entry(r2_chain[0], FAT_EOC_VALUE).unwrap();
        assert_eq!(
            fs2.set_times(last_ino, [FileTime::Now, FileTime::Now]),
            Err(FsError::Corrupted)
        );
        assert_eq!(
            fs2.clear_dir_span(r2, (entries_per_clus, entries_per_clus)),
            Err(FsError::Corrupted)
        );
        assert_eq!(
            fs2.write_dir_slot(&[r2_chain[0]], entries_per_clus, &[0u8; DIR_ENTRY_SIZE]),
            Err(FsError::Corrupted)
        );
    }
}

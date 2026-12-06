//! 内核诊断日志。消费读取和清屏各有独立游标。

use crate::hal::with_local_irqs_disabled;
use spin::Mutex;

pub const LOG_BUF_LEN: usize = 16 * 1024;

pub const SYSLOG_ACTION_CLOSE: i32 = 0;
pub const SYSLOG_ACTION_OPEN: i32 = 1;
pub const SYSLOG_ACTION_READ: i32 = 2;
pub const SYSLOG_ACTION_READ_ALL: i32 = 3;
pub const SYSLOG_ACTION_READ_CLEAR: i32 = 4;
pub const SYSLOG_ACTION_CLEAR: i32 = 5;
pub const SYSLOG_ACTION_CONSOLE_OFF: i32 = 6;
pub const SYSLOG_ACTION_CONSOLE_ON: i32 = 7;
pub const SYSLOG_ACTION_CONSOLE_LEVEL: i32 = 8;
pub const SYSLOG_ACTION_SIZE_UNREAD: i32 = 9;
pub const SYSLOG_ACTION_SIZE_BUFFER: i32 = 10;

const DEFAULT_CONSOLE_LEVEL: u8 = 7;

struct KlogRing {
    buf: [u8; LOG_BUF_LEN],
    head_seq: u64,
    next_seq: u64,
    read_seq: u64,
    clear_seq: u64,
    // 0 表示默认级别或尚未保存，使静态缓冲区可以放在 .bss。
    console_loglevel: u8,
    saved_console_loglevel: u8,
}

impl KlogRing {
    const fn new() -> Self {
        Self {
            buf: [0; LOG_BUF_LEN],
            head_seq: 0,
            next_seq: 0,
            read_seq: 0,
            clear_seq: 0,
            console_loglevel: 0,
            saved_console_loglevel: 0,
        }
    }

    fn index(seq: u64) -> usize {
        (seq as usize) & (LOG_BUF_LEN - 1)
    }

    fn byte(&self, seq: u64) -> u8 {
        self.buf[Self::index(seq)]
    }

    fn write_bytes(&mut self, data: &[u8]) {
        let mut partial = false;
        for &byte in data {
            let index = Self::index(self.next_seq);
            if self.next_seq - self.head_seq == LOG_BUF_LEN as u64 {
                partial = self.buf[index] != b'\n';
                self.head_seq += 1;
            }
            self.buf[index] = byte;
            self.next_seq += 1;
        }
        if partial
            && let Some(end) = (self.head_seq..self.next_seq).find(|&seq| self.byte(seq) == b'\n')
        {
            self.head_seq = end + 1;
        }
        self.read_seq = self.read_seq.max(self.head_seq);
        self.clear_seq = self.clear_seq.max(self.head_seq);
    }

    fn copy(&self, start: u64, out: &mut [u8]) {
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = self.byte(start + i as u64);
        }
    }

    fn size_unread(&self) -> usize {
        (self.next_seq - self.read_seq.max(self.head_seq)) as usize
    }

    fn read_consume(&mut self, out: &mut [u8]) -> usize {
        let start = self.read_seq.max(self.head_seq);
        let limit = out.len().min(self.size_unread());
        let n = (0..limit)
            .rfind(|&i| self.byte(start + i as u64) == b'\n')
            .map_or(limit, |i| i + 1);
        self.copy(start, &mut out[..n]);
        self.read_seq = start + n as u64;
        n
    }

    fn read_all(&mut self, out: &mut [u8], clear: bool) -> usize {
        let start = self.clear_seq.max(self.head_seq);
        let limit = self.next_seq - out.len().min((self.next_seq - start) as usize) as u64;
        // 找到能放进输出的最长整行后缀。日志尾部可能尚未写入换行。
        let from = (limit..self.next_seq)
            .find(|&seq| seq == start || self.byte(seq - 1) == b'\n')
            .unwrap_or(self.next_seq);
        let n = (self.next_seq - from) as usize;
        self.copy(from, &mut out[..n]);
        if clear {
            self.clear();
        }
        n
    }

    fn clear(&mut self) {
        self.clear_seq = self.next_seq;
    }

    fn console_level(&self) -> u8 {
        if self.console_loglevel == 0 {
            DEFAULT_CONSOLE_LEVEL
        } else {
            self.console_loglevel
        }
    }

    fn console_off(&mut self) {
        if self.saved_console_loglevel == 0 {
            self.saved_console_loglevel = self.console_level();
        }
        self.console_loglevel = 1;
    }

    fn console_on(&mut self) {
        if self.saved_console_loglevel != 0 {
            self.console_loglevel = core::mem::take(&mut self.saved_console_loglevel);
        }
    }

    fn set_console_level(&mut self, level: u8) {
        assert!((1..=8).contains(&level));
        self.console_loglevel = level;
        self.saved_console_loglevel = 0;
    }
}

static KLOG: Mutex<KlogRing> = Mutex::new(KlogRing::new());

pub fn append(bytes: &[u8]) {
    with_local_irqs_disabled(|| {
        // 仅在本核持有 KLOG 锁期间同步触发 fault/panic 重入时 try_lock 才会失败：
        // 此时放弃写入环形缓冲以避免自死锁，调用方 hal::console_write 仍继续直写硬件串口。
        if let Some(mut ring) = KLOG.try_lock() {
            ring.write_bytes(bytes);
        }
    });
}

fn with_ring<R>(f: impl FnOnce(&mut KlogRing) -> R) -> R {
    with_local_irqs_disabled(|| f(&mut KLOG.lock()))
}

pub fn size_unread() -> usize {
    with_ring(|ring| ring.size_unread())
}

pub fn read_consume(out: &mut [u8]) -> usize {
    with_ring(|ring| ring.read_consume(out))
}

pub fn read_all(out: &mut [u8], clear: bool) -> usize {
    with_ring(|ring| ring.read_all(out, clear))
}

pub fn clear() {
    with_ring(KlogRing::clear);
}

pub fn console_off() {
    with_ring(KlogRing::console_off);
}

pub fn console_on() {
    with_ring(KlogRing::console_on);
}

pub fn set_console_level(level: u8) {
    with_ring(|ring| ring.set_console_level(level));
}

pub fn console_level() -> u8 {
    with_ring(|ring| ring.console_level())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consume_whole_lines_when_possible_and_make_progress_with_small_buffers() {
        let mut ring = KlogRing::new();
        let mut out = [0; 16];
        assert_eq!(ring.read_consume(&mut out), 0);
        ring.write_bytes(b"first\nsecond\ntail");
        assert_eq!(ring.size_unread(), 17);
        let n = ring.read_consume(&mut out);
        assert_eq!(&out[..n], b"first\nsecond\n");
        assert_eq!(ring.read_consume(&mut []), 0);
        assert_eq!(ring.read_consume(&mut out[..2]), 2);
        assert_eq!(&out[..2], b"ta");
        let n = ring.read_consume(&mut out);
        assert_eq!(&out[..n], b"il");
        assert_eq!(ring.size_unread(), 0);
    }

    #[test]
    fn read_all_selects_the_longest_whole_line_suffix() {
        let mut ring = KlogRing::new();
        let mut out = [0; 12];
        ring.write_bytes(b"old\nnew\nlast\n");
        let n = ring.read_all(&mut out, false);
        assert_eq!(&out[..n], b"new\nlast\n");
        let n = ring.read_all(&mut out[..5], false);
        assert_eq!(&out[..n], b"last\n");
        assert_eq!(ring.read_all(&mut out[..4], false), 0);
        ring.write_bytes(b"tail");
        assert_eq!(ring.read_all(&mut out[..3], false), 0);
    }

    #[test]
    fn overwrite_skips_partial_head_and_clamps_both_cursors() {
        let mut ring = KlogRing::new();
        ring.write_bytes(b"old\n");
        ring.write_bytes(&[b'x'; LOG_BUF_LEN - 5]);
        ring.write_bytes(b"\nnew\n");
        assert_eq!(ring.next_seq, LOG_BUF_LEN as u64 + 4);
        assert_eq!(ring.head_seq, 4);
        ring.write_bytes(b"tail\n");
        assert_eq!(ring.head_seq, LOG_BUF_LEN as u64);
        assert_eq!(ring.read_seq, ring.head_seq);
        assert_eq!(ring.clear_seq, ring.head_seq);
        let mut out = [0; 16];
        let n = ring.read_all(&mut out, false);
        assert_eq!(&out[..n], b"new\ntail\n");
    }

    #[test]
    fn consume_and_clear_are_independent_even_when_read_clear_copies_nothing() {
        let mut ring = KlogRing::new();
        let mut out = [0; 16];
        ring.write_bytes(b"one\ntwo\n");
        assert_eq!(ring.read_consume(&mut out[..4]), 4);
        assert_eq!(ring.read_all(&mut out, false), 8);
        assert_eq!(&out[..8], b"one\ntwo\n");
        ring.clear();
        assert_eq!(ring.read_all(&mut out, false), 0);
        assert_eq!(ring.size_unread(), 4);
        ring.write_bytes(b"three\n");
        assert_eq!(ring.read_all(&mut out[..1], true), 0);
        assert_eq!(ring.read_all(&mut out, false), 0);
        assert_eq!(ring.size_unread(), 10);
        ring.write_bytes(b"four\n");
        assert_eq!(ring.read_all(&mut out, true), 5);
        assert_eq!(&out[..5], b"four\n");
        assert_eq!(ring.read_all(&mut out, false), 0);
        assert_eq!(ring.size_unread(), 15);
    }

    #[test]
    fn console_off_preserves_the_level_until_on_or_an_explicit_level_change() {
        let mut ring = KlogRing::new();
        assert_eq!(ring.console_level(), 7);
        ring.set_console_level(8);
        ring.console_off();
        ring.console_off();
        assert_eq!(ring.console_level(), 1);
        ring.console_on();
        assert_eq!(ring.console_level(), 8);
        ring.console_off();
        ring.set_console_level(4);
        ring.console_on();
        assert_eq!(ring.console_level(), 4);
    }
}

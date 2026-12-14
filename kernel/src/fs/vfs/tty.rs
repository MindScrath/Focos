//! 架构无关的串口终端行规程与 Linux `termios` / `winsize` 状态机。
//!
//! 严禁包含 `unsafe` 或 `#[cfg(target_arch)]`，由平台/架构提供 [`SerialBackend`]，
//! 供 `/dev/console` 与 `/dev/tty` 共用，同时支持宿主单元测试直接注入虚拟串口验证。

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::fs::error::FsError;
use crate::fs::vfs::pseudo::ConsoleIo;

/// RV64 Linux `asm-generic/termbits.h` 控制字符数组长度。
pub const NCCS: usize = 19;

// `c_iflag`
pub const ISTRIP: u32 = 0x0020;
pub const INLCR: u32 = 0x0040;
pub const IGNCR: u32 = 0x0080;
pub const ICRNL: u32 = 0x0100;
pub const IXON: u32 = 0x0400;

// `c_oflag`
pub const OPOST: u32 = 0x0001;
pub const ONLCR: u32 = 0x0004;

// `c_cflag`
pub const CS8: u32 = 0x0030;
pub const CREAD: u32 = 0x0080;
pub const B115200: u32 = 0x1002;

// `c_lflag`
pub const ISIG: u32 = 0x0001;
pub const ICANON: u32 = 0x0002;
pub const ECHO: u32 = 0x0008;
pub const ECHOE: u32 = 0x0010;
pub const ECHOK: u32 = 0x0020;
pub const ECHONL: u32 = 0x0040;
pub const NOFLSH: u32 = 0x0080;
pub const IEXTEN: u32 = 0x8000;

// `c_cc` 索引
pub const VINTR: usize = 0;
pub const VQUIT: usize = 1;
pub const VERASE: usize = 2;
pub const VKILL: usize = 3;
pub const VEOF: usize = 4;
pub const VTIME: usize = 5;
pub const VMIN: usize = 6;
pub const VSTART: usize = 8;
pub const VSTOP: usize = 9;
pub const VSUSP: usize = 10;
pub const VEOL: usize = 11;
pub const VREPRINT: usize = 12;
pub const VDISCARD: usize = 13;
pub const VWERASE: usize = 14;
pub const VLNEXT: usize = 15;
pub const VEOL2: usize = 16;

// Linux 信号编号（用于 ISIG）
const SIGINT: usize = 2;
const SIGQUIT: usize = 3;
const SIGTSTP: usize = 20;

/// 输入与行编辑环形缓冲区硬上限，防止成批串口输入耗尽内核静态堆。
const MAX_INPUT_BYTES: usize = 4096;

/// RV64 Linux `struct termios`（`include/uapi/asm-generic/termbits.h`，36 字节）。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Termios {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    pub c_line: u8,
    pub c_cc: [u8; NCCS],
}

const _: () = assert!(core::mem::size_of::<Termios>() == 36);
const _: () = assert!(core::mem::offset_of!(Termios, c_iflag) == 0);
const _: () = assert!(core::mem::offset_of!(Termios, c_oflag) == 4);
const _: () = assert!(core::mem::offset_of!(Termios, c_cflag) == 8);
const _: () = assert!(core::mem::offset_of!(Termios, c_lflag) == 12);
const _: () = assert!(core::mem::offset_of!(Termios, c_line) == 16);
const _: () = assert!(core::mem::offset_of!(Termios, c_cc) == 17);

impl Default for Termios {
    fn default() -> Self {
        let mut c_cc = [0u8; NCCS];
        c_cc[VINTR] = 0x03; // ^C
        c_cc[VQUIT] = 0x1c; // ^\
        c_cc[VERASE] = 0x7f; // DEL (^?)
        c_cc[VKILL] = 0x15; // ^U
        c_cc[VEOF] = 0x04; // ^D
        c_cc[VTIME] = 0;
        c_cc[VMIN] = 1;
        c_cc[VSTART] = 0x11; // ^Q
        c_cc[VSTOP] = 0x13; // ^S
        c_cc[VSUSP] = 0x1a; // ^Z
        c_cc[VREPRINT] = 0x12; // ^R
        c_cc[VDISCARD] = 0x0f; // ^O
        c_cc[VWERASE] = 0x17; // ^W
        c_cc[VLNEXT] = 0x16; // ^V
        Self {
            c_iflag: ICRNL | IXON,
            c_oflag: OPOST | ONLCR,
            c_cflag: B115200 | CS8 | CREAD,
            c_lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | IEXTEN,
            c_line: 0,
            c_cc,
        }
    }
}

impl Termios {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        let mut c_cc = [0u8; NCCS];
        c_cc.copy_from_slice(&raw[17..36]);
        Self {
            c_iflag: u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            c_oflag: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            c_cflag: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            c_lflag: u32::from_le_bytes(raw[12..16].try_into().unwrap()),
            c_line: raw[16],
            c_cc,
        }
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.c_iflag.to_le_bytes());
        out[4..8].copy_from_slice(&self.c_oflag.to_le_bytes());
        out[8..12].copy_from_slice(&self.c_cflag.to_le_bytes());
        out[12..16].copy_from_slice(&self.c_lflag.to_le_bytes());
        out[16] = self.c_line;
        out[17..36].copy_from_slice(&self.c_cc);
        out
    }
}

/// RV64 Linux `struct termios2`（`include/uapi/asm-generic/termbits.h`，44 字节）。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Termios2 {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    pub c_line: u8,
    pub c_cc: [u8; NCCS],
    pub c_ispeed: u32,
    pub c_ospeed: u32,
}

const _: () = assert!(core::mem::size_of::<Termios2>() == 44);
const _: () = assert!(core::mem::offset_of!(Termios2, c_ispeed) == 36);
const _: () = assert!(core::mem::offset_of!(Termios2, c_ospeed) == 40);

impl Default for Termios2 {
    fn default() -> Self {
        Self::from_termios(Termios::default(), 115_200, 115_200)
    }
}

impl Termios2 {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_termios(t: Termios, c_ispeed: u32, c_ospeed: u32) -> Self {
        Self {
            c_iflag: t.c_iflag,
            c_oflag: t.c_oflag,
            c_cflag: t.c_cflag,
            c_lflag: t.c_lflag,
            c_line: t.c_line,
            c_cc: t.c_cc,
            c_ispeed,
            c_ospeed,
        }
    }

    pub fn to_termios(self) -> Termios {
        Termios {
            c_iflag: self.c_iflag,
            c_oflag: self.c_oflag,
            c_cflag: self.c_cflag,
            c_lflag: self.c_lflag,
            c_line: self.c_line,
            c_cc: self.c_cc,
        }
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        let base = Termios::from_bytes(raw[0..36].try_into().unwrap());
        Self::from_termios(
            base,
            u32::from_le_bytes(raw[36..40].try_into().unwrap()),
            u32::from_le_bytes(raw[40..44].try_into().unwrap()),
        )
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..36].copy_from_slice(&self.to_termios().to_bytes());
        out[36..40].copy_from_slice(&self.c_ispeed.to_le_bytes());
        out[40..44].copy_from_slice(&self.c_ospeed.to_le_bytes());
        out
    }
}

/// RV64 Linux `struct winsize`（`include/uapi/asm-generic/termios.h`，8 字节）。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Winsize {
    pub ws_row: u16,
    pub ws_col: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

const _: () = assert!(core::mem::size_of::<Winsize>() == 8);
const _: () = assert!(core::mem::offset_of!(Winsize, ws_row) == 0);
const _: () = assert!(core::mem::offset_of!(Winsize, ws_col) == 2);
const _: () = assert!(core::mem::offset_of!(Winsize, ws_xpixel) == 4);
const _: () = assert!(core::mem::offset_of!(Winsize, ws_ypixel) == 6);

impl Default for Winsize {
    fn default() -> Self {
        Self {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

impl Winsize {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            ws_row: u16::from_le_bytes(raw[0..2].try_into().unwrap()),
            ws_col: u16::from_le_bytes(raw[2..4].try_into().unwrap()),
            ws_xpixel: u16::from_le_bytes(raw[4..6].try_into().unwrap()),
            ws_ypixel: u16::from_le_bytes(raw[6..8].try_into().unwrap()),
        }
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..2].copy_from_slice(&self.ws_row.to_le_bytes());
        out[2..4].copy_from_slice(&self.ws_col.to_le_bytes());
        out[4..6].copy_from_slice(&self.ws_xpixel.to_le_bytes());
        out[6..8].copy_from_slice(&self.ws_ypixel.to_le_bytes());
        out
    }
}

/// 底层串口字符收发回调（由平台/架构提供或由宿主单测注入）。
pub trait SerialBackend: Send + Sync {
    fn try_read_byte(&self) -> Option<u8>;
    fn write_bytes(&self, data: &[u8]);
}

/// 非规范模式下 `read()` 阻塞决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtyReadWait {
    Ready,
    ReturnZero,
    Again,
    /// 阻塞等待至少 `usize` 字节可读（或规范模式行/EOF）。
    Block(usize),
    /// `VMIN == 0, VTIME > 0`：立即启动 `tenths * 100ms` 定时，超时无字节返回 0。
    Timed(u8),
    /// `VMIN > 0, VTIME > 0`：先等首字节，收到首字节后启动 `tenths * 100ms` 字节间定时，
    /// 直到凑齐 `min` 字节或字节间超时到期返回已收字节。
    InterByte {
        min: usize,
        tenths: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadyUnit {
    Byte(u8),
    LineEnd(u8),
    Flush,
    Eof,
}

struct TtyState {
    termios: Termios2,
    winsize: Winsize,
    fg_pgrp: usize,
    session_id: usize,
    edit_buf: Vec<u8>,
    ready: VecDeque<ReadyUnit>,
    readable_bytes: usize,
    read_gen: u64,
    pending_signals: VecDeque<usize>,
    output_stopped: bool,
    tx_pending: VecDeque<u8>,
}

impl Default for TtyState {
    fn default() -> Self {
        Self {
            termios: Termios2::default(),
            winsize: Winsize::default(),
            fg_pgrp: 1,
            session_id: 1,
            edit_buf: Vec::new(),
            ready: VecDeque::new(),
            readable_bytes: 0,
            read_gen: 0,
            pending_signals: VecDeque::new(),
            output_stopped: false,
            tx_pending: VecDeque::new(),
        }
    }
}

impl TtyState {
    fn is_canonical(&self) -> bool {
        self.termios.c_lflag & ICANON != 0
    }

    fn echo_enabled(&self) -> bool {
        self.termios.c_lflag & ECHO != 0
    }

    fn is_ready_locked(&self) -> bool {
        if self.is_canonical() {
            !self.ready.is_empty()
        } else {
            let vmin = self.termios.c_cc[VMIN] as usize;
            let vtime = self.termios.c_cc[VTIME];
            if vmin > 1 && vtime == 0 {
                self.readable_bytes >= vmin || matches!(self.ready.front(), Some(ReadyUnit::Eof))
            } else {
                !self.ready.is_empty()
            }
        }
    }

    fn push_ready(&mut self, unit: ReadyUnit) {
        // 允许容纳当前已满的编辑行（含行尾换行符）与已有未读队列，同时保持严格内存上界。
        if self.ready.len() >= MAX_INPUT_BYTES * 2 {
            return;
        }
        if matches!(unit, ReadyUnit::Byte(_) | ReadyUnit::LineEnd(_)) {
            self.readable_bytes += 1;
        }
        self.ready.push_back(unit);
        let notify = if self.is_canonical() {
            matches!(
                unit,
                ReadyUnit::LineEnd(_) | ReadyUnit::Flush | ReadyUnit::Eof
            )
        } else {
            self.is_ready_locked()
        };
        if notify {
            self.read_gen = self.read_gen.wrapping_add(1);
        }
    }

    fn pop_ready(&mut self) -> Option<ReadyUnit> {
        let unit = self.ready.pop_front()?;
        if matches!(unit, ReadyUnit::Byte(_) | ReadyUnit::LineEnd(_)) {
            self.readable_bytes = self.readable_bytes.saturating_sub(1);
        }
        Some(unit)
    }

    fn flush_input(&mut self) {
        self.edit_buf.clear();
        self.ready.clear();
        self.readable_bytes = 0;
    }

    fn emit_raw(&mut self, backend: &dyn SerialBackend, data: &[u8]) {
        if !self.output_stopped {
            backend.write_bytes(data);
            return;
        }
        for &b in data {
            if self.tx_pending.len() >= MAX_INPUT_BYTES {
                break;
            }
            self.tx_pending.push_back(b);
        }
    }

    fn flush_tx(&mut self, backend: &dyn SerialBackend) {
        if self.output_stopped || self.tx_pending.is_empty() {
            return;
        }
        let (a, b) = self.tx_pending.as_slices();
        if !a.is_empty() {
            backend.write_bytes(a);
        }
        if !b.is_empty() {
            backend.write_bytes(b);
        }
        self.tx_pending.clear();
    }

    fn write_cooked(&mut self, backend: &dyn SerialBackend, data: &[u8]) {
        if self.termios.c_oflag & (OPOST | ONLCR) != (OPOST | ONLCR) {
            self.emit_raw(backend, data);
            return;
        }
        let mut start = 0usize;
        for (i, &b) in data.iter().enumerate() {
            if b == b'\n' {
                if i > start {
                    self.emit_raw(backend, &data[start..i]);
                }
                self.emit_raw(backend, b"\r\n");
                start = i + 1;
            }
        }
        if start < data.len() {
            self.emit_raw(backend, &data[start..]);
        }
    }

    fn echo_byte(&mut self, backend: &dyn SerialBackend, byte: u8) {
        if byte == b'\n' {
            self.write_cooked(backend, b"\n");
        } else if byte < 0x20 && byte != b'\t' && byte != b'\r' {
            let repr = [b'^', byte + b'@'];
            self.emit_raw(backend, &repr);
        } else {
            self.emit_raw(backend, &[byte]);
        }
    }

    fn ingest_byte(&mut self, backend: &dyn SerialBackend, mut byte: u8) {
        let iflag = self.termios.c_iflag;
        let lflag = self.termios.c_lflag;
        if iflag & ISTRIP != 0 {
            byte &= 0x7f;
        }
        if byte == b'\r' {
            if iflag & IGNCR != 0 {
                return;
            }
            if iflag & ICRNL != 0 {
                byte = b'\n';
            }
        } else if byte == b'\n' && iflag & INLCR != 0 {
            byte = b'\r';
        }

        // ISIG 信号字符优先拦截（c_cc 为 0 表示禁用该特殊字符）。
        if lflag & ISIG != 0 && byte != 0 {
            let sig = if byte == self.termios.c_cc[VINTR] {
                Some(SIGINT)
            } else if byte == self.termios.c_cc[VQUIT] {
                Some(SIGQUIT)
            } else if byte == self.termios.c_cc[VSUSP] {
                Some(SIGTSTP)
            } else {
                None
            };
            if let Some(sig) = sig {
                if self.echo_enabled() {
                    self.echo_byte(backend, byte);
                }
                if lflag & NOFLSH == 0 {
                    self.flush_input();
                }
                if self.pending_signals.len() < 16 {
                    self.pending_signals.push_back(sig);
                }
                return;
            }
        }

        // IXON 软件流控：消费 VSTOP/VSTART 控制字符，暂停或恢复输出并刷出暂存字节。
        if iflag & IXON != 0 && byte != 0 {
            if byte == self.termios.c_cc[VSTOP] {
                self.output_stopped = true;
                return;
            }
            if byte == self.termios.c_cc[VSTART] {
                self.output_stopped = false;
                self.flush_tx(backend);
                return;
            }
        }

        if !self.is_canonical() {
            if self.echo_enabled() {
                self.echo_byte(backend, byte);
            }
            self.push_ready(ReadyUnit::Byte(byte));
            return;
        }

        // 规范行模式（ICANON）行编辑。
        let erase = self.termios.c_cc[VERASE];
        let kill = self.termios.c_cc[VKILL];
        let eof = self.termios.c_cc[VEOF];
        let werase = self.termios.c_cc[VWERASE];
        let eol = self.termios.c_cc[VEOL];
        let eol2 = self.termios.c_cc[VEOL2];

        if byte != 0 && (byte == erase || byte == 0x08) {
            if self.edit_buf.pop().is_some() && self.echo_enabled() && lflag & ECHOE != 0 {
                self.emit_raw(backend, b"\x08 \x08");
            }
            return;
        }
        if byte != 0 && byte == kill {
            let count = self.edit_buf.len();
            self.edit_buf.clear();
            if self.echo_enabled() && lflag & ECHOK != 0 {
                if lflag & ECHOE != 0 {
                    for _ in 0..count {
                        self.emit_raw(backend, b"\x08 \x08");
                    }
                } else {
                    self.write_cooked(backend, b"\n");
                }
            }
            return;
        }
        if byte != 0 && lflag & IEXTEN != 0 && byte == werase {
            let mut popped = 0usize;
            while self
                .edit_buf
                .last()
                .is_some_and(|&c| c == b' ' || c == b'\t')
            {
                self.edit_buf.pop();
                popped += 1;
            }
            while self
                .edit_buf
                .last()
                .is_some_and(|&c| c != b' ' && c != b'\t')
            {
                self.edit_buf.pop();
                popped += 1;
            }
            if self.echo_enabled() && lflag & ECHOE != 0 {
                for _ in 0..popped {
                    self.emit_raw(backend, b"\x08 \x08");
                }
            }
            return;
        }
        if byte != 0 && byte == eof {
            if self.edit_buf.is_empty() {
                self.push_ready(ReadyUnit::Eof);
            } else {
                let pending = core::mem::take(&mut self.edit_buf);
                for b in pending {
                    self.push_ready(ReadyUnit::Byte(b));
                }
                self.push_ready(ReadyUnit::Flush);
            }
            return;
        }
        let is_line_end = byte == b'\n' || (byte != 0 && (byte == eol || byte == eol2));
        if is_line_end {
            if self.echo_enabled() || (byte == b'\n' && lflag & ECHONL != 0) {
                self.echo_byte(backend, byte);
            }
            let pending = core::mem::take(&mut self.edit_buf);
            for b in pending {
                self.push_ready(ReadyUnit::Byte(b));
            }
            self.push_ready(ReadyUnit::LineEnd(byte));
            return;
        }

        // 始终为行终止符保留 1 字节空间，超出上限的普通字符被丢弃，但行编辑键与换行符仍可恢复。
        if self.edit_buf.len() < MAX_INPUT_BYTES - 1 {
            self.edit_buf.push(byte);
            if self.echo_enabled() {
                self.echo_byte(backend, byte);
            }
        }
    }

    fn drain_hardware(&mut self, backend: &dyn SerialBackend) {
        // 每次最多排空一轮缓冲容量，防止单次调用死循环；仅当就绪队列已满时停止排空，
        // 避免规范模式 edit_buf 写满后阻塞后续换行、退格或整行删除字符。
        for _ in 0..MAX_INPUT_BYTES {
            if self.ready.len() >= MAX_INPUT_BYTES {
                break;
            }
            let Some(byte) = backend.try_read_byte() else {
                break;
            };
            self.ingest_byte(backend, byte);
        }
    }
}

/// 带完整行规程与 `termios`/`winsize`/前台进程组状态的控制台终端。
pub struct TtyConsole {
    backend: Arc<dyn SerialBackend>,
    state: Mutex<TtyState>,
}

impl TtyConsole {
    pub fn new(backend: Arc<dyn SerialBackend>) -> Self {
        Self {
            backend,
            state: Mutex::new(TtyState::default()),
        }
    }

    /// 组间清理或新会话启动时复位为标准规范模式。
    pub fn reset(&self) {
        *self.state.lock() = TtyState::default();
    }

    /// 主动从硬件串口排空字节到环形队列，返回触发的 `(fg_pgrp, signals)` 列表。
    pub fn poll_input(&self) -> (usize, Vec<usize>) {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        let sigs: Vec<usize> = st.pending_signals.drain(..).collect();
        (st.fg_pgrp, sigs)
    }

    pub fn termios(&self) -> Termios {
        self.state.lock().termios.to_termios()
    }

    pub fn termios2(&self) -> Termios2 {
        self.state.lock().termios
    }

    pub fn set_termios(&self, next: Termios, flush_input: bool) {
        let mut st = self.state.lock();
        let next2 = Termios2::from_termios(next, st.termios.c_ispeed, st.termios.c_ospeed);
        self.apply_termios2_locked(&mut st, next2, flush_input);
    }

    pub fn set_termios2(&self, next: Termios2, flush_input: bool) {
        let mut st = self.state.lock();
        self.apply_termios2_locked(&mut st, next, flush_input);
    }

    fn apply_termios2_locked(&self, st: &mut TtyState, next: Termios2, flush_input: bool) {
        let was_canon = st.is_canonical();
        st.termios = next;
        if st.termios.c_iflag & IXON == 0 && st.output_stopped {
            st.output_stopped = false;
            st.flush_tx(self.backend.as_ref());
        }
        if flush_input {
            st.flush_input();
        } else if was_canon && !st.is_canonical() && !st.edit_buf.is_empty() {
            // 从规范模式切到原始模式时，将未提交的行编辑内容直接转交就绪队列。
            let pending = core::mem::take(&mut st.edit_buf);
            for b in pending {
                st.push_ready(ReadyUnit::Byte(b));
            }
        }
    }

    pub fn set_output_stopped(&self, stopped: bool) {
        let mut st = self.state.lock();
        st.output_stopped = stopped;
        if !stopped {
            st.flush_tx(self.backend.as_ref());
        }
    }

    pub fn output_stopped(&self) -> bool {
        self.state.lock().output_stopped
    }

    pub fn winsize(&self) -> Winsize {
        self.state.lock().winsize
    }

    /// 更新窗口尺寸，返回 `(changed, fg_pgrp)` 供调用方决定是否发送 `SIGWINCH`。
    pub fn set_winsize(&self, ws: Winsize) -> (bool, usize) {
        let mut st = self.state.lock();
        let changed = st.winsize.ws_row != ws.ws_row || st.winsize.ws_col != ws.ws_col;
        st.winsize = ws;
        (changed, st.fg_pgrp)
    }

    pub fn fg_pgrp(&self) -> usize {
        self.state.lock().fg_pgrp
    }

    pub fn set_fg_pgrp(&self, pgid: usize) {
        self.state.lock().fg_pgrp = pgid;
    }

    pub fn session_id(&self) -> usize {
        self.state.lock().session_id
    }

    pub fn set_session_id(&self, sid: usize) {
        self.state.lock().session_id = sid;
    }

    pub fn flush_input(&self) {
        self.state.lock().flush_input();
    }

    pub fn readable_bytes(&self) -> usize {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        st.readable_bytes
    }

    pub fn read_gen(&self) -> u64 {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        st.read_gen
    }

    pub fn has_eof_front(&self) -> bool {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        matches!(st.ready.front(), Some(ReadyUnit::Eof))
    }

    /// 检查针对特定读缓冲长度 `count` 是否已满足唤醒条件（`min(VMIN, count)`）。
    pub fn read_ready_for(&self, count: usize) -> bool {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        if st.is_canonical() {
            !st.ready.is_empty()
        } else {
            let vmin = st.termios.c_cc[VMIN] as usize;
            let vtime = st.termios.c_cc[VTIME];
            if vmin > 0 && vtime == 0 {
                let need = vmin.min(count).max(1);
                st.readable_bytes >= need || matches!(st.ready.front(), Some(ReadyUnit::Eof))
            } else {
                !st.ready.is_empty()
            }
        }
    }

    /// 供 `read()` 系统调用根据规范/非规范 `VMIN`/`VTIME` 判断是否立即读、返 0 或定时阻塞。
    pub fn read_wait_check(&self, count: usize, nonblocking: bool) -> TtyReadWait {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        if count == 0 {
            return TtyReadWait::ReturnZero;
        }
        if st.is_canonical() {
            return if !st.ready.is_empty() {
                TtyReadWait::Ready
            } else if nonblocking {
                TtyReadWait::Again
            } else {
                TtyReadWait::Block(1)
            };
        }
        if nonblocking {
            return if !st.ready.is_empty() {
                TtyReadWait::Ready
            } else {
                TtyReadWait::Again
            };
        }
        let vmin = st.termios.c_cc[VMIN] as usize;
        let vtime = st.termios.c_cc[VTIME];
        match (vmin, vtime) {
            (0, 0) => {
                if !st.ready.is_empty() {
                    TtyReadWait::Ready
                } else {
                    TtyReadWait::ReturnZero
                }
            }
            (0, t) => {
                if !st.ready.is_empty() {
                    TtyReadWait::Ready
                } else {
                    TtyReadWait::Timed(t)
                }
            }
            (min, 0) => {
                let need = min.min(count).max(1);
                if st.readable_bytes >= need || matches!(st.ready.front(), Some(ReadyUnit::Eof)) {
                    TtyReadWait::Ready
                } else {
                    TtyReadWait::Block(need)
                }
            }
            (min, t) => {
                let need = min.min(count).max(1);
                if st.readable_bytes >= need || matches!(st.ready.front(), Some(ReadyUnit::Eof)) {
                    TtyReadWait::Ready
                } else {
                    TtyReadWait::InterByte {
                        min: need,
                        tenths: t,
                    }
                }
            }
        }
    }
}

impl ConsoleIo for TtyConsole {
    fn tty(&self) -> Option<&TtyConsole> {
        Some(self)
    }

    fn read_ready(&self) -> bool {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        st.is_ready_locked()
    }

    fn read(&self, buf: &mut [u8]) -> Result<usize, FsError> {
        let mut st = self.state.lock();
        st.drain_hardware(self.backend.as_ref());
        if buf.is_empty() {
            return Ok(0);
        }
        let canonical = st.is_canonical();
        let mut n = 0usize;
        while n < buf.len() {
            match st.ready.front().copied() {
                None => break,
                Some(ReadyUnit::Byte(b)) => {
                    st.pop_ready();
                    buf[n] = b;
                    n += 1;
                }
                Some(ReadyUnit::LineEnd(b)) => {
                    st.pop_ready();
                    buf[n] = b;
                    n += 1;
                    if canonical {
                        break;
                    }
                }
                Some(ReadyUnit::Flush) => {
                    st.pop_ready();
                    if n > 0 {
                        break;
                    }
                }
                Some(ReadyUnit::Eof) => {
                    if n == 0 {
                        st.pop_ready();
                        return Ok(0);
                    }
                    break;
                }
            }
        }
        if n == 0 {
            Err(FsError::WouldBlock)
        } else {
            Ok(n)
        }
    }

    fn write(&self, data: &[u8]) -> Result<usize, FsError> {
        let mut st = self.state.lock();
        st.write_cooked(self.backend.as_ref(), data);
        Ok(data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockSerial {
        rx: Mutex<VecDeque<u8>>,
        tx: Mutex<Vec<u8>>,
    }

    impl MockSerial {
        fn push(&self, bytes: &[u8]) {
            self.rx.lock().extend(bytes.iter().copied());
        }
        fn take_tx(&self) -> Vec<u8> {
            core::mem::take(&mut *self.tx.lock())
        }
    }

    impl SerialBackend for MockSerial {
        fn try_read_byte(&self) -> Option<u8> {
            self.rx.lock().pop_front()
        }
        fn write_bytes(&self, data: &[u8]) {
            self.tx.lock().extend_from_slice(data);
        }
    }

    #[test]
    fn canonical_editing_echo_eof_and_onlcr() {
        let serial = Arc::new(MockSerial::default());
        let tty = TtyConsole::new(serial.clone());

        // 未收换行前规范模式不可读，收到 DEL 退格和 \r 后交付编辑后的整行并带回显。
        serial.push(b"ab\x7fc");
        assert!(!tty.read_ready());
        assert_eq!(tty.read(&mut [0u8; 8]), Err(FsError::WouldBlock));
        serial.push(b"\r");
        assert!(tty.read_ready());
        assert_eq!(tty.readable_bytes(), 3);
        let mut buf = [0u8; 8];
        assert_eq!(tty.read(&mut buf), Ok(3));
        assert_eq!(&buf[..3], b"ac\n");
        assert_eq!(serial.take_tx(), b"ab\x08 \x08c\r\n");

        // 空行 ^D 产生单次 EOF (0)，随后恢复 WouldBlock；非空行 ^D 立即刷出不附带 ^D。
        serial.push(b"\x04");
        assert!(tty.read_ready());
        assert_eq!(tty.read(&mut buf), Ok(0));
        assert!(!tty.read_ready());
        serial.push(b"hi\x04");
        assert_eq!(tty.read(&mut buf), Ok(2));
        assert_eq!(&buf[..2], b"hi");

        // OPOST|ONLCR 将输出 \n 转为 \r\n。
        let _ = serial.take_tx();
        assert_eq!(tty.write(b"x\ny\n"), Ok(4));
        assert_eq!(serial.take_tx(), b"x\r\ny\r\n");
    }

    #[test]
    fn raw_mode_preserves_cr_and_burst_input_without_loss() {
        let serial = Arc::new(MockSerial::default());
        let tty = TtyConsole::new(serial.clone());

        let mut t = tty.termios();
        t.c_iflag &= !(ICRNL | IXON);
        t.c_oflag &= !OPOST;
        t.c_lflag &= !(ICANON | ECHO | ISIG);
        t.c_cc[VMIN] = 0;
        t.c_cc[VTIME] = 0;
        tty.set_termios(t, false);

        // VMIN=0, VTIME=0 空队列立返 ReturnZero。
        assert_eq!(tty.read_wait_check(16, false), TtyReadWait::ReturnZero);
        assert_eq!(tty.read_wait_check(16, true), TtyReadWait::Again);

        // 模拟 Vim 串口成批输入（含 Esc 与 \r），必须原样保留 0x0d 且无回显。
        let burst = b"iFOCOS-VIM\x1b:wq\r";
        serial.push(burst);
        assert_eq!(tty.readable_bytes(), burst.len());
        let mut out = [0u8; 32];
        assert_eq!(tty.read(&mut out), Ok(burst.len()));
        assert_eq!(&out[..burst.len()], burst);
        assert!(serial.take_tx().is_empty());

        // 成批 256 字节零丢包。
        let big: Vec<u8> = (0u8..=255).collect();
        serial.push(&big);
        let _ = tty.poll_input();
        assert_eq!(tty.readable_bytes(), 256);
        let mut got = [0u8; 256];
        assert_eq!(tty.read(&mut got), Ok(256));
        assert_eq!(&got[..], &big[..]);

        // 原始模式输出直通，不做 ONLCR。
        assert_eq!(tty.write(b"a\nb"), Ok(3));
        assert_eq!(serial.take_tx(), b"a\nb");
    }

    #[test]
    fn isig_generates_signals_and_flushes_unless_noflsh() {
        let serial = Arc::new(MockSerial::default());
        let tty = TtyConsole::new(serial.clone());
        tty.set_fg_pgrp(42);
        serial.push(b"abc\x03");
        let (pgrp, sigs) = tty.poll_input();
        assert_eq!(pgrp, 42);
        assert_eq!(sigs, alloc::vec![SIGINT]);
        assert_eq!(tty.readable_bytes(), 0);
        assert!(!tty.read_ready());

        // VMIN=0, VTIME=2 报告 Timed(2)。
        let mut t = tty.termios();
        t.c_lflag &= !ICANON;
        t.c_cc[VMIN] = 0;
        t.c_cc[VTIME] = 2;
        tty.set_termios(t, true);
        assert_eq!(tty.read_wait_check(4, false), TtyReadWait::Timed(2));
    }

    #[test]
    fn vmin_respects_buffer_length_and_interbyte_wait() {
        let serial = Arc::new(MockSerial::default());
        let tty = TtyConsole::new(serial.clone());

        let mut t = tty.termios();
        t.c_lflag &= !(ICANON | ECHO | ISIG);
        t.c_cc[VMIN] = 5;
        t.c_cc[VTIME] = 0;
        tty.set_termios(t, true);

        // VMIN=5, VTIME=0, 请求 2 字节时只需等待 2 字节而非 5 字节。
        assert_eq!(tty.read_wait_check(2, false), TtyReadWait::Block(2));
        serial.push(b"a");
        assert!(!tty.read_ready_for(2));
        serial.push(b"b");
        assert!(tty.read_ready_for(2));
        assert_eq!(tty.read_wait_check(2, false), TtyReadWait::Ready);
        let mut buf = [0u8; 4];
        assert_eq!(tty.read(&mut buf[..2]), Ok(2));
        assert_eq!(&buf[..2], b"ab");

        // VMIN=4, VTIME=1 时，到达 1 字节不能直接 Ready，应进入 InterByte 等待凑齐或超时。
        t.c_cc[VMIN] = 4;
        t.c_cc[VTIME] = 1;
        tty.set_termios(t, true);
        assert_eq!(
            tty.read_wait_check(10, false),
            TtyReadWait::InterByte { min: 4, tenths: 1 }
        );
        serial.push(b"x");
        assert_eq!(
            tty.read_wait_check(10, false),
            TtyReadWait::InterByte { min: 4, tenths: 1 }
        );
        serial.push(b"yzw");
        assert_eq!(tty.read_wait_check(10, false), TtyReadWait::Ready);
    }

    #[test]
    fn canonical_full_edit_buffer_remains_recoverable() {
        let serial = Arc::new(MockSerial::default());
        let tty = TtyConsole::new(serial.clone());

        // 连续写入超过 4096 字节非换行符，再输入换行符，终端不能卡死且应提交完整一行。
        let filler = alloc::vec![b'a'; MAX_INPUT_BYTES + 16];
        serial.push(&filler);
        assert!(!tty.read_ready());
        // 退格 1 字节再补 'z' 和换行，确认编辑键和终止符仍可消费。
        serial.push(b"\x7fz\n");
        assert!(tty.read_ready());
        let mut out = alloc::vec![0u8; MAX_INPUT_BYTES + 16];
        let n = tty.read(&mut out).unwrap();
        assert_eq!(n, MAX_INPUT_BYTES);
        assert_eq!(out[n - 2], b'z');
        assert_eq!(out[n - 1], b'\n');
    }

    #[test]
    fn ixon_stops_and_resumes_output_without_queuing_flow_chars() {
        let serial = Arc::new(MockSerial::default());
        let tty = TtyConsole::new(serial.clone());

        // 默认开启 IXON：^S 消费并暂停输出，^Q 恢复并刷出暂存字节，不进入应用读队列。
        serial.push(b"\x13");
        let _ = tty.poll_input();
        assert!(tty.output_stopped());
        assert_eq!(tty.readable_bytes(), 0);
        assert_eq!(tty.write(b"hold\n"), Ok(5));
        assert!(serial.take_tx().is_empty());

        serial.push(b"\x11");
        let _ = tty.poll_input();
        assert!(!tty.output_stopped());
        assert_eq!(tty.readable_bytes(), 0);
        assert_eq!(serial.take_tx(), b"hold\r\n");
    }

    #[test]
    fn read_gen_tracks_epollet_new_lines_and_vmin_threshold() {
        let serial = Arc::new(MockSerial::default());
        let tty = TtyConsole::new(serial.clone());

        // 规范模式：队列非空时再提交新行仍应推进 read_gen 以再次触发 EPOLLET。
        let g0 = tty.read_gen();
        serial.push(b"a\n");
        let g1 = tty.read_gen();
        assert!(g1 > g0);
        serial.push(b"b\n");
        let g2 = tty.read_gen();
        assert!(g2 > g1);

        // 非规范 VMIN=3, VTIME=0：未凑齐 3 字节时不推进 read_gen，凑齐后及后续新字节推进。
        let mut t = tty.termios();
        t.c_lflag &= !(ICANON | ECHO | ISIG);
        t.c_cc[VMIN] = 3;
        t.c_cc[VTIME] = 0;
        tty.set_termios(t, true);
        let base = tty.read_gen();
        serial.push(b"12");
        assert!(!tty.read_ready());
        assert_eq!(tty.read_gen(), base);
        serial.push(b"3");
        assert!(tty.read_ready());
        let g3 = tty.read_gen();
        assert!(g3 > base);
        serial.push(b"4");
        assert!(tty.read_gen() > g3);
    }
}

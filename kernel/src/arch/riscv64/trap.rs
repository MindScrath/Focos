//! 单 hart 的 S/U 异常入口、Linux RISC-V 寄存器约定与 SBI TIME。

use core::arch::{asm, global_asm};
use core::mem::offset_of;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{local_irqs_enabled, read_time, with_local_irqs_disabled};

#[repr(C)]
#[derive(Clone, Default)]
pub struct UserContext {
    regs: [usize; 32],
    pc: usize,
    fp: [u64; 32],
    fcsr: usize,
    kernel_sp: usize,
}

impl UserContext {
    pub fn stack(&self) -> usize {
        self.regs[2]
    }

    pub fn set_tls(&mut self, address: usize) {
        self.regs[4] = address;
    }
    pub fn new(entry: usize, sp: usize) -> Self {
        let mut context = Self {
            pc: entry,
            ..Self::default()
        };
        context.set_stack(sp);
        context
    }

    pub fn set_stack(&mut self, sp: usize) {
        self.regs[2] = sp;
    }
    pub fn set_result(&mut self, value: isize) {
        self.regs[10] = value as usize;
    }
    pub fn finish_syscall(&mut self) {
        self.pc += 4;
    }
    pub fn pc(&self) -> usize {
        self.pc
    }
}

/// RV64 Linux rt_sigframe: siginfo_t, ucontext_t（含整数与 F/D 寄存器）。
pub const SIGNAL_FRAME_BYTES: usize = 1088;
const UCONTEXT: usize = 128;
const MCONTEXT: usize = UCONTEXT + 176;
pub const SIGNAL_RETURN_CODE: [u32; 2] = [0x08b0_0893, 0x0000_0073];

impl UserContext {
    pub fn signal_frame(
        &self,
        info: [u8; 128],
        mask: u64,
        alt: [usize; 3],
    ) -> [u8; SIGNAL_FRAME_BYTES] {
        let mut frame = [0; SIGNAL_FRAME_BYTES];
        frame[..128].copy_from_slice(&info);
        let mut word =
            |at: usize, value: usize| frame[at..at + 8].copy_from_slice(&value.to_le_bytes());
        for (i, value) in alt.into_iter().enumerate() {
            word(UCONTEXT + 16 + i * 8, value);
        }
        word(UCONTEXT + 40, mask as usize);
        word(MCONTEXT, self.pc);
        for i in 1..32 {
            word(MCONTEXT + 8 * i, self.regs[i]);
        }
        for i in 0..32 {
            word(MCONTEXT + 256 + 8 * i, self.fp[i] as usize);
        }
        word(MCONTEXT + 512, self.fcsr & 0xff);
        frame
    }

    pub fn start_handler(&mut self, signal: usize, handler: usize, frame: usize, restorer: usize) {
        self.pc = handler;
        self.regs[1] = restorer;
        self.regs[2] = frame;
        self.regs[10] = signal;
        self.regs[11] = frame;
        self.regs[12] = frame + UCONTEXT;
    }

    /// 仅恢复用户可控寄存器。内核栈、地址空间和特权状态始终由 trap 入口管理。
    pub fn restore_signal_frame(
        &mut self,
        frame: &[u8; SIGNAL_FRAME_BYTES],
        user_end: usize,
    ) -> Option<(u64, [usize; 3])> {
        let word = |at: usize| usize::from_le_bytes(frame[at..at + 8].try_into().unwrap());
        let pc = word(MCONTEXT);
        if pc >= user_end || pc & 1 != 0 || word(MCONTEXT + 16) >= user_end {
            return None;
        }
        self.pc = pc;
        for i in 1..32 {
            self.regs[i] = word(MCONTEXT + i * 8);
        }
        for i in 0..32 {
            self.fp[i] = word(MCONTEXT + 256 + i * 8) as u64;
        }
        self.fcsr = word(MCONTEXT + 512) & 0xff;
        Some((
            word(UCONTEXT + 40) as u64,
            core::array::from_fn(|i| word(UCONTEXT + 16 + i * 8)),
        ))
    }
}

#[repr(C)]
struct RawTrap {
    cause: usize,
    value: usize,
}

global_asm!(include_str!("trap.S"), pc = const offset_of!(UserContext, pc),
    fp = const offset_of!(UserContext, fp), fcsr = const offset_of!(UserContext, fcsr),
    kernel_sp = const offset_of!(UserContext, kernel_sp));

/// Linux RV64 的 rt_sigaction 使用三个 64 位字段，没有 sa_restorer 槽。
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct UserSignalAction {
    pub handler: usize,
    pub flags: usize,
    pub mask: u64,
}

impl UserSignalAction {
    pub fn decode(bytes: [u8; 24]) -> Self {
        Self {
            handler: usize::from_le_bytes(bytes[..8].try_into().unwrap()),
            flags: usize::from_le_bytes(bytes[8..16].try_into().unwrap()),
            mask: u64::from_le_bytes(bytes[16..].try_into().unwrap()),
        }
    }
    pub fn encode(self) -> [u8; 24] {
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(&self.handler.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.flags.to_le_bytes());
        bytes[16..].copy_from_slice(&self.mask.to_le_bytes());
        bytes
    }
}

unsafe extern "C" {
    fn focos_trap_entry();
    fn focos_enter_user(ctx: *mut UserContext, satp: usize) -> RawTrap;
}

const INTERRUPT: usize = 1 << (usize::BITS - 1);
const TIMER_IRQ: usize = INTERRUPT | 5;
const STIE: usize = 1 << 5;
static SUPERVISOR_TICKS: AtomicUsize = AtomicUsize::new(0);

pub enum UserEvent {
    Syscall {
        number: usize,
        args: [usize; 6],
    },
    Timer,
    Fault {
        signal: i32,
        cause: usize,
        address: usize,
        instruction_page_fault: bool,
        load_page_fault: bool,
        store_page_fault: bool,
    },
}

/// 安装共享异常入口；启动时保持 S 模式全局中断关闭。
///
/// # Safety
/// 仅限启动 hart，在有效内核栈上、关中断时初始化一次。
pub unsafe fn install_traps() {
    unsafe {
        asm!("csrw sscratch, zero", "csrw stvec, {}", in(reg) focos_trap_entry as *const () as usize);
    }
}

/// 在用户页表中运行到下一个异常，返回前恢复内核页表与栈。
///
/// # Safety
/// satp 必须是存活的用户页表，内核槽位须保持有效，调用时 SIE 关闭。
pub unsafe fn enter_user(ctx: &mut UserContext, satp: usize) -> UserEvent {
    let event = loop {
        let event = unsafe { focos_enter_user(ctx, satp) };
        if event.cause & INTERRUPT == 0 {
            break event;
        }
        if event.cause == TIMER_IRQ {
            return UserEvent::Timer;
        }
        mask_unhandled_irq(event.cause, "user");
    };
    match event.cause {
        8 => UserEvent::Syscall {
            number: ctx.regs[17],
            args: core::array::from_fn(|n| ctx.regs[10 + n]),
        },
        cause => UserEvent::Fault {
            signal: match cause {
                2 => 4,
                3 => 5,
                0 | 4 | 6 => 7,
                _ => 11,
            },
            cause,
            address: event.value,
            instruction_page_fault: cause == 12,
            load_page_fault: cause == 13,
            store_page_fault: cause == 15,
        },
    }
}

fn mask_unhandled_irq(cause: usize, origin: &str) {
    let irq = cause & !INTERRUPT;
    assert!(irq < usize::BITS as usize, "unsupported interrupt {irq}");
    // 尚无设备处理器的中断先在本 hart 屏蔽，避免 sret 回到同一条指令时反复触发。
    unsafe { asm!("csrc sie, {}", in(reg) 1usize << irq, options(nostack)) };
    crate::hal::console_write_fmt(format_args!(
        "irq: masked unhandled {origin} interrupt {irq}\n"
    ));
}

fn set_deadline(deadline: u64) {
    let error: isize;
    // SBI v0.2+ TIME.set_timer 使用绝对 tick；成功也会清除旧的 STIP。
    unsafe {
        asm!("ecall", inlateout("a0") deadline as usize => error,
        lateout("a1") _, in("a6") 0usize, in("a7") 0x54494d45usize, options(nostack));
    }
    assert_eq!(error, 0, "SBI TIME.set_timer failed");
}

pub struct Timer {
    pub frequency: u64,
    slice: u64,
}

impl Timer {
    pub fn start(frequency: u64) -> Self {
        assert!(frequency > 0);
        let timer = Self {
            frequency,
            slice: (frequency / 100).max(1),
        };
        timer.rearm();
        unsafe {
            asm!("csrs sie, {}", in(reg) STIE);
        }
        timer
    }

    pub fn rearm(&self) {
        set_deadline(self.next_tick());
    }

    pub fn slice(&self) -> u64 {
        self.slice
    }

    pub fn next_tick(&self) -> u64 {
        read_time().saturating_add(self.slice)
    }

    pub fn idle_until(&self, deadline: u64) {
        set_deadline(deadline);
        while read_time() < deadline {
            // STIE 已开启，SIE 保持关闭。pending 会唤醒 WFI，避免开中断与休眠间漏唤醒。
            unsafe {
                asm!("wfi", options(nostack));
            }
        }
        self.rearm();
    }

    pub fn stop(&self) {
        unsafe {
            asm!("csrc sie, {}", in(reg) STIE);
        }
        set_deadline(u64::MAX);
    }
}

#[unsafe(no_mangle)]
extern "C" fn focos_kernel_trap(cause: usize, address: usize, pc: usize) {
    if cause & INTERRUPT != 0 && cause != TIMER_IRQ {
        mask_unhandled_irq(cause, "kernel");
        return;
    }
    if cause != TIMER_IRQ {
        panic!("kernel trap cause={cause:#x} sepc={pc:#x} stval={address:#x}");
    }
    set_deadline(u64::MAX);
    SUPERVISOR_TICKS.fetch_add(1, Ordering::Relaxed);
}

fn timer_pending() -> bool {
    let pending: usize;
    unsafe {
        asm!("csrr {}, sip", out(reg) pending, options(nomem, nostack));
    }
    pending & STIE != 0
}

/// CORE-001 QEMU 专项：在嵌套临界区等到真实 STIP，分别核对进入时 SIE 开/关。
///
/// # Safety
/// 仅限单 hart 启动时，已安装异常向量、SIE 关闭且定时器尚未被调度器占用。
pub unsafe fn check_irq_delivery(frequency: u64) {
    unsafe {
        asm!("csrs sie, {}", in(reg) STIE);
    }
    for initially_enabled in [false, true] {
        if initially_enabled {
            unsafe {
                asm!("csrsi sstatus, 2");
            }
        }
        let before = SUPERVISOR_TICKS.load(Ordering::Relaxed);
        let limit = read_time().saturating_add(frequency);
        assert_eq!(local_irqs_enabled(), initially_enabled);
        let mut entries = 0;
        let once = with_local_irqs_disabled(|| {
            entries += 1;
            assert!(!local_irqs_enabled());
            entries
        });
        assert_eq!(once, 1);
        assert_eq!(local_irqs_enabled(), initially_enabled);
        let returned = with_local_irqs_disabled(|| {
            entries += 1;
            assert!(!local_irqs_enabled());
            set_deadline(read_time().saturating_add((frequency / 1000).max(1)));
            let inner = with_local_irqs_disabled(|| {
                entries += 1;
                assert!(!local_irqs_enabled());
                while !timer_pending() {
                    assert!(read_time() < limit, "timer never became pending");
                }
                42
            });
            assert!(!local_irqs_enabled());
            assert_eq!(SUPERVISOR_TICKS.load(Ordering::Relaxed), before);
            inner
        });
        assert_eq!((entries, returned), (3, 42));
        assert_eq!(local_irqs_enabled(), initially_enabled);
        if !initially_enabled {
            assert!(timer_pending());
            assert_eq!(SUPERVISOR_TICKS.load(Ordering::Relaxed), before);
            unsafe {
                asm!("csrsi sstatus, 2");
            }
        }
        while SUPERVISOR_TICKS.load(Ordering::Relaxed) == before {
            assert!(read_time() < limit, "pending timer not delivered");
        }
        unsafe {
            asm!("csrci sstatus, 2");
        }
        assert_eq!(SUPERVISOR_TICKS.load(Ordering::Relaxed), before + 1);
        crate::hal::console_write_fmt(format_args!(
            "timer: initial SIE={} restored, pending delivered once\n",
            usize::from(initially_enabled)
        ));
    }
    unsafe {
        asm!("csrc sie, {}", in(reg) STIE);
    }
    crate::hal::console_write("timer: pending masked and delivered\n");
    // 自检时挂起一个真实 SSIP。下一次进入用户态应屏蔽该源并从原 PC 继续。
    unsafe {
        asm!("csrsi sip, 2", "csrsi sie, 2", options(nostack));
    }
}

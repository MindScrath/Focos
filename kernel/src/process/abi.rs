//! 当前实现的 Linux asm-generic 系统调用号和用户 ABI 标志。
pub mod nr {
    pub const SETXATTR: usize = 5;
    pub const LSETXATTR: usize = 6;
    pub const FSETXATTR: usize = 7;
    pub const GETXATTR: usize = 8;
    pub const LGETXATTR: usize = 9;
    pub const FGETXATTR: usize = 10;
    pub const LISTXATTR: usize = 11;
    pub const LLISTXATTR: usize = 12;
    pub const FLISTXATTR: usize = 13;
    pub const REMOVEXATTR: usize = 14;
    pub const LREMOVEXATTR: usize = 15;
    pub const FREMOVEXATTR: usize = 16;
    pub const GETCWD: usize = 17;
    pub const EVENTFD2: usize = 19;
    pub const EPOLL_CREATE1: usize = 20;
    pub const EPOLL_CTL: usize = 21;
    pub const EPOLL_PWAIT: usize = 22;
    pub const DUP: usize = 23;
    pub const DUP3: usize = 24;
    pub const FCNTL: usize = 25;
    pub const INOTIFY_INIT1: usize = 26;
    pub const INOTIFY_ADD_WATCH: usize = 27;
    pub const INOTIFY_RM_WATCH: usize = 28;
    pub const IOCTL: usize = 29;
    pub const IOPRIO_SET: usize = 30;
    pub const IOPRIO_GET: usize = 31;
    pub const FLOCK: usize = 32;
    pub const MKNODAT: usize = 33;
    pub const MKDIRAT: usize = 34;
    pub const UNLINKAT: usize = 35;
    pub const SYMLINKAT: usize = 36;
    pub const LINKAT: usize = 37;
    pub const RENAMEAT: usize = 38;
    pub const UMOUNT2: usize = 39;
    pub const MOUNT: usize = 40;
    pub const STATFS: usize = 43;
    pub const FSTATFS: usize = 44;
    pub const TRUNCATE: usize = 45;
    pub const FTRUNCATE: usize = 46;
    pub const FALLOCATE: usize = 47;
    pub const FACCESSAT: usize = 48;
    pub const CHDIR: usize = 49;
    pub const FCHDIR: usize = 50;
    pub const CHROOT: usize = 51;
    pub const FCHMOD: usize = 52;
    pub const FCHMODAT: usize = 53;
    pub const FCHOWNAT: usize = 54;
    pub const FCHOWN: usize = 55;
    pub const OPENAT: usize = 56;
    pub const CLOSE: usize = 57;
    pub const PIPE2: usize = 59;
    pub const GETDENTS64: usize = 61;
    pub const LSEEK: usize = 62;
    pub const READ: usize = 63;
    pub const WRITE: usize = 64;
    pub const READV: usize = 65;
    pub const WRITEV: usize = 66;
    pub const PREAD64: usize = 67;
    pub const PWRITE64: usize = 68;
    pub const PREADV: usize = 69;
    pub const PWRITEV: usize = 70;
    pub const SENDFILE: usize = 71;
    pub const PSELECT6: usize = 72;
    pub const PPOLL: usize = 73;
    pub const SIGNALFD4: usize = 74;
    pub const VMSPLICE: usize = 75;
    pub const SPLICE: usize = 76;
    pub const TEE: usize = 77;
    pub const READLINKAT: usize = 78;
    pub const NEWFSTATAT: usize = 79;
    pub const FSTAT: usize = 80;
    pub const SYNC: usize = 81;
    pub const FSYNC: usize = 82;
    pub const FDATASYNC: usize = 83;
    pub const TIMERFD_CREATE: usize = 85;
    pub const TIMERFD_SETTIME: usize = 86;
    pub const TIMERFD_GETTIME: usize = 87;
    pub const UTIMENSAT: usize = 88;
    pub const CAPGET: usize = 90;
    pub const CAPSET: usize = 91;
    pub const PERSONALITY: usize = 92;
    pub const EXIT: usize = 93;
    pub const EXIT_GROUP: usize = 94;
    pub const WAITID: usize = 95;
    pub const SET_TID_ADDRESS: usize = 96;
    pub const UNSHARE: usize = 97;
    pub const FUTEX: usize = 98;
    pub const SET_ROBUST_LIST: usize = 99;
    pub const GET_ROBUST_LIST: usize = 100;
    pub const GETITIMER: usize = 102;
    pub const SETITIMER: usize = 103;
    pub const TIMER_CREATE: usize = 107;
    pub const TIMER_GETTIME: usize = 108;
    pub const TIMER_GETOVERRUN: usize = 109;
    pub const TIMER_SETTIME: usize = 110;
    pub const TIMER_DELETE: usize = 111;
    pub const KILL: usize = 129;
    pub const TKILL: usize = 130;
    pub const TGKILL: usize = 131;
    pub const SIGALTSTACK: usize = 132;
    pub const RT_SIGSUSPEND: usize = 133;
    pub const RT_SIGPENDING: usize = 136;
    pub const RT_SIGTIMEDWAIT: usize = 137;
    pub const RT_SIGRETURN: usize = 139;
    pub const NANOSLEEP: usize = 101;
    pub const CLOCK_SETTIME: usize = 112;
    pub const CLOCK_GETTIME: usize = 113;
    pub const CLOCK_GETRES: usize = 114;
    pub const CLOCK_NANOSLEEP: usize = 115;
    pub const SYSLOG: usize = 116;
    pub const SCHED_SETPARAM: usize = 118;
    pub const SCHED_SETSCHEDULER: usize = 119;
    pub const SCHED_GETSCHEDULER: usize = 120;
    pub const SCHED_GETPARAM: usize = 121;
    pub const SCHED_SETAFFINITY: usize = 122;
    pub const SCHED_GETAFFINITY: usize = 123;
    pub const SCHED_YIELD: usize = 124;
    pub const SCHED_GET_PRIORITY_MAX: usize = 125;
    pub const SCHED_GET_PRIORITY_MIN: usize = 126;
    pub const SCHED_RR_GET_INTERVAL: usize = 127;
    pub const RT_SIGACTION: usize = 134;
    pub const RT_SIGPROCMASK: usize = 135;
    pub const RT_SIGQUEUEINFO: usize = 138;
    pub const SETPRIORITY: usize = 140;
    pub const GETPRIORITY: usize = 141;
    pub const SETREGID: usize = 143;
    pub const SETGID: usize = 144;
    pub const SETREUID: usize = 145;
    pub const SETUID: usize = 146;
    pub const SETRESUID: usize = 147;
    pub const GETRESUID: usize = 148;
    pub const SETRESGID: usize = 149;
    pub const GETRESGID: usize = 150;
    pub const SETFSUID: usize = 151;
    pub const SETFSGID: usize = 152;
    pub const TIMES: usize = 153;
    pub const SETPGID: usize = 154;
    pub const GETPGID: usize = 155;
    pub const GETSID: usize = 156;
    pub const SETSID: usize = 157;
    pub const GETGROUPS: usize = 158;
    pub const SETGROUPS: usize = 159;
    pub const UNAME: usize = 160;
    pub const SETHOSTNAME: usize = 161;
    pub const SETDOMAINNAME: usize = 162;
    pub const GETRLIMIT: usize = 163;
    pub const SETRLIMIT: usize = 164;
    pub const SETNS: usize = 268;
    pub const PRLIMIT64: usize = 261;
    pub const GETRUSAGE: usize = 165;
    pub const UMASK: usize = 166;
    pub const PRCTL: usize = 167;
    pub const GETCPU: usize = 168;
    pub const GETTIMEOFDAY: usize = 169;
    pub const SETTIMEOFDAY: usize = 170;
    pub const GETPID: usize = 172;
    pub const GETPPID: usize = 173;
    pub const GETUID: usize = 174;
    pub const GETEUID: usize = 175;
    pub const GETGID: usize = 176;
    pub const GETEGID: usize = 177;
    pub const GETTID: usize = 178;
    pub const SYSINFO: usize = 179;
    pub const MQ_OPEN: usize = 180;
    pub const MQ_UNLINK: usize = 181;
    pub const MQ_TIMEDSEND: usize = 182;
    pub const MQ_TIMEDRECEIVE: usize = 183;
    pub const MQ_NOTIFY: usize = 184;
    pub const MQ_GETSETATTR: usize = 185;
    pub const MSGGET: usize = 186;
    pub const MSGCTL: usize = 187;
    pub const MSGRCV: usize = 188;
    pub const MSGSND: usize = 189;
    pub const SEMGET: usize = 190;
    pub const SEMCTL: usize = 191;
    pub const SEMTIMEDOP: usize = 192;
    pub const SEMOP: usize = 193;
    pub const SHMGET: usize = 194;
    pub const SHMCTL: usize = 195;
    pub const SHMAT: usize = 196;
    pub const SHMDT: usize = 197;
    pub const SOCKET: usize = 198;
    pub const SOCKETPAIR: usize = 199;
    pub const BIND: usize = 200;
    pub const LISTEN: usize = 201;
    pub const ACCEPT: usize = 202;
    pub const CONNECT: usize = 203;
    pub const GETSOCKNAME: usize = 204;
    pub const GETPEERNAME: usize = 205;
    pub const SENDTO: usize = 206;
    pub const RECVFROM: usize = 207;
    pub const SETSOCKOPT: usize = 208;
    pub const GETSOCKOPT: usize = 209;
    pub const SHUTDOWN: usize = 210;
    pub const SENDMSG: usize = 211;
    pub const RECVMSG: usize = 212;
    pub const RECVMMSG: usize = 243;
    pub const SENDMMSG: usize = 269;
    pub const READAHEAD: usize = 213;
    pub const BRK: usize = 214;
    pub const MUNMAP: usize = 215;
    pub const MREMAP: usize = 216;
    pub const CLONE: usize = 220;
    pub const EXECVE: usize = 221;
    pub const MMAP: usize = 222;
    pub const FADVISE64: usize = 223;
    pub const MPROTECT: usize = 226;
    pub const MSYNC: usize = 227;
    pub const MLOCK: usize = 228;
    pub const MUNLOCK: usize = 229;
    pub const MLOCKALL: usize = 230;
    pub const MUNLOCKALL: usize = 231;
    pub const MINCORE: usize = 232;
    pub const MADVISE: usize = 233;
    pub const ACCEPT4: usize = 242;
    pub const WAIT4: usize = 260;
    pub const PROCESS_VM_READV: usize = 270;
    pub const PROCESS_VM_WRITEV: usize = 271;
    pub const KCMP: usize = 272;
    pub const SCHED_SETATTR: usize = 274;
    pub const SCHED_GETATTR: usize = 275;
    pub const RENAMEAT2: usize = 276;
    pub const GETRANDOM: usize = 278;
    pub const MEMFD_CREATE: usize = 279;
    pub const MEMBARRIER: usize = 283;
    pub const MLOCK2: usize = 284;
    pub const COPY_FILE_RANGE: usize = 285;
    pub const PREADV2: usize = 286;
    pub const PWRITEV2: usize = 287;
    pub const STATX: usize = 291;
    pub const PIDFD_SEND_SIGNAL: usize = 424;
    pub const PIDFD_OPEN: usize = 434;
    pub const CLONE3: usize = 435;
    pub const CLOSE_RANGE: usize = 436;
    pub const PIDFD_GETFD: usize = 438;
    pub const FACCESSAT2: usize = 439;
    pub const EPOLL_PWAIT2: usize = 441;
    pub const FCHMODAT2: usize = 452;
}

pub const CSIGNAL: usize = 0xff;
pub const CLONE_VM: usize = 0x100;
pub const CLONE_FS: usize = 0x200;
pub const CLONE_FILES: usize = 0x400;
pub const CLONE_PIDFD: usize = 0x1000;
pub const CLONE_NEWCGROUP: usize = 0x0200_0000;
pub const CLONE_NEWNS: usize = 0x0002_0000;
pub const CLONE_NEWUSER: usize = 0x1000_0000;
pub const CLONE_NEWPID: usize = 0x2000_0000;
pub const CLONE_SYSVSEM: usize = 0x0004_0000;
pub const CLONE_NEWUTS: usize = 0x0400_0000;
pub const CLONE_NEWIPC: usize = 0x0800_0000;
pub const CLONE_NEWNET: usize = 0x4000_0000;
pub const CLONE_IO: usize = 0x8000_0000;
pub const CLONE_VFORK: usize = 0x4000;
pub const PIDFD_NONBLOCK: u32 = 0o4000;

pub const WNOHANG: u32 = 1;
pub const WUNTRACED: u32 = 2;
pub const WCONTINUED: u32 = 8;
pub const WALL: u32 = 0x4000_0000;
pub const WCLONE: u32 = 0x8000_0000;

pub const MAP_TYPE: usize = 0x0f;
pub const MAP_SHARED: usize = 1;
pub const MAP_PRIVATE: usize = 2;
pub const MAP_SHARED_VALIDATE: usize = 3;
pub const MAP_FIXED: usize = 0x10;
pub const MAP_ANONYMOUS: usize = 0x20;
pub const MAP_GROWSDOWN: usize = 0x0100;
pub const MAP_DENYWRITE: usize = 0x0800;
pub const MAP_EXECUTABLE: usize = 0x1000;
pub const MAP_LOCKED: usize = 0x2000;
pub const MAP_NORESERVE: usize = 0x4000;
pub const MAP_POPULATE: usize = 0x8000;
pub const MAP_NONBLOCK: usize = 0x10000;
pub const MAP_STACK: usize = 0x20000;
pub const MAP_FIXED_NOREPLACE: usize = 0x100000;

pub const LINUX_CAPABILITY_VERSION_1: u32 = 0x1998_0330;
pub const LINUX_CAPABILITY_VERSION_2: u32 = 0x2007_1026;
pub const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
pub const CAP_FOWNER: u64 = 1 << 3;
pub const CAP_LINUX_IMMUTABLE: u64 = 1 << 9;
pub const CAP_KILL: u64 = 1 << 5;
pub const CAP_SETGID: u64 = 1 << 6;
pub const CAP_SETUID: u64 = 1 << 7;
pub const CAP_SETPCAP: u64 = 1 << 8;
pub const CAP_SYS_CHROOT: u64 = 1 << 18;
pub const CAP_SYS_PTRACE: u64 = 1 << 19;
pub const CAP_SYS_ADMIN: u64 = 1 << 21;
pub const CAP_SYS_RESOURCE: u64 = 1 << 24;
pub const CAP_SYS_TIME: u64 = 1 << 25;
/// Linux 6.x `CAP_LAST_CAP = 40` 对应的 41 位全集掩码。
pub const CAP_FULL_SET: u64 = (1u64 << 41) - 1;
pub const SECBIT_NOROOT: u32 = 1 << 0;
pub const SECBIT_NO_SETUID_FIXUP: u32 = 1 << 2;
pub const SECBIT_KEEP_CAPS: u32 = 1 << 4;
pub const SECBIT_KEEP_CAPS_LOCKED: u32 = 1 << 5;

pub const SIGKILL: usize = 9;
pub const SIGSTOP: usize = 19;
pub const SIGXCPU: usize = 24;
pub const SIGXFSZ: usize = 25;
pub const UNMASKABLE_SIGNALS: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));
pub const SA_NOCLDWAIT: usize = 2;
pub const SA_NOCLDSTOP: usize = 1;
const SA_SIGINFO: usize = 4;
pub const SA_ONSTACK: usize = 0x0800_0000;
pub const SA_RESTART: usize = 0x1000_0000;
pub const SA_NODEFER: usize = 0x4000_0000;
pub const SA_RESETHAND: usize = 0x8000_0000;
pub const SUPPORTED_SA_FLAGS: usize =
    SA_NOCLDSTOP | SA_NOCLDWAIT | SA_SIGINFO | SA_ONSTACK | SA_RESTART | SA_NODEFER | SA_RESETHAND;

pub const MLOCK_ONFAULT: usize = 1;
pub const MCL_CURRENT: usize = 1;
pub const MCL_FUTURE: usize = 2;
pub const MCL_ONFAULT: usize = 4;

pub const RLIMIT_CPU: usize = 0;
pub const RLIMIT_FSIZE: usize = 1;
pub const RLIMIT_DATA: usize = 2;
pub const RLIMIT_STACK: usize = 3;
pub const RLIMIT_NPROC: usize = 6;
pub const RLIMIT_NOFILE: usize = 7;
pub const RLIMIT_MEMLOCK: usize = 8;
pub const RLIMIT_AS: usize = 9;
pub const RLIMIT_NICE: usize = 13;
pub const RLIMIT_RTPRIO: usize = 14;

/// RV64 Linux `struct timeval`（`include/uapi/linux/time.h`，16 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Timeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}
const _: () = assert!(core::mem::size_of::<Timeval>() == 16);
const _: () = assert!(core::mem::offset_of!(Timeval, tv_sec) == 0);
const _: () = assert!(core::mem::offset_of!(Timeval, tv_usec) == 8);

impl Timeval {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            tv_sec: i64::from_le_bytes(raw[0..8].try_into().unwrap()),
            tv_usec: i64::from_le_bytes(raw[8..16].try_into().unwrap()),
        }
    }

    pub fn checked_nonneg_ns(self) -> Option<u64> {
        if self.tv_sec < 0 || !(0..1_000_000).contains(&self.tv_usec) {
            return None;
        }
        (self.tv_sec as u64)
            .checked_mul(1_000_000_000)?
            .checked_add((self.tv_usec as u64) * 1_000)
    }
}

/// RV64 Linux `struct timezone`（`include/uapi/linux/time.h`，8 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Timezone {
    pub tz_minuteswest: i32,
    pub tz_dsttime: i32,
}
const _: () = assert!(core::mem::size_of::<Timezone>() == 8);
const _: () = assert!(core::mem::offset_of!(Timezone, tz_minuteswest) == 0);
const _: () = assert!(core::mem::offset_of!(Timezone, tz_dsttime) == 4);

impl Timezone {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            tz_minuteswest: i32::from_le_bytes(raw[0..4].try_into().unwrap()),
            tz_dsttime: i32::from_le_bytes(raw[4..8].try_into().unwrap()),
        }
    }

    pub const fn is_valid(self) -> bool {
        self.tz_minuteswest >= -15 * 60 && self.tz_minuteswest <= 15 * 60
    }
}

/// RV64 Linux `struct epoll_event`（`include/uapi/linux/eventpoll.h`，非 packed，16 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct EpollEvent {
    pub events: u32,
    pub _pad: u32,
    pub data: u64,
}
const _: () = assert!(core::mem::size_of::<EpollEvent>() == 16);
const _: () = assert!(core::mem::offset_of!(EpollEvent, events) == 0);
const _: () = assert!(core::mem::offset_of!(EpollEvent, data) == 8);

impl EpollEvent {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub const fn new(events: u32, data: u64) -> Self {
        Self {
            events,
            _pad: 0,
            data,
        }
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            events: u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            _pad: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            data: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
        }
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.events.to_le_bytes());
        out[4..8].copy_from_slice(&self._pad.to_le_bytes());
        out[8..16].copy_from_slice(&self.data.to_le_bytes());
        out
    }
}

/// RV64 Linux `struct __kernel_timespec`（`include/uapi/linux/time_types.h`，16 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}
const _: () = assert!(core::mem::size_of::<Timespec>() == 16);
const _: () = assert!(core::mem::offset_of!(Timespec, tv_sec) == 0);
const _: () = assert!(core::mem::offset_of!(Timespec, tv_nsec) == 8);

impl Timespec {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub const fn from_ns(ns: u64) -> Self {
        Self {
            tv_sec: (ns / 1_000_000_000) as i64,
            tv_nsec: (ns % 1_000_000_000) as i64,
        }
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            tv_sec: i64::from_le_bytes(raw[0..8].try_into().unwrap()),
            tv_nsec: i64::from_le_bytes(raw[8..16].try_into().unwrap()),
        }
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.tv_sec.to_le_bytes());
        out[8..16].copy_from_slice(&self.tv_nsec.to_le_bytes());
        out
    }

    pub fn checked_nonneg_ns(self) -> Option<u64> {
        if self.tv_sec < 0 || !(0..1_000_000_000).contains(&self.tv_nsec) {
            return None;
        }
        Some(
            (self.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(self.tv_nsec as u64),
        )
    }
}

/// RV64 Linux `struct __kernel_itimerspec`（`include/uapi/linux/time_types.h`，32 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Itimerspec {
    pub it_interval: Timespec,
    pub it_value: Timespec,
}
const _: () = assert!(core::mem::size_of::<Itimerspec>() == 32);
const _: () = assert!(core::mem::offset_of!(Itimerspec, it_interval) == 0);
const _: () = assert!(core::mem::offset_of!(Itimerspec, it_value) == 16);

impl Itimerspec {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub const fn from_ns(interval_ns: u64, value_ns: u64) -> Self {
        Self {
            it_interval: Timespec::from_ns(interval_ns),
            it_value: Timespec::from_ns(value_ns),
        }
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            it_interval: Timespec::from_bytes(raw[0..16].try_into().unwrap()),
            it_value: Timespec::from_bytes(raw[16..32].try_into().unwrap()),
        }
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..16].copy_from_slice(&self.it_interval.to_bytes());
        out[16..32].copy_from_slice(&self.it_value.to_bytes());
        out
    }
}

/// RV64 Linux `struct sigevent`（`include/uapi/asm-generic/siginfo.h`，64 字节）。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sigevent {
    pub sigev_value: u64,
    pub sigev_signo: i32,
    pub sigev_notify: i32,
    pub sigev_notify_tid: i32,
    pub _pad: [i32; 11],
}
const _: () = assert!(core::mem::size_of::<Sigevent>() == 64);
const _: () = assert!(core::mem::offset_of!(Sigevent, sigev_value) == 0);
const _: () = assert!(core::mem::offset_of!(Sigevent, sigev_signo) == 8);
const _: () = assert!(core::mem::offset_of!(Sigevent, sigev_notify) == 12);
const _: () = assert!(core::mem::offset_of!(Sigevent, sigev_notify_tid) == 16);

impl Sigevent {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        let mut pad = [0i32; 11];
        for (i, slot) in pad.iter_mut().enumerate() {
            let off = 20 + i * 4;
            *slot = i32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
        }
        Self {
            sigev_value: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            sigev_signo: i32::from_le_bytes(raw[8..12].try_into().unwrap()),
            sigev_notify: i32::from_le_bytes(raw[12..16].try_into().unwrap()),
            sigev_notify_tid: i32::from_le_bytes(raw[16..20].try_into().unwrap()),
            _pad: pad,
        }
    }
}

/// RV64 Linux `struct signalfd_siginfo`（`include/uapi/linux/signalfd.h`，128 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct SignalfdSiginfo {
    pub ssi_signo: u32,
    pub ssi_errno: i32,
    pub ssi_code: i32,
    pub ssi_pid: u32,
    pub ssi_uid: u32,
    pub ssi_fd: i32,
    pub ssi_tid: u32,
    pub ssi_band: u32,
    pub ssi_overrun: u32,
    pub ssi_trapno: u32,
    pub ssi_status: i32,
    pub ssi_int: i32,
    pub ssi_ptr: u64,
    pub ssi_utime: u64,
    pub ssi_stime: u64,
    pub ssi_addr: u64,
    pub ssi_addr_lsb: u16,
    pub __pad2: u16,
    pub ssi_syscall: i32,
    pub ssi_call_addr: u64,
    pub ssi_arch: u32,
    pub __pad: [u8; 28],
}
const _: () = assert!(core::mem::size_of::<SignalfdSiginfo>() == 128);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_signo) == 0x00);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_code) == 0x08);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_pid) == 0x0c);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_uid) == 0x10);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_tid) == 0x18);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_overrun) == 0x20);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_status) == 0x28);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_int) == 0x2c);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_ptr) == 0x30);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_addr) == 0x48);
const _: () = assert!(core::mem::offset_of!(SignalfdSiginfo, ssi_arch) == 0x60);

impl SignalfdSiginfo {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0x00..0x04].copy_from_slice(&self.ssi_signo.to_le_bytes());
        out[0x04..0x08].copy_from_slice(&self.ssi_errno.to_le_bytes());
        out[0x08..0x0c].copy_from_slice(&self.ssi_code.to_le_bytes());
        out[0x0c..0x10].copy_from_slice(&self.ssi_pid.to_le_bytes());
        out[0x10..0x14].copy_from_slice(&self.ssi_uid.to_le_bytes());
        out[0x14..0x18].copy_from_slice(&self.ssi_fd.to_le_bytes());
        out[0x18..0x1c].copy_from_slice(&self.ssi_tid.to_le_bytes());
        out[0x1c..0x20].copy_from_slice(&self.ssi_band.to_le_bytes());
        out[0x20..0x24].copy_from_slice(&self.ssi_overrun.to_le_bytes());
        out[0x24..0x28].copy_from_slice(&self.ssi_trapno.to_le_bytes());
        out[0x28..0x2c].copy_from_slice(&self.ssi_status.to_le_bytes());
        out[0x2c..0x30].copy_from_slice(&self.ssi_int.to_le_bytes());
        out[0x30..0x38].copy_from_slice(&self.ssi_ptr.to_le_bytes());
        out[0x38..0x40].copy_from_slice(&self.ssi_utime.to_le_bytes());
        out[0x40..0x48].copy_from_slice(&self.ssi_stime.to_le_bytes());
        out[0x48..0x50].copy_from_slice(&self.ssi_addr.to_le_bytes());
        out[0x50..0x52].copy_from_slice(&self.ssi_addr_lsb.to_le_bytes());
        out[0x52..0x54].copy_from_slice(&self.__pad2.to_le_bytes());
        out[0x54..0x58].copy_from_slice(&self.ssi_syscall.to_le_bytes());
        out[0x58..0x60].copy_from_slice(&self.ssi_call_addr.to_le_bytes());
        out[0x60..0x64].copy_from_slice(&self.ssi_arch.to_le_bytes());
        out[0x64..0x80].copy_from_slice(&self.__pad);
        out
    }
}

/// RV64 Linux `struct __user_cap_header_struct`（`include/uapi/linux/capability.h`，8 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct CapUserHeader {
    pub version: u32,
    pub pid: i32,
}
const _: () = assert!(core::mem::size_of::<CapUserHeader>() == 8);
const _: () = assert!(core::mem::offset_of!(CapUserHeader, version) == 0);
const _: () = assert!(core::mem::offset_of!(CapUserHeader, pid) == 4);

impl CapUserHeader {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            version: u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            pid: i32::from_le_bytes(raw[4..8].try_into().unwrap()),
        }
    }
}

/// RV64 Linux `struct __user_cap_data_struct`（`include/uapi/linux/capability.h`，12 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct CapUserData {
    pub effective: u32,
    pub permitted: u32,
    pub inheritable: u32,
}
const _: () = assert!(core::mem::size_of::<CapUserData>() == 12);
const _: () = assert!(core::mem::offset_of!(CapUserData, effective) == 0);
const _: () = assert!(core::mem::offset_of!(CapUserData, permitted) == 4);
const _: () = assert!(core::mem::offset_of!(CapUserData, inheritable) == 8);

impl CapUserData {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            effective: u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            permitted: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            inheritable: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
        }
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.effective.to_le_bytes());
        out[4..8].copy_from_slice(&self.permitted.to_le_bytes());
        out[8..12].copy_from_slice(&self.inheritable.to_le_bytes());
        out
    }
}

/// RV64 Linux `struct clone_args`（`include/uapi/linux/sched.h`，88 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct CloneArgs {
    pub flags: u64,
    pub pidfd: u64,
    pub child_tid: u64,
    pub parent_tid: u64,
    pub exit_signal: u64,
    pub stack: u64,
    pub stack_size: u64,
    pub tls: u64,
    pub set_tid: u64,
    pub set_tid_size: u64,
    pub cgroup: u64,
}
const _: () = assert!(core::mem::size_of::<CloneArgs>() == 88);
const _: () = assert!(core::mem::offset_of!(CloneArgs, flags) == 0);
const _: () = assert!(core::mem::offset_of!(CloneArgs, pidfd) == 8);
const _: () = assert!(core::mem::offset_of!(CloneArgs, child_tid) == 16);
const _: () = assert!(core::mem::offset_of!(CloneArgs, parent_tid) == 24);
const _: () = assert!(core::mem::offset_of!(CloneArgs, exit_signal) == 32);
const _: () = assert!(core::mem::offset_of!(CloneArgs, stack) == 40);
const _: () = assert!(core::mem::offset_of!(CloneArgs, stack_size) == 48);
const _: () = assert!(core::mem::offset_of!(CloneArgs, tls) == 56);
const _: () = assert!(core::mem::offset_of!(CloneArgs, set_tid) == 64);
const _: () = assert!(core::mem::offset_of!(CloneArgs, set_tid_size) == 72);
const _: () = assert!(core::mem::offset_of!(CloneArgs, cgroup) == 80);

impl CloneArgs {
    pub const SIZE_VER0: usize = 64;
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        let u = |off: usize| u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
        Self {
            flags: u(0),
            pidfd: u(8),
            child_tid: u(16),
            parent_tid: u(24),
            exit_signal: u(32),
            stack: u(40),
            stack_size: u(48),
            tls: u(56),
            set_tid: u(64),
            set_tid_size: u(72),
            cgroup: u(80),
        }
    }
}

/// RV64 Linux `struct kcmp_epoll_slot`（`include/uapi/linux/kcmp.h`，12 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KcmpEpollSlot {
    pub efd: u32,
    pub tfd: u32,
    pub toff: u32,
}
const _: () = assert!(core::mem::size_of::<KcmpEpollSlot>() == 12);
const _: () = assert!(core::mem::offset_of!(KcmpEpollSlot, efd) == 0);
const _: () = assert!(core::mem::offset_of!(KcmpEpollSlot, tfd) == 4);
const _: () = assert!(core::mem::offset_of!(KcmpEpollSlot, toff) == 8);

impl KcmpEpollSlot {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            efd: u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            tfd: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            toff: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
        }
    }
}

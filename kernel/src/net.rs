//! 与架构、板型无关的回环网络栈。
//!
//! 只接一个 `smoltcp` 实例，底层用 `phy::Loopback`，因此不需要真实网卡。
//! 换到真板时替换 `Device` 实现即可，上层 socket 表不动。

use alloc::rc::Rc;
use alloc::vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Loopback, Medium};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpCidr, IpListenEndpoint};
pub use smoltcp::wire::{IpAddress, IpEndpoint};
use spin::Mutex;

/// 与 Linux errno 对齐的错误码。
pub const EBADF: isize = 9;
pub const EAGAIN: isize = 11;
pub const EINVAL: isize = 22;
pub const EOPNOTSUPP: isize = 95;
pub const EADDRINUSE: isize = 98;
pub const ENETDOWN: isize = 100;
pub const ECONNREFUSED: isize = 111;
pub const ENOTCONN: isize = 107;
pub const EINPROGRESS: isize = 115;

const RX_CAPACITY: usize = 8192;
const TX_CAPACITY: usize = 8192;
const UDP_SLOTS: usize = 8;
const UDP_SIZE: usize = 4096;
/// 回环上握手在同一轮 poll 里就能走完，给一个上限避免死循环。
const CONNECT_POLLS: usize = 32;
/// 关闭前把发送队列和 FIN 推出去的机会次数。
const DRAIN_POLLS: usize = 8;
const EPHEMERAL_BASE: u16 = 49152;
const EPHEMERAL_LAST: u16 = 60999;

static STACK: Mutex<Option<Stack>> = Mutex::new(None);
static NEXT_EPHEMERAL: AtomicU16 = AtomicU16::new(EPHEMERAL_BASE);
static MICROS_PER_TICK: AtomicU64 = AtomicU64::new(1);

struct Stack {
    iface: Interface,
    device: Loopback,
    sockets: SocketSet<'static>,
}

/// 一个 socket 在协议栈里的位置和状态。多个 FD 可以共享同一个 `Socket`。
///
/// 内部用 `RefCell`，单核内核里只需要引用计数，不需要跨线程共享，所以用 `Rc`。
pub struct Socket {
    inner: RefCell<Inner>,
}

struct Inner {
    handle: SocketHandle,
    kind: Kind,
    removed: bool,
    nonblocking: bool,
    /// 已 `connect` 的 UDP 目标。
    peer: Option<IpEndpoint>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Tcp,
    Udp,
}

/// 单调时钟。宿主单测没有平台时钟，固定返回 0，只验证纯逻辑。
#[cfg(target_arch = "riscv64")]
fn ticks() -> u64 {
    crate::hal::read_time()
}

#[cfg(not(target_arch = "riscv64"))]
fn ticks() -> u64 {
    0
}

fn now() -> Instant {
    // 不能在这里再锁 STACK：调用方可能已经持有它，自旋锁不可重入。
    let micros =
        (ticks() as u128 * MICROS_PER_TICK.load(Ordering::Relaxed) as u128 / 1_000_000) as i64;
    Instant::from_micros(micros)
}

/// 在给定频率下初始化回环栈。重复调用只更新频率。
pub fn init(frequency: u64) {
    MICROS_PER_TICK.store(1_000_000 / frequency.max(1), Ordering::Relaxed);
    let mut guard = STACK.lock();
    if guard.is_some() {
        return;
    }
    let mut device = Loopback::new(Medium::Ip);
    let mut config = Config::new(HardwareAddress::Ip);
    config.random_seed = ticks();
    let stamp = Instant::ZERO;
    let mut iface = Interface::new(config, &mut device, stamp);
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
    });
    *guard = Some(Stack {
        iface,
        device,
        sockets: SocketSet::new(vec![]),
    });
}

/// 推进协议栈：收包、丢包、重传计时都靠它。
pub fn poll() {
    let mut guard = STACK.lock();
    if let Some(stack) = guard.as_mut() {
        poll_locked(stack);
    }
}

fn poll_locked(stack: &mut Stack) {
    let stamp = now();
    stack
        .iface
        .poll(stamp, &mut stack.device, &mut stack.sockets);
}

fn with_stack<R>(f: impl FnOnce(&mut Stack) -> Result<R, isize>) -> Result<R, isize> {
    let mut guard = STACK.lock();
    let stack = guard.as_mut().ok_or(ENETDOWN)?;
    poll_locked(stack);
    f(stack)
}

impl Socket {
    fn new(handle: SocketHandle, kind: Kind) -> Self {
        Self {
            inner: RefCell::new(Inner {
                handle,
                kind,
                removed: false,
                nonblocking: false,
                peer: None,
            }),
        }
    }

    pub fn kind(&self) -> Kind {
        self.inner.borrow().kind
    }

    pub fn set_nonblocking(&self, nonblocking: bool) {
        self.inner.borrow_mut().nonblocking = nonblocking;
    }

    pub fn nonblocking(&self) -> bool {
        self.inner.borrow().nonblocking
    }

    fn handle(&self) -> SocketHandle {
        self.inner.borrow().handle
    }

    /// 有数据可读，或者对端已关闭（读会返回 0）。
    pub fn read_ready(&self) -> bool {
        let kind = self.inner.borrow().kind;
        with_stack(|stack| {
            let handle = self.handle();
            Ok(match kind {
                Kind::Tcp => {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    socket.can_recv() || !socket.may_recv()
                }
                Kind::Udp => stack.sockets.get_mut::<udp::Socket>(handle).can_recv(),
            })
        })
        .unwrap_or(false)
    }

    /// 读一段数据。TCP 返回 0 表示对端已关闭；无数据且非阻塞返回 `EAGAIN`。
    pub fn read(&self, dst: &mut [u8]) -> Result<usize, isize> {
        let kind = self.inner.borrow().kind;
        with_stack(|stack| {
            let handle = self.handle();
            match kind {
                Kind::Tcp => {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    match socket.recv_slice(dst) {
                        Ok(n) => Ok(n),
                        Err(_) if !socket.may_recv() => Ok(0),
                        Err(_) => Err(EAGAIN),
                    }
                }
                Kind::Udp => {
                    let socket = stack.sockets.get_mut::<udp::Socket>(handle);
                    match socket.recv_slice(dst) {
                        Ok((n, _)) => Ok(n),
                        Err(_) => Err(EAGAIN),
                    }
                }
            }
        })
    }

    /// 读一段数据并给出源地址。
    pub fn recv_from(&self, dst: &mut [u8]) -> Result<(usize, Option<IpEndpoint>), isize> {
        let kind = self.inner.borrow().kind;
        with_stack(|stack| {
            let handle = self.handle();
            match kind {
                Kind::Tcp => {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    let remote = socket.remote_endpoint();
                    match socket.recv_slice(dst) {
                        Ok(n) => Ok((n, remote)),
                        Err(_) if !socket.may_recv() => Ok((0, remote)),
                        Err(_) => Err(EAGAIN),
                    }
                }
                Kind::Udp => {
                    let socket = stack.sockets.get_mut::<udp::Socket>(handle);
                    match socket.recv_slice(dst) {
                        Ok((n, meta)) => Ok((n, Some(meta.endpoint))),
                        Err(_) => Err(EAGAIN),
                    }
                }
            }
        })
    }

    /// 写一段数据。`dst` 只对 UDP 有意义；TCP 用已建立的连接。
    pub fn write(&self, src: &[u8], dst: Option<IpEndpoint>) -> Result<usize, isize> {
        let kind = self.inner.borrow().kind;
        let peer = self.inner.borrow().peer;
        with_stack(|stack| {
            let handle = self.handle();
            match kind {
                Kind::Tcp => {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    if !socket.may_send() {
                        return Err(ENOTCONN);
                    }
                    match socket.send_slice(src) {
                        Ok(0) => Err(EAGAIN),
                        Ok(n) => Ok(n),
                        Err(_) => Err(EAGAIN),
                    }
                }
                Kind::Udp => {
                    let target = dst.or(peer).ok_or(EINVAL)?;
                    let socket = stack.sockets.get_mut::<udp::Socket>(handle);
                    socket
                        .send_slice(src, target)
                        .map(|()| src.len())
                        .map_err(|_| EAGAIN)
                }
            }
        })
    }

    pub fn shutdown(&self) -> Result<(), isize> {
        if self.kind() != Kind::Tcp {
            return Ok(());
        }
        with_stack(|stack| {
            stack.sockets.get_mut::<tcp::Socket>(self.handle()).close();
            Ok(())
        })
    }

    /// 本端地址；还没绑定时返回 `None`。
    pub fn local_endpoint(&self) -> Option<IpEndpoint> {
        with_stack(|stack| {
            Ok(match self.kind() {
                Kind::Tcp => stack
                    .sockets
                    .get::<tcp::Socket>(self.handle())
                    .local_endpoint(),
                Kind::Udp => {
                    let endpoint = stack.sockets.get::<udp::Socket>(self.handle()).endpoint();
                    Some(IpEndpoint::new(
                        endpoint.addr.unwrap_or(IpAddress::v4(127, 0, 0, 1)),
                        endpoint.port,
                    ))
                }
            })
        })
        .ok()
        .flatten()
    }

    /// 对端地址；没有连接时返回 `None`。
    pub fn peer_endpoint(&self) -> Option<IpEndpoint> {
        match self.kind() {
            Kind::Tcp => with_stack(|stack| {
                Ok(stack
                    .sockets
                    .get::<tcp::Socket>(self.handle())
                    .remote_endpoint())
            })
            .ok()
            .flatten(),
            Kind::Udp => self.inner.borrow().peer,
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let mut inner = self.inner.borrow_mut();
        if inner.removed {
            return;
        }
        inner.removed = true;
        let handle = inner.handle;
        let kind = inner.kind;
        drop(inner);
        let mut guard = STACK.lock();
        let Some(stack) = guard.as_mut() else {
            return;
        };
        if kind == Kind::Tcp {
            // 直接摘掉 socket 会把还没发出去的字节连同 FIN 一起丢掉，
            // 先关闭再空转几轮，让回环把剩余数据交付出去。
            let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
            if socket.is_open() {
                socket.close();
            }
            for _ in 0..DRAIN_POLLS {
                poll_locked(stack);
            }
        }
        stack.sockets.remove(handle);
    }
}

/// 建一个 TCP/UDP socket。参数用 Linux 的 `AF_INET`、`SOCK_STREAM`/`SOCK_DGRAM`。
pub fn socket(domain: usize, sock_type: usize, protocol: usize) -> Result<Rc<Socket>, isize> {
    const AF_INET: usize = 2;
    const SOCK_STREAM: usize = 1;
    const SOCK_DGRAM: usize = 2;
    if domain != AF_INET {
        return Err(EOPNOTSUPP);
    }
    let kind = match sock_type & 0xf {
        SOCK_STREAM => Kind::Tcp,
        SOCK_DGRAM => Kind::Udp,
        _ => return Err(EOPNOTSUPP),
    };
    let want = match kind {
        Kind::Tcp => 6,
        Kind::Udp => 17,
    };
    if protocol != 0 && protocol != want {
        return Err(EOPNOTSUPP);
    }
    with_stack(|stack| {
        let handle = match kind {
            Kind::Tcp => stack.sockets.add(tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; RX_CAPACITY]),
                tcp::SocketBuffer::new(vec![0; TX_CAPACITY]),
            )),
            Kind::Udp => stack.sockets.add(udp::Socket::new(
                udp::PacketBuffer::new(
                    vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
                    vec![0; UDP_SIZE],
                ),
                udp::PacketBuffer::new(
                    vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
                    vec![0; UDP_SIZE],
                ),
            )),
        };
        Ok(Rc::new(Socket::new(handle, kind)))
    })
}

fn listen_endpoint(addr: IpAddress, port: u16) -> IpListenEndpoint {
    IpListenEndpoint {
        addr: (!addr.is_unspecified()).then_some(addr),
        port,
    }
}

pub fn bind(socket: &Socket, addr: IpAddress, port: u16) -> Result<(), isize> {
    if port == 0 {
        return Err(EINVAL);
    }
    let kind = socket.kind();
    with_stack(|stack| {
        let handle = socket.handle();
        match kind {
            // smoltcp 的 TCP 监听就是 socket 进入 Listen，没有单独的 bind 状态。
            Kind::Tcp => stack
                .sockets
                .get_mut::<tcp::Socket>(handle)
                .listen(listen_endpoint(addr, port))
                .map_err(|_| EADDRINUSE),
            Kind::Udp => stack
                .sockets
                .get_mut::<udp::Socket>(handle)
                .bind(listen_endpoint(addr, port))
                .map_err(|_| EADDRINUSE),
        }
    })
}

pub fn listen(socket: &Socket, _backlog: usize) -> Result<(), isize> {
    if socket.kind() != Kind::Tcp {
        return Err(EOPNOTSUPP);
    }
    with_stack(|stack| {
        let tcp = stack.sockets.get_mut::<tcp::Socket>(socket.handle());
        if tcp.listen_endpoint().port == 0 {
            return Err(EINVAL);
        }
        Ok(())
    })
}

pub fn connect(socket: &Socket, addr: IpAddress, port: u16) -> Result<(), isize> {
    match socket.kind() {
        Kind::Udp => {
            socket.inner.borrow_mut().peer = Some(IpEndpoint::new(addr, port));
            return Ok(());
        }
        Kind::Tcp => {}
    }
    let local = next_port();
    with_stack(|stack| {
        stack
            .sockets
            .get_mut::<tcp::Socket>(socket.handle())
            .connect(
                stack.iface.context(),
                IpEndpoint::new(addr, port),
                listen_endpoint(IpAddress::v4(0, 0, 0, 0), local),
            )
            .map_err(|_| EINVAL)?;
        // 回环上握手是同步推进的，转几轮就能定下来。
        for _ in 0..CONNECT_POLLS {
            poll_locked(stack);
            let state = stack.sockets.get::<tcp::Socket>(socket.handle()).state();
            match state {
                tcp::State::Established => return Ok(()),
                tcp::State::Closed => return Err(ECONNREFUSED),
                _ => {}
            }
        }
        Err(EINPROGRESS)
    })
}

fn next_port() -> u16 {
    let port = NEXT_EPHEMERAL.fetch_add(1, Ordering::Relaxed);
    if port > EPHEMERAL_LAST {
        NEXT_EPHEMERAL.store(EPHEMERAL_BASE, Ordering::Relaxed);
        EPHEMERAL_BASE
    } else {
        port
    }
}

/// 取出已经建立的连接。
///
/// smoltcp 没有排队模型：监听 socket 自己会变成 Established。所以这里返回的是
/// 同一个连接的另一个引用，应用关掉监听 fd 也不影响已接受的连接。第二次
/// `accept` 在连接被关闭、应用重新 `listen` 之前一律返回 `EAGAIN`。
pub fn accept(socket: &Rc<Socket>) -> Result<Rc<Socket>, isize> {
    if socket.kind() != Kind::Tcp {
        return Err(EOPNOTSUPP);
    }
    with_stack(
        |stack| match stack.sockets.get::<tcp::Socket>(socket.handle()).state() {
            tcp::State::Established => Ok(Rc::clone(socket)),
            tcp::State::Closed => Err(ECONNREFUSED),
            _ => Err(EAGAIN),
        },
    )
}

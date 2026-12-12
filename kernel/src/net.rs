//! 与架构、板型无关的回环网络栈。
//!
//! 只接一个 `smoltcp` 实例，底层用 `phy::Loopback`，因此不需要真实网卡。
//! 换到真板时替换 `Device` 实现即可，上层 socket 表不动。

use alloc::collections::VecDeque;
use alloc::rc::{Rc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Loopback, Medium};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpCidr, IpListenEndpoint};
pub use smoltcp::wire::{IpAddress, IpEndpoint};
use spin::Mutex;

/// 与 Linux errno 对齐的错误码。
pub const EAGAIN: isize = 11;
pub const ENOMEM: isize = 12;
pub const EINVAL: isize = 22;
pub const EPIPE: isize = 32;
pub const EOPNOTSUPP: isize = 95;
pub const EAFNOSUPPORT: isize = 97;
pub const EADDRINUSE: isize = 98;
pub const ENETDOWN: isize = 100;
pub const ENOTCONN: isize = 107;
pub const ECONNREFUSED: isize = 111;
pub const EINPROGRESS: isize = 115;

const RX_CAPACITY: usize = 8192;
const TX_CAPACITY: usize = 8192;
const UDP_SLOTS: usize = 8;
const UDP_SIZE: usize = 4096;
/// 回环上握手在同一轮 poll 里就能走完，给一个上限避免死循环。
const CONNECT_POLLS: usize = 32;
/// 关闭前把发送队列和 FIN 推出去的机会次数。
const DRAIN_POLLS: usize = 8;
/// 半连接最长等多久，单位秒。
const HANDSHAKE_TIMEOUT_SECONDS: u64 = 20;

/// 换算成平台 tick，避免换板后时长漂移。
fn handshake_timeout_ticks(frequency: u64) -> u64 {
    frequency.max(1).saturating_mul(HANDSHAKE_TIMEOUT_SECONDS)
}
/// 每个监听 FD 最多开几个监听槽，用来接住同一批到达的并行连接。
const MAX_LISTEN_SLOTS: usize = 8;
const EPHEMERAL_BASE: u16 = 49152;
const EPHEMERAL_LAST: u16 = 60999;

static STACK: Mutex<Option<Stack>> = Mutex::new(None);
/// 登记所有监听 FD，`poll` 才能在逐包处理时给它们补监听槽。
static LISTENERS: Mutex<Vec<ListenerEntry>> = Mutex::new(Vec::new());

/// `Rc` 家族的指针不是 `Send`，但这里是单核内核，登记表只在本 hart 上使用，
/// 放在自旋锁里只是为了防重入，不会有跨核访问。
struct ListenerEntry(Weak<Socket>);
unsafe impl Send for ListenerEntry {}
static NEXT_EPHEMERAL: AtomicU16 = AtomicU16::new(EPHEMERAL_BASE);
/// 平台时钟频率。`Instant` 要的是微秒，不能把「每 tick 多少微秒」整除后丢掉精度。
static TIMEBASE_HZ: AtomicU64 = AtomicU64::new(1_000_000);

struct Stack {
    iface: Interface,
    device: Loopback,
    sockets: SocketSet<'static>,
    /// bind 与主动连接占用的本地端口。accept 的子连接不重复占用。
    bound_tcp: Vec<(IpAddress, u16)>,
}

/// 一个 socket 在协议栈里的位置和状态。多个 FD 可以共享同一个 `Socket`。
/// 内部用 `RefCell`，单核内核里只需要引用计数，所以用 `Rc`。
pub struct Socket {
    inner: RefCell<Inner>,
    ipv6: bool,
    shut_read: Cell<bool>,
    shut_write: Cell<bool>,
    /// 相对接收超时，单位为时钟 tick。None 表示无限等待，Some(0) 表示立即超时。
    pub(crate) recv_timeout_ticks: Cell<Option<u64>>,
    last_events: Cell<Events>,
    generations: Cell<(u64, u64, u64)>,
}

#[derive(Clone, Copy, Default)]
pub struct Events {
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
    pub error: bool,
}

enum Inner {
    Tcp(TcpState),
    Udp(UdpState),
}

struct TcpState {
    /// 当前监听槽。一旦它离开 Listen，就移交给 `pending` 并在这里补一个新的。
    handle: SocketHandle,
    /// 是否已经发起过 connect。用来区分"还没开始"和"连过又回到 Closed（失败）"。
    connecting: bool,
    /// 记录成功握手，区分未连接的 Closed 和连接结束后的 EOF。
    connected: bool,
    listening: bool,
    /// bind 过的本地地址和端口。补监听槽时要用同一个端口。
    local: Option<(IpAddress, u16)>,
    backlog: usize,
    /// 已从监听槽移交出来、还没被 accept 取走的连接（含握手中的半连接）。
    pending: VecDeque<PendingConnection>,
    removed: bool,
}

/// 一条已经离开监听槽的连接。`since` 是移出时刻，用来做超时回收。
struct PendingConnection {
    handle: SocketHandle,
    since: u64,
}

impl TcpState {
    /// 首次观察到握手完成就记住结果。不能要求调用方额外读取 SO_ERROR。
    fn observe(&mut self, phase: tcp::State) {
        if self.connecting && connect_completed(phase) {
            self.connecting = false;
            self.connected = true;
        }
    }
}

struct UdpState {
    handle: SocketHandle,
    bound_addr: Option<IpAddress>,
    peer: Option<IpEndpoint>,
    removed: bool,
}

fn ticks() -> u64 {
    #[cfg(target_arch = "riscv64")]
    {
        crate::hal::read_time()
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        0
    }
}

fn now() -> Instant {
    // 不能在这里锁 STACK：调用方可能已经持有它，自旋锁不可重入。
    let micros =
        (ticks() as u128 * 1_000_000 / TIMEBASE_HZ.load(Ordering::Relaxed).max(1) as u128) as i64;
    Instant::from_micros(micros)
}

/// 在给定频率下初始化回环栈。重复调用只更新频率。
pub fn init(frequency: u64) {
    TIMEBASE_HZ.store(frequency.max(1), Ordering::Relaxed);
    let mut guard = STACK.lock();
    if guard.is_some() {
        return;
    }
    let mut device = Loopback::new(Medium::Ip);
    let mut config = Config::new(HardwareAddress::Ip);
    config.random_seed = ticks();
    let mut iface = Interface::new(config, &mut device, Instant::ZERO);
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
        // iperf3 的服务端在通配地址上强制用 AF_INET6，回环必须有 ::1 才能 bind。
        let _ = addrs.push(IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 128));
    });
    *guard = Some(Stack {
        iface,
        device,
        sockets: SocketSet::new(vec![]),
        bound_tcp: Vec::new(),
    });
}

/// 推进协议栈：收包、丢包、重传计时都靠它。
///
/// 收包是一个一个处理的，每处理一个就检查监听槽是否已经离开 LISTEN、要不要补位。
/// 一次性跑完整个入站队列的话，同一批到达的第二、三个 SYN 会因为监听槽已经变成
/// SYN-RECEIVED 而没有监听者，被直接回 RST。
pub fn poll() {
    let mut guard = STACK.lock();
    if let Some(stack) = guard.as_mut() {
        poll_locked(stack);
    }
}

fn poll_locked(stack: &mut Stack) {
    let stamp = now();
    stack.iface.poll_maintenance(stamp);
    loop {
        let result = stack
            .iface
            .poll_ingress_single(stamp, &mut stack.device, &mut stack.sockets);
        replenish_listeners(stack);
        if matches!(result, smoltcp::iface::PollIngressSingleResult::None) {
            break;
        }
    }
    loop {
        if stack
            .iface
            .poll_egress(stamp, &mut stack.device, &mut stack.sockets)
            == smoltcp::iface::PollResult::None
        {
            break;
        }
    }
    reap_pending(stack);
}

/// 监听槽一旦离开 LISTEN（收到 SYN 进入 SYN-RECEIVED 也算），立刻移交给 `pending`，
/// 并用一个新的 TCP socket 在同一端口补位，保证下一条 SYN 还有监听者。
fn replenish_listeners(stack: &mut Stack) {
    // 第一阶段：持锁和可变借用，只改句柄归属，不动网络栈。
    let mut doomed = Vec::new();
    {
        let mut registry = LISTENERS.lock();
        registry.retain(|entry| entry.0.strong_count() > 0);
        for entry in registry.iter() {
            let Some(socket) = entry.0.upgrade() else {
                continue;
            };
            let mut inner = socket.inner.borrow_mut();
            let Inner::Tcp(state) = &mut *inner else {
                continue;
            };
            if !state.listening {
                continue;
            }
            let leaving = state.handle;
            if stack.sockets.get::<tcp::Socket>(leaving).state() == tcp::State::Listen {
                continue;
            }
            let Some((addr, port)) = state.local else {
                continue;
            };
            if admits(state.pending.len(), state.backlog) {
                state.pending.push_back(PendingConnection {
                    handle: leaving,
                    since: ticks(),
                });
            } else {
                // 队列满：这条连接不交付，交给第二阶段关掉。
                doomed.push(leaving);
            }
            let replacement = stack.sockets.add(new_tcp());
            let _ = stack
                .sockets
                .get_mut::<tcp::Socket>(replacement)
                .listen(listen_endpoint(addr, port));
            state.handle = replacement;
        }
    }
    // 第二阶段：锁和借用都释放了，再关。关闭只排出站队列，不会再进监听维护。
    for handle in doomed {
        close_and_remove_with(stack, handle, true);
    }
}
/// 一条待接受连接该不该回收。
///
/// 已经关掉的直接回收；还停在握手中的，超时才算死。已经建好（哪怕对端已经发了
/// FIN，变成 CloseWait）的不能回收，那是要交付给 accept 的连接。
fn reap_decision(state: tcp::State, since: u64, now: u64, timeout: u64) -> bool {
    if state == tcp::State::Closed {
        return true;
    }
    state == tcp::State::SynReceived && now.saturating_sub(since) > timeout
}

/// 队列还有位置吗。回收之后要靠它确认容量真的恢复了。
fn admits(pending: usize, backlog: usize) -> bool {
    pending < backlog
}

/// 半连接超时回收：一直停在 SYN-RECEIVED 的连接占着缓冲，超时就关掉。
fn reap_pending(stack: &mut Stack) {
    let stamp = ticks();
    let timeout = handshake_timeout_ticks(TIMEBASE_HZ.load(Ordering::Relaxed));
    let mut registry = LISTENERS.lock();
    registry.retain(|entry| entry.0.strong_count() > 0);
    let mut dead = Vec::new();
    for entry in registry.iter() {
        let Some(socket) = entry.0.upgrade() else {
            continue;
        };
        let mut inner = socket.inner.borrow_mut();
        let Inner::Tcp(state) = &mut *inner else {
            continue;
        };
        if !state.listening {
            continue;
        }
        dead.extend(reap_entries(
            &mut stack.sockets,
            &mut state.pending,
            stamp,
            timeout,
        ));
    }
    drop(registry);
    for handle in dead {
        close_and_remove(stack, handle);
    }
}

/// 从待接受队列里挑出该回收的连接。
///
/// 单独拆出来是为了能在宿主测试里用一条真实的 smoltcp socket 走这条路径：
/// 构造一个停在 `SynReceived` 的半连接，推进受控时钟，看它是否被移除、
/// 容量是否恢复。
fn reap_entries(
    sockets: &mut SocketSet<'_>,
    pending: &mut VecDeque<PendingConnection>,
    now: u64,
    timeout: u64,
) -> Vec<SocketHandle> {
    let mut dead = Vec::new();
    let mut index = 0;
    while index < pending.len() {
        let entry = &pending[index];
        let state = sockets.get::<tcp::Socket>(entry.handle).state();
        if reap_decision(state, entry.since, now, timeout) {
            dead.push(pending.remove(index).expect("index in range").handle);
        } else {
            index += 1;
        }
    }
    dead
}

fn with_stack<R>(f: impl FnOnce(&mut Stack) -> Result<R, isize>) -> Result<R, isize> {
    let mut guard = STACK.lock();
    let stack = guard.as_mut().ok_or(ENETDOWN)?;
    poll_locked(stack);
    f(stack)
}

fn new_tcp() -> tcp::Socket<'static> {
    tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; RX_CAPACITY]),
        tcp::SocketBuffer::new(vec![0; TX_CAPACITY]),
    )
}

fn listen_endpoint(addr: IpAddress, port: u16) -> IpListenEndpoint {
    // smoltcp 的 None 同时匹配两种协议。回环接口只配置了一个 IPv4 地址，
    // AF_INET 通配只使用该地址，AF_INET6 通配保留双栈。
    let addr = match addr {
        IpAddress::Ipv4(ip) if ip.is_unspecified() => Some(IpAddress::v4(127, 0, 0, 1)),
        address if address.is_unspecified() => None,
        address => Some(address),
    };
    IpListenEndpoint { addr, port }
}

/// 关闭并把发送队列、FIN 推出去，然后从 socket 表摘掉。
fn close_and_remove(stack: &mut Stack, handle: SocketHandle) {
    close_and_remove_with(stack, handle, false);
}

/// `reset` 为真时直接回 RST，用在"队列满、不打算交付"的连接上：客户端要能立刻
/// 拿到明确失败，而不是一直停在 SynSent 等超时。
fn close_and_remove_with(stack: &mut Stack, handle: SocketHandle, reset: bool) {
    {
        let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
        if reset {
            socket.abort();
        } else if socket.is_open() {
            socket.close();
        }
    }
    // 只排出站队列把 FIN 推出去。这里绝不能调 `poll_locked`：它会进站并触发
    // 监听补位，而补位可能又走到关闭逻辑，形成重入。
    let stamp = now();
    for _ in 0..DRAIN_POLLS {
        if stack
            .iface
            .poll_egress(stamp, &mut stack.device, &mut stack.sockets)
            == smoltcp::iface::PollResult::None
        {
            break;
        }
    }
    stack.sockets.remove(handle);
}

/// 一条待接受连接是否已经"建好了"。
///
/// 除了 Established，还要认 CloseWait 这类对端已经发了 FIN 的状态：客户端
/// `connect` 之后立刻 `shutdown(SHUT_WR)`，服务端还没来得及 accept，连接就已经
/// 收完 FIN 了，这种连接照样要交付。
fn is_acceptable(state: tcp::State) -> bool {
    !matches!(
        state,
        tcp::State::Listen | tcp::State::SynReceived | tcp::State::Closed
    )
}

impl Socket {
    fn new(inner: Inner, ipv6: bool) -> Self {
        Self {
            inner: RefCell::new(inner),
            ipv6,
            shut_read: Cell::new(false),
            shut_write: Cell::new(false),
            recv_timeout_ticks: Cell::new(None),
            last_events: Cell::new(Events::default()),
            generations: Cell::new((0, 0, 0)),
        }
    }

    fn tcp(handle: SocketHandle, ipv6: bool, connected: bool) -> Self {
        Self::new(
            Inner::Tcp(TcpState {
                handle,
                connecting: false,
                connected,
                listening: false,
                local: None,
                backlog: 0,
                pending: VecDeque::new(),
                removed: false,
            }),
            ipv6,
        )
    }

    fn udp(handle: SocketHandle, ipv6: bool) -> Self {
        Self::new(
            Inner::Udp(UdpState {
                handle,
                bound_addr: None,
                peer: None,
                removed: false,
            }),
            ipv6,
        )
    }

    fn any_addr(&self) -> IpAddress {
        if self.ipv6 {
            IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 0)
        } else {
            IpAddress::v4(0, 0, 0, 0)
        }
    }

    /// 在交给协议栈之前检查用户传入的地址族。双栈对端使用 IPv4 映射地址。
    fn peer_addr(&self, addr: IpAddress) -> Result<IpAddress, isize> {
        match (self.ipv6, addr) {
            (false, IpAddress::Ipv4(_)) => Ok(addr),
            (true, IpAddress::Ipv6(v6)) => Ok(v6.to_ipv4_mapped().map_or(addr, IpAddress::Ipv4)),
            _ => Err(EAFNOSUPPORT),
        }
    }

    fn user_endpoint(&self, mut endpoint: IpEndpoint) -> IpEndpoint {
        if self.ipv6
            && let IpAddress::Ipv4(v4) = endpoint.addr
        {
            endpoint.addr = IpAddress::Ipv6(v4.to_ipv6_mapped());
        }
        endpoint
    }

    pub fn is_tcp(&self) -> bool {
        matches!(&*self.inner.borrow(), Inner::Tcp(_))
    }

    pub fn address_capacity(&self) -> usize {
        if self.ipv6 { 28 } else { 16 }
    }

    pub fn is_listener(&self) -> bool {
        matches!(
            &*self.inner.borrow(),
            Inner::Tcp(TcpState {
                listening: true,
                ..
            })
        )
    }

    /// 先处理入站包并回收失效连接，再查看当前队列。不能跨 poll 缓存句柄。
    pub fn events(&self) -> Events {
        let events = with_stack(|stack| {
            let mut inner = self.inner.borrow_mut();
            let mut events = Events::default();
            match &mut *inner {
                Inner::Tcp(state) if state.listening => {
                    events.readable = state.pending.iter().any(|entry| {
                        is_acceptable(stack.sockets.get::<tcp::Socket>(entry.handle).state())
                    });
                }
                Inner::Tcp(state) => {
                    let tcp = stack.sockets.get::<tcp::Socket>(state.handle);
                    let phase = tcp.state();
                    state.observe(phase);
                    if state.connecting && phase == tcp::State::Closed {
                        events.error = true;
                        events.hangup = true;
                        events.writable = true;
                    } else if state.connected {
                        events.readable = self.shut_read.get() || tcp.can_recv() || !tcp.may_recv();
                        events.writable = tcp.can_send();
                        events.hangup = !tcp.may_recv() && !tcp.may_send();
                    }
                }
                Inner::Udp(state) => {
                    let udp = stack.sockets.get::<udp::Socket>(state.handle);
                    events.readable = self.shut_read.get() || udp.can_recv();
                    events.writable = !self.shut_write.get() && udp.can_send();
                }
            }
            Ok(events)
        })
        .unwrap_or_default();
        let prev = self.last_events.replace(events);
        let (r, w, h) = self.generations.get();
        self.generations.set((
            r.wrapping_add(u64::from(events.readable && !prev.readable)),
            w.wrapping_add(u64::from(events.writable && !prev.writable)),
            h.wrapping_add(u64::from(
                (events.hangup && !prev.hangup) || (events.error && !prev.error),
            )),
        ));
        events
    }

    pub fn event_generations(&self) -> (u64, u64, u64) {
        self.generations.get()
    }

    pub fn read_ready(&self) -> bool {
        let events = self.events();
        events.readable || events.error
    }

    pub fn write_ready(&self) -> bool {
        let events = self.events();
        self.shut_write.get() || events.writable || events.error || events.hangup
    }

    fn drained(&self) {
        self.last_events.set(Events {
            readable: false,
            ..self.last_events.get()
        });
    }

    pub fn read(&self, dst: &mut [u8]) -> Result<usize, isize> {
        self.recv_from(dst).map(|(n, _)| n)
    }

    /// 只有已建连的 TCP 才能把不可再收解释为 EOF。
    pub fn recv_from(&self, dst: &mut [u8]) -> Result<(usize, Option<IpEndpoint>), isize> {
        with_stack(|stack| {
            let mut inner = self.inner.borrow_mut();
            match &mut *inner {
                Inner::Tcp(state) => {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(state.handle);
                    state.observe(socket.state());
                    if !state.connected {
                        return Err(
                            if state.connecting && socket.state() != tcp::State::Closed {
                                EAGAIN
                            } else {
                                ENOTCONN
                            },
                        );
                    }
                    let remote = socket.remote_endpoint();
                    if self.shut_read.get() || dst.is_empty() || !socket.may_recv() {
                        return Ok((0, remote));
                    }
                    let n = socket.recv_slice(dst).map_err(|_| EAGAIN)?;
                    if !socket.can_recv() {
                        self.drained();
                    }
                    if n == 0 {
                        return Err(EAGAIN);
                    }
                    Ok((n, remote))
                }
                Inner::Udp(state) => {
                    if self.shut_read.get() {
                        return Ok((0, state.peer));
                    }
                    let socket = stack.sockets.get_mut::<udp::Socket>(state.handle);
                    let (packet, meta) = socket.recv().map_err(|_| EAGAIN)?;
                    let n = packet.len().min(dst.len());
                    dst[..n].copy_from_slice(&packet[..n]);
                    if !socket.can_recv() {
                        self.drained();
                    }
                    Ok((n, Some(meta.endpoint)))
                }
            }
        })
        .map(|(n, from)| (n, from.map(|ep| self.user_endpoint(ep))))
    }

    /// 写一段数据。`dst` 只对 UDP 有意义；TCP 用已建立的连接。
    pub fn write(&self, src: &[u8], dst: Option<IpEndpoint>) -> Result<usize, isize> {
        if self.shut_write.get() {
            return Err(EPIPE);
        }
        with_stack(|stack| {
            let mut inner = self.inner.borrow_mut();
            match &mut *inner {
                Inner::Tcp(state) => {
                    if state.listening {
                        return Err(ENOTCONN);
                    }
                    let socket = stack.sockets.get_mut::<tcp::Socket>(state.handle);
                    state.observe(socket.state());
                    if !socket.may_send() {
                        return Err(ENOTCONN);
                    }
                    if src.is_empty() {
                        return Ok(0);
                    }
                    let sent = socket.send_slice(src);
                    if !socket.can_send() {
                        self.last_events.set(Events {
                            writable: false,
                            ..self.last_events.get()
                        });
                    }
                    match sent {
                        Ok(0) => Err(EAGAIN),
                        Ok(n) => Ok(n),
                        Err(_) => Err(EAGAIN),
                    }
                }
                Inner::Udp(state) => {
                    let target = match dst {
                        Some(to) => IpEndpoint::new(self.peer_addr(to.addr)?, to.port),
                        None => state.peer.ok_or(EINVAL)?,
                    };
                    let socket = stack.sockets.get_mut::<udp::Socket>(state.handle);
                    // 没 bind 过的 UDP socket 没有本地端口，smoltcp 会拒绝发送。
                    if socket.endpoint().port == 0 {
                        socket
                            .bind(listen_endpoint(self.any_addr(), next_port()))
                            .map_err(|_| EADDRINUSE)?;
                    }
                    socket
                        .send_slice(src, target)
                        .map(|()| src.len())
                        .map_err(|_| EAGAIN)
                }
            }
        })
    }

    /// SHUT_RD 只结束本地读取，SHUT_WR / SHUT_RDWR 才向 TCP 对端发送 FIN。
    pub fn shutdown(&self, how: usize) -> Result<(), isize> {
        if how > 2 {
            return Err(EINVAL);
        }
        with_stack(|stack| {
            let mut inner = self.inner.borrow_mut();
            match &mut *inner {
                Inner::Tcp(state) => {
                    let tcp = stack.sockets.get_mut::<tcp::Socket>(state.handle);
                    state.observe(tcp.state());
                    if state.listening || !connect_completed(tcp.state()) {
                        return Err(ENOTCONN);
                    }
                    if how != 0 {
                        tcp.close();
                    }
                }
                Inner::Udp(state) if state.peer.is_none() => return Err(ENOTCONN),
                Inner::Udp(_) => {}
            }
            if how != 1 {
                self.shut_read.set(true);
            }
            if how != 0 {
                self.shut_write.set(true);
            }
            Ok(())
        })
    }

    /// 取走 connect 的错误码：0 表示成功，`EINPROGRESS` 表示还在进行。
    /// 读取后清掉在途标记，和 `SO_ERROR` 的语义一致。
    pub fn take_connect_error(&self) -> isize {
        let inner = self.inner.borrow();
        let Inner::Tcp(state) = &*inner else {
            return 0;
        };
        if state.listening || !state.connecting {
            return 0;
        }
        let handle = state.handle;
        drop(inner);
        let code = with_stack(|stack| {
            let state = stack.sockets.get::<tcp::Socket>(handle).state();
            Ok(if connect_completed(state) {
                0
            } else if state == tcp::State::Closed {
                ECONNREFUSED
            } else {
                EINPROGRESS
            })
        })
        .unwrap_or(0);
        if code != EINPROGRESS
            && let Ok(mut inner) = self.inner.try_borrow_mut()
            && let Inner::Tcp(state) = &mut *inner
        {
            state.connecting = false;
            state.connected = code == 0;
        }
        code
    }

    /// connect 是否已经定下来（成功或失败）。
    pub fn connect_settled(&self) -> bool {
        connect_settled(self)
    }

    /// 本端地址；还没绑定时返回 `None`。
    pub fn local_endpoint(&self) -> Option<IpEndpoint> {
        with_stack(|stack| {
            let inner = self.inner.borrow();
            Ok(match &*inner {
                Inner::Tcp(state) => stack
                    .sockets
                    .get::<tcp::Socket>(state.handle)
                    .local_endpoint()
                    .or_else(|| state.local.map(|(addr, port)| IpEndpoint::new(addr, port)))
                    .unwrap_or_else(|| IpEndpoint::new(self.any_addr(), 0)),
                Inner::Udp(state) => {
                    let endpoint = stack.sockets.get::<udp::Socket>(state.handle).endpoint();
                    IpEndpoint::new(
                        state
                            .bound_addr
                            .or(endpoint.addr)
                            .unwrap_or_else(|| self.any_addr()),
                        endpoint.port,
                    )
                }
            })
        })
        .ok()
        .map(|ep| self.user_endpoint(ep))
    }

    /// 对端地址；没有连接时返回 `None`。
    pub fn peer_endpoint(&self) -> Option<IpEndpoint> {
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) => {
                if state.listening {
                    return None;
                }
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| Ok(stack.sockets.get::<tcp::Socket>(handle).remote_endpoint()))
                    .ok()
                    .flatten()
            }
            Inner::Udp(state) => state.peer,
        }
        .map(|ep| self.user_endpoint(ep))
    }

    /// 关闭时把监听槽和还没被接受走的连接一起回收。
    fn take_handles(&self) -> (bool, Option<SocketHandle>, Vec<SocketHandle>) {
        let mut inner = self.inner.borrow_mut();
        match &mut *inner {
            Inner::Tcp(state) => {
                if state.removed {
                    return (true, None, Vec::new());
                }
                state.removed = true;
                let queued: Vec<SocketHandle> = core::mem::take(&mut state.pending)
                    .into_iter()
                    .map(|entry| entry.handle)
                    .collect();
                (true, Some(state.handle), queued)
            }
            Inner::Udp(state) => {
                if state.removed {
                    return (false, None, Vec::new());
                }
                state.removed = true;
                (false, Some(state.handle), Vec::new())
            }
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let (tcp_kind, handle, queued) = self.take_handles();
        let Some(handle) = handle else {
            return;
        };
        let mut guard = STACK.lock();
        let Some(stack) = guard.as_mut() else {
            return;
        };
        if tcp_kind {
            if let Inner::Tcp(state) = self.inner.get_mut()
                && let Some(local) = state.local.take()
            {
                stack.bound_tcp.retain(|ep| *ep != local);
            }
            for pending in queued {
                close_and_remove(stack, pending);
            }
            close_and_remove(stack, handle);
        } else {
            stack.sockets.remove(handle);
        }
    }
}

/// 建一个 TCP/UDP socket。参数用 Linux 的 `AF_INET`、`SOCK_STREAM`/`SOCK_DGRAM`。
pub fn socket(domain: usize, sock_type: usize, protocol: usize) -> Result<Rc<Socket>, isize> {
    const AF_INET: usize = 2;
    const AF_INET6: usize = 10;
    const SOCK_STREAM: usize = 1;
    const SOCK_DGRAM: usize = 2;
    if domain != AF_INET && domain != AF_INET6 {
        return Err(EOPNOTSUPP);
    }
    let kind = sock_type & 0xf;
    let want = match kind {
        SOCK_STREAM => 6,
        SOCK_DGRAM => 17,
        _ => return Err(EOPNOTSUPP),
    };
    if protocol != 0 && protocol != want {
        return Err(EOPNOTSUPP);
    }
    with_stack(|stack| {
        let socket = if kind == SOCK_STREAM {
            Socket::tcp(stack.sockets.add(new_tcp()), domain == AF_INET6, false)
        } else {
            Socket::udp(
                stack.sockets.add(udp::Socket::new(
                    udp::PacketBuffer::new(
                        vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
                        vec![0; UDP_SIZE],
                    ),
                    udp::PacketBuffer::new(
                        vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
                        vec![0; UDP_SIZE],
                    ),
                )),
                domain == AF_INET6,
            )
        };
        Ok(Rc::new(socket))
    })
}

fn tcp_port(stack: &Stack, addr: IpAddress, port: u16) -> Result<u16, isize> {
    let available = |port| {
        !stack.bound_tcp.iter().any(|&(other, used)| {
            port == used && (addr == other || addr.is_unspecified() || other.is_unspecified())
        })
    };
    if port != 0 {
        return available(port).then_some(port).ok_or(EADDRINUSE);
    }
    (EPHEMERAL_BASE..=EPHEMERAL_LAST)
        .map(|_| next_port())
        .find(|&port| available(port))
        .ok_or(EADDRINUSE)
}

pub fn bind(socket: &Socket, addr: IpAddress, port: u16) -> Result<(), isize> {
    if socket.ipv6 != matches!(addr, IpAddress::Ipv6(_)) {
        return Err(EINVAL);
    }
    with_stack(|stack| {
        let mut inner = socket.inner.borrow_mut();
        match &mut *inner {
            Inner::Tcp(state) => {
                if state.listening || state.local.is_some() || state.connected || state.connecting {
                    return Err(EINVAL);
                }
                // 只保留本地端点，主动连接仍需要 Closed 状态。
                let local = (addr, tcp_port(stack, addr, port)?);
                stack.bound_tcp.push(local);
                state.local = Some(local);
                Ok(())
            }
            Inner::Udp(state) => {
                let port = if port == 0 { next_port() } else { port };
                stack
                    .sockets
                    .get_mut::<udp::Socket>(state.handle)
                    .bind(listen_endpoint(addr, port))
                    .map_err(|_| EADDRINUSE)?;
                state.bound_addr = Some(addr);
                Ok(())
            }
        }
    })
}

/// 仅在 listen 时接收 SYN。重复 listen 只调整 backlog。
pub fn listen(socket: &Rc<Socket>, backlog: usize) -> Result<(), isize> {
    with_stack(|stack| {
        let mut inner = socket.inner.borrow_mut();
        let Inner::Tcp(state) = &mut *inner else {
            return Err(EOPNOTSUPP);
        };
        if state.connecting || state.connected {
            return Err(EINVAL);
        }
        if !state.listening {
            let (addr, port) = match state.local {
                Some(local) => local,
                None => {
                    let addr = socket.any_addr();
                    (addr, tcp_port(stack, addr, 0)?)
                }
            };
            stack
                .sockets
                .get_mut::<tcp::Socket>(state.handle)
                .listen(listen_endpoint(addr, port))
                .map_err(|_| EADDRINUSE)?;
            if state.local.is_none() {
                stack.bound_tcp.push((addr, port));
                state.local = Some((addr, port));
            }
            state.listening = true;
            LISTENERS.lock().push(ListenerEntry(Rc::downgrade(socket)));
        }
        state.backlog = backlog.clamp(1, MAX_LISTEN_SLOTS);
        Ok(())
    })
}

pub fn connect(
    socket: &Socket,
    addr: IpAddress,
    port: u16,
    nonblocking: bool,
) -> Result<(), isize> {
    let addr = socket.peer_addr(addr)?;
    let mut inner = socket.inner.borrow_mut();
    match &mut *inner {
        Inner::Udp(state) => {
            state.peer = Some(IpEndpoint::new(addr, port));
            let handle = state.handle;
            let local = socket.any_addr();
            drop(inner);
            with_stack(|stack| {
                let socket = stack.sockets.get_mut::<udp::Socket>(handle);
                // 已连接的 UDP socket 必须有本地端口，否则对端回包没有目标。
                if socket.endpoint().port == 0 {
                    socket
                        .bind(listen_endpoint(local, next_port()))
                        .map_err(|_| EADDRINUSE)?;
                }
                Ok(())
            })
        }
        Inner::Tcp(state) => {
            if state.listening {
                return Err(EINVAL);
            }
            let handle = state.handle;
            let resumed = state.connecting;
            let mut bound = state.local;
            if state.connected {
                return Err(EINVAL);
            }
            drop(inner);

            // 分阶段推进：只有握手真的发起成功才算在途，参数错误不能污染这个 FD。
            let stage = with_stack(|stack| {
                if !resumed {
                    let local = match bound {
                        Some(local) => local,
                        None => {
                            let any = socket.any_addr();
                            (any, tcp_port(stack, any, 0)?)
                        }
                    };
                    let tcp = stack.sockets.get_mut::<tcp::Socket>(handle);
                    if tcp.state() != tcp::State::Closed {
                        return Err(EINVAL);
                    }
                    tcp.connect(
                        stack.iface.context(),
                        IpEndpoint::new(addr, port),
                        listen_endpoint(local.0, local.1),
                    )
                    .map_err(|_| EINVAL)?;
                    if bound.is_none() {
                        stack.bound_tcp.push(local);
                        bound = Some(local);
                    }
                    if nonblocking {
                        // 只把 SYN 送出去。完成状态由后续事件或 I/O 观察。
                        poll_locked(stack);
                        return Ok(ConnectStage::Initiated);
                    }
                } else if stack.sockets.get::<tcp::Socket>(handle).state() == tcp::State::Closed {
                    return Ok(ConnectStage::Refused);
                }
                // 回环上握手同步推进，转几轮就能定下来。
                for _ in 0..CONNECT_POLLS {
                    poll_locked(stack);
                    match stack.sockets.get::<tcp::Socket>(handle).state() {
                        state if connect_completed(state) => {
                            return Ok(ConnectStage::Connected);
                        }
                        tcp::State::Closed if resumed => return Ok(ConnectStage::Refused),
                        _ => {}
                    }
                }
                Ok(if resumed {
                    ConnectStage::Pending
                } else {
                    ConnectStage::Initiated
                })
            });

            // 在途标记只在"发起成功且还没定下来"时成立；成功、失败、参数错误都清掉。
            if let Ok(mut inner) = socket.inner.try_borrow_mut()
                && let Inner::Tcp(state) = &mut *inner
            {
                state.local = bound;
                state.connected = matches!(stage, Ok(ConnectStage::Connected));
                state.connecting =
                    matches!(stage, Ok(ConnectStage::Initiated | ConnectStage::Pending));
            }
            match stage {
                Ok(ConnectStage::Connected) => Ok(()),
                Ok(ConnectStage::Refused) => Err(ECONNREFUSED),
                Ok(ConnectStage::Initiated | ConnectStage::Pending) => Err(EINPROGRESS),
                Err(error) => Err(error),
            }
        }
    }
}

/// connect 的推进阶段。
enum ConnectStage {
    /// 刚发起，握手还没定。
    Initiated,
    /// 之前发起过，这一轮仍未定。
    Pending,
    Connected,
    Refused,
}

/// 主动连接是否已经完成握手。
///
/// 对端可能在建连之后、调用方还没读取结果之前就发了 FIN，本地直接进 CloseWait。
/// 那同样算连接成功——调用方接着读就能拿到数据和 EOF，不能当成"还在连接中"。
fn connect_completed(state: tcp::State) -> bool {
    !matches!(
        state,
        tcp::State::Closed | tcp::State::Listen | tcp::State::SynSent | tcp::State::SynReceived
    )
}

/// connect 是否已经有结论。阻塞 connect 用它决定何时醒来。
pub fn connect_settled(socket: &Socket) -> bool {
    let inner = socket.inner.borrow();
    let Inner::Tcp(state) = &*inner else {
        return true;
    };
    if state.listening || !state.connecting {
        return true;
    }
    let handle = state.handle;
    drop(inner);
    with_stack(|stack| {
        let state = stack.sockets.get::<tcp::Socket>(handle).state();
        Ok(connect_completed(state) || state == tcp::State::Closed)
    })
    .unwrap_or(true)
}

fn next_port() -> u16 {
    NEXT_EPHEMERAL
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |p| {
            Some(if p >= EPHEMERAL_LAST {
                EPHEMERAL_BASE
            } else {
                p + 1
            })
        })
        .expect("ephemeral port update")
}

/// 从待接受队列取一条已经建立好的连接。
///
/// 监听槽在离开 LISTEN 的那一刻就被 `poll` 移交给 `pending` 并补了新槽，所以这里
/// 只是按顺序找第一条 Established 的连接交出去，每条连接只会出队一次。
pub fn accept(socket: &Rc<Socket>) -> Result<Rc<Socket>, isize> {
    with_stack(|stack| {
        let mut closing = Vec::new();
        let result =
            {
                let mut inner = socket.inner.borrow_mut();
                let Inner::Tcp(state) = &mut *inner else {
                    return Err(EOPNOTSUPP);
                };
                if !state.listening {
                    return Err(EINVAL);
                }
                let mut found = None;
                let mut index = 0;
                while index < state.pending.len() {
                    let handle = state.pending[index].handle;
                    let state_now = stack.sockets.get::<tcp::Socket>(handle).state();
                    if is_acceptable(state_now) {
                        state.pending.remove(index);
                        found = Some(handle);
                        break;
                    }
                    if matches!(state_now, tcp::State::Closed) {
                        state.pending.remove(index);
                        closing.push(handle);
                    } else {
                        index += 1;
                    }
                }
                if !state.pending.iter().any(|entry| {
                    is_acceptable(stack.sockets.get::<tcp::Socket>(entry.handle).state())
                }) {
                    socket.drained();
                }
                // 子连接从协议栈取得实际本地地址，不继承监听者的通配地址。
                found.map(|handle| {
                    let child = Socket::tcp(handle, socket.ipv6, true);
                    child
                        .recv_timeout_ticks
                        .set(socket.recv_timeout_ticks.get());
                    Rc::new(child)
                })
            };
        // 已关闭的句柄在借用释放之后再回收，避免在可变借用里动网络栈。
        for handle in closing {
            close_and_remove(stack, handle);
        }
        result.ok_or(EAGAIN)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 半连接超时随平台时钟频率换算，不能写死某一个频率下的 tick 数。
    #[test]
    fn handshake_timeout_scales_with_timebase() {
        assert_eq!(handshake_timeout_ticks(10_000_000), 200_000_000);
        assert_eq!(handshake_timeout_ticks(1_000_000_000), 20_000_000_000);
        assert_eq!(handshake_timeout_ticks(1_000_000), 20_000_000);
    }

    #[test]
    fn listener_readiness_uses_queue_after_reap() {
        init(1_000_000);
        let listener = socket(2, 1, 0).unwrap();
        let addr = IpAddress::v4(127, 0, 0, 1);
        bind(&listener, addr, 39001).unwrap();
        listen(&listener, 1).unwrap();
        // 注入 Closed 项。read_ready 入口会先回收它，之后不能使用旧句柄。
        with_stack(|stack| {
            let mut inner = listener.inner.borrow_mut();
            let Inner::Tcp(state) = &mut *inner else {
                unreachable!()
            };
            state.pending.push_back(PendingConnection {
                handle: stack.sockets.add(new_tcp()),
                since: 0,
            });
            Ok(())
        })
        .unwrap();
        assert!(!listener.read_ready());
        let client = socket(2, 1, 0).unwrap();
        connect(&client, addr, 39001, false).unwrap();
        assert!(listener.read_ready());
        let accepted = accept(&listener).unwrap();
        assert!(!listener.read_ready());
        assert_eq!(
            accepted.local_endpoint(),
            Some(IpEndpoint::new(addr, 39001))
        );
    }

    /// 半连接超时用受控时钟验证：没超时不动，超时才回收，建好的永不回收。
    #[test]
    fn half_open_reaped_only_after_timeout() {
        let timeout = 200_000_000; // 10 MHz 下 20 秒
        // 握手还没超时：保留。
        assert!(!reap_decision(
            tcp::State::SynReceived,
            1_000,
            1_000 + 10,
            timeout
        ));
        // 超过超时：回收。
        assert!(reap_decision(
            tcp::State::SynReceived,
            1_000,
            1_000 + timeout + 1,
            timeout
        ));
        // 已经建好的连接不因超时被回收。
        assert!(!reap_decision(
            tcp::State::Established,
            1_000,
            1_000 + timeout + 1,
            timeout
        ));
        assert!(!reap_decision(
            tcp::State::CloseWait,
            1_000,
            1_000 + timeout + 1,
            timeout
        ));
        // 已经关掉的立刻回收，不用等超时。
        assert!(reap_decision(tcp::State::Closed, 1_000, 1_001, timeout));
    }

    /// 回收之后队列要能重新接客，这就是"容量恢复"。
    #[test]
    fn capacity_recovers_after_reap() {
        let backlog = 1;
        assert!(!admits(1, backlog));
        // 回收一条之后又有位置。
        assert!(admits(0, backlog));
        assert!(admits(2, 4));
    }

    /// 用真实的 smoltcp socket 走一遍回收路径：喂一个 SYN 让监听槽停在
    /// `SynReceived`，推进受控时钟后它要被移除，backlog 也要恢复。
    #[test]
    fn half_open_socket_reaped_and_capacity_restored() {
        use smoltcp::iface::{Config, Interface, SocketSet};
        use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
        use smoltcp::wire::{
            HardwareAddress, IpAddress, IpProtocol, Ipv4Address, Ipv4Cidr, Ipv4Packet, Ipv4Repr,
            TcpControl, TcpPacket, TcpRepr, TcpSeqNumber,
        };

        struct ScriptedDevice {
            rx: Vec<Vec<u8>>,
        }
        struct ScriptedRx(Vec<u8>);
        struct ScriptedTx;

        impl RxToken for ScriptedRx {
            fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
                f(&self.0)
            }
        }
        impl TxToken for ScriptedTx {
            fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
                let mut buffer = vec![0u8; len];
                f(&mut buffer)
            }
        }
        impl Device for ScriptedDevice {
            type RxToken<'a> = ScriptedRx;
            type TxToken<'a> = ScriptedTx;
            fn receive(&mut self, _: Instant) -> Option<(ScriptedRx, ScriptedTx)> {
                self.rx.pop().map(|bytes| (ScriptedRx(bytes), ScriptedTx))
            }
            fn transmit(&mut self, _: Instant) -> Option<ScriptedTx> {
                Some(ScriptedTx)
            }
            fn capabilities(&self) -> DeviceCapabilities {
                let mut caps = DeviceCapabilities::default();
                caps.medium = Medium::Ip;
                caps.max_transmission_unit = 1500;
                caps
            }
        }

        // 构造一条 SYN：127.0.0.1:40000 -> 127.0.0.1:9000。
        let src = Ipv4Address::new(127, 0, 0, 1);
        let dst = Ipv4Address::new(127, 0, 0, 1);
        let tcp_repr = TcpRepr {
            src_port: 40000,
            dst_port: 9000,
            seq_number: TcpSeqNumber(1000),
            ack_number: None,
            window_len: 4096,
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None; 3],
            payload: &[],
            control: TcpControl::Syn,
            timestamp: None,
        };
        let ip_repr = Ipv4Repr {
            src_addr: src,
            dst_addr: dst,
            next_header: IpProtocol::Tcp,
            payload_len: tcp_repr.buffer_len(),
            hop_limit: 64,
        };
        let mut bytes = vec![0u8; ip_repr.buffer_len() + ip_repr.payload_len];
        let mut ip_packet = Ipv4Packet::new_unchecked(&mut bytes[..]);
        ip_repr.emit(&mut ip_packet, &Default::default());
        let mut tcp_packet = TcpPacket::new_unchecked(ip_packet.payload_mut());
        tcp_repr.emit(
            &mut tcp_packet,
            &IpAddress::Ipv4(src),
            &IpAddress::Ipv4(dst),
            &Default::default(),
        );

        let mut device = ScriptedDevice { rx: vec![bytes] };
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = 1;
        let mut iface = Interface::new(config, &mut device, Instant::ZERO);
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::Ipv4(Ipv4Cidr::new(src, 8)));
        });
        let mut sockets = SocketSet::new(vec![]);
        let handle = sockets.add(new_tcp());
        sockets
            .get_mut::<tcp::Socket>(handle)
            .listen(listen_endpoint(IpAddress::v4(127, 0, 0, 1), 9000))
            .expect("listen");

        // 吃掉这个 SYN：监听槽进入 SYN-RECEIVED，没有 ACK 来收尾。
        let _ = iface.poll_ingress_single(Instant::ZERO, &mut device, &mut sockets);
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::SynReceived
        );

        let mut pending: VecDeque<PendingConnection> = VecDeque::new();
        pending.push_back(PendingConnection { handle, since: 0 });
        let timeout = 1_000;

        // 还没超时：不动。
        assert!(reap_entries(&mut sockets, &mut pending, timeout - 1, timeout).is_empty());
        assert_eq!(pending.len(), 1);
        assert!(sockets.get::<tcp::Socket>(handle).is_open());

        // 超时：走真实回收路径把它移除。
        let dead = reap_entries(&mut sockets, &mut pending, timeout + 1, timeout);
        assert_eq!(dead, vec![handle]);
        assert!(pending.is_empty());
        for handle in dead {
            sockets.remove(handle);
        }
        assert!(admits(pending.len(), 1), "队列要能重新接客");
    }

    /// 待接受判定：握手中的不算建好，已建立和收到 FIN 的算建好。
    #[test]
    fn acceptable_covers_close_wait() {
        assert!(!is_acceptable(tcp::State::Listen));
        assert!(!is_acceptable(tcp::State::SynReceived));
        assert!(!is_acceptable(tcp::State::Closed));
        assert!(is_acceptable(tcp::State::Established));
        assert!(is_acceptable(tcp::State::CloseWait));
        assert!(is_acceptable(tcp::State::FinWait1));
        assert!(is_acceptable(tcp::State::LastAck));
    }
}

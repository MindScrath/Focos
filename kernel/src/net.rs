//! 与架构、板型无关的回环网络栈。
//!
//! 只接一个 `smoltcp` 实例，底层用 `phy::Loopback`，因此不需要真实网卡。
//! 换到真板时替换 `Device` 实现即可，上层 socket 表不动。

use alloc::collections::{BTreeMap, VecDeque};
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
pub const ENETUNREACH: isize = 101;
pub const ENOTCONN: isize = 107;
pub const ECONNREFUSED: isize = 111;
pub const EINPROGRESS: isize = 115;

const RX_CAPACITY: usize = 8192;
const TX_CAPACITY: usize = 8192;
const UDP_SLOTS: usize = 16;
const UDP_SIZE: usize = 16 * 1024;
/// 每个用户态 UDP socket 的独立接收队列上限，防止无上限带宽灌包撑爆静态堆。
const MAX_UDP_RX_PACKETS: usize = 32;
const MAX_UDP_RX_BYTES: usize = 64 * 1024;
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

static STACKS: Mutex<BTreeMap<u64, Stack>> = Mutex::new(BTreeMap::new());
static NEXT_NET_NS: AtomicU64 = AtomicU64::new(1);
/// `Rc` 家族的指针不是 `Send`，但这里是单核内核，登记表只在本 hart 上使用，
/// 放在自旋锁里只是为了防重入，不会有跨核访问。
struct SocketEntry(Weak<Socket>);
unsafe impl Send for SocketEntry {}

/// 登记所有监听 FD，`poll` 才能在逐包处理时给它们补监听槽。
static LISTENERS: Mutex<Vec<SocketEntry>> = Mutex::new(Vec::new());
static NEXT_EPHEMERAL: AtomicU16 = AtomicU16::new(EPHEMERAL_BASE);
/// 平台时钟频率。`Instant` 要的是微秒，不能把「每 tick 多少微秒」整除后丢掉精度。
static TIMEBASE_HZ: AtomicU64 = AtomicU64::new(1_000_000);

/// 同一本地 UDP 端口共享一个底层 `smoltcp` socket，按四元组把入站报文分流给各成员。
struct UdpPort {
    handle: SocketHandle,
    members: Vec<SocketEntry>,
}

struct Stack {
    iface: Interface,
    device: Loopback,
    sockets: SocketSet<'static>,
    /// bind 与主动连接占用的本地端口。accept 的子连接不重复占用。
    bound_tcp: Vec<(IpAddress, u16)>,
    /// 按本地端口聚合的 UDP 入口与成员表，支持同端口并行 UDP 接收分流。
    udp_ports: BTreeMap<u16, UdpPort>,
    /// 命名空间句柄是否仍存活；为 `false` 且 `live_sockets == 0` 时回收本栈。
    ns_alive: bool,
    live_sockets: usize,
}

/// 一个 socket 在协议栈里的位置和状态。多个 FD 可以共享同一个 `Socket`。
/// 内部用 `RefCell`，单核内核里只需要引用计数，所以用 `Rc`。
pub struct Socket {
    inner: RefCell<Inner>,
    ns_id: u64,
    ipv6: bool,
    reuse_addr: Cell<bool>,
    reuse_port: Cell<bool>,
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
    pub rdhup: bool,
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

struct UdpPacket {
    data: Vec<u8>,
    dst: Option<IpAddress>,
    from: IpEndpoint,
}

struct UdpState {
    port: Option<u16>,
    bound_addr: Option<IpAddress>,
    peer: Option<IpEndpoint>,
    rx_queue: VecDeque<UdpPacket>,
    rx_bytes: usize,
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

fn new_stack() -> Stack {
    let mut device = Loopback::new(Medium::Ip);
    let mut config = Config::new(HardwareAddress::Ip);
    config.random_seed = ticks();
    let mut iface = Interface::new(config, &mut device, Instant::ZERO);
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
        // iperf3 的服务端在通配地址上强制用 AF_INET6，回环必须有 ::1 才能 bind。
        let _ = addrs.push(IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 128));
    });
    Stack {
        iface,
        device,
        sockets: SocketSet::new(vec![]),
        bound_tcp: Vec::new(),
        udp_ports: BTreeMap::new(),
        ns_alive: true,
        live_sockets: 0,
    }
}

/// 分配一个新的网络命名空间 ID（延迟到该命名空间首次创建 socket 时才分配协议栈）。
pub fn alloc_namespace_id() -> u64 {
    NEXT_NET_NS.fetch_add(1, Ordering::Relaxed)
}

/// 标记非根网络命名空间已无任务引用；若仍有存活 socket，待最后一个 socket 关闭时回收协议栈。
pub fn drop_namespace(ns_id: u64) {
    if ns_id == 0 {
        return;
    }
    let mut guard = STACKS.lock();
    if let Some(stack) = guard.get_mut(&ns_id) {
        stack.ns_alive = false;
        if stack.live_sockets == 0 {
            guard.remove(&ns_id);
        }
    }
    drop(guard);
    LISTENERS.lock().retain(|entry| entry.0.strong_count() > 0);
}

/// 在给定频率下初始化根回环栈。重复调用只更新频率。
pub fn init(frequency: u64) {
    TIMEBASE_HZ.store(frequency.max(1), Ordering::Relaxed);
    let mut guard = STACKS.lock();
    guard.entry(0).or_insert_with(new_stack);
}

/// 推进全部活跃网络命名空间的协议栈：收包、丢包、重传计时都靠它。
///
/// 收包是一个一个处理的，每处理一个就检查监听槽是否已经离开 LISTEN、要不要补位。
/// 一次性跑完整个入站队列的话，同一批到达的第二、三个 SYN 会因为监听槽已经变成
/// SYN-RECEIVED 而没有监听者，被直接回 RST。
pub fn poll() {
    let mut guard = STACKS.lock();
    for (&ns_id, stack) in guard.iter_mut() {
        poll_locked(ns_id, stack);
    }
}

fn poll_locked(ns_id: u64, stack: &mut Stack) {
    let stamp = now();
    stack.iface.poll_maintenance(stamp);
    loop {
        let result = stack
            .iface
            .poll_ingress_single(stamp, &mut stack.device, &mut stack.sockets);
        replenish_listeners(ns_id, stack);
        dispatch_udp_ingress(stack);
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
    dispatch_udp_ingress(stack);
    reap_pending(ns_id, stack);
}

/// 监听槽一旦离开 LISTEN（收到 SYN 进入 SYN-RECEIVED 也算），立刻移交给 `pending`，
/// 并用一个新的 TCP socket 在同一端口补位，保证下一条 SYN 还有监听者。
fn replenish_listeners(ns_id: u64, stack: &mut Stack) {
    // 第一阶段：持锁和可变借用，只改句柄归属，不动网络栈。
    let mut doomed = Vec::new();
    {
        let mut registry = LISTENERS.lock();
        registry.retain(|entry| entry.0.strong_count() > 0);
        for entry in registry.iter() {
            let Some(socket) = entry.0.upgrade() else {
                continue;
            };
            if socket.ns_id != ns_id {
                continue;
            }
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
fn reap_pending(ns_id: u64, stack: &mut Stack) {
    let stamp = ticks();
    let timeout = handshake_timeout_ticks(TIMEBASE_HZ.load(Ordering::Relaxed));
    let mut registry = LISTENERS.lock();
    registry.retain(|entry| entry.0.strong_count() > 0);
    let mut dead = Vec::new();
    for entry in registry.iter() {
        let Some(socket) = entry.0.upgrade() else {
            continue;
        };
        if socket.ns_id != ns_id {
            continue;
        }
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

fn ensure_stack_ns<R>(
    ns_id: u64,
    f: impl FnOnce(&mut Stack) -> Result<R, isize>,
) -> Result<R, isize> {
    let mut guard = STACKS.lock();
    if !guard.contains_key(&0) {
        return Err(ENETDOWN);
    }
    let stack = guard.entry(ns_id).or_insert_with(new_stack);
    poll_locked(ns_id, stack);
    f(stack)
}

fn with_stack_ns<R>(
    ns_id: u64,
    f: impl FnOnce(&mut Stack) -> Result<R, isize>,
) -> Result<R, isize> {
    let mut guard = STACKS.lock();
    if !guard.contains_key(&0) {
        return Err(ENETDOWN);
    }
    let stack = guard.get_mut(&ns_id).ok_or(ENETDOWN)?;
    poll_locked(ns_id, stack);
    f(stack)
}

#[cfg(test)]
fn with_stack<R>(f: impl FnOnce(&mut Stack) -> Result<R, isize>) -> Result<R, isize> {
    with_stack_ns(0, f)
}

fn new_tcp() -> tcp::Socket<'static> {
    tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; RX_CAPACITY]),
        tcp::SocketBuffer::new(vec![0; TX_CAPACITY]),
    )
}

fn new_udp() -> udp::Socket<'static> {
    udp::Socket::new(
        udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
            vec![0; UDP_SIZE],
        ),
        udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
            vec![0; UDP_SIZE],
        ),
    )
}

fn normalize_addr(addr: IpAddress) -> IpAddress {
    match addr {
        IpAddress::Ipv6(v6) => v6.to_ipv4_mapped().map_or(addr, IpAddress::Ipv4),
        IpAddress::Ipv4(_) => addr,
    }
}

fn udp_addrs_overlap(a_ipv6: bool, a_addr: IpAddress, b_ipv6: bool, b_addr: IpAddress) -> bool {
    let a = normalize_addr(a_addr);
    let b = normalize_addr(b_addr);
    match (a_ipv6, a, b_ipv6, b) {
        // 任一方为 AF_INET6 双栈通配 `::`，覆盖全部 IPv4 与 IPv6 地址。
        (true, IpAddress::Ipv6(v6), _, _) if v6.is_unspecified() => true,
        (_, _, true, IpAddress::Ipv6(v6)) if v6.is_unspecified() => true,
        // 同为 IPv4（含 IPv4-mapped IPv6）：任一通配或地址相等即重叠。
        (_, IpAddress::Ipv4(x), _, IpAddress::Ipv4(y)) => {
            x.is_unspecified() || y.is_unspecified() || x == y
        }
        // 同为纯 IPv6：相等即重叠。
        (_, IpAddress::Ipv6(x), _, IpAddress::Ipv6(y)) => x == y,
        // 一方纯 IPv4、另一方具体纯 IPv6（如 ::1）：不重叠。
        _ => false,
    }
}

fn udp_local_match_score(
    ipv6: bool,
    bound: Option<IpAddress>,
    dst: Option<IpAddress>,
    from: IpAddress,
) -> Option<u8> {
    let dst = dst.map(normalize_addr);
    let from = normalize_addr(from);
    if !ipv6 {
        if !matches!(from, IpAddress::Ipv4(_)) || !matches!(dst, Some(IpAddress::Ipv4(_))) {
            return None;
        }
        return match bound {
            None => Some(0),
            Some(IpAddress::Ipv4(ip)) if ip.is_unspecified() => Some(0),
            Some(addr) if Some(addr) == dst => Some(2),
            _ => None,
        };
    }
    match bound {
        None => Some(0),
        Some(addr) if addr.is_unspecified() => Some(0),
        Some(addr) => (Some(normalize_addr(addr)) == dst).then_some(2),
    }
}

/// 校验已绑定的具体本地地址与目标地址的协议族兼容性；通配/未绑定返回 `Ok(None)`。
fn udp_local_for_target(
    bound_addr: Option<IpAddress>,
    target_addr: IpAddress,
) -> Result<Option<IpAddress>, isize> {
    let Some(bound) = bound_addr.filter(|addr| !addr.is_unspecified()) else {
        return Ok(None);
    };
    match (normalize_addr(bound), normalize_addr(target_addr)) {
        (IpAddress::Ipv4(local), IpAddress::Ipv4(_)) => Ok(Some(IpAddress::Ipv4(local))),
        (IpAddress::Ipv6(local), IpAddress::Ipv6(_)) => Ok(Some(IpAddress::Ipv6(local))),
        (IpAddress::Ipv6(_), IpAddress::Ipv4(_)) => Err(ENETUNREACH),
        (IpAddress::Ipv4(_), IpAddress::Ipv6(_)) => Err(EAFNOSUPPORT),
    }
}

fn udp_flow_hash(dst: Option<IpAddress>, from: IpEndpoint) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    if let Some(addr) = dst.map(normalize_addr) {
        match addr {
            IpAddress::Ipv4(v4) => mix(&v4.octets()),
            IpAddress::Ipv6(v6) => mix(&v6.octets()),
        }
    }
    match normalize_addr(from.addr) {
        IpAddress::Ipv4(v4) => mix(&v4.octets()),
        IpAddress::Ipv6(v6) => mix(&v6.octets()),
    }
    mix(&from.port.to_be_bytes());
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// 在同端口成员中按四元组精确匹配优先、未连接兜底的规则投递单个入站 UDP 报文；
/// 当多个未连接/同分 `SO_REUSEPORT` 成员并列最高分时，按流哈希分发以支持并行收包。
fn deliver_udp_packet(
    members: &[SocketEntry],
    skip: Option<*const Socket>,
    dst: Option<IpAddress>,
    from: IpEndpoint,
    data: Vec<u8>,
) {
    let mut best_score = 0u8;
    let mut candidates: Vec<Rc<Socket>> = Vec::new();
    for entry in members {
        let Some(member) = entry.0.upgrade() else {
            continue;
        };
        if skip.is_some_and(|p| core::ptr::eq(Rc::as_ptr(&member), p)) {
            continue;
        }
        if member.shut_read.get() {
            continue;
        }
        let Ok(inner) = member.inner.try_borrow() else {
            continue;
        };
        let Inner::Udp(state) = &*inner else {
            continue;
        };
        let Some(local_score) =
            udp_local_match_score(member.ipv6, state.bound_addr, dst, from.addr)
        else {
            continue;
        };
        let peer_score = match state.peer {
            Some(expected) if expected == from => 4u8,
            Some(_) => continue,
            None => 1u8,
        };
        let score = local_score + peer_score;
        drop(inner);
        if candidates.is_empty() || score > best_score {
            best_score = score;
            candidates.clear();
            candidates.push(member);
        } else if score == best_score {
            candidates.push(member);
        }
    }
    if candidates.is_empty() {
        return;
    }
    let target = if candidates.len() == 1 {
        &candidates[0]
    } else {
        let reuseport: Vec<&Rc<Socket>> = candidates
            .iter()
            .filter(|member| member.reuse_port.get())
            .collect();
        if reuseport.len() > 1 {
            let idx = (udp_flow_hash(dst, from) as usize) % reuseport.len();
            reuseport[idx]
        } else {
            &candidates[0]
        }
    };
    let Ok(mut inner) = target.inner.try_borrow_mut() else {
        return;
    };
    let Inner::Udp(state) = &mut *inner else {
        return;
    };
    if state.rx_queue.len() >= MAX_UDP_RX_PACKETS
        || state.rx_bytes.saturating_add(data.len()) > MAX_UDP_RX_BYTES
    {
        return;
    }
    state.rx_bytes += data.len();
    state.rx_queue.push_back(UdpPacket { data, dst, from });
    // 对齐 Linux sk_data_ready：队列非空时新到达或重路由入队的报文仍推进读代数以触发 EPOLLET。
    let (r, w, h) = target.generations.get();
    target.generations.set((r.wrapping_add(1), w, h));
    target.last_events.set(Events {
        readable: true,
        ..target.last_events.get()
    });
}

/// 把各共享 UDP 端口底层 `smoltcp` socket 收到的入站包分流到各自成员的独立队列。
fn dispatch_udp_ingress(stack: &mut Stack) {
    let mut empty_ports = Vec::new();
    for (&port, entry) in stack.udp_ports.iter_mut() {
        entry.members.retain(|m| m.0.strong_count() > 0);
        if entry.members.is_empty() {
            empty_ports.push(port);
            continue;
        }
        loop {
            let packet = {
                let udp = stack.sockets.get_mut::<udp::Socket>(entry.handle);
                match udp.recv() {
                    Ok((data, meta)) => {
                        let mut copy = Vec::new();
                        if copy.try_reserve_exact(data.len()).is_err() {
                            None
                        } else {
                            copy.extend_from_slice(data);
                            Some((copy, meta.local_address, meta.endpoint))
                        }
                    }
                    Err(_) => break,
                }
            };
            if let Some((data, dst, from)) = packet {
                deliver_udp_packet(&entry.members, None, dst, from, data);
            }
        }
    }
    for port in empty_ports {
        if let Some(entry) = stack.udp_ports.remove(&port) {
            stack.sockets.remove(entry.handle);
        }
    }
}

fn alloc_ephemeral_udp_port(stack: &Stack) -> Result<u16, isize> {
    (EPHEMERAL_BASE..=EPHEMERAL_LAST)
        .map(|_| next_port())
        .find(|port| !stack.udp_ports.contains_key(port))
        .ok_or(EADDRINUSE)
}

fn attach_udp_port(
    stack: &mut Stack,
    socket: &Rc<Socket>,
    addr: IpAddress,
    requested_port: u16,
) -> Result<u16, isize> {
    let port = if requested_port == 0 {
        alloc_ephemeral_udp_port(stack)?
    } else {
        if let Some(entry) = stack.udp_ports.get_mut(&requested_port) {
            entry.members.retain(|m| m.0.strong_count() > 0);
            for existing in &entry.members {
                let Some(other) = existing.0.upgrade() else {
                    continue;
                };
                if Rc::ptr_eq(&other, socket) {
                    return Err(EINVAL);
                }
                let other_addr = match &*other.inner.borrow() {
                    Inner::Udp(s) => s.bound_addr.unwrap_or_else(|| other.any_addr()),
                    Inner::Tcp(_) => continue,
                };
                let allow_reuse = (socket.reuse_addr.get() && other.reuse_addr.get())
                    || (socket.reuse_port.get() && other.reuse_port.get());
                if udp_addrs_overlap(socket.ipv6, addr, other.ipv6, other_addr) && !allow_reuse {
                    return Err(EADDRINUSE);
                }
            }
        }
        requested_port
    };
    if let Some(entry) = stack.udp_ports.get_mut(&port) {
        entry.members.push(SocketEntry(Rc::downgrade(socket)));
    } else {
        let handle = stack.sockets.add(new_udp());
        if stack
            .sockets
            .get_mut::<udp::Socket>(handle)
            .bind(IpListenEndpoint { addr: None, port })
            .is_err()
        {
            stack.sockets.remove(handle);
            return Err(EADDRINUSE);
        }
        stack.udp_ports.insert(
            port,
            UdpPort {
                handle,
                members: vec![SocketEntry(Rc::downgrade(socket))],
            },
        );
    }
    Ok(port)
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
    fn new(inner: Inner, ns_id: u64, ipv6: bool) -> Self {
        Self {
            inner: RefCell::new(inner),
            ns_id,
            ipv6,
            reuse_addr: Cell::new(false),
            reuse_port: Cell::new(false),
            shut_read: Cell::new(false),
            shut_write: Cell::new(false),
            recv_timeout_ticks: Cell::new(None),
            last_events: Cell::new(Events::default()),
            generations: Cell::new((0, 0, 0)),
        }
    }

    pub fn set_reuse_addr(&self, enabled: bool) {
        self.reuse_addr.set(enabled);
    }

    pub fn reuse_addr(&self) -> bool {
        self.reuse_addr.get()
    }

    pub fn set_reuse_port(&self, enabled: bool) {
        self.reuse_port.set(enabled);
    }

    pub fn reuse_port(&self) -> bool {
        self.reuse_port.get()
    }

    fn tcp(handle: SocketHandle, ns_id: u64, ipv6: bool, connected: bool) -> Self {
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
            ns_id,
            ipv6,
        )
    }

    fn udp(ns_id: u64, ipv6: bool) -> Self {
        Self::new(
            Inner::Udp(UdpState {
                port: None,
                bound_addr: None,
                peer: None,
                rx_queue: VecDeque::new(),
                rx_bytes: 0,
                removed: false,
            }),
            ns_id,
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
        let events = with_stack_ns(self.ns_id, |stack| {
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
                        events.rdhup = true;
                        events.writable = true;
                    } else if state.connected {
                        // smoltcp 在 CloseWait 等已收 FIN 状态若接收缓冲仍有未读数据，may_recv() 仍为 true；
                        // 必须按状态机直接判定对端 FIN，才能在有未读数据时立即上报 EPOLLRDHUP 并推进读边沿。
                        let peer_fin = matches!(
                            phase,
                            tcp::State::CloseWait
                                | tcp::State::LastAck
                                | tcp::State::Closing
                                | tcp::State::TimeWait
                                | tcp::State::Closed
                        );
                        events.readable = self.shut_read.get() || tcp.can_recv() || peer_fin;
                        events.writable = tcp.can_send();
                        events.rdhup = self.shut_read.get() || peer_fin;
                        events.hangup = !tcp.may_recv() && !tcp.may_send();
                    }
                }
                Inner::Udp(state) => {
                    events.readable = self.shut_read.get() || !state.rx_queue.is_empty();
                    let can_send = state.port.is_none_or(|port| {
                        stack
                            .udp_ports
                            .get(&port)
                            .is_none_or(|up| stack.sockets.get::<udp::Socket>(up.handle).can_send())
                    });
                    events.writable = !self.shut_write.get() && can_send;
                }
            }
            Ok(events)
        })
        .unwrap_or_default();
        let prev = self.last_events.replace(events);
        let (r, w, h) = self.generations.get();
        self.generations.set((
            r.wrapping_add(u64::from(
                (events.readable && !prev.readable) || (events.rdhup && !prev.rdhup),
            )),
            w.wrapping_add(u64::from(events.writable && !prev.writable)),
            h.wrapping_add(u64::from(
                (events.hangup && !prev.hangup)
                    || (events.error && !prev.error)
                    || (events.rdhup && !prev.rdhup),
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
        self.recv_message(dst, false).map(|(n, ep, _)| (n, ep))
    }

    /// 返回复制长度、源地址与原始数据报长度。窥视不改变队列和边沿触发状态。
    pub fn recv_message(
        &self,
        dst: &mut [u8],
        peek: bool,
    ) -> Result<(usize, Option<IpEndpoint>, usize), isize> {
        with_stack_ns(self.ns_id, |stack| {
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
                        return Ok((0, remote, 0));
                    }
                    let n = if peek {
                        socket.peek_slice(dst)
                    } else {
                        socket.recv_slice(dst)
                    }
                    .map_err(|_| EAGAIN)?;
                    if !peek && !socket.can_recv() {
                        self.drained();
                    }
                    if n == 0 {
                        return Err(EAGAIN);
                    }
                    Ok((n, remote, n))
                }
                Inner::Udp(state) => {
                    if self.shut_read.get() {
                        return Ok((0, state.peer, 0));
                    }
                    let pkt = state.rx_queue.front().ok_or(EAGAIN)?;
                    let (len, from) = (pkt.data.len(), pkt.from);
                    let n = len.min(dst.len());
                    dst[..n].copy_from_slice(&pkt.data[..n]);
                    if !peek {
                        state.rx_queue.pop_front();
                        state.rx_bytes = state.rx_bytes.saturating_sub(len);
                        if state.rx_queue.is_empty() {
                            self.drained();
                        }
                    }
                    Ok((n, Some(from), len))
                }
            }
        })
        .map(|(n, from, len)| (n, from.map(|ep| self.user_endpoint(ep)), len))
    }

    /// TCP 使用当前连接，UDP 可单独指定目标地址。
    pub fn write(self: &Rc<Self>, src: &[u8], dst: Option<IpEndpoint>) -> Result<usize, isize> {
        if self.shut_write.get() {
            return Err(EPIPE);
        }
        with_stack_ns(self.ns_id, |stack| {
            let udp_plan = {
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
                        return match sent {
                            Ok(0) => Err(EAGAIN),
                            Ok(n) => Ok(n),
                            Err(_) => Err(EAGAIN),
                        };
                    }
                    Inner::Udp(state) => {
                        let target = match dst {
                            Some(to) => IpEndpoint::new(self.peer_addr(to.addr)?, to.port),
                            None => state.peer.ok_or(EINVAL)?,
                        };
                        (state.port, state.bound_addr, target)
                    }
                }
            };
            let (bound_port, bound_addr, target) = udp_plan;
            let local_address = udp_local_for_target(bound_addr, target.addr)?;
            let port = match bound_port {
                Some(p) => p,
                None => {
                    let any = self.any_addr();
                    let p = attach_udp_port(stack, self, any, 0)?;
                    if let Inner::Udp(state) = &mut *self.inner.borrow_mut() {
                        state.port = Some(p);
                        state.bound_addr = Some(any);
                    }
                    p
                }
            };
            let handle = stack.udp_ports.get(&port).ok_or(ENETDOWN)?.handle;
            let meta = udp::UdpMetadata {
                endpoint: target,
                local_address,
                meta: Default::default(),
            };
            if !stack.sockets.get::<udp::Socket>(handle).can_send() {
                let stamp = now();
                let _ = stack
                    .iface
                    .poll_egress(stamp, &mut stack.device, &mut stack.sockets);
            }
            stack
                .sockets
                .get_mut::<udp::Socket>(handle)
                .send_slice(src, meta)
                .map_err(|_| EAGAIN)?;
            // 立即将刚发出的报文推入回环设备队列，确保紧随其后的非阻塞读或 poll(0) 首次即可收到。
            let stamp = now();
            let _ = stack
                .iface
                .poll_egress(stamp, &mut stack.device, &mut stack.sockets);
            Ok(src.len())
        })
    }

    /// SHUT_RD 只结束本地读取，SHUT_WR / SHUT_RDWR 才向 TCP 对端发送 FIN。
    pub fn shutdown(&self, how: usize) -> Result<(), isize> {
        if how > 2 {
            return Err(EINVAL);
        }
        with_stack_ns(self.ns_id, |stack| {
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
                        poll_locked(self.ns_id, stack);
                        poll_locked(self.ns_id, stack);
                    }
                }
                Inner::Udp(state) if state.peer.is_none() => return Err(ENOTCONN),
                Inner::Udp(state) => {
                    if how != 1 {
                        state.rx_queue.clear();
                        state.rx_bytes = 0;
                    }
                }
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
        let code = with_stack_ns(self.ns_id, |stack| {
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
        with_stack_ns(self.ns_id, |stack| {
            let inner = self.inner.borrow();
            Ok(match &*inner {
                Inner::Tcp(state) => stack
                    .sockets
                    .get::<tcp::Socket>(state.handle)
                    .local_endpoint()
                    .or_else(|| state.local.map(|(addr, port)| IpEndpoint::new(addr, port)))
                    .unwrap_or_else(|| IpEndpoint::new(self.any_addr(), 0)),
                Inner::Udp(state) => {
                    let addr = match (state.bound_addr, state.peer) {
                        (Some(a), _) if !a.is_unspecified() => a,
                        (_, Some(peer)) => match peer.addr {
                            IpAddress::Ipv4(_) => IpAddress::v4(127, 0, 0, 1),
                            IpAddress::Ipv6(_) => IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1),
                        },
                        (Some(a), None) => a,
                        (None, None) => self.any_addr(),
                    };
                    IpEndpoint::new(addr, state.port.unwrap_or(0))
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
                with_stack_ns(self.ns_id, |stack| {
                    Ok(stack.sockets.get::<tcp::Socket>(handle).remote_endpoint())
                })
                .ok()
                .flatten()
            }
            Inner::Udp(state) => state.peer,
        }
        .map(|ep| self.user_endpoint(ep))
    }

    /// 关闭时把监听槽和还没被接受走的连接一起回收。
    fn take_handles(&self) -> (bool, Option<SocketHandle>, Vec<SocketHandle>, Option<u16>) {
        let mut inner = self.inner.borrow_mut();
        match &mut *inner {
            Inner::Tcp(state) => {
                if state.removed {
                    return (true, None, Vec::new(), None);
                }
                state.removed = true;
                let queued: Vec<SocketHandle> = core::mem::take(&mut state.pending)
                    .into_iter()
                    .map(|entry| entry.handle)
                    .collect();
                (true, Some(state.handle), queued, None)
            }
            Inner::Udp(state) => {
                if state.removed {
                    return (false, None, Vec::new(), None);
                }
                state.removed = true;
                state.rx_queue.clear();
                state.rx_bytes = 0;
                (false, None, Vec::new(), state.port.take())
            }
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let (tcp_kind, handle, queued, udp_port) = self.take_handles();
        let mut guard = STACKS.lock();
        let Some(stack) = guard.get_mut(&self.ns_id) else {
            return;
        };
        if tcp_kind {
            if let Some(handle) = handle {
                if let Inner::Tcp(state) = self.inner.get_mut()
                    && let Some(local) = state.local.take()
                {
                    stack.bound_tcp.retain(|ep| *ep != local);
                }
                for pending in queued {
                    close_and_remove(stack, pending);
                }
                close_and_remove(stack, handle);
            }
        } else if let Some(port) = udp_port
            && let Some(entry) = stack.udp_ports.get_mut(&port)
        {
            entry.members.retain(|m| m.0.strong_count() > 0);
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
            if entry.members.is_empty()
                && let Some(removed) = stack.udp_ports.remove(&port)
            {
                stack.sockets.remove(removed.handle);
            }
        }
        stack.live_sockets = stack.live_sockets.saturating_sub(1);
        let reclaim = self.ns_id != 0 && !stack.ns_alive && stack.live_sockets == 0;
        if reclaim {
            guard.remove(&self.ns_id);
        }
        drop(guard);
        if reclaim {
            LISTENERS.lock().retain(|entry| entry.0.strong_count() > 0);
        }
    }
}

/// 在根网络命名空间建一个 TCP/UDP socket。
pub fn socket(domain: usize, sock_type: usize, protocol: usize) -> Result<Rc<Socket>, isize> {
    socket_in_ns(0, domain, sock_type, protocol)
}

/// 在指定网络命名空间建一个 TCP/UDP socket。参数用 Linux 的 `AF_INET`、`SOCK_STREAM`/`SOCK_DGRAM`。
pub fn socket_in_ns(
    ns_id: u64,
    domain: usize,
    sock_type: usize,
    protocol: usize,
) -> Result<Rc<Socket>, isize> {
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
    ensure_stack_ns(ns_id, |stack| {
        let socket = if kind == SOCK_STREAM {
            Socket::tcp(
                stack.sockets.add(new_tcp()),
                ns_id,
                domain == AF_INET6,
                false,
            )
        } else {
            Socket::udp(ns_id, domain == AF_INET6)
        };
        stack.live_sockets = stack.live_sockets.saturating_add(1);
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

pub fn bind(socket: &Rc<Socket>, addr: IpAddress, port: u16) -> Result<(), isize> {
    if socket.ipv6 != matches!(addr, IpAddress::Ipv6(_)) {
        return Err(EINVAL);
    }
    with_stack_ns(socket.ns_id, |stack| {
        let is_udp = matches!(&*socket.inner.borrow(), Inner::Udp(_));
        if is_udp {
            if let Inner::Udp(state) = &*socket.inner.borrow()
                && state.port.is_some()
            {
                return Err(EINVAL);
            }
            let bound = attach_udp_port(stack, socket, addr, port)?;
            if let Inner::Udp(state) = &mut *socket.inner.borrow_mut() {
                state.port = Some(bound);
                state.bound_addr = Some(addr);
            }
            return Ok(());
        }
        let mut inner = socket.inner.borrow_mut();
        let Inner::Tcp(state) = &mut *inner else {
            unreachable!()
        };
        if state.listening || state.local.is_some() || state.connected || state.connecting {
            return Err(EINVAL);
        }
        // 只保留本地端点，主动连接仍需要 Closed 状态。
        let local = (addr, tcp_port(stack, addr, port)?);
        stack.bound_tcp.push(local);
        state.local = Some(local);
        Ok(())
    })
}

/// 仅在 listen 时接收 SYN。重复 listen 只调整 backlog。
pub fn listen(socket: &Rc<Socket>, backlog: usize) -> Result<(), isize> {
    with_stack_ns(socket.ns_id, |stack| {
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
            LISTENERS.lock().push(SocketEntry(Rc::downgrade(socket)));
        }
        state.backlog = backlog.clamp(1, MAX_LISTEN_SLOTS);
        Ok(())
    })
}

pub fn connect(
    socket: &Rc<Socket>,
    addr: IpAddress,
    port: u16,
    nonblocking: bool,
) -> Result<(), isize> {
    let addr = socket.peer_addr(addr)?;
    let is_udp = matches!(&*socket.inner.borrow(), Inner::Udp(_));
    if is_udp {
        let peer = IpEndpoint::new(addr, port);
        return with_stack_ns(socket.ns_id, |stack| {
            let (bound_port, bound_addr) = {
                let inner = socket.inner.borrow();
                let Inner::Udp(state) = &*inner else {
                    unreachable!()
                };
                (state.port, state.bound_addr)
            };
            // 先校验具体绑定地址与对端地址族兼容性，再完成端口分配，避免失败时污染状态或丢包。
            udp_local_for_target(bound_addr, peer.addr)?;
            let local_port = match bound_port {
                Some(p) => p,
                None => {
                    let any = socket.any_addr();
                    let p = attach_udp_port(stack, socket, any, 0)?;
                    if let Inner::Udp(state) = &mut *socket.inner.borrow_mut() {
                        state.port = Some(p);
                        state.bound_addr = Some(any);
                    }
                    p
                }
            };
            let stray = {
                let mut inner = socket.inner.borrow_mut();
                let Inner::Udp(state) = &mut *inner else {
                    unreachable!()
                };
                state.peer = Some(peer);
                let mut kept = VecDeque::new();
                let mut stray = Vec::new();
                let mut kept_bytes = 0usize;
                while let Some(pkt) = state.rx_queue.pop_front() {
                    if pkt.from == peer {
                        kept_bytes += pkt.data.len();
                        kept.push_back(pkt);
                    } else {
                        stray.push(pkt);
                    }
                }
                state.rx_queue = kept;
                state.rx_bytes = kept_bytes;
                if state.rx_queue.is_empty() {
                    socket.drained();
                }
                stray
            };
            if !stray.is_empty()
                && let Some(entry) = stack.udp_ports.get(&local_port)
            {
                let self_ptr = Rc::as_ptr(socket);
                for pkt in stray {
                    deliver_udp_packet(&entry.members, Some(self_ptr), pkt.dst, pkt.from, pkt.data);
                }
            }
            Ok(())
        });
    }
    let mut inner = socket.inner.borrow_mut();
    match &mut *inner {
        Inner::Udp(_) => unreachable!(),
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
            let stage = with_stack_ns(socket.ns_id, |stack| {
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
                        poll_locked(socket.ns_id, stack);
                        return Ok(ConnectStage::Initiated);
                    }
                } else if stack.sockets.get::<tcp::Socket>(handle).state() == tcp::State::Closed {
                    return Ok(ConnectStage::Refused);
                }
                // 回环上握手同步推进，转几轮就能定下来。
                for _ in 0..CONNECT_POLLS {
                    poll_locked(socket.ns_id, stack);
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
    with_stack_ns(socket.ns_id, |stack| {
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
    with_stack_ns(socket.ns_id, |stack| {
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
                    let child = Socket::tcp(handle, socket.ns_id, socket.ipv6, true);
                    child
                        .recv_timeout_ticks
                        .set(socket.recv_timeout_ticks.get());
                    stack.live_sockets = stack.live_sockets.saturating_add(1);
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

    /// 同端口并行 UDP：未开复用被 EADDRINUSE 拒绝；开启 SO_REUSEADDR 后按四元组分流、
    /// connect 重路由已入队串包且全部关闭后释放端口。
    #[test]
    fn udp_parallel_same_port_demux_and_stray_redelivery() {
        init(1_000_000);
        let any_v6 = IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 0);
        let v4 = IpAddress::v4(127, 0, 0, 1);
        let port = 39120u16;

        let s0 = socket(10, 2, 17).unwrap();
        let s1 = socket(10, 2, 17).unwrap();
        let s2 = socket(10, 2, 17).unwrap();
        // 默认未开 SO_REUSEADDR：第二条重复绑定返回 EADDRINUSE。
        bind(&s0, any_v6, port).unwrap();
        assert_eq!(bind(&s1, any_v6, port), Err(EADDRINUSE));

        // 双方开启 SO_REUSEADDR 后可共享同一本地端口。
        s0.set_reuse_addr(true);
        s1.set_reuse_addr(true);
        s2.set_reuse_addr(true);
        bind(&s1, any_v6, port).unwrap();
        bind(&s2, any_v6, port).unwrap();

        let c0 = socket(2, 2, 17).unwrap();
        let c1 = socket(2, 2, 17).unwrap();
        let c2 = socket(2, 2, 17).unwrap();
        let dst = Some(IpEndpoint::new(v4, port));
        assert_eq!(c0.write(b"h0", dst), Ok(2));
        assert_eq!(c1.write(b"h1", dst), Ok(2));
        assert_eq!(c2.write(b"h2", dst), Ok(2));
        poll();
        poll();

        // s0 先收到全部 3 个未连接握手包中的第一包；随后 connect 到 c0，其余串包重路由给 s1。
        let mut buf = [0u8; 8];
        let (n, ep0) = s0.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"h0");
        let ep0 = ep0.unwrap();
        connect(&s0, ep0.addr, ep0.port, false).unwrap();

        let (n, ep1) = s1.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"h1");
        let ep1 = ep1.unwrap();
        connect(&s1, ep1.addr, ep1.port, false).unwrap();

        let (n, ep2) = s2.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"h2");
        let ep2 = ep2.unwrap();
        connect(&s2, ep2.addr, ep2.port, false).unwrap();

        // 建连后三路并发发包，各自只收到对应对端报文、零串流。
        assert_eq!(c0.write(b"p0", dst), Ok(2));
        assert_eq!(c1.write(b"p1", dst), Ok(2));
        assert_eq!(c2.write(b"p2", dst), Ok(2));
        poll();
        poll();
        let (n, _) = s0.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"p0");
        let (n, _) = s1.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"p1");
        let (n, _) = s2.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"p2");
        assert_eq!(s0.recv_from(&mut buf), Err(EAGAIN));
        assert_eq!(s1.recv_from(&mut buf), Err(EAGAIN));
        assert_eq!(s2.recv_from(&mut buf), Err(EAGAIN));

        drop(s0);
        drop(s1);
        drop(s2);
        // 全部关闭后底层共享端口被回收，未设 SO_REUSEADDR 的新 socket 可重新绑定。
        let fresh = socket(2, 2, 17).unwrap();
        bind(&fresh, v4, port).unwrap();
    }

    #[test]
    fn udp_reuseport_distributes_unconnected_flows_by_hash() {
        init(1_000_000);
        let any_v6 = IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 0);
        let v4 = IpAddress::v4(127, 0, 0, 1);
        let port = 39121u16;

        let workers: Vec<_> = (0..3)
            .map(|_| {
                let s = socket(10, 2, 17).unwrap();
                s.set_reuse_port(true);
                bind(&s, any_v6, port).unwrap();
                s
            })
            .collect();

        let clients: Vec<_> = (0..12).map(|_| socket(2, 2, 17).unwrap()).collect();
        let dst = Some(IpEndpoint::new(v4, port));
        for (i, c) in clients.iter().enumerate() {
            assert_eq!(c.write(&[i as u8, 0], dst), Ok(2));
            assert_eq!(c.write(&[i as u8, 1], dst), Ok(2));
        }
        poll();
        poll();

        let mut owner: [Option<usize>; 12] = [None; 12];
        let mut per_worker = [0usize; 3];
        let mut buf = [0u8; 8];
        for (wi, w) in workers.iter().enumerate() {
            while let Ok((n, _)) = w.recv_from(&mut buf) {
                assert_eq!(n, 2);
                let cid = buf[0] as usize;
                assert!(cid < 12);
                if let Some(prev) = owner[cid] {
                    assert_eq!(prev, wi);
                } else {
                    owner[cid] = Some(wi);
                }
                per_worker[wi] += 1;
            }
        }
        assert_eq!(per_worker.iter().sum::<usize>(), 24);
        assert!(per_worker.iter().all(|&count| count > 0));
    }

    #[test]
    fn udp_immediate_egress_read_gen_and_bound_family_mismatch() {
        init(1_000_000);
        let v4 = IpAddress::v4(127, 0, 0, 1);
        let v6_lo = IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1);
        let v4_mapped = IpAddress::v6(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001);

        // 1. 绑定 [::1] 发往/连接 IPv4-mapped 返回 ENETUNREACH；绑定 IPv4-mapped 发往/连接 [::1] 返回 EAFNOSUPPORT。
        let s_v6 = socket(10, 2, 17).unwrap();
        bind(&s_v6, v6_lo, 39122).unwrap();
        assert_eq!(
            s_v6.write(b"x", Some(IpEndpoint::new(v4_mapped, 39123))),
            Err(ENETUNREACH)
        );
        assert_eq!(connect(&s_v6, v4_mapped, 39123, false), Err(ENETUNREACH));

        let s_v4m = socket(10, 2, 17).unwrap();
        bind(&s_v4m, v4_mapped, 39123).unwrap();
        assert_eq!(
            s_v4m.write(b"x", Some(IpEndpoint::new(v6_lo, 39122))),
            Err(EAFNOSUPPORT)
        );
        assert_eq!(connect(&s_v4m, v6_lo, 39122, false), Err(EAFNOSUPPORT));

        // 2. UDP write 立即推入回环设备队列，接收端无需额外 poll 首次即可收到；
        // 且队列非空时再到达新报文仍推进 read_gen（供 EPOLLET 再次触发）。
        let rx = socket(2, 2, 17).unwrap();
        let tx = socket(2, 2, 17).unwrap();
        bind(&rx, v4, 39124).unwrap();
        let dst = Some(IpEndpoint::new(v4, 39124));
        assert_eq!(tx.write(b"first", dst), Ok(5));
        assert!(rx.read_ready());
        let g1 = rx.event_generations().0;
        assert!(g1 > 0);
        // 不读出 first，继续发 second，read_gen 必须继续推进。
        assert_eq!(tx.write(b"second", dst), Ok(6));
        assert!(rx.read_ready());
        let g2 = rx.event_generations().0;
        assert!(g2 > g1);
        let mut buf = [0u8; 16];
        let (n, from, full) = rx.recv_message(&mut buf[..2], true).unwrap();
        assert_eq!((&buf[..n], full), (&b"fi"[..], 5));
        assert!(from.is_some());
        assert_eq!(rx.event_generations().0, g2);
        let (n, _) = rx.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"first");
        let (n, _) = rx.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"second");
    }

    #[test]
    fn tcp_rdhup_advances_read_gen_with_buffered_data() {
        init(1_000_000);
        let addr = IpAddress::v4(127, 0, 0, 1);
        let listener = socket(2, 1, 0).unwrap();
        bind(&listener, addr, 39125).unwrap();
        listen(&listener, 2).unwrap();
        let client = socket(2, 1, 0).unwrap();
        connect(&client, addr, 39125, false).unwrap();
        let server = accept(&listener).unwrap();
        assert_eq!(client.write(b"hi", None), Ok(2));
        poll();
        let ev1 = server.events();
        assert!(ev1.readable && !ev1.rdhup);
        let (r1, _, h1) = server.event_generations();
        client.shutdown(1).unwrap();
        poll();
        let ev2 = server.events();
        assert!(ev2.readable && ev2.rdhup);
        let (r2, _, h2) = server.event_generations();
        assert!(r2 > r1 && h2 > h1);
    }

    #[test]
    fn net_namespaces_isolate_loopback_ports_and_connections() {
        init(1_000_000);
        let ns_a = alloc_namespace_id();
        let ns_b = alloc_namespace_id();
        let addr = IpAddress::v4(127, 0, 0, 1);

        let l_a = socket_in_ns(ns_a, 2, 1, 0).unwrap();
        bind(&l_a, addr, 39130).unwrap();
        listen(&l_a, 2).unwrap();

        // 不同网络命名空间可独立绑定相同端口。
        let l_b = socket_in_ns(ns_b, 2, 1, 0).unwrap();
        bind(&l_b, addr, 39130).unwrap();
        listen(&l_b, 2).unwrap();

        // ns_c 中无监听者，connect 同端口进入在途后立刻收到 RST -> ECONNREFUSED。
        let ns_c = alloc_namespace_id();
        let c_c = socket_in_ns(ns_c, 2, 1, 0).unwrap();
        assert_eq!(connect(&c_c, addr, 39130, false), Err(EINPROGRESS));
        assert_eq!(c_c.take_connect_error(), ECONNREFUSED);

        drop(c_c);
        drop(l_b);
        drop(l_a);
        drop_namespace(ns_c);
        drop_namespace(ns_b);
        drop_namespace(ns_a);
    }
}

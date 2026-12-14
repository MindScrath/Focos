#![no_std]
#![no_main]

//! 验证同端口并行 UDP 接收分流、SO_REUSEADDR/SO_REUSEPORT 冲突校验与端口回收。
use core::arch::{asm, global_asm};

global_asm!(
    ".section .text.entry",
    ".global _start",
    "_start:",
    "tail start"
);

const AF_INET: usize = 2;
const AF_INET6: usize = 10;
const DGRAM: usize = 2;
const SOL_SOCKET: usize = 1;
const SO_REUSEADDR: usize = 2;
const SO_REUSEPORT: usize = 15;
const EAGAIN: isize = -11;
const EADDRINUSE: isize = -98;
const DONTWAIT: usize = 0x40;
const STREAMS: usize = 5;
const PORT: u16 = 5280;

fn call(n: usize, args: [usize; 6]) -> isize {
    let result: isize;
    // SAFETY: 使用 RV64 Linux 系统调用约定，所有缓冲在调用期间保持有效。
    unsafe {
        asm!("ecall", inlateout("a0") args[0] => result,
             in("a1") args[1], in("a2") args[2], in("a3") args[3],
             in("a4") args[4], in("a5") args[5], in("a7") n);
    }
    result
}

fn sys(n: usize, a: usize, b: usize, c: usize) -> isize {
    call(n, [a, b, c, 0, 0, 0])
}

fn print(text: &str) {
    sys(64, 1, text.as_ptr() as usize, text.len());
}

fn exit(status: usize) -> ! {
    sys(93, status, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn fd(value: isize) -> usize {
    usize::try_from(value).expect("fd")
}

fn close(sock: usize) {
    assert_eq!(sys(57, sock, 0, 0), 0);
}

fn decimal(mut value: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            return &buf[i..];
        }
    }
}

fn addr(family: usize, port: u16, any: bool) -> [u8; 28] {
    let mut bytes = [0; 28];
    bytes[..2].copy_from_slice(&(family as u16).to_le_bytes());
    bytes[2..4].copy_from_slice(&port.to_be_bytes());
    if !any {
        if family == AF_INET {
            bytes[4..8].copy_from_slice(&[127, 0, 0, 1]);
        } else {
            bytes[23] = 1;
        }
    }
    bytes
}

fn set_opt_i32(sock: usize, opt: usize, val: i32) {
    assert_eq!(
        call(208, [sock, SOL_SOCKET, opt, &raw const val as usize, 4, 0]),
        0
    );
}

fn get_opt_i32(sock: usize, opt: usize) -> i32 {
    let mut val = -1i32;
    let mut len = 4u32;
    assert_eq!(
        call(
            209,
            [
                sock,
                SOL_SOCKET,
                opt,
                &raw mut val as usize,
                &raw mut len as usize,
                0
            ]
        ),
        0
    );
    assert_eq!(len, 4);
    val
}

fn check_reuse_conflict() {
    let a = fd(sys(198, AF_INET6, DGRAM, 17));
    let b = fd(sys(198, AF_INET6, DGRAM, 17));
    assert_eq!(get_opt_i32(a, SO_REUSEADDR), 0);
    assert_eq!(get_opt_i32(a, SO_REUSEPORT), 0);
    let any_v6 = addr(AF_INET6, PORT, true);
    assert_eq!(sys(200, a, any_v6.as_ptr() as usize, 28), 0);
    assert_eq!(sys(200, b, any_v6.as_ptr() as usize, 28), EADDRINUSE);
    // 单边设置仍不允许复用，双边设置后允许同端口绑定。
    set_opt_i32(b, SO_REUSEADDR, 1);
    assert_eq!(get_opt_i32(b, SO_REUSEADDR), 1);
    assert_eq!(get_opt_i32(b, SO_REUSEPORT), 0);
    assert_eq!(sys(200, b, any_v6.as_ptr() as usize, 28), EADDRINUSE);
    set_opt_i32(a, SO_REUSEADDR, 1);
    assert_eq!(sys(200, b, any_v6.as_ptr() as usize, 28), 0);
    close(a);
    close(b);
    print("udp_par: reuse conflict ok\n");
}

fn check_parallel_demux() {
    let mut pipe = [-1i32; 2];
    assert_eq!(sys(59, pipe.as_mut_ptr() as usize, 0, 0), 0);
    let (rd, wr) = (pipe[0] as usize, pipe[1] as usize);

    let mut servers = [0usize; STREAMS];
    let any_v6 = addr(AF_INET6, PORT, true);
    for slot in &mut servers {
        let s = fd(sys(198, AF_INET6, DGRAM, 17));
        set_opt_i32(s, SO_REUSEADDR, 1);
        assert_eq!(sys(200, s, any_v6.as_ptr() as usize, 28), 0);
        *slot = s;
    }

    let pid = fd(sys(220, 17, 0, 0));
    if pid == 0 {
        close(wr);
        for &s in &servers {
            close(s);
        }
        let dst = addr(AF_INET, PORT, false);
        let mut clients = [0usize; STREAMS];
        for (i, slot) in clients.iter_mut().enumerate() {
            let c = fd(sys(198, AF_INET, DGRAM, 17));
            let hello = [b'H', b'0' + i as u8];
            assert_eq!(
                call(
                    206,
                    [c, hello.as_ptr() as usize, 2, 0, dst.as_ptr() as usize, 16]
                ),
                2
            );
            *slot = c;
        }
        // 等待 5 路握手回包，确认每路客户端都能拿到对应应答。
        for (i, &c) in clients.iter().enumerate() {
            let mut ack = [0u8; 4];
            assert_eq!(sys(207, c, ack.as_mut_ptr() as usize, ack.len()), 2);
            assert_eq!(&ack[..2], &[b'A', b'0' + i as u8]);
        }
        // 建连完成后 5 路并发连续发送 3 轮载荷。
        for round in 0..3u8 {
            for (i, &c) in clients.iter().enumerate() {
                let payload = [b'D', b'0' + i as u8, b'0' + round];
                assert_eq!(
                    call(
                        206,
                        [
                            c,
                            payload.as_ptr() as usize,
                            3,
                            0,
                            dst.as_ptr() as usize,
                            16
                        ]
                    ),
                    3
                );
            }
        }
        let mut done = [0u8; 1];
        assert_eq!(sys(63, rd, done.as_mut_ptr() as usize, 1), 1);
        for c in clients {
            close(c);
        }
        close(rd);
        exit(0);
    }

    close(rd);
    let mut stream_id = [0u8; STREAMS];
    for (idx, &s) in servers.iter().enumerate() {
        let mut hello = [0u8; 4];
        let mut peer = [0u8; 28];
        let mut peer_len = 28u32;
        assert_eq!(
            call(
                207,
                [
                    s,
                    hello.as_mut_ptr() as usize,
                    hello.len(),
                    0,
                    peer.as_mut_ptr() as usize,
                    &raw mut peer_len as usize
                ]
            ),
            2
        );
        assert_eq!(hello[0], b'H');
        assert_eq!(peer_len, 28);
        let id = hello[1] - b'0';
        assert!((id as usize) < STREAMS);
        stream_id[idx] = id;
        assert_eq!(sys(203, s, peer.as_ptr() as usize, peer_len as usize), 0);
        let ack = [b'A', hello[1]];
        assert_eq!(call(206, [s, ack.as_ptr() as usize, 2, 0, 0, 0]), 2);
        print("udp_par: handshake ok\n");
    }

    // 校验 5 条已连接 UDP socket 各自只收到所属客户端的 3 个数据包，零串流。
    for (idx, &s) in servers.iter().enumerate() {
        let id = stream_id[idx];
        for round in 0..3u8 {
            let mut buf = [0u8; 8];
            assert_eq!(sys(207, s, buf.as_mut_ptr() as usize, buf.len()), 3);
            assert_eq!(&buf[..3], &[b'D', b'0' + id, b'0' + round]);
        }
        let mut extra = [0u8; 4];
        assert_eq!(
            call(207, [s, extra.as_mut_ptr() as usize, 4, DONTWAIT, 0, 0]),
            EAGAIN
        );
        print("udp_par: demux ok\n");
    }

    assert_eq!(sys(64, wr, b"x".as_ptr() as usize, 1), 1);
    close(wr);
    let mut status = -1i32;
    assert_eq!(
        call(260, [pid, &raw mut status as usize, 0, 0, 0, 0]),
        pid as isize
    );
    assert_eq!(status, 0);

    for s in servers {
        close(s);
    }
    // 全部关闭后端口应完全释放，不设 SO_REUSEADDR 即可重新绑定。
    let fresh = fd(sys(198, AF_INET, DGRAM, 17));
    let v4 = addr(AF_INET, PORT, false);
    assert_eq!(sys(200, fresh, v4.as_ptr() as usize, 16), 0);
    close(fresh);
    print("udp_par: reclaim ok\n");
}

fn check_reuseport_distribution() {
    const WORKERS: usize = 3;
    const FLOWS: usize = 12;
    const RP_PORT: u16 = 5281;
    let any_v6 = addr(AF_INET6, RP_PORT, true);
    let mut workers = [0usize; WORKERS];
    for slot in &mut workers {
        let s = fd(sys(198, AF_INET6, DGRAM, 17));
        set_opt_i32(s, SO_REUSEPORT, 1);
        assert_eq!(sys(200, s, any_v6.as_ptr() as usize, 28), 0);
        *slot = s;
    }

    let dst = addr(AF_INET, RP_PORT, false);
    let mut clients = [0usize; FLOWS];
    for (i, slot) in clients.iter_mut().enumerate() {
        let c = fd(sys(198, AF_INET, DGRAM, 17));
        let p0 = [i as u8, 0];
        let p1 = [i as u8, 1];
        assert_eq!(
            call(
                206,
                [c, p0.as_ptr() as usize, 2, 0, dst.as_ptr() as usize, 16]
            ),
            2
        );
        assert_eq!(
            call(
                206,
                [c, p1.as_ptr() as usize, 2, 0, dst.as_ptr() as usize, 16]
            ),
            2
        );
        *slot = c;
    }

    let mut owner = [usize::MAX; FLOWS];
    let mut per_worker = [0usize; WORKERS];
    for (wi, &w) in workers.iter().enumerate() {
        loop {
            let mut buf = [0u8; 4];
            let got = call(207, [w, buf.as_mut_ptr() as usize, 4, DONTWAIT, 0, 0]);
            if got == EAGAIN {
                break;
            }
            assert_eq!(got, 2);
            let cid = buf[0] as usize;
            assert!(cid < FLOWS);
            if owner[cid] == usize::MAX {
                owner[cid] = wi;
            } else {
                assert_eq!(owner[cid], wi);
            }
            per_worker[wi] += 1;
        }
    }
    let total: usize = per_worker.iter().sum();
    assert_eq!(total, FLOWS * 2);
    for count in per_worker {
        assert!(count > 0);
    }

    for c in clients {
        close(c);
    }
    for w in workers {
        close(w);
    }
    print("udp_par: reuseport dist ok\n");
}

#[unsafe(no_mangle)]
pub extern "C" fn start() -> ! {
    check_reuse_conflict();
    check_parallel_demux();
    check_reuseport_distribution();
    print("udp_par: PASS\n");
    exit(0)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    print("udp_par: FAIL line ");
    if let Some(loc) = info.location() {
        let mut buf = [0; 20];
        let digits = decimal(loc.line() as u64, &mut buf);
        sys(64, 1, digits.as_ptr() as usize, digits.len());
    }
    print("\n");
    exit(1)
}

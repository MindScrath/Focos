# 双进程 TCP 回环（2026-12-01）

[#24](https://github.com/MindScrath/Focos/issues/24) 的第二个切片：两个独立的用户进程通过 `127.0.0.1` 建立真实 TCP，核对双向载荷、阻塞唤醒、关闭和资源回收。协议栈用 `smoltcp`，载体是它的 `phy::Loopback`，因此不需要物理网卡。

## 选型与锁定

| 项 | 值 |
|---|---|
| crate | `smoltcp` |
| 版本 | `0.14.0`（`Cargo.lock` 锁定） |
| 许可 | 0BSD（[smoltcp-rs/smoltcp](https://github.com/smoltcp-rs/smoltcp)） |
| MSRV | 1.91，仓库锁 1.99.0 |
| 启用 feature | `medium-ip`、`proto-ipv4`、`socket-tcp`、`socket-udp`、`alloc` |
| 目标 | `riscv64gc-unknown-none-elf` 可编译 |

`medium-ip` 而不是 `medium-ethernet`：回环只需要 IP 报文，省掉 ARP 和以太网头。接真板时把 `Device` 实现换成网卡驱动即可，协议栈和 socket 表都不动。

## 代码落在哪

| 位置 | 内容 |
|---|---|
| `kernel/src/net.rs` | 整个协议栈：`Interface` + `Loopback` + `SocketSet`，以及 socket 生命周期 |
| `kernel/src/process/fd.rs` | `Kind::Socket`，读、写、就绪、`poll_events`、`stat` |
| `kernel/src/process/syscall.rs` | `socket`、`bind`、`listen`、`connect`、`accept`/`accept4`、`sendto`、`recvfrom`、`getsockname`、`getpeername`、`setsockopt`、`shutdown` |
| `kernel/src/process/mod.rs` | 调度循环每轮推进协议栈；socket 等待算作有效唤醒源 |
| `tests/process/net.rs` | 用户态测试程序：父进程客户端、子进程服务端 |
| `scripts/net_smoke.py` | 把测试程序送进镜像并跑完整个验收 |

`net.rs` 里没有任何 `#[cfg(target_arch)]`，只有时钟入口一处宿主垫片（宿主单测没有平台时钟，返回 0）。

## 三个必须这么做的点

**调度循环要泵协议栈。** 回环没有中断，`iface.poll()` 没人调用就既收不到也发不出去。调度器每轮循环先 `net::poll()`，空闲等到下个 tick 再看一次，所以收发最迟晚一个 tick。

**socket 必须算作唤醒源。** 原来的 `Wait::external_wakeup` 只认控制台输入，其他阻塞任务被判定成"没有唤醒源"会直接打印 `FOCOS deadlock`。现在 socket 等待也算，阻塞的 `recvfrom` 才能靠 tick 重试醒来。

**关闭前要排空发送队列。** 直接 `SocketSet::remove` 会把还没发的字节和 FIN 一起丢掉。最后一个引用消失时先 `close()` 再空转几轮，然后才摘掉 socket——这一点是实测踩出来的：服务端 `send` 返回 4 之后进程立刻退出，客户端永远等不到数据。

## 怎么复现

```bash
make build
python scripts/net_smoke.py --image ../inputs/sdcard-rv.img
```

比赛盘是 ext4，宿主没有写入口，所以脚本用一个临时的原始块设备当搬运工：把 ELF 补零到 4 KiB 整块，挂成第二块 virtio-blk；客体里 `dd` 覆盖一个已有的 `0755` 文件（覆盖保留原 inode 权限位，新建文件是 `0644`，`execve` 会拒绝），然后 `exec` 它。整个过程 `-snapshot`，原镜像一个字节都不改。

注意两块盘的顺序：后创建的那块拿到更低的 virtio-mmio 地址，所以先挂载搬运盘、后挂根盘；反了的话内核会把搬运盘当根盘。

验收断言（任一条不满足即失败）：`net: server listening`、`client connected`、`server accepted`、`server got ping`、`server done`、`client got pong through dup`、`net: PASS` 各出现一次，而且 `FocOS init exit=0`、`FOCOS_BOOT_OK` 都在。

## 实测

内核 `release` 构建，QEMU 9.2.4，`-m 1G -smp 1`，镜像 `95973543…`。串口原文在 `target/evidence/net-tcp-loopback.log`。

```text
net: server listening
net: client connected
net: client closed original fd
net: server accepted
net: server got ping
net: server done
net: client got pong through dup
net: PASS
FocOS init exit=0
FOCOS_BOOT_OK
```

测试程序覆盖的路径：

1. 子进程 `socket`/`bind`/`listen`/`accept`，父进程 `socket`/`connect`，握手在回环上完成。
2. 客户端发 `ping`，服务端 `recv` 到完整 4 字节后回 `pong`。
3. 客户端 `dup` 之后关掉原 fd，用剩下的引用读回复——验证多 FD 共享同一连接、最后一个引用才拆栈。
4. 双方都正常退出，`wait4` 拿到服务端状态 0，没有卡住也没有死锁。

## 还没做到的部分

- **accept 没有排队模型。** smoltcp 的监听 socket 自己就是连接，`accept` 返回的是同一条连接的另一个引用。应用关掉监听 fd 不影响已接受的连接，但第二次 `accept` 在重新 `listen` 之前返回 `EAGAIN`。iperf3 的服务端循环要连续 accept，这里得补一个真正的监听队列。
- **UDP 只做了最小通路**（bind/connect/sendto/recvfrom），没有测过。
- **阻塞语义只覆盖读。** 写满缓冲返回 `EAGAIN`，不阻塞；`SO_RCVTIMEO` 这类超时选项没有实现。
- **`connect` 是有界轮询**，回环上够用；换成真网络需要靠阻塞等待加超时。
- **`kill(2)`、`setsid` 仍然没有**，netperf 的服务端回收和 iperf 服务端的 `-D` 还要等它们的归属确定。

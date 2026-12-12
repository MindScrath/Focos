# TCP 回环与用户态 socket

[#24](https://github.com/MindScrath/Focos/issues/24) 的 TCP 切片。两个用户进程可以通过回环建立连接，重复 accept、并发请求、半关闭和错误返回都由用户程序验证。真板和物理网卡未验证。

## 实现范围

- `kernel/src/net.rs` 使用 [smoltcp 0.14.0](https://github.com/smoltcp-rs/smoltcp) 的 `phy::Loopback`，许可 0BSD，最低 Rust 1.91。关闭默认特性，启用 `medium-ip`、`proto-ipv4`、`proto-ipv6`、`socket-tcp`、`socket-udp`、`alloc`。依赖见[来源记录](../references.md)。
- `bind` 保留本地端点，主动连接复用端口。调用 `listen` 后才接收 SYN。每处理一个入站包就检查监听槽，离开 LISTEN 时将原连接移入待接受队列，并立即补上新槽。队列上限按 backlog 限制在 1 到 8，满时回 RST。握手超过 20 秒仍未完成的连接会回收。
- 监听就绪在轮询和回收之后读取当前队列。已收到 FIN 的 CloseWait 连接仍可被接受，接收方能先读完数据再得到 EOF。关闭监听者仅回收监听槽与队列中尚未交付的连接。关闭时只排出站包，避免从监听维护中再次进入收包。
- `process/fd.rs` 在安装 socket 时一次性分配 inode，设备号与 socketpair 同为 7。`dup`、`fork` 和 `/proc/self/fd` 共享身份。`O_PATH` 可查看元数据，普通重开返回 `ENXIO`。
- 调度循环推进协议栈，再执行主线的等待者唤醒循环。读写等待、poll/select 和 epoll 识别 socket 唤醒源。握手中不报告 EOF 或挂断，非阻塞连接发出 SYN 后返回 `EINPROGRESS`。轮询或 I/O 一旦观察到握手完成就记住结果，调用方即使从未取过 `SO_ERROR`，后续正常关闭也能读到 EOF。
- `process/syscall.rs` 处理 socket、bind、listen、connect、accept/accept4、sendto/recvfrom、getsockname/getpeername、setsockopt/getsockopt、shutdown。IPv4 / IPv6 地址按容量截断复制，返回完整长度 16 / 28。读取前检查用户缓冲区，`MSG_DONTWAIT` 仅影响当次收发。TCP 发送缓冲区满时，阻塞式 `sendto`、`write` 和 `writev` 等待可写后重试，非阻塞操作返回 `EAGAIN`。`SHUT_RD` 保留发送方向，`SHUT_WR` 和 `SHUT_RDWR` 才发送 FIN。
- `AF_INET` 通配绑定只匹配回环接口的 IPv4 地址。IPv6 通配支持双栈，对 IPv4 对端使用映射地址。主动连接和显式 UDP 发送先核对地址族，错误返回 `EAFNOSUPPORT`。
- `SO_RCVTIMEO` 用两个 64 位整数表示秒和微秒。零值取消超时，正值按平台时钟向上取整。空队列上的阻塞 `read`、`recvfrom` 和 `accept` 到期返回 `EAGAIN`。非阻塞接收不等待。复制的 FD 共享超时设置，接受的连接继承监听者当前设置。

## 怎么验证

在仓库根目录使用固定的 [2025 比赛镜像](official-test-entry.md)，解压后 SHA-256 为 `95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8`。

```bash
make check
python3 -B scripts/net_smoke.py --image ../inputs/sdcard-rv.img
```

第二条命令独立执行下列五个 QEMU 用例。宿主用 rustc 编译用户程序，把补齐至 4 KiB 的 ELF 作为第一块 virtio-blk 设备挂载，第二块设备挂比赛盘。当前 QEMU virt 的探测顺序让比赛盘成为 `/dev/vda`，ELF 成为 `/dev/vdb`。客体在快照中把 ELF 写入已有可执行文件并启动，改动随快照丢弃。

| 用例和串口日志（`target/evidence/`） | 验收重点 |
|---|---|
| `net.rs` · `net.log` | 空队列 EAGAIN、两次 accept、关闭监听者后两个连接仍可用、未接受连接回收 |
| `net_parallel.rs` · `net-parallel.log` | 三个客户端各调用一次 connect，三条连接分别接收并回显标记字节 |
| `net_edge.rs` · `net-edge.log` | accept 前 FIN、backlog 满时阻塞与非阻塞错误、容量恢复、坏参数后重试和快速半关闭 |
| `net_abi.rs` · `net-abi.log` | IPv4/IPv6 实际端点与长度、短缓冲区、错误地址重读、源端口、零字节写、shutdown、FD 身份、epoll 边沿触发及 UDP/TCP 接收超时 |
| `net_io.rs` · `net-io.log` | 跨族拒绝、双栈应答、非阻塞建连后不读取 SO_ERROR、缓冲区满后阻塞写与延迟读取唤醒 |

每条日志记录提交、内核与输入哈希、命令和串口。脚本逐项核对标记出现次数、QEMU 返回码、`FocOS init exit=0` 与 `FOCOS_BOOT_OK`，出现 panic 则失败。宿主单测另用受控时钟与 smoltcp 测试设备验证半连接回收，用实际队列中的 Closed 项验证回收后的可读性检查。

原盘回归使用项目的 `/sbin/init` 和 `/sbin/runner`，由它们为对应 libc 准备动态解释器。单组复现时在 [QEMU 启动参数](official-test-entry.md) 中设置 `-append "focos.suites=musl focos.groups=libctest"`。再将套件换为 `glibc`，分别验证 `basic`、`libctest`、`netperf`。检查 static 与 dynamic 的 `socket` 分项、五项 netperf 的实际数值和退出状态。

## 独立分支与组合验证

本切片具备基础 UDP 收发。同端口并行 UDP 的接收分流单独维护。glibc 守护化会核对 `/dev/null` 的设备号，修订见 [#114](https://github.com/MindScrath/Focos/pull/114)。完整 iperf 组需在包含两项修订的组合提交上复测。结果须逐项核对，不能只看组脚本退出码。

回环缓冲区有固定上限，部分 socket 选项仅做兼容处理，尚未实现完整 Linux 选项和双栈策略。netperf 仍可能报告 `SO_DONTROUTE` 等可选项不支持。真板与物理网卡未验证。

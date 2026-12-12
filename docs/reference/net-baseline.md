# iperf / netperf 基线核对与首个失败点（2026-12-01）

> 这是 2026-12-01 的基线快照，记录当时还没有 socket 的状态，按当时的事实保留，不回填后来的进展。socket 接通之后的实现与结果另文记录。

对应 [Issue #24](https://github.com/MindScrath/Focos/issues/24) 的第一个切片：核对固定比赛盘里的网络组脚本与二进制，在 FOCOS 上用原盘跑一遍能跑的入口，记录首个失败点，并标出 socket 要接进现有层的具体位置。

结论先写在这里：脚本和二进制都能从镜像里原样取到，两套 libc 的 iperf3 都是静态的，netperf/netserver 是动态的。FOCOS 现在没有任何 `socket` 系统调用，所以 iperf 组 6 项、netperf 组 5 项全部 fail；过程中先撞到 `/dev/urandom` 缺失，已在本分支补上。

## 脚本来源

镜像 `pre-20250615` 的 `sdcard-rv.img`（解压后 SHA-256 `95973543…`）根目录只有 `musl/` 和 `glibc/`。四个组脚本原样提取后与本地 `work/image_dump/` 的副本逐字节相同，说明之前的副本没被改过。

| 文件 | 大小 | SHA-256 |
|---|---|---|
| `musl/iperf_testcode.sh` | 763 | `9880903b788174a1efb4c50193fc3ffdb71d37e4d486fc998bff34b5cec47ea5` |
| `glibc/iperf_testcode.sh` | 765 | `abfc1ed786c1e78092276f13b7def006cb6d06b217256a1a3711b854dd0d8fc8` |
| `musl/netperf_testcode.sh` | 757 | `f21b968600090c837d47d825ddd8e311a00c75ad7d9b6d2cf8f312d62a335b6f` |
| `glibc/netperf_testcode.sh` | 759 | `06725f6fe0ce659bcca896c131db913ba4b93155905f20d0bfcd5bffac52e4c3` |

两套 libc 的脚本除了组标记里的 libc 后缀，内容一致。下面两张表可以用一个只读脚本复现，不挂载、不写盘。脚本依赖 `ext4` 包，本次验证的环境是 Python 3.13.14 + ext4 1.4.1（`python -m pip install ext4==1.4.1`，许可与用途登记在 [`docs/references.md`](../references.md)）：

```bash
python scripts/net_inventory.py --image ../inputs/sdcard-rv.img --json ../work/net-baseline/net-inventory.json
```

## 二进制身份

| 程序 | libc | 大小 | 动态链接 | 解释器 / 依赖 |
|---|---|---|---|---|
| `iperf3` | musl | 831,544 | 静态 | 无 `PT_INTERP`，无 `DT_NEEDED` |
| `iperf3` | glibc | 1,372,080 | 静态 | 同上，和 musl 那份不是同一个构建 |
| `netperf` | musl | 232,720 | 动态 | `/lib/ld-musl-riscv64-sf.so.1`，`NEEDED libc.so` |
| `netserver` | musl | 242,568 | 动态 | 同上 |
| `netperf` | glibc | 251,288 | 动态 | `/lib/ld-linux-riscv64-lp64d.so.1`，`NEEDED libm.so.6`、`libc.so.6`、`ld-linux-riscv64-lp64d.so.1` |
| `netserver` | glibc | 261,200 | 动态 | 同上 |

`iperf3` 的完整哈希是 `8a87cda6b79966699bc68c72894288ba9aa4a5d44dc0036cfb257a4a4d73860b`（musl）和 `8c6a87b84675b0c57fa8cef83342d5d2cb151379b6ac7a12758b59a1bfa962e3`（glibc）。两份大小差 65%，静态链接的 libc 和编译选项不同，不能把一组的结果套到另一组。

## 镜像里两个容易踩的结构差异

1. **没有 `/lib`。** 镜像根目录只有 `musl/`、`glibc/`、`lost+found`。所有动态程序写的解释器路径都是 `/lib/ld-…`，在镜像里并不存在。
2. **`/musl` 里混着 glibc 构建。** `/musl/basic/*` 的 `PT_INTERP` 是 `/lib/ld-linux-riscv64-lp64d.so.1`，`/musl/lib` 里也没有 musl 的加载器，只有 `libc.so`。`/glibc/lib` 才是完整的：`ld-linux-riscv64-lp64d.so.1`、`libc.so.6`、`libm.so.6` 都在。

FOCOS 现在在 `kernel/src/process/files.rs:38` 用一个只属于当前进程的别名绕过：`/lib/ld-…-lp64d.so.1` 指到 `/glibc/lib/…`，`/lib/ld-musl-riscv64-sf.so.1` 指到 `/musl/lib/libc.so`（musl 的 `libc.so` 本身就能当加载器）。所以 musl 的 netperf 能起来，glibc 的 netperf 反而起不来，原因见下面实测。

## 命令矩阵

iperf 组，两套 libc 一样。服务端 `./iperf3 -s -p 5001 -D` 后台常驻，**脚本结束不回收**。

| 项 | 协议 | 客户端参数 | 并发 | 时长 |
|---|---|---|---|---|
| BASIC_UDP | UDP | `-u -b 1000G` | 1 | `-t 2` |
| BASIC_TCP | TCP | 无 | 1 | `-t 2` |
| PARALLEL_UDP | UDP | `-u -P 5 -b 1000G` | 5 | `-t 2` |
| PARALLEL_TCP | TCP | `-P 5` | 5 | `-t 2` |
| REVERSE_UDP | UDP | `-u -R -b 1000G` | 1（反向） | `-t 2` |
| REVERSE_TCP | TCP | `-R` | 1（反向） | `-t 2` |

判据是客户端退出码：0 打 `success`，非 0 打 `fail`。`-b 1000G` 是无上限带宽，UDP 会满速灌。

netperf 组，两套 libc 一样。服务端 `./netserver -D -L 127.0.0.1 -p 12865 &`，末尾 `kill -9 $server_pid`。

| 项 | 协议 | 附加参数 |
|---|---|---|
| UDP_STREAM | UDP 单向 | `-l 1 -- -s 16k -S 16k -m 1k -M 1k` |
| TCP_STREAM | TCP 单向 | 同上 |
| UDP_RR | UDP 往返 | 同上 + `-r 64,64 -R 1` |
| TCP_RR | TCP 往返 | 同上 + `-r 64,64 -R 1` |
| TCP_CRR | TCP 连接/请求/断开 | 同上 + `-r 64,64 -R 1` |

服务端回收依赖 `kill(2)`。FOCOS 现在没有 `kill`，脚本会打印 `sh: can't kill pid 3: Function not implemented`，服务端进程留着。

## FOCOS 实测

环境：Windows 11、Rust 1.99.0、QEMU 9.2.4（xPack）、`-m 1G -smp 1`，镜像 `inputs/sdcard-rv.img`（解压后 SHA-256 `95973543…`），`snapshot=on` 丢弃写入。内核基线 `6a08c04` 加本分支改动，ELF SHA-256 `63ab6e61c53c1187d6e27410a99e0a305378edc7a809e8464758388d20f23c17`。下面的命令可原样复跑。

```bash
MSYS_NO_PATHCONV=1 qemu-system-riscv64 -machine virt -bios default -m 1G -smp 1 \
  -nographic -no-reboot -snapshot \
  -append 'init=/musl/busybox cwd=/musl -- sh ./iperf_testcode.sh' \
  -drive file=../inputs/sdcard-rv.img,format=raw,if=none,id=root,snapshot=on \
  -device virtio-blk-device,drive=root \
  -kernel target/riscv64gc-unknown-none-elf/release/focos-kernel
```

把 `init=`/`cwd=`/脚本换成 `/glibc` 那一套就得到 glibc 的结果。串口原文在 `work/net-baseline/logs/`（不入库）。

| 组 | 第一处失败 | 组结束标记 | 结果 |
|---|---|---|---|
| iperf-musl | 客户端 connect 返回 `ENOSYS`（38） | 到达 | 6 项全 fail，退出 0 |
| iperf-glibc | 服务端 `-D` 先报 `unable to become a daemon`（`setsid` 缺失），客户端同 musl | 到达 | 6 项全 fail，退出 0 |
| netperf-musl | `getaddrinfo` 返回 `EAI_SYSTEM`，根因是 `socket` 缺失 | 到达 | 5 项全 fail，退出 0 |
| netperf-glibc | `libm.so.6: failed to map segment from shared object` | 到达 | 5 项全 fail，退出 0 |

三点值得记住：

1. **组结束标记和退出 0 都不代表跑过。** 四组都打到了 `GROUP END`，QEMU 也退出 0，实际一次网络请求都没发出去。这和 `docs/reference/official-test-entry.md` 里记的坑是同一类。
2. **glibc 的 netperf 卡在 #80。** `libm.so.6` 的映射失败就是文件型 `MAP_PRIVATE` 被拒，跟 vim/git 同一个点。**#80 合入后这一项要重跑**，否则会把“mmap 没实现”误记成“网络没实现”。
3. **`/dev/urandom` 是第一处硬阻塞，已在本分支修掉。** iperf3 客户端启动时先读它取随机标识，缺了就 `failed to open /dev/urandom` 直接退 1，连 `socket` 都走不到。

## `/dev/urandom`

`kernel/src/fs/vfs/pseudo.rs` 的 `DevFs` 可以注册一个随机源：注册了才暴露 `urandom`，没注册时目录里没有这个节点。随机源只转发真实种子初始化的 ChaCha20，**平台没给可信种子时不出现这个设备，也不拿时钟凑数**；注册了但熵池为空时读取返回 `EIO`，不会返回可预测字节。

QEMU 的 DTB 带 `/chosen/rng-seed`，所以 `process::runtime::seeded()` 为真、设备存在。实测 `ls /dev` 里出现 `urandom`，连续两次 `head -c 8 /dev/urandom | od` 输出不同。

平台不给种子时（真板还没确认），`urandom` 直接不出现在目录里，iperf3 会在启动时打印 `failed to open /dev/urandom: No such file or directory` 并退 1 —— 加设备之前就是这种情况，串口原文在 `work/net-baseline/logs/iperf-client-probe.log`。这是如实反映环境缺能力，不是内核 bug。

## socket 要接到哪

现在内核里一个 `socket` 系统调用都没有（`kernel/src/process/abi.rs` 只有 71 个调用号，没有 `socket`/`bind`/`connect`/`listen`/`accept`/`sendto`/`recvfrom`/`setsockopt`/`shutdown`）。要接的位置是这些：

| 文件:行 | 现在的内容 | 需要什么 |
|---|---|---|
| `process/fd.rs:23` | `enum Kind { Node, ReadPipe, WritePipe }`，闭合枚举 | 加 `Socket` 变体。**这是 #80/#81 也在改的文件**，改之前先和这两条对齐 |
| `process/fd.rs:61` | `poll_events` 只按管道和控制台算就绪 | socket 的 IN/OUT/HUP/ERR |
| `process/fd.rs:104` | `read_ready` 同样只覆盖节点和管道 | socket 有可读数据时返回 true |
| `process/fd.rs:114`/`131` | `read`/`write` 只处理节点和管道 | socket 收发，空时返回 `EAGAIN` |
| `process/mod.rs:151` | `Wait::external_wakeup` 只认控制台输入 | socket 等待要算作有效唤醒源，否则会打出 `FOCOS deadlock` |
| `process/mod.rs:246` | `Wait::Read` 用 `read_ready()` 判唤醒 | 加 socket 后自动生效 |
| `process/poll.rs:163` | `WaitSet::external_wakeup` 同样只认控制台 | 加 socket |
| `process/syscall.rs:676` | 读空时按 `NONBLOCK` 返回 `EAGAIN` 或阻塞 | 逻辑可复用，前提是 `read_ready`/`read` 认识 socket |

调度器的空转路径（`process/mod.rs:478` 起）在没有就绪任务时只等到下一个时钟 tick，所以 socket 的数据到达最多晚一个 tick 被看到。第一个切片够用，要更实时需要给网卡中断加唤醒。

另外 netperf 的服务端回收要 `kill(2)`，现在也没有；它和 #79 的信号是一块，不在本轮范围。

## smoltcp 选型

- 最新版 0.14.0（2026-08 前后），0.13.1、0.12.0 也在维护线上。全部 **0BSD** 许可，仓库 `https://github.com/smoltcp-rs/smoltcp`。
- 0.14/0.13 的 MSRV 是 Rust 1.91，仓库锁的是 1.99.0，够用。0.12 的 MSRV 是 1.80。
- 它有 `phy::Loopback`，回环不需要真的网卡；协议栈本身和板型无关，接 VisionFive2 时换 `phy` 实现即可。
- 本轮还没有把它加进 `Cargo.toml`，因为要先定 `fd.rs` 的接口归属。

## 未完成

- 双进程 TCP 回环实测：需要先加 `socket` 系列调用号和 `Kind::Socket`。
- UDP、并行连接（`-P 5`）、反向模式（`-R`）、两套 libc 全组结果。
- `setsid`、`kill`：前者影响 iperf 服务端 `-D`，后者影响 netperf 服务端回收。
- glibc netperf 要等 #80 合入才能越过 `libm.so.6`。

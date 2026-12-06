# FocOS

FocOS（读作 Focus）是 Rust `no_std` 操作系统。我们要在 VisionFive2 上运行常用 Linux 程序，做好 FAT32 文件访问，再研究文件缓存如何帮助有限内存下的 AI 记忆检索。

## 区域赛要交什么

- **兼容性**：2025 初赛全部测试（原 11 组及比赛冻结版本 LTP），RISC-V 的 musl/glibc 都通过。
- **可用性**：vim 编辑保存，gcc 编译并运行新程序，make 完整与增量构建；在 QEMU RISC-V 和 VisionFive2 分别演示。
- **内核与存储**：真板自有设备驱动、内存与任务、用户态；FAT32 同步后重启读回。Ext4 后端运行历史原版镜像。
- **实验**：真板 FAT32 基线与缓存对照，有原始数据和可重画的图表。

准确范围见 [REGION-001](specs/REGION-001.md)。LoongArch 双平台、当届新增兼容测试、2026 复杂负载和真实磁盘 HNSW 查询留到全国赛。新目标工期风险较高，检查点见 [路线](docs/roadmap.md)。


## 当前到哪里了

`main` 已完成 **M0 底座瘦身重构**（[PR #69](https://github.com/MindScrath/Focos/pull/69)）并接入 **官方 RISC-V 测试入口**（[PR #64](https://github.com/MindScrath/Focos/pull/64)）：

- **启动与平台**：QEMU RISC-V 启动、SBI 输出与关机、可嵌套本核中断开关（`with_local_irqs_disabled`）及 CI。2026-11-05 的首次 VisionFive2 启动证据见 [PR #16](https://github.com/MindScrath/Focos/pull/16)，它不代表自有 UART/SD 已完成。
- **内存与分页（M0）**：引入 `buddy_system_allocator`（24 MiB 内核全局堆）、`fdt`、`spin`、`bitflags`；通过 DTB 动态读取物理 RAM 与时钟基频，实现 $O(1)$ 页帧分配与简洁 Sv39 页表（2 MiB 大页加速、高地址 MMIO 映射、支持 `copy_from_user`/`copy_to_user`）。运行 `make check` 可同时验证 `128M` 与 `1G` 启动。
- **块设备与驱动**：已有统一 512 字节 `BlockDevice` trait、内存盘（[HAL-001](specs/HAL-001.md)）及 QEMU VirtIO-MMIO 块设备驱动（[PR #71](https://github.com/MindScrath/Focos/pull/71)，`drivers/virtio_blk.rs`，基于 `virtio-drivers`，支持 DTB 发现、有界超时读写与落盘验收）；VisionFive2 SD 驱动待 M3 接入（`#3`）。
- **官方测试入口与 M1 差距表（#8）**：宿主入口 [scripts/official_test.py](scripts/official_test.py) 支持无参默认 `basic` 与 `--groups`/`--suites` 多组串行执行，内核提供组间后台进程/SHM/页帧与 `/tmp`、`/dev/shm` 自动清理；已完成 12 组官方判分器核对与 [M1 原 11 组 + LTP 实测差距表](docs/reference/m1-gap-report.md)（[TEST-001](specs/TEST-001.md)）。
- **用户进程与运行时（#5 / #4 / #23 / #95，[PR #72](https://github.com/MindScrath/Focos/pull/72)、[PR #77](https://github.com/MindScrath/Focos/pull/77)、[PR #79](https://github.com/MindScrath/Focos/pull/79)、[PR #80](https://github.com/MindScrath/Focos/pull/80)、[PR #81](https://github.com/MindScrath/Focos/pull/81)、[PR #87](https://github.com/MindScrath/Focos/pull/87)、[PR #90](https://github.com/MindScrath/Focos/pull/90)、[PR #93](https://github.com/MindScrath/Focos/pull/93)、[PR #96](https://github.com/MindScrath/Focos/pull/96)、[PR #97](https://github.com/MindScrath/Focos/pull/97)、[PR #99](https://github.com/MindScrath/Focos/pull/99)）**：QEMU 单核运行磁盘中的 RISC-V ELF。已支持时钟与系统调用返回抢占、单核实时优先级调度（`SCHED_FIFO`/`SCHED_RR` `1..=99`、`10 ms` 轮转、`SCHED_RESET_ON_FORK` 与 `RLIMIT_RTPRIO`，含 57 项参考 RISC-V Linux 差分契约）、子进程创建、ELF 分段加载与 `DT_TEXTREL` 重定位、`execve` 空 `argv` 兜底、私有定址映射与 `fork` 写时复制（COW）、用户栈按需扩展（至 8 MiB）、`mremap`/`madvise(MADV_DONTNEED)`、System V 共享内存与 `memfd_create`、管道/本地 `socketpair(AF_UNIX)` 与控制台通信、用户态信号（含 `rt_sigqueueinfo` 与 `PR_SET_PDEATHSIG`）与 `ITIMER_REAL`/`ITIMER_VIRTUAL`/`ITIMER_PROF`、用户线程/TLS 与 `futex` 同步、真实进程凭据（`set*uid`/`set*gid`/`getres*id`）与非 root 文件权限校验、`O_PATH`、`prctl`/`sysinfo`/`flock`、跨进程 `fcntl(F_GETLK/F_SETLK/F_SETLKW)` 字节范围锁（含阻塞唤醒/`EINTR`/`EDEADLK`）、`fadvise64`/`sendfile`/`copy_file_range`、`waitid`/`close_range`、16 项 `RLIMIT_*` 参数读写（当前强制执行 `STACK`/`NOFILE`/`RTPRIO` 及非 root 硬限制上限保护）、`pread`/`pwrite`/`clock_nanosleep`/`mlock*`、16 KiB 静态内核环形日志 `syslog`（含 37 项参考 RISC-V Linux 差分契约），以及当前待 #95 解耦的库目录/BusyBox 路径兼容层。运行 `make process-smoke`、`scripts/syslog_diff_smoke.py`、`scripts/sched_diff_smoke.py` 与 `scripts/runtime_smoke.py` 可核对用户态回归及比赛盘 `pthread`（musl/glibc 26/26）、`libcbench`（musl/glibc 27/27）、`cyclictest`（含 400 进程 `hackbench` 全通）、`iozone`（单/4 进程全通）、`BusyBox`（musl/glibc 均 **55/55**，0 失败）、`libctest`（未修改原版 `libctest_testcode.sh` musl **215 Pass!**，仅余 `#24` 网络 `socket`）、`lmbench-musl`（18 项全通）、`UnixBench`（原盘可执行子项全通）与核心系统调用类 musl LTP 抽样。见 [CORE-001](specs/CORE-001.md) 与 [MM-004](specs/MM-004.md)。
- **文件系统与 VFS（#22 / #7 / #6，[PR #74](https://github.com/MindScrath/Focos/pull/74)、[PR #77](https://github.com/MindScrath/Focos/pull/77)、[PR #82](https://github.com/MindScrath/Focos/pull/82)、[PR #87](https://github.com/MindScrath/Focos/pull/87)、[PR #90](https://github.com/MindScrath/Focos/pull/90)、[PR #93](https://github.com/MindScrath/Focos/pull/93)、[PR #96](https://github.com/MindScrath/Focos/pull/96)）**：已接入基于 `rsext4` 的可读写 Ext4 后端（`kernel/src/fs/ext4.rs`，含磁盘 inode 属主更新）、自研 FAT32 核心（`kernel/src/fs/fat32.rs`）、稀疏内存 `TmpFs`（`kernel/src/fs/vfs/tmpfs.rs`，开机挂载 `/tmp` 与 `/dev/shm`，支持 `mount(..., "tmpfs", ...)`、`MS_RDONLY` 与内存节点属主更新）、统一 `Vfs` / `FdTable`（含 `O_PATH`、`set_mode`/`fchmod*`、`set_owner`/`init_owner`/`fchown*`、`truncate`、`renameat2(RENAME_NOREPLACE)`、`ENAMETOOLONG`）与 `/dev`（含 `/dev/vda2`、`rtc0`/`misc/rtc`、`urandom`/`random`）、`/proc` 动态视图（`mounts`/`meminfo`/`version`/`cpuinfo`/`sys/kernel/pid_max`/`passwd`/`group`/`self/{stat,status,exe,fd}`/`<pid>`，并为缺失的 `/etc/passwd`、`/etc/group` 提供回退），支持用户态 `mount`/`umount2`。进程系统调用和程序加载器共用这套接口，由 `make process-smoke` 与 2025 原版 `basic`（musl/glibc 均 32/32）验证。
- **2025 工具镜像基线（#25，[PR #84](https://github.com/MindScrath/Focos/pull/84)）**：已通过 `scripts/tool_inventory.py` 清点现场 Alpine 工具镜像并记录 `vim`/`gcc`/`make` 首个失败点（[工具基线](docs/reference/tools-baseline.md)），待基于 PR #80/#87/#90/#93 复测闭环。

M1 检查点（`basic` 双 libc 32/32 与原 11 组差距表）已收口，接下来集中推进 **M2 合规语义/网络/工具/LTP 冲刺**（去路径硬编码与语义做实 `#95`、`smoltcp` 回环网络 `#24`、`libctest`/`lmbench`/LTP 缺口 `#23` 与 `vim`/`gcc`/`make` 闭环 `#25`）及 **M3 真板与存储研究**（`#2`/`#3`/`#6`/`#9`），详见 [路线](docs/roadmap.md) 与 [任务导航](docs/backlog.md)。

历史镜像的逐组判分方法见[上手指南](docs/getting-started.md)。开发工具、真板文件闭环与性能实验仍待验收。

## 第一天怎么做

1. 按 [上手指南](docs/getting-started.md) 运行 `make check`，看到 `128M` 与 `1G` 均输出 `PASS: BOOT-001`。
2. 从 [任务导航](docs/backlog.md) 或 GitHub [Milestones](https://github.com/MindScrath/Focos/milestones) 认领一个当前里程碑（M2/M3）的 Issue。
3. 按 [AGENTS.md](AGENTS.md) 与 [协作流程](docs/collaboration.md) 直接以“代码 + 简要 PR 说明 + 实测证据”提交 PR。

| 想了解什么 | 去哪里 |
| --- | --- |
| 分层与平台扩展 | [架构与职责](docs/architecture.md) · [平台推进顺序](docs/roadmap.md#多平台怎样推进) |
| 测试版本和通过标准 | [功能验证](docs/verification.md) |
| 缓存实验与图表 | [性能实验](docs/benchmarks.md) |
| 赛规、来源与 AI 记录 | [来源](docs/references.md) · [AI 使用](docs/ai-usage.md) |

## 仓库结构

代码看 `kernel/`，规格看 `specs/`，操作入口看 `docs/`，按模块职责组织如下（仅维护顶级模块概览）：

```text
Focos/
├── README.md                          # 项目首页与模块导航
├── AGENTS.md                          # 冲刺期开发、依赖复用与协作约定
├── Makefile                           # 构建、检查、QEMU 冒烟与官方测试入口
├── Cargo.toml / Cargo.lock            # Rust 工作区与依赖锁定
├── rust-toolchain.toml                # 固定 Rust 版本、组件与目标
├── kernel/                            # Rust no_std 内核
│   ├── Cargo.toml / build.rs          # 内核构建与平台配置
│   └── src/                           # arch / platform / drivers / mm / block / fs / hal / sched / process（用户进程、管道与 I/O 等待）
├── scripts/                           # 官方测试入口（official_test.py）、QEMU 冒烟与构建检查脚本
├── specs/                             # 用户进程 CORE-001、测试入口 TEST-001 与区域赛范围 REGION-001 等
├── tests/                             # 往届测例清单、固定来源与用户态验收程序（含 ELF 测试解释器）
└── docs/                              # 上手指南、架构设计、路线、实验与参考资料
```

固定约定：Rust 内核；FAT32 基础与缓存研究；硬件差异按架构、板级、驱动分层，通过统一接口提供给公共内核；公有 upstream + 成员 fork + PR；保持 `main` 可构建。GitHub 不能替代赛方 GitLab 提交；个人资料与凭据不入库。

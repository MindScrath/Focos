# 第一天：运行 → 认领 → 提交

先通过开发机测试和 QEMU 128M / 1G 启动检查，再认领一个当前里程碑任务直接推进。

## 1. 准备环境

需要 Linux、Git、rustup、make、sed、Python 3.11 或更新版本、QEMU RISC-V 和 e2fsprogs（用 `mke2fs` 创建临时测试盘）。开发机测试还需要本机 C 链接工具（`cc`）。Ubuntu / Debian 安装示例：

```sh
sudo apt update
sudo apt install -y git build-essential binutils sed python3 qemu-system-misc e2fsprogs
```

按 [rustup 官方说明](https://www.rust-lang.org/tools/install) 安装 Rust 管理器。仓库的 `rust-toolchain.toml` 固定工具链；首次运行会自动下载。Fedora 使用对应系统包；WSL2 可用于 QEMU 开发，板卡连接需另配。

## 2. 获取并运行

在 [团队仓库](https://github.com/MindScrath/Focos) 点击 Fork，再将下方用户名和 fork 名改成自己的：

```sh
git clone https://github.com/YOUR_GITHUB_LOGIN/Focos.git
cd Focos
git remote add upstream https://github.com/MindScrath/Focos.git
git fetch upstream
git switch -c feat/5-trap-syscall upstream/main
make check
```

`origin` 是个人 fork，`upstream` 是团队仓库。分支名中的编号换成认领的 Issue 编号。

`make check` 会依次执行格式检查、Clippy、Rust/Python 单元测试、RISC-V 裸机编译和 QEMU 实测。终端分别报告 `BOOT-001`（128M/1G 启动）、`IO-001`（虚拟块设备读写落盘）及 `CORE-001`（用户进程）。完整命令和串口在 `target/evidence/`。

| 命令 | 用途 |
| --- | --- |
| `make build` | 编译 `riscv64gc-unknown-none-elf` release 内核 |
| `make fmt` / `make lint` | 格式检查与 riscv64 / host Clippy（`-D warnings`） |
| `make test` | 运行 Rust 开发机单测与 `scripts/test_*.py` |
| `make smoke` | 在 QEMU `128M`/`1G` 下运行启动冒烟，并验收 VirtIO-MMIO 块设备读写落盘（[scripts/smoke.py](../scripts/smoke.py)） |
| `make process-smoke` | 在临时 Ext4 盘实测中断、进程、管道、ELF、目录改名和共享文件映射。卸载后用 `e2fsck -fn` 检查磁盘，并用 `debugfs` 读回映射写入的字节和用户指定的文件时间。串口见 `target/evidence/process-*.log` |
| `make check` | 一次执行 `fmt`、`lint`、`test`、`smoke` 与 `process-smoke` |

运行官方 2025 测试镜像入口见 [scripts/official_test.py](../scripts/official_test.py)、[官方入口核查记录](reference/official-test-entry.md) 与 [M1 原 11 组差距表](reference/m1-gap-report.md)（支持 `--suites` 与 `--groups all|<组列表>` 串行运行并在组间自动回收后台进程、SHM、页帧及 `/tmp`、`/dev/shm`）。

已有固定版本的 `sdcard-rv.img` 时，可在 `make build` 后运行 `python3 scripts/process_smoke.py --image /path/to/sdcard-rv.img`。脚本核对镜像 SHA-256，每次 QEMU 启动使用独立的可写快照，退出后丢弃改动。它分别让 musl/glibc 的 BusyBox 执行并核对真实 shell 管道，再显式用 `sh ./run-all.sh` 读取镜像中的 basic 脚本。完整串口见 `target/evidence/basic-process-{musl,glibc}.log`。未指定启动程序时，内核优先运行 `/init`；比赛盘上运行两个原版 `basic_testcode.sh`。

要取得 basic、BusyBox、Lua 的逐项成绩，在同一命令后加 `--groups basic busybox lua --judge-dir /path/to/autotest-for-oskernel/kernel/judge`。BusyBox 和 Lua 运行原盘的 `*_testcode.sh`。脚本核对判分器 SHA-256，将六份 JSON 写入 `target/evidence/<组名>-<libc>-judge.json`，同时显示完整通过的用例数和断言数。管道回归核对 `while read` 依次输出 `one`、`two`。Lua 另行检查原版 `file_io.lua` 的返回值，写文件后关闭并重新打开，比对读回的字节。两份串口保存在 `target/evidence/lua-io-{musl,glibc}.log`。[固定版官方判分器](https://github.com/oscomp/autotest-for-oskernel/tree/d1bb3a3c4b27274e196a2648518525c1a304e339/kernel/judge)

`pre-20250615` 比赛盘内，两份 `basic/run-all.sh` 的权限都是 `0644`。原版外层脚本直接 `./run-all.sh` 会因无执行权限收到 `-EACCES`，默认入口在检测到 `0644` 时改用 `busybox sh ./run-all.sh` 读取执行并保留标准组标记（不放宽 `execve` 权限校验）。可用 `debugfs -R 'stat /musl/basic/run-all.sh' sdcard-rv.img` 查看原盘权限。

用户文件描述符和 ELF 加载器共用虚拟文件系统（VFS）。普通文件支持读写、目录枚举、元数据查询、同步和共享映射。当前根卷为 Ext4，`/dev` 和 `/proc` 在启动时挂载；`/dev/vda2`（独立 VirtIO 盘/MBR 分区或稀疏 FAT32 卷）支持用户态 `mount`/`umount2` 挂载 `vfat`。

| 遇到问题 | 先检查 |
| --- | --- |
| 找不到 QEMU | `qemu-system-riscv64 --version` |
| Rust 下载失败 | 网络与 rustup 安装 |
| 格式不对 | `cargo fmt --all` 后查看 diff |
| Clippy 报错 | 按 `make lint` 输出修复后复跑 |
| 开发机测试找不到链接器 | 运行 `cc --version`，缺失时安装 `build-essential` |
| 启动超时 | 查看 `target/evidence/boot-qemu-rv-*.log` 中的完整命令与串口输出 |

## 当前 QEMU 平台运行配置

| 项目 | 实际配置及来源 |
| --- | --- |
| 工具链与目标 | [rust-toolchain.toml](../rust-toolchain.toml)：Rust 1.99.0，`riscv64gc-unknown-none-elf` |
| 板型与加载布局 | `qemu_riscv64`；[linker.ld](../kernel/src/platform/qemu_riscv64/linker.ld)，加载地址 `0x80200000` |
| 机器与内存 | `-machine virt -smp 1`；通过 `fdt` 从 DTB 动态读取 RAM，默认同时验证 `-m 128M` 与 `-m 1G` |
| 固件与控制台 | `-bios default -nographic -no-reboot`，内核经 SBI 输出 |
| 内存底座 | 16 MiB `buddy_system_allocator` 堆 + O(1) 页帧分配器 + Sv39 页表（2 MiB 大页恒等映射 RAM，高地址映射 MMIO） |

## 3. 提交 PR

1. 从 [任务导航](backlog.md) 或 [Milestones](https://github.com/MindScrath/Focos/milestones) 认领一个 Issue。
2. 直接实现功能与必要验证（以真实 QEMU 测例/冒烟为主，纯算法保留轻量单测），无需先开纯 SPEC PR。
3. 运行 `make check` 及对应功能实测，提交并推送到个人 fork：

```sh
git commit -m "feat: implement riscv64 trap and timer entry"
git push -u origin HEAD
```

PR 目标选 `MindScrath/Focos:main`，按模板写清改动、实测命令与限制；完整协作说明见 [协作流程](collaboration.md)。

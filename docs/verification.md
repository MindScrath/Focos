# 怎样证明功能可用

**原 11 组与比赛 LTP 尚未全套通过。** 已完成 M1 原 11 组 + LTP 双 libc 基线扫描、12 组官方判分器（`d1bb3a3c`）核对与多组串行/组间清理入口（基线详表见 [M1 实测差距表](reference/m1-gap-report.md) 与 [官方测试接入记录](reference/official-test-entry.md#12-组官方判分器核对d1bb3a3c)）。随着 [PR #85](https://github.com/MindScrath/Focos/pull/85)（`aa2f94c`）、[PR #86](https://github.com/MindScrath/Focos/pull/86)（`ca6c626`）、[PR #90](https://github.com/MindScrath/Focos/pull/90)（`0cc2ea1`）、[PR #93](https://github.com/MindScrath/Focos/pull/93)（`42dd032`）、[PR #96](https://github.com/MindScrath/Focos/pull/96)（`62c275f`）、[PR #97](https://github.com/MindScrath/Focos/pull/97)（`2d502a7`）、[PR #99](https://github.com/MindScrath/Focos/pull/99)（`d7d729e`）、[PR #100](https://github.com/MindScrath/Focos/pull/100)（`0b757f5`）、[PR #101](https://github.com/MindScrath/Focos/pull/101)（`651d188`）、[PR #102](https://github.com/MindScrath/Focos/pull/102)（`7a86aff`）、[PR #104](https://github.com/MindScrath/Focos/pull/104)（`96be896`）、[PR #105](https://github.com/MindScrath/Focos/pull/105)（`b6cc4e4`）、[PR #109](https://github.com/MindScrath/Focos/pull/109)（`568b8b7`）、[PR #111](https://github.com/MindScrath/Focos/pull/111)（`e86fd20`）、[PR #112](https://github.com/MindScrath/Focos/pull/112)（`5a2085b`）、[PR #114](https://github.com/MindScrath/Focos/pull/114)（`c1fe8d9`）、[PR #115](https://github.com/MindScrath/Focos/pull/115)（`c9bcbde`）、[PR #117](https://github.com/MindScrath/Focos/pull/117)（`a0e3ae2`）、[PR #120](https://github.com/MindScrath/Focos/pull/120)（`0b4c8a4`）、[PR #121](https://github.com/MindScrath/Focos/pull/121)（`3cbabad`）、[PR #123](https://github.com/MindScrath/Focos/pull/123)（`5792dd6`）、[PR #125](https://github.com/MindScrath/Focos/pull/125)（`6ff9744`）、[PR #128](https://github.com/MindScrath/Focos/pull/128)（`65d68c7`）、[PR #129](https://github.com/MindScrath/Focos/pull/129)（`a04350a`）、[PR #132](https://github.com/MindScrath/Focos/pull/132)（`4b0e2cc`）、[PR #133](https://github.com/MindScrath/Focos/pull/133)（`64b5d5d`）、[PR #135](https://github.com/MindScrath/Focos/pull/135)（`ecbfb34`）、[PR #138](https://github.com/MindScrath/Focos/pull/138)（`d5ac2b9`）、[PR #142](https://github.com/MindScrath/Focos/pull/142)（`2e8adff`）、[PR #141](https://github.com/MindScrath/Focos/pull/141)（`07c3a02`）、[PR #144](https://github.com/MindScrath/Focos/pull/144)（`9ead85f`）、[PR #140](https://github.com/MindScrath/Focos/pull/140)（`ff8bcbf`）、[PR #136](https://github.com/MindScrath/Focos/pull/136)（`51032d6`）与 [PR #145](https://github.com/MindScrath/Focos/pull/145)（`85707a6`）合入，当前在 QEMU 1G 上已完成内核比赛路径硬编码清零并切换至静态 `/sbin/init` + `/sbin/runner` 用户态 `MountNamespace` 隔离装配，跑通 2025 原版镜像 `basic`（musl/glibc 均 32/32）、`Lua`（9/9）、`libcbench`（27/27）、`cyclictest`（musl/glibc 均 **5/5**，含 400 进程 `hackbench` 与组间后台任务回收）、`iozone`（20/20 吞吐指标）、`BusyBox`（原生 `busybox_cmd.txt` 55/55 `success`，0 失败）、`libctest`（未修改原版 `libctest_testcode.sh` musl **217/217** 全通；glibc **179/217 零超时**，静态与动态 `socket` 均已通过）、`netperf`（musl/glibc 均 **5/5**，见 [回环记录](reference/tcp-loopback.md)）、`iperf`（musl/glibc 均 **6/6**，含 `-P 5` 并行 TCP/UDP 与反向传输）、`UnixBench`（原盘可执行子项全通）、`lmbench-musl`（18 项全通），建立 `syslog` 37 项、单核实时调度 `sched` 57 项、`MountNamespace`/`MS_BIND` 39 项、凭据/执行/VFS DAC 64 项与 VMA `mlock*`/精确 `RLIMIT_*` 54 项（累计 251 项）同二进制参考 RISC-V Linux 差分契约（`scripts/syslog_diff_smoke.py`、`scripts/sched_diff_smoke.py`、`scripts/mountns_diff_smoke.py`、`scripts/creds_dac_diff_smoke.py`、`scripts/mlock_rlimit_diff_smoke.py`），打通 musl/glibc 动态 LTP 入口并完成 `main` `a04350a` 上 2025 冻结比赛盘双 libc 比赛 LTP 全量扫描（`musl` 2,820 项 **807 PASS / 441 TCONF**，`glibc` 2,840 项 **829 PASS / 432 TCONF**，合计 5,660 项 **0 真实内核 panic**；PR #128/#129 44 项核心目标集双 libc 均 **40/44 PASS** + `clone303` 预期 TCONF；PR #135 9 项信号/能力/边界定向集双 libc 均 **9/9 PASS**，合计 +18 PASS；PR #138 10 项 `pidfd`/`pagemap`/`MAP_GROWSDOWN` 定向集双 libc 均 **10/10 PASS**，合计 +20 PASS；PR #142 13 项命名空间定向集双 libc 均 **12/13 PASS**，合计 +24 PASS；PR #141 解除 `/tmp` 8 MiB 堆上限使 `tst_device` 6 项 `ENOSPC` 推进至预期 `TCONF`；PR #144 带 `KCONFIG_PATH` 的 `userns02`/`03`/`05`/`07` 双 libc 均 **4/6 PASS**，合计 +8 PASS；PR #140 14 项 `inotify*` 定向集双 libc 均 **9/14 PASS**，合计 +18 PASS；PR #145 打通 `cgroup v2` 统一层级挂载、`pids`/`memory`/`cpu` 控制器记账与 LTP `tst_cgroup` 自动挂载建组，113 项 Rust 单测 + `check_cgroupfs` QEMU 回归通过）及 QEMU FAT32 7 轮块缓存对照与容量消融流水线（`scripts/fat32_cache_bench.py`，见 [性能实验](benchmarks.md)）；剩余缺口集中在 `libctest-glibc` 测例差异或镜像缺 locale/`libgcc_s.so.1` 项与比赛 LTP 剩余未支持子系统/系统调用（`#23`，在途 [PR #139](https://github.com/MindScrath/Focos/pull/139)、[PR #143](https://github.com/MindScrath/Focos/pull/143)）；同时已完成 2025 现场工具镜像清点、QEMU 双盘串口逐键 `Vim`、`GCC` 正反例与 `make` 全量/增量/清理/重建复测记录，串口终端行规程/`termios`·`ioctl` 与 `BusyBox` `tty`/`stty -a`/`vi` 成批串口输入验证，以及 TCP 串口下 Alpine 工具盘完整 `Vim` 成批输入保存重开/`stty -a` 快照恢复与 `make` 增量闭环自动化复测（`scripts/vim_tcp_probe.py`，见 [工具基线](reference/tools-baseline.md)，复跑与判分方法见[上手指南](getting-started.md)）。比赛 LTP 全量与 VisionFive2 真板工具/文件闭环及缓存复测仍待验收。

## 本次选哪套

区域赛主线为 `pre-2025` 的全部测试（原 11 组及比赛 LTP），RISC-V 的 musl/glibc 都纳入。`pre-2024` 32 个 basic 程序只用于早期定位，不再是区域赛交付上限。

| 内容 | 入口 |
| --- | --- |
| 交付范围与平台 | [REGION-001](../specs/REGION-001.md) |
| 测试组与来源参考 | [regional-plan.json](../tests/regional-plan.json) |
| 历史分支固定提交 | [sources.lock.json](../tests/sources.lock.json) |
| 起步用 basic 清单 | [catalog.json](../tests/catalog.json) |
| 版本选择、工具来源和已知坑 | [测例审计](reference/test-audit.md) |

## 接入顺序

1. **核实官方流程。** 对照比赛版本确认测试源码、镜像、脚本、运行环境及官方判分方式，BusyBox 版本差异已由 [#48](https://github.com/MindScrath/Focos/issues/48) 核实。
2. **提供运行入口。** 在仓库根目录执行 `python3 scripts/official_test.py --image /绝对路径/sdcard-rv.img --out target/official/run-001`（默认运行 `basic`，可加 `--groups all` 或指定组名串行执行多组并自动执行内核组间清理），选择新的输出目录。串口原文见 `serial.log`，运行条件及结束原因见 `run.json`。依赖、12 组官方判分器核对与镜像下载见[运行说明](reference/official-test-entry.md#在仓库运行)。
3. **验证内核兼容。** 在 FocOS 上运行规定范围的原版测试，musl/glibc 分开记录。沿用对应版本的官方判分工具；没有工具时按官方标准核对，不自行生成通过率。参考 Linux 仅用于检查环境和运行方式。
4. **接工具演示。** 2025 原版 vim/gcc，加已锁定来源的 make（镜像清点与基线见[工具基线](reference/tools-baseline.md)）；编辑、构建、执行并检查磁盘副作用。版本输出只是加载检查。

全部纳入的比赛测试通过才完成区域赛测试目标；脚本结束或退出 0 不代表全套通过。旧分母、槽位、PROFILE/CRITERIA 和自研判分要求已停用，见 [TEST-001](../specs/TEST-001.md)。

## 每次留下什么

保存内核版本、测试与工具版本、镜像身份、环境、完整命令、原始输出和进程退出情况。若运行官方判分工具，同时保存其版本、命令与原始报告；不修改输出来适配旧解析器，不用后来的成功覆盖失败记录。

QEMU、VF2、LoongArch 分开报告；原版 Ext4 镜像与适配镜像分开报告。改 argv、打包或脚本须留补丁，不能改被测语义。写入和工具构建同时核对文件内容与新产物。

额外自测覆盖坏指针、OOM、异常隔离、簇链环、跨簇写、失败同步及资源释放。官方测试只证明它实际覆盖的行为。

# M1 检查点：2025 原 11 组与 LTP 实测差距表

本报告记录 FocOS 在 M1 收口阶段对 2025 初赛固定镜像原 11 组与比赛 LTP（RISC-V `musl` / `glibc` 双套）的实测基线、官方判分器核对结果、首失败点与模块归属，用于对齐 [Issue #8](https://github.com/MindScrath/Focos/issues/8) 与 [路线](../roadmap.md#检查点与风险控制) 的 12/06 检查点要求。

## 1. 测试基线与环境

| 项目 | 实际取值 |
| --- | --- |
| 基线提交 | `c26bd0a`（PR `#89` 合入后的 `main`）；多组串行与组间清理验证基于 `feat/8-official-test-groups` |
| QEMU 与固件 | `QEMU emulator version 11.1.3 (qemu-11.1.3-1.fc45)`，OpenSBI v1.8.1（`-bios /usr/share/qemu/opensbi-riscv64-generic-fw_dynamic.bin`） |
| 虚拟机配置 | `-machine virt -m 1G -smp 1 -no-reboot -rtc base=utc`，VirtIO-MMIO 块设备（临时写层保护基础镜像）+ `virtio-net-device`（`-netdev user`） |
| 比赛镜像 | `pre-20250615/sdcard-rv.img`，SHA-256：`95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8` |
| 官方判分器 | `oscomp/autotest-for-oskernel@d1bb3a3c4b27274e196a2648518525c1a304e339` 的 `kernel/judge/judge_<组名>-<libc>.py`（共 22 份脚本，`unixbench` 无对应 judge） |

> 本表严格区分**未修改原盘脚本结果**与**单项诊断探针结果**，不自行合成总通过率，也不把环境/上游判分差异隐藏为通过。

## 2. 原 11 组 + LTP 实测差距总表

| # | 测试组 | `musl`（原脚本） | `glibc`（原脚本） | 官方 judge (`d1bb3a3c`) 口径 | 首失败点 / 差距原因与责任 Issue |
| --- | --- | --- | --- | --- | --- |
| 1 | `basic` | **32/32**（102/102 断言，2.7s） | **32/32**（102/102 断言，2.6s） | `judge_basic`：32 用例 / 102 断言 | **已全通**（内核默认入口检测到 `0644` 的 `basic/run-all.sh` 时改用 `busybox sh` 读取执行，不放宽 `execve` 权限校验） |
| 2 | `busybox` | 脚本 53/55，判分 **52/55**（8.4s） | 脚本 53/55，判分 **52/55**（9.2s） | `judge_busybox`：55 键 | 缺 `/bin/ls`（`which ls` fail，`#23`）、缺 `/dev/misc/rtc`（`hwclock` fail）；`kill 10` 为上游 judge 与镜像 `kill $!` 已知版本差异（[#48](https://github.com/MindScrath/Focos/issues/48)） |
| 3 | `lua` | **9/9**（1.5s） | **9/9**（2.0s） | `judge_lua`：9 用例 | **已全通** |
| 4 | `libcbench` | **27/27**（4.9s） | **27/27**（12.1s） | `judge_libcbench`：27 项耗时指标 | **已全通** |
| 5 | `cyclictest` | **4/4**（15.8s，含 `kill hackbench: success`） | **4/4**（15.9s，含 `kill hackbench: success`） | `judge_cyclictest`：4 项延迟指标 + hackbench 回收 | **已全通**（注意脚本退出后仍可能残留正在退出的 `hackbench` 子进程，由内核组间清理回收） |
| 6 | `iozone` | **20/20**（122.6s） | **20/20**（121.8s） | `judge_iozone`：7 组 4 进程共 20 项吞吐指标 | **已全通**（单进程 `-a -r 1k -s 4m` 与全部 7 组 4 进程吞吐测试均正常完成） |
| 7 | `unixbench` | **24/27** 正向指标（428.2s） | **24/27** 正向指标（432.5s） | 无官方 judge，按 27 项正向指标核对 | 缺 `SHELL1`/`SHELL8`/`SHELL16`（原盘 `multi.sh`/`tst.sh` 无 `+x` 权限且缺 `sort.src`，属固定镜像自身打包问题；其余 24 项全部正向无错） |
| 8 | `libctest` | 原脚本 **0/220**（0.3s）；见下方探针 | 原脚本 **0/220**（0.4s）；见下方探针 | `judge_libctest`：220 键（109 static + 111 dynamic） | 原脚本直接执行无 `#!` 的 `./run-static.sh` / `./run-dynamic.sh` 报 `not found`（`#23`）；另有 `socket` 缺 `#24`，`glibc` 另有 18+ 项失败（`#23`）；且 judge 基线多出 3 个镜像脚本不存在的条目（见第 3 节） |
| 9 | `lmbench` | 300s 超时，产出 **8/36** | 300s 超时，产出 **7/36** | `judge_lmbench`：36 项延迟/带宽/上下文切换指标 | `lat_sig` 校准极慢/超时（`musl` 止于 `Signal handler installation`，`glibc` 止于 `Select on 100 fd's`）；单项探针确认 `lat_fs` 全返回 `-1`、`cp hello /tmp` 缺 `/bin/cp`（`#23`） |
| 10 | `iperf` | **0/6**（0.6s，脚本退出 0） | **0/6**（0.8s，脚本退出 0） | `judge_iperf`：6 项接收端吞吐 | 首失败点：`failed to open /dev/urandom: No such file or directory`，且缺 socket / `127.0.0.1` 回环协议栈（[#24](https://github.com/MindScrath/Focos/issues/24)） |
| 11 | `netperf` | **0/5**（0.8s，脚本退出 0） | **0/5**（1.1s，脚本退出 0） | `judge_netperf`：5 项吞吐/事务率 | 首失败点：`getaddrinfo returned -11 System error` / `Unable to start netserver`（[#24](https://github.com/MindScrath/Focos/issues/24)） |
| 12 | `ltp`（入口探针） | 90s 超时，**0** 通过 | 20.7s 触发 `FocOS deadlock` panic（`errno 35`） | `judge_ltp`：按 `RUN LTP CASE` / `Summary:` / `FAIL LTP CASE : <rc>` 计分 | 缺 `/bin/basename`、`/bin/bash`、`musl` 动态链接器路径与 `fchmod`/`fchmodat`（`ENOSYS 38`），部分 `glibc` 用例触发调度死锁（`#23`） |

## 3. 单项诊断探针与上游判分差异（不替代原脚本结果）

### 3.1 `libctest` 显式 `busybox sh` 探针

仅在诊断探针中改以 `./busybox sh ./run-static.sh; ./busybox sh ./run-dynamic.sh` 绕过无 `#!` 子脚本触发的 `not found`（不修改镜像文件），将输出标准化换行（`\r\n` → `\n`）后送入官方 `judge_libctest-{musl,glibc}.py`：

- **`musl`**：`static` **106/107** 实际用例通过（judge 计 **106/109**，实际失败仅 `socket`），`dynamic` **109/110** 实际用例通过（judge 计 **109/111**，实际失败仅 `socket`），合计 judge **215/220**。
- **`glibc`**：`static` judge **88/109**、`dynamic` judge **89/111**，合计 judge **177/220**（除 `socket` 与 3 项脚本缺失键外，还失败于 `clocale_mbfuncs`、`fnmatch`、`fscanf`、`fwscanf`、`mbc`、`pthread_cancel_points`、`pthread_cancel`、`sscanf`、`strftime`、`strtol`、`swprintf`、`wcstol`、`daemon_failure` 等）。
- **上游镜像与判分器核对发现**：
  1. `pre-20250615` 镜像中 `run-static.sh` 实际仅 107 行、`run-dynamic.sh` 仅 110 行，不包含 `judge_libctest` 基线里的 `static crypt`、`static pleval`、`dynamic crypt` 3 项；
  2. `judge_libctest-*.py` 用 `output.split("\n")` 精确比对 `line == "Pass!"`，直接喂入带 `\r\n` 的 QEMU 原始串口会全部判 0，复核时需以通用换行模式读取（Python `text=True` 或去除行尾 `\r`）。

### 3.2 `lmbench` 单项探针

- 已产出正向指标：`lat_syscall`（null/read/write/stat/fstat/open）、`lat_select`、`lat_sig install`（musl）、`lmdd`（`5201 KB/sec`）、`lat_pagefault`（`13.7031 microseconds`）、`bw_file_rd io_only`（`0.524288 25.50`）。
- 已知阻塞：`lat_sig` 系列校准在 QEMU TCG 下耗时过长导致整组 300s 超时；`lat_fs /var/tmp` 全部输出 `-1`；`cp hello /tmp` 缺 `/bin/cp` 且原盘 `hello` 含制盘机绝对路径。

## 4. 多组串行执行与组间清理实测

在 `feat/8-official-test-groups` 上通过内核参数 `focos.suites=musl,glibc focos.groups=basic,busybox,lua,libcbench,cyclictest,iperf,netperf` 进行单次 QEMU 1G 启动连续跑 14 组（含正常通过组与网络失败组）：

- 全程 **69.25s** 串行完成 14 组，内核输出 `FocOS groups summary: ran=14 ok=14 failed=0` 并正常关机（`FOCOS_BOOT_OK`，退出码 0）。
- `musl/cyclictest` 退出后内核自动强杀并回收 **199 个**残留 `hackbench` 后台任务（`FocOS cleanup: reaped 199 background tasks`），`glibc/cyclictest` 后回收 **1 个**残留任务，每组均通过页帧零泄漏检查并重建全新 `/tmp` 与 `/dev/shm` `TmpFs` 实例。
- `make check` 中的 `process-smoke` 新增 `inter-group cleanup` 回归测试，端到端验证了跨组遗留后台进程、SysV SHM 映射与 `/tmp`、`/dev/shm` 文件的自动回收与隔离。

## 5. 复跑命令

在仓库根目录执行（默认无参仅运行 `basic`，加 `--groups` 可指定子集或 `all`）：

```bash
# 官方无参默认入口（当前默认运行 musl/glibc basic）
python3 scripts/official_test.py --image /绝对路径/sdcard-rv.img --out target/official/run-basic

# 单次 QEMU 串行运行指定多组（含组间清理）
python3 scripts/official_test.py --image /绝对路径/sdcard-rv.img \
  --out target/official/run-multi \
  --suites musl glibc \
  --groups basic busybox lua libcbench cyclictest iozone

# 单次 QEMU 串行扫描全部 12 组（含 LTP）
python3 scripts/official_test.py --image /绝对路径/sdcard-rv.img \
  --out target/official/run-all --groups all --timeout 3600
```

所有 12 组官方判分器（`d1bb3a3c`）的 SHA-256 与核对方法见 [官方测试接入记录](official-test-entry.md#12-组官方判分器核对d1bb3a3c)。

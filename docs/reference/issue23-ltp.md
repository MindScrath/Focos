# #23 冻结盘 LTP 回归

基线为 [9326752](https://github.com/MindScrath/Focos/commit/932675230fc5428826ea9775632b762bb27a0847)。原主线记录中 musl 与 glibc 分别有 894、924 项返回 0。并发和时序会影响结果，增量不等同于新增接口的收益。本次使用 QEMU 8.2.2、RISC-V `virt` 单核、1 GiB RAM、磁盘快照。扫描内核 SHA-256 为 `889de5ce0a6640fcf49708f793c123408ffdf73ea79c1d401ac254d04ab61169`，原始比赛盘为 `95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8`。VisionFive2 未运行。

## 结果怎样读

扫描 `ltp/testcases/bin`，包括需要参数或外部环境的辅助程序。每批 50 个目录项共用一个快照，异常退出或超时后从下一项重新启动。每套 6 个并发实例，两套同时运行。单项最长 20 秒，连续 10 秒无输出即终止。按镜像文件名逐一核对覆盖，排除 `datafiles`、`ftrace_stress` 两个目录。退出码为 0 只表示程序正常返回，不代表官方 LTP 判分。

| libc | 文件 | 返回 0 | 返回 32 | 其他非零 | 126/127 | 超时 | 无唤醒源 | init 非零退出 | 其他 panic / 无结果 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| musl | 2820 | 901 | 513 | 1260 | 76 | 58 | 3 | 9 | 0 |
| glibc | 2840 | 933 | 509 | 1250 | 76 | 56 | 6 | 10 | 0 |

启动入口对无唤醒源（errno 35）和 init 非零退出也会打印 `FOCOS_PANIC`。串口中两套分别出现 12 和 16 次，按上表单列，未把它们算进通过数。若退出码紧接在无换行输出后，仍按实际退出码统计。

## 定向复核

首轮扫描发现 `proc01` 读取 5 种命名空间句柄时收到 `ENOENT`。将零长度句柄读改为返回 EOF 后，重跑上表全部文件，两个 `proc01` 都通过。`make check` 通过 114 项 Rust 测试、91 项 Python 测试、启动、进程与差分冒烟。

- 两套各 14 项逐项启动，均返回 0。覆盖 `proc01`、`cgroup_core01..03`、`setns01..02`、`pidns13/30/31`、`mq_open01`、`mq_notify02`、`mq_timedsend01`、`mq_timedreceive01`、`mq_unlink01`。
- 旧主线 glibc 的 `ftest04/06`、`genfabs`、`genfmod`、`genldexp`、`genpow`、`nanosleep01`、`pwritev201_64`、`semctl07`、`syscall01` 在原内核复测均返回 0。
- 相对主线有 11 项 musl、13 项 glibc 从通过变为未通过。每项独立启动 QEMU，3 个实例并行复测 22/24 返回 0。余下 glibc `epoll_wait02`、`clock_nanosleep02` 在原主线上同样报休眠过长，最终内核单实例串行复测两项均返回 0。计时仍受负载影响，上表未用复测结果覆盖。
- 本轮官方入口独立构建（内核 SHA-256 `7289471ec5264db6707f24df813a1108eb8fd82b6b0e7f4a5b114002a7f7b1aa`）， `basic busybox lua` 两套共 6 组正常结束。两套各自 basic 为 32/32（102/102 断言），Lua 为 9/9。BusyBox 各输出 55 条成功，固定判分器为 54/55，唯一未命中项为 [`kill 10` 与镜像 `kill $!` 的差异](official-test-entry.md)。未修改脚本或判分器。WSL 使用带 user 网络后端的 QEMU 和本机 QEMU 安装目录中的 OpenSBI 固件。
- 保留限制见 [CORE-001](../../specs/CORE-001.md)。`mq_notify01/03` 需要线程回调，5 个 PID 空间用例依赖内核配置文件。未补造配置或跳过这些用例。

## 复跑

先按[官方入口说明](official-test-entry.md)准备原始镜像。以下命令在 Linux 仓库根目录运行，输出目录须为新目录。保留每批原始串口、JSON、内核和镜像摘要。单独核验使用 `--verify-only`。

```sh
make check
out=target/issue23-scan
python3 scripts/ltp_scan.py musl "$out" --jobs 6 &
musl_pid=$!
python3 scripts/ltp_scan.py glibc "$out" --jobs 6
wait "$musl_pid"
for suite in musl glibc; do
    python3 scripts/ltp_scan.py "$suite" "$out" --verify-only
done
python3 scripts/official_test.py --image target/official-images/sdcard-rv.img \
    --out target/issue23-official --groups basic busybox lua --suites musl glibc
```

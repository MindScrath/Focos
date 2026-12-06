# CORE-001 单核用户进程、文件与管道

在 QEMU 上启动磁盘内的用户程序。父进程可以创建子进程、执行新程序，通过管道读取输出并等待退出。关联 [Issue #5](https://github.com/MindScrath/Focos/issues/5)。

## 行为约定

- 架构层负责保存用户整数寄存器、浮点寄存器、浮点控制状态和线程指针。异常入口向公共内核交付系统调用、时钟或用户故障。调用者进入用户态前须独占当前硬件线程、持有用户页表并关闭本核中断。
- 公共内核按优先级运行就绪任务，等待管道和子进程时阻塞。非法指令或访问受保护的页会结束出错任务，父进程可读取终止信号。未知系统调用返回 `-ENOSYS`，无效用户地址返回 `-EFAULT`。
- `fork` 复制描述符表。父子共享私有页直到其中一方写入，内核向用户缓冲区写回也会分离该页。继承的描述符共享文件位置。`execve` 成功后替换地址空间、关闭标记为 `FD_CLOEXEC` 的描述符。参数与环境变量按原始字节传给新程序，可以包含非 UTF-8 字节。错误架构 ELF 返回 `-ENOEXEC`，原程序和描述符仍可用。
- 程序和用户文件共用 VFS。普通文件可创建、读写（含 `pread64`/`pwrite64`/`preadv`/`pwritev`）、同步和删除。`statfs` 报告挂载卷的块和 inode 计数，可用空间扣除 Ext4 保留块。`utimensat` 可更新或保留访问与修改时间（整秒精度）：`TmpFs`（`/tmp` 与 `/dev/shm`）支持 64 位有符号秒数，Ext4/FAT32 超出 32 位无符号秒数范围时返回 `-EOVERFLOW`。目录改名后，当前目录及已打开的目录描述符仍指向原目录。
- 用户态可通过 `mount` 与 `umount2` 在已有目录上挂载/卸载 `/dev` 块设备（支持 `vfat` 自研 FAT32 与 `ext4`，支持 `MS_RDONLY`（兼容忽略 `MS_SILENT` 与 `MS_MGC_VAL`）与 `UMOUNT_NOFOLLOW`）；同一块设备不可重复挂载，仍有活跃描述符或共享映射时卸载返回 `-EBUSY`。
- 创建目录或链接时，目标名字可以位于符号链接指向的父目录中。已有末级链接时，`mkdirat("link/")` 返回 `-EEXIST`，保留链接及其目标。比赛盘上的 `readlinkat` 使用进程自己的库目录，按缓冲区大小返回原始链接内容。
- 定时器 `ITIMER_REAL` 到期向进程投递 `SIGALRM`。`kill` 可向进程或进程组发信号。`rt_sigreturn` 从用户信号帧恢复寄存器、浮点状态及信号掩码。处理函数可使用备用栈，阻塞的休眠在信号处理后返回 `-EINTR` 和剩余时长。`ppoll` 和 `pselect6` 被中断时回写可写的剩余时长。父进程可以用 `wait4` 各观察一次停止、继续和退出，`SA_NOCLDSTOP` 可关闭前两种状态的信号通知。
- 同一进程内的线程各有线程号、TLS、信号掩码和用户栈。用户栈初始预分配 32 KiB，缺页时按需扩展至 `RLIMIT_STACK`（默认 8 MiB）。按 `clone` 标志共享地址空间、文件描述符、工作目录和信号处理方式。线程退出时清零子线程号并唤醒等待者，整个进程结束后父进程才可回收退出记录。`futex` 支持比较后等待、唤醒、位掩码和重排队，超时返回 `-ETIMEDOUT`。线程可登记、查询健壮锁链表；持锁线程退出时，等待者可观察到持有者死亡。优先级继承操作返回 `-ENOSYS`。
- 进程资源与调度接口支持全部 16 项 `RLIMIT_*`、`getsid`/`setsid`、`syslog`、`clock_getres`、`clock_nanosleep`（含 `TIMER_ABSTIME`）、`mlock`/`mlockall`、`mremap`、`madvise`、`waitid`、`close_range`、`fchmod`/`fchmodat`/`fchmodat2`/`fchown`/`fchownat`/`truncate`（含 `TmpFs` 内存节点属主更新、`Ext4` 磁盘 inode 属主更新、SUID/SGID 清除与非 root 权限校验，不支持属主语义的后端返回 `-ENOSYS`）、`renameat2(RENAME_NOREPLACE)`、`mount tmpfs`（含 `MS_RDONLY`）、`ITIMER_REAL`/`ITIMER_VIRTUAL`/`ITIMER_PROF`、`rt_sigqueueinfo`、单核调度策略/优先级与亲和性（`sched_*`/`sched_rr_get_interval`/`sched_getattr`/`sched_setattr`）、进程凭据（`set*uid`/`set*gid`/`getres*id`）、`O_PATH`、`prctl`、`sysinfo`、`flock`、跨进程 `fcntl(F_GETLK/F_SETLK/F_SETLKW)` 字节范围锁（`F_SETLKW` 冲突时阻塞等待并在锁释放后唤醒，支持信号中断 `-EINTR`、死锁环 `-EDEADLK` 及 `close`/`close_range`/`dup3`/`execve(FD_CLOEXEC)`/退出释放）、`fadvise64`、`memfd_create`、`sendfile`、`copy_file_range`、`execve` 空 `argv` 兜底、System V 共享内存（`shmget`/`shmat`/`shmdt`/`shmctl`）、本地全双工 `socketpair(AF_UNIX)`、`/dev/rtc0`/`/dev/misc/rtc`（`RTC_RD_TIME`）、`/dev/urandom`/`/dev/random`、`/etc/passwd` 与 `/etc/group` 兜底及 `/proc/cpuinfo`、`/proc/sys/kernel/pid_max`、`/proc/self/{stat,status,exe,fd/<n>}` 动态视图。
- 单核就绪等级从高到低为 `SCHED_DEADLINE` 占位桶、`SCHED_FIFO`/`SCHED_RR` 实时等级 99 到 1、`SCHED_OTHER`/`SCHED_BATCH`、`SCHED_IDLE`。同一实时优先级的 FIFO 和 RR 共用队列。高优先级任务就绪或当前任务主动降级使就绪队列出现更高等级任务时，可在时钟中断或系统调用返回前抢占，被抢占的运行任务排入自身当前等级队首。修改已在就绪队列中等待任务的策略或优先级时，排入新等级队尾。FIFO 不按时间片轮转，RR 的时间片为 10 ms，耗尽后排到同级队尾。`sched_yield` 也排到同级队尾，低等级任务仍须等待。
- 父任务设置 `SCHED_RESET_ON_FORK` 后，子任务以 `SCHED_OTHER` 和优先级 0 启动，子任务的标志清零。非 root 只能修改同用户任务，不能清除已设置的标志，也不能把 `SCHED_IDLE` 提升到其他策略。实时优先级受调用者的 `RLIMIT_RTPRIO` 软限制约束，PID 1 的软硬限制均为 0，子进程继承。非 root 不能提高资源硬限制。权限按有效用户 ID（`euid`）简化处理。当前未实现 `CAP_SYS_NICE`、Linux 安全模块（LSM）、多核调度或 CFS nice 权重。Deadline 支持参数校验、回读与队列位置。周期传 0 时以截止时长为周期，目前尚无截止时间排序或带宽节流。
- `syslog` 读取 16 KiB 静态内核环形日志，`READ`/`SIZE_UNREAD` 共用消费游标，`READ_ALL`/`READ_CLEAR`/`CLEAR` 使用独立清屏游标。当前采用基于 `euid` 的简化凭据模型（对齐 `dmesg_restrict=0` 参考环境，未实现 `CAP_SYSLOG` capability 或 LSM 钩子）：`euid != 0` 仅可调用 `READ_ALL` 和 `SIZE_BUFFER`，其余操作优先返回 `-EPERM`。
- 普通文件的共享映射（`MAP_SHARED`）按 inode 和文件偏移共享页。对同一页的改动可由其他映射、子进程和文件描述符看见。关闭描述符后映射仍有效，`msync`、`fsync` 和 `munmap` 写回有效字节。访问文件末尾以外的整页产生 `SIGBUS`，只读描述符不能创建可写共享映射。
- ELF 按程序头从文件直接读入目标页，文件可以大于内核堆，也可以省略节表。代码与可写数据共享的页先允许重定位，首次取指时仅将该页切成只读可执行，之后写该页会触发异常。动态解释器放入空闲且对齐的区间。比赛盘上的进程跨 `/musl`、`/glibc` 执行程序时，库目录随目标切换。
- 普通文件的私有映射可通过只读描述符创建。写入对文件及其他进程不可见。`MAP_FIXED` 在新页和页表就绪后替换旧映射，`MAP_FIXED_NOREPLACE` 遇到重叠返回 `-EEXIST`。带 `DT_TEXTREL` 的 ELF 可临时把私有代码页切为可写，恢复执行时页表始终保持写、执行互斥。
- 初始栈始终有 16 字节 `AT_RANDOM`。设备树缺少随机种子时，启动字节仅由时钟生成，熵很低。此时非空 `getrandom` 请求返回 `-ENOSYS`，应用可选择其他随机源。
- 管道的一次写入（含 `writev`）总长不超过 4096 字节时保持原子性，空间不足时阻塞，非阻塞模式返回 `-EAGAIN`。更大的阻塞写在读端腾出空间后继续，直到写完或出错。非阻塞大写入可返回已写入的字节数。
- `ppoll` 和 `pselect6` 可等待管道数据、可写空间或超时。最后一个写端关闭会唤醒读者，已有数据仍可读取，读空后返回 0。最后一个读端关闭会唤醒写者。
- 标准输入、`/dev/tty` 和 `/dev/console` 共用串口输入。空闲时阻塞读等待下一个字节，非阻塞读返回 `-EAGAIN`。`ppoll` 和 `pselect6` 查询就绪状态时保留字节供后续读取。
- 子进程退出时释放地址空间和描述符。`wait4` 按 PID 或进程组回收。`setpgid` 按进程组长 PID 作用于整个线程组，传入非组长线程号返回 `-EINVAL`。`clone` 的退出信号为 0 时用 `__WCLONE` 或 `__WALL` 等待；任一线程调用 `execve` 成功后将进程退出信号重置为 `SIGCHLD`。对于请求 `SIGCHLD` 的子进程，父进程显式忽略该信号或设置 `SA_NOCLDWAIT` 时自动回收。
- 硬件异步中断与用户故障分别处理。单核没有就绪任务时，定时器或串口仍能唤醒等待者。所有任务都在等待彼此且没有外部唤醒源时，内核报告死锁并结束本次运行。

两套 libc 的线程用例通过比赛盘中的 `runtest.exe` 运行。它固定返回 1，验收按原版程序输出的 `START`、`Pass!` 和 `END` 核对，并检查中间有无错误。[冻结版测试驱动](https://github.com/oscomp/testsuits-for-oskernel/blob/8b58dd16d26d30f7c74d48d5832d870d3051b703/libc-test/src/common/runtest.c)

UnixBench 的三个 shell 子项可加 `--unixbench-sort-source <sort.src>` 单独复测。QEMU 临时快照内补入[同版测试输入](https://github.com/oscomp/testsuits-for-oskernel/blob/8b58dd16d26d30f7c74d48d5832d870d3051b703/scripts/unixbench/sort.src)，恢复两个脚本的执行位，核对脚本字节一致后运行原脚本。该入口分别报告缺项和零计数，完整通过要求 27 个正数结果。`--groups shell-workers` 配合同一输入另外运行 8 和 16 路原始任务，每个任务结束才记一次，只验证完成个数。

## 怎样验收

| 入口 | 可观察结果 |
| --- | --- |
| `python3 -B scripts/runtime_smoke.py --image <比赛盘> --suite musl --groups unixbench lmbench pthread`，另用 `glibc` 重跑 | UnixBench 分项报告正数指标，`--require-all` 要求原版全部 27 项。lmbench 进程、信号用例打印微秒值。静态、动态线程程序均实际执行。 |
| `make process-smoke` | 中断初始开、关均恢复。硬件时钟切换两个用户进程，线程指针和浮点值保持。父进程读到子进程写入的字节及退出状态，结束时页帧计数归还到启动值。宿主从串口分次送入字节，验证重新打开的控制台能从读和轮询等待中唤醒。可写临时盘还需通过一致性检查，并从已卸载的磁盘读回 `Foc!` 和指定的文件时间；同时在 `/dev/vda2` 验证 `vfat` 挂载/只读重挂载、长文件名读写、共享映射与 `EBUSY`/`ENOTBLK` 边界。 |
| `python3 -B scripts/sched_diff_smoke.py --linux-kernel <RISC-V Linux Image>` | 同一静态 ELF 在两套单核 QEMU 中输出一致的调度顺序、权限和 ABI 结果。串口和差分证据写入 `target/evidence/sched-diff/`。 |
| 固定比赛盘的 `process_smoke.py --image` | 两套 BusyBox 的 `while read` 都从管道逐行输出 `one`、`two`。加 `--groups basic busybox lua` 可运行三组子用例，配合 `--judge-dir` 核对成绩。basic 显式用 shell 读取内层脚本。Lua 另行创建、写入并重开文件核对字节。 |
| 官方入口 `scripts/official_test.py` | 保留原版外层脚本和完整串口。结合 #4 内存、#7 VFS、#22 Ext4、#23 运行时联调后，复查实际执行的子用例。 |

架构职责见 [ARCH-001](ARCH-001.md)。镜像、命令和结果位置见[上手指南](../docs/getting-started.md)。

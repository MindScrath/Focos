# AI 辅助记录

工具：历史条目沿用原文的 Codex 标注；2026-11-16 本核临界区实现条目由 DeepSeek Harness（deepseek-flash）生成，本轮审阅修复由 Codex 完成。AI 起草不等于人工审阅或板上验收；每个 PR 仍须提供实际测试和队友批准。原会话保留在本地，发布摘录先去除个人信息和凭据。

历史条目按当时工作记录保留；已停用的 TEST-001 路线不再代表当前要求，现行目标以 Issue #8 和 TEST-001 停用说明为准。初始化提交：`46222643e3c2c2e25521684b0d30d37ab20abee6`；规划未导入第三方内核实现。首次真板启动的实现和证据在 [PR #16](https://github.com/MindScrath/Focos/pull/16) 独立审阅，不能以本文代替板上日志。

## 已发生的工作

| 日期 | 辅助内容 | 实际验证与边界 |
| --- | --- | --- |
| 11/4 初始化 | 赛规/历史分支审计、启动 SPEC、Rust 内核与 CI | 冒烟先因 ELF 缺失失败，再通过 make check；[初始 CI](https://github.com/MindScrath/Focos/actions/runs/41846818776)。未跑官方测例与性能 |
| 11/4 协作 | 按负责人要求改公有 fork 流程、保护配置和成员指南 | 本地启动回归与 GitHub 配置核对；未确认的成员/功能不计完成 |
| 11/4 审阅修复 | 持久化写作约定；移除入门页会随 PR 合入失效的提示 | 检查事实、链接和 diff；人工需核对 unsafe、ABI 和规格 |
| 11/5 架构与文件树 | 目标分层图、路径用途及维护规则 | 检查渲染、路径与链接；目标图不是实现成绩 |
| 11/5 应用定位 | AI 记忆检索动机、HNSW 与两赛段范围；项目外汇报材料 | 文档/展示检查；未实现 AI 或 HNSW，不把论文结果算本项目成绩 |
| 11/6 目标重塑 | 2025 非 LTP 全套与 vim/gcc/make；重写指南、SPEC、Issue/PR，增加短模板和 SOP | 审官方分支、脚本和发布元数据；检查文档/清单，实际运行记录见 PR #17；未运行历史测试或工具 |
| 11/6 HAL-001 | Codex 实现用户起草的块设备规格，包括 `BlockDevice`、`MemoryDisk`、开发机测试和文档 | 先运行 9 项测试确认内存盘尚未实现，再补齐实现和字节顺序用例。10 项开发机测试与 QEMU 启动回归均通过。同步错误来自测试设备的故障注入。接口和同步语义仍需人工审阅。[PR #26](https://github.com/MindScrath/Focos/pull/26) · [CI 记录](https://github.com/MindScrath/Focos/actions/runs/42389431603) |
| 11/8 页分配规格 | Codex 辅助起草 [MM-001](../specs/MM-001.md)，作者已审阅 | 文档与链接检查通过，规格已通过 [PR #27](https://github.com/MindScrath/Focos/pull/27) 合入 |
| 11/8 页分配与回收 | Codex 按 [MM-001](../specs/MM-001.md) 编写测试和实现，作者已审阅全部代码 | 测试先失败后通过；`make check` 通过，包含 17 项页分配测试、10 项块设备测试及 QEMU 启动回归。未接入真实内存，待两名队友审阅。日志保留在本地 `target/evidence/` |
| 11/9 页分配审阅调整 | 统一页分配接口与测试注释，测试共用页大小常量并补规格断言，作者已审阅全部代码 | `make check` 与测试代码 Clippy 通过，28 项测试通过；待队友复审 |
| 11/9 真实内存接入规格 | Codex 按模板起草 [MM-002](../specs/MM-002.md)，核对现有启动代码、QEMU/OpenSBI 固定版本来源；作者已审阅 | 模板、事实与链接检查通过；仅规格草案，待另外两名队友审阅。未实现内存接入，未运行新增测试或 `make check` |
| 11/9 QEMU 真实内存接入 | Codex 按 [MM-002](../specs/MM-002.md) 实现布局校验、启动页分配和整页读写自检，补开发机与检查器测试；作者已审阅全部代码 | 旧内核专项检查先失败，新增 Rust 测试先有 7 项失败；实现后 `make check`、`make mm-smoke` 与测试代码 Clippy 通过，38 项 Rust 测试、9 项检查器测试通过。环境为 QEMU 8.2.2 / OpenSBI 1.3.1；日志在 `target/evidence/`。待另外两名队友审阅，未做真板验证 |
| 11/11 多平台设计 | Codex 参考 KernelX 固定快照补充分层、三份边界 SPEC 和分平台验收计划 | 完成依赖、初始化、资源所有权与移植场景的静态审查；具体检查结果见对应 PR。未修改内核；未做新增平台运行验证，规格待另外两名成员审阅 |
| 11/11 PR #32 审阅修订 | 补齐开/关中断与嵌套临界区验收，修正设备清理和默认板型规则；明确服务提供方、资源交接及三个首步任务 | 仅修改文档，新增行为测试仍待对应实现；检查结果见 PR |
| 11/11 PR #32 第二轮审阅 | 补编译器屏障的静态审阅门槛与负例，以及带待处理事件的 IRQ 初始化顺序/失败验收 | 仅补文档，实际检查与复审请求见 PR |
| 11/11 PR #32 规划补充 | 明确公共缓存及请求统计位置、平台运行配置、跨后端共享块设备验收；补固定版本来源 | 仅修改文档，当前检查与 Codex 复审请求见 PR |
| 11/11 CI 下载修复 | 按负责人授权补最小 CI 下载修复：QEMU 安装使用独立域名的 HTTPS 镜像与 Ubuntu 官方镜像回退、有限重试/超时及步骤时限，保留 Ubuntu 签名验证及全部构建与测试门禁 | 触发原因是 CI 日志中 Azure HTTP 源连续下载重试及后续官方域名 DNS 解析失败；验证结果见 PR |
| 11/12 PLAT-002 规格 | Codex 按模板起草并根据作者审阅意见修订 [PLAT-002](../specs/PLAT-002.md)，明确 #33 的迁移范围、模块接口、链接符号、安全约束及验收；同步 PLAT-001、架构导航和 README | 已对照现有源码检查事实，并检查文档结构、本地链接与空白。仅文档变更，未运行 `make check`、`make mm-smoke` 或新增验收；作者已审阅草案，最终规格及实施顺序仍待另外两名成员审阅 |
| 11/12 PR #32 任务落地 | 发布 #33/#34 两个重构子任务及 #35 临界区任务，更新 #2/#3/#4/#5/#9/#11 和相关接口依赖，同步任务入口与当前 CI 门禁说明 | 保留现有负责人及 #1 完成状态；未修改内核，发布后的核对结果见对应 PR |
| 11/12 PLAT-002 实现 | Codex 按 [PLAT-002](../specs/PLAT-002.md) 迁移 QEMU 内存布局、布局测试和链接脚本，补统一平台入口、构建目标检查及配套文档；作者已审阅本次实现 | 平台选择与目标拒绝测试先失败后通过；Ubuntu（QEMU 8.2.2 / OpenSBI 1.3.1）与 Fedora 45（QEMU 11.1.3 / OpenSBI 1.8.1）均通过 `make check`、`make mm-smoke`（38 项 Rust、12 项 Python）。迁移前后内存范围一致，链接脚本增量重链接及恢复验证通过。源码快照与日志在本地 `target/evidence/`；待另外两名成员审阅，未做真板验证 |
| 11/14 MM-003 规格 | Codex 按模板起草 [MM-003](../specs/MM-003.md) 及[分页参考页](reference/sv39-paging.md)，核对现有内存规格、启动代码、相关 PR 审阅记录和固定版本的 RISC-V/OpenSBI 来源；同步 README 文件树与来源索引 | 模板、文件树、链接锚点、数值示例及空白检查通过。仅文档草案，未修改内核；`make check`、`make mm-smoke` 未运行，新增接口及 `make vm-smoke` 尚未实现。作者已审阅草案，仍需另外两名成员审阅 |
| 11/14 TEST-002 独立镜像模型 | Codex 核查 PR #38 历次评论与实现，按负责人要求放弃同源快照与增加复核遍数方案，起草 [TEST-002](../specs/TEST-002.md) 并实现独立镜像模型检查 | 保留原 10 项内存盘测试与接口语义；本地 `make check`、`make mm-smoke` 和 host 测试代码 Clippy 通过（52 项 Rust、9 项脚本测试，Rust 1.99.0 / QEMU 10.2.2）。全零镜像字节置换、半块复制/交换、仅写路径置换负例先失败后修复；五种变异均触发断言失败，恢复后通过。未做 VirtIO/SD、DMA 或重启持久化验收；待非作者人工审阅 |
| 11/16 本核临界区 | DeepSeek Harness（deepseek-flash）按 [ARCH-001](../specs/ARCH-001.md) 实现 `with_local_irqs_disabled`，先加 QEMU 单层/两层与初态开/关状态自检，再补 `sstatus.SIE` 保存/恢复、两处编译器屏障、检查器与[参考页](reference/local-irq-critical-section.md)；待作者审阅全部代码。原文误写为 Codex，已更正 | 接口缺失时 `make build` 先失败；两次临时变异（不关中断、恢复时总开）均被 QEMU 自检报告并触发 `FOCOS_PANIC`，已还原。`make check`、`make mm-smoke`、`make irq-smoke` 通过；环境为 QEMU 10.2.2 / OpenSBI 1.7。真实定时中断未验收，待 #2/#5，未做真板 |
| 11/16 临界区审阅修复 | Codex 核对 PR #42 的三轮审阅与整份差异，将启动自检及其辅助函数标为 `unsafe`，补充调用点前提、SPEC 和调用方编译回归；同时明确恢复函数允许按调用栈嵌套配对。待作者与队友审阅 | 新回归在修复前确认 HAL、架构层的普通调用均意外编译成功；修复后普通调用均报 E0133，显式 `unsafe` 与普通临界区可编译。`make check`（38 项 Rust、15 项 Python）、`make mm-smoke`、`make irq-smoke` 通过；QEMU 10.2.2 / OpenSBI 1.7。未做真实定时中断与真板验收 |
| 11/16–17 MM-003 实现与复核 | Codex 辅助 [MM-003](../specs/MM-003.md) 实现与复核，覆盖页表访问、异常处理、页面所有权与回收、`unsafe` 安全契约及验收脚本 | 执行失败回归、故障注入、开发机测试和 QEMU 专项，按提交保存的结果见 [PR #43](https://github.com/MindScrath/Focos/pull/43)。内核运行验收限于 QEMU 单核内核态，i686 未运行测试程序；接口与内存安全需两名非作者成员人工审阅 |
| 11/17 TEST-001 重设计 | Codex 使用本地 gh 审计 PR #29 最终提交与评审讨论，起草 [TEST-001 重设计](../specs/TEST-001.md) 及阶段接口、所有权、状态与验收矩阵 | 仅交付设计草案，未实现新 runner、未新增参考 Linux 或真板成绩；文档检查和既有工程回归见替代 PR，仍待非作者人工审阅 |
| 11/17 PR #44 首轮评审 | Codex 复核 PR #44 的四条评审意见，补齐构建包基盘、运行选择范围与全套汇总、逐命令退出码和外部日志 unknown 来源 | 仅修改设计文档，检查文档链接与契约一致性；新 runner 行为测试仍待实现 |
| 11/17 PR #44 采集实现一致性 | Codex 按 PR #44 新一轮评审补齐全套汇总的采集实现一致性：完整实现文件集合和逐文件 SHA256 必须一致，缺失或不同均阻断；补充仅改变采集实现的验收负例 | 仅修改设计文档，实际汇总测试仍待 D 阶段实现 |
| 11/17 PR #44 第三轮评审 | Codex 按 PR #44 第三轮评审明确 D 阶段每槽单组单 libc 独立启动，核对 selection、run_id、采集清单/报告哈希与绑定，补多选运行重复引用和改名复制负例 | 仅修改设计，实际汇总检查待实现 |
| 11/17 PR #44 第四轮评审 | Codex 按 PR #44 第四轮评审补齐 OpenSBI 固件身份：capture 强制显式冻结固件输入，复制后以实际副本启动，运行包保留固件并校验，D 比较固件 SHA256 | 核对现有 smoke 的 `-bios default` 与上手指南；仅修改设计，固件冻结值和实际负例待 C/D 实现 |
| 11/17 PR #44 第五轮评审 | Codex 处理 PR #44 第五轮评审并自审：新增采集前不可变批次计划、启动前独占 claim、完整槽位枚举及禁止补跑替换；补齐实际 QEMU/参数/限额一致性，以及外部日志同一快照解析、哈希和归档 | 设计负例含省略失败、并发 claim、崩溃与原路径替换；实际批次/快照行为测试仍待实现 |
| 11/17 PR #44 第六轮评审 | Codex 处理 PR #44 第六轮评审并自审：将 campaign 纳入主 SPEC、四命令清单、示例和验收入口，标明 A–D 交付顺序；明确写时复制层、只读依赖复核及 `input_integrity` 验收门槛 | 文档与既有工程检查见 PR；新行为仍待实现 |
| 11/17 PR #44 实现身份补充 | Codex 按 PR #44 新一轮评审补齐 campaign/汇总实现身份：计划与最终 summary 记录完整实现文件集合及逐文件 SHA256，编排和汇总从同一私有快照执行并归档，身份缺失或不一致禁止全套 PASS | 新增源码切换、helper 变化和不同版本重判的待实现验收；仅修改设计 |
| 11/18 TEST-001/REGION-001 修订 | Codex 按负责人要求从最新 main 修订 TEST-001/REGION-001：比赛 LTP 纳入区域赛，补版本化配置、显式调用分母、原生结果、预审分片及资源策略；同步测试计划与导航 | 用本地 gh 核对 #8/#12 和固定提交 LTP 脚本/结果标志；检查结果见对应 PR。仅规格，runner、LTP 实测和 FocOS/VF2 成绩均未新增，需一名非作者审阅 |
| 11/18 PR #45 首轮审阅修复 | 分离采集 PROFILE 与分析 CRITERIA 身份，补显式判据选择、兼容映射、重判报告角色及原批次不可替换约束；修正槽位条件检查表述并同步验证指南适配器边界 | 文档检查与 `make check` 结果见本轮 PR 回复。仅规格，新增验收矩阵待实现，未运行 LTP |
| 11/18 TEST-001 第三轮规格 | Codex 用本地 gh 复查 #8、#29/#46 评审及 #47，检查 `dec0ac4` 的协议/证据实现，从 `upstream/main` 新建第三轮规格分支；新增唯一解析/归属/判分契约，A 拆为 A0–A3，运行包验收留到 C | 本轮不委派下层模型、不导入旧实现、不新增执行成绩；旧评审反例尚未在本轮运行，后续实现须先复现。文档检查见 PR，需一名非作者人工审阅 |
| 11/18 A0 BusyBox/Lua 子集审计 | Codex 在 #49 合并后从 `c118086` 开始 A0 BusyBox/Lua 子集审计；更新 #8/#47 并读取固定上游 judge，核对私有镜像副本与文本/ELF 哈希，先写失败测试再实现只读枚举和差异报告 | 未调用下层模型，未执行来宾测例或 judge，未发布可执行 PROFILE；环境/资源/标记及其余组仍待审计。提交前按 `AGENTS.md` 自审，证据和限制见 PR |
| 11/19 A0 LTP 目录审计 | Codex 在 #50 合并后从 `d4bd19c` 开始 A0 LTP 目录与遍历审计；同步 #8 并核对固定上游 judge 目录，先写失败测试再实现严格目录解析、候选再生和 libc 差异 | 未委派下层模型，未运行 LTP 或 judge，未宣称执行顺序、可执行 PROFILE 或测试成绩；依赖/语法/资源闭合仍待后续审查。实际检查结果见 PR，需非作者人工批准 |
| 11/19 A0 ELF 程序头与动态段审计 | Codex 在 #51 合并后从 `8e89fb6` 继续 A0，核对 BusyBox/Lua 四份锁定 ELF 的程序头与动态段，先写失败测试再实现限量私有副本和 `readelf` 证据工具 | 以实际镜像提取字节匹配既有锁，保存原始工具输出和版本。未执行来宾或 `ldd`，未重做整盘验证，未宣称全部依赖闭合；检查结果见 PR，人工审批仍需非作者 |
| 11/19 A0 启动路径审计 | Codex 在 #52 合并后从 `f5b7deb` 继续 A0，重新提取根目录和两套 libc 目录与已有脚本文本交叉核对；新增只读启动路径审计，补 BusyBox/Lua 共享文件生命周期及 PATH 需求 | 先写失败测试再实现和自审；不执行来宾、不伪造启动条件或兼容成绩。验证结果见 PR，需一名非作者审阅 |
| 11/19 A0 Lua 真实语法样本 | Codex 在 #53 合并后从 `4f5d414` 准备 A0 Lua 真实语法样本；以已锁定两套 ELF/脚本、固定 Alpine 内核和显式 OpenSBI 在最小 initramfs 中各启动一次最终 Lua 实验 | 保留原生 CRLF 片段、身份和完整日志哈希；实测 `return -1` 仍退出 0、缺文件时原包装器打印 fail 但自身退出 0。样本测试保护来源与观察，不作新判分器；未实现生产 build/capture，也无 FocOS/VF2 成绩。验证见 PR，需非作者审阅 |
| 11/19 backlog 与协作 SOP 精简 | Codex 按负责人反馈及 PR #54 审阅意见，将 backlog 改为稳定模块索引与开放/未认领任务筛选入口，删除与 Issue 重复的进度与待审 PR 描述；协作 SOP 明确具体任务变化只在 Issue 更新 | 仅修改文档，事实、筛选条件与链接检查见 PR，需一名非作者审阅 |
| 11/19 PR #56 词法预处理重设计 | Codex 复现 PR #56 新评审（允许 SGR 分隔非法 UTF-8 片段时先删除再解码会把损坏字符修复为合法信息），暂停代码修补，单独重设计原始字节/Unit/Token/合法与损坏分类流水线 | 未 resolve 该线程；仅设计变更，矩阵尚未实现验证，需非作者审定后再恢复实现 |
| 11/21 MM-004 规格 | Antigravity（Gemini）起草并按审阅修订 [MM-004](../specs/MM-004.md) 及[用户映射参考页](reference/user-mapping.md)，同步 README 文件树与来源索引 | 仅修改文档，链接锚点、空白及 `scripts/smoke.py` 兼容性检查通过；未改内核，新增接口和 `make user-vm-smoke` 待实现，仍需两名非作者成员审阅 |
| 11/21–24 ARCH-002 规格 | Codex 起草并按审阅意见修订 [ARCH-002](../specs/ARCH-002.md) 与[接口参考](reference/trap-timer.md)，补齐板级最小设备树读取器、显式切换中断的 `unsafe` 接口、换算例子、来源与导航，删除无触发条件的 `InvalidFrequency` | 对照现有启动内存和中断代码核对前提，检查本地链接、接口代码块括号与空白；仅文档，未运行 `make check` 或 QEMU smoke。新增接口及固件转交 STIP 行为待实现验证，需另外两名成员审阅 |
| 11/23 清理旧 TEST-001 路线 | Codex 在 `main` `5a81ce1` 上清理旧 TEST-001 路线：移除 8 份参考规格/审计说明、4 个审计工具、5 个专用测试文件及 `tests/test001` 的 47 个输入/样本文件；同步 README、任务导航、验证指南与 REGION-001 | 未修改内核、Makefile、CI 或其保留测试；移除旧工具专用 43 项 Python 测试后，`make check` 通过 87 Rust / 32 Python / BOOT-001，`mm-smoke`、`irq-smoke`、`vm-smoke` 均通过。未运行比赛测试，不新增兼容成绩 |
| 11/23 官方测试入口规格草案 | Codex 核查固定上游 README、BusyBox/LTP judge 与镜像脚本，提取镜像输入做参考 Linux 小范围实验并整理 TEST-001 草案；复查两套 libc 的 24 个组入口脚本并对照 FocOS 在 1G 与 128M 配置下的启动 | 原始输出保存在本地；1G 配置 panic、128M 完成启动自检，均非官方测例成绩。规格明确内存配置依赖，组间后台服务隔离待完整运行设计验证；未实现正式入口，待人工审阅 |
| 11/24 MM-004 实现与复核 | Codex 辅助实现并复核 [MM-004](../specs/MM-004.md) 的用户映射、根切换、内核态隔离探针、受控用户拷贝及验收检查器 | 开发机测试覆盖错误优先级、部分拷贝、借用与表页回收；QEMU 单核启动、物理页、中断状态、内核分页和用户映射 5 个入口通过；旧内核、缺失权限清零、越界检查失效及提前回收非空表等负例均被拒绝。U 模式执行侧留待 #5 联调 |
| 11/30 冲刺重整与 M0 底座瘦身 | Antigravity（Gemini）辅助盘点项目进度与复杂度后，合入官方测试入口 [PR #64](https://github.com/MindScrath/Focos/pull/64)，关闭旧流程 PR #62/#66/#67，按 M0–M4 重排 Issues，通过 [PR #68](https://github.com/MindScrath/Focos/pull/68) 切换冲刺协作规范，通过 [PR #69](https://github.com/MindScrath/Focos/pull/69) 完成 M0 底座瘦身重构（`+1,040 / -8,761`，接入 `buddy_system_allocator`/`fdt`/`spin`/`bitflags`，实现 O(1) 页帧分配、DTB 动态 128M/1G 内存与简洁 Sv39 页表）并同步核心文档 | `make check`（含 128M 与 1G QEMU 启动）全部通过；尚未运行官方兼容测例，无兼容成绩新增 |
| 11/30 单核用户进程与管道 | Codex 辅助实现并复核 [CORE-001](../specs/CORE-001.md)（[PR #72](https://github.com/MindScrath/Focos/pull/72)），完成单核用户进程、ELF 加载与 shell 管道 | QEMU 8.2.2 上通过 `make check`，实测中断恢复、用户任务切换、退出回收和两套 BusyBox 管道。固定比赛盘默认入口因内层脚本缺少执行权限，两套 `basic` 均执行 0 项；显式用 `sh` 运行原脚本后，官方判分器对 musl 和 glibc 均给出 21/32 项完整通过、65/102 条断言通过。跨模块联调和真板验证待完成 |
| 12/1 可读写 Ext4 与统一 VFS/FD | Antigravity（Gemini）辅助实现并按 Codex 与队友审阅意见修订架构无关的 `kernel/src/fs/` 模块（[PR #74](https://github.com/MindScrath/Focos/pull/74)，#22 / #7）：引入 `rsext4 0.9.2`（Apache-2.0）对接统一 `BlockDevice` 与实时/单调 `FsClock`，实现统一 `Vfs`/`FdTable`、多挂载点管理、符号链接与末尾 `/` 约束、原子 `O_APPEND`、`unlink`-while-open 延迟回收与重试、唯一 `dev_id` 及 `/dev` `/proc` 伪文件系统 | 本地（Rust 1.99.0、QEMU 11.1.3）`make check` 通过 19 项 Rust 单测、36 项 Python 测试、QEMU `128M`/`1G` 启动、VirtIO-blk、VirtIO-Ext4 落盘（含 `e2fsck -fn`、`debugfs`、`mtime > 0` 与未标记盘 SHA-256 不变校验）及全部 `process-smoke`。尚未将 `process/syscall.rs` 切换至统一 VFS，亦未在 VisionFive2 真板验证 |
| 12/1 用户文件与共享映射 | Codex 辅助将进程文件描述符和 ELF 加载器接入统一 VFS，补齐文件与目录系统调用、Ext4 容量查询与文件时间更新、共享文件映射和 ELF 分段读取，并编写 QEMU 用户态回归。见[实现提交](https://github.com/hellorester/Focos/commit/f09824ef2072453b5325660cdb72d8711548dd73)和 [CORE-001](../specs/CORE-001.md) | 单核 QEMU 8.2.2 通过 `make check`，卸载 Ext4 后核对映射写入的字节和文件时间。两套 libc 显式运行原版 basic 各通过 30/32 项、92/102 条断言，BusyBox 各 50/55，Lua 各 9/9。默认 basic 入口各执行 0 项。真板未运行，涉及用户 ABI 与页权限的改动待人工复核。 |
| 12/1 私有映射与写时复制 | Codex 辅助实现定址映射、独占写入、ELF 文本重定位和页表回收。见 [MM-004](../specs/MM-004.md) | QEMU 实测页表权限、物理帧变化、父子隔离及冻结盘 glibc 动态程序。 |
| 12/1 用户 VFS 接入评审修复 | Codex 按 [PR #77](https://github.com/MindScrath/Focos/pull/77) 的评审统一控制台就绪与唤醒，修正创建目录与链接的尾斜杠、目录回溯、文件操作错误码和读链接路径别名，补充 QEMU 回归 | 单核 QEMU 通过交互串口和可写 Ext4 用户态回归。完整检查、固定比赛盘的逐组复测及串口证据见 PR。VisionFive2 未运行。 |
| 12/1 自研 FAT32 与 `basic` 32/32 收口 | Antigravity（Gemini）辅助实现架构无关的自研 FAT32 核心（`kernel/src/fs/fat32.rs` + `Fat32Filesystem`）、稀疏/共享块设备与 MBR 分区探测（`kernel/src/block/sparse.rs`）、多盘 VirtIO 探测、`/dev/vda2` 块节点、VFS `mount`/`umount2`（系统调用 40/39）及默认比赛盘 `0644` `basic/run-all.sh` 启动适配，补充 host 边界单测与 QEMU 用户态回归 | `make check`（23 项 Rust 单测、36 项 Python 单测、`smoke`、`process-smoke`）全过；`process_smoke.py --image` 在 2025 原版镜像上跑通 `basic` musl/glibc 各 **32/32（102/102 断言）**、`BusyBox` 各 50/55、`Lua` 各 9/9；无参数 `official_test.py` 默认入口已复验。VisionFive2 真板重启校验留 M3（#6）继续 |
| 12/1 进程信号与定时器 | Codex 辅助实现 RISC-V 用户信号帧、进程信号、实时定时器和阻塞唤醒，补充用户态回归。见 [CORE-001](../specs/CORE-001.md) | 单核 QEMU 运行信号、备用栈、休眠中断和原版 musl 进程基准。 |
| 12/1 线程与比赛盘联调 | Codex 与 Antigravity 辅助实现线程创建、TLS、futex、退出唤醒及进程组审阅修复，编写两套 libc 实测入口。见 [CORE-001](../specs/CORE-001.md) | 单核 QEMU 验证静态及动态条件变量、健壮锁与线程退出。UnixBench 和 lmbench 的原始串口与逐项结果见 PR。VisionFive2 未运行。 |
| 12/2 M2 运行时与内存扩展 | Antigravity（Gemini）辅助实现架构无关稀疏内存 `TmpFs`（`/tmp` 与 `/dev/shm`）、用户栈按需扩展（至 8 MiB）、System V 共享内存、`RLIMIT_NOFILE`、`pread64`/`pwrite64`/`preadv`/`pwritev`、调度与亲和性、`clock_nanosleep`/`clock_getres`、`mlock*`、`syslog`、`setsid` 及本地 `socketpair(AF_UNIX)`，补充用户态回归并同步 [CORE-001](../specs/CORE-001.md) | 单核 QEMU 8.2.2 通过完整 `make check`；2025 冻结比赛盘上 `libcbench`（musl/glibc 均 27/27，0 fault）、`cyclictest`（musl/glibc 含 400 进程 `hackbench` 全通）、`iozone`（musl/glibc 单进程与 4 进程全通）、`libctest`（musl static 106/107、dynamic 109/110，仅缺归属 #24 的 `socket`）、`busybox`（musl 53/55、glibc 52/55）。VisionFive2 真板未运行。 |
| 12/2 M2 LTP 入口与高频系统调用补齐 | Antigravity（Gemini）辅助补齐 musl 动态解释器 `/lib/ld-musl-riscv64.so.1` 与 BusyBox `/bin/*` 别名、VFS `set_mode`（`fchmod`/`fchmodat`/`fchmodat2`）、`truncate`、`mremap`、`madvise(MADV_DONTNEED)`、`waitid`、`close_range`、全部 16 项 `rlimit`、`ITIMER_VIRTUAL`/`ITIMER_PROF`、`rt_sigqueueinfo`、`sched_rr_get_interval`/`sched_getattr`/`sched_setattr`、`renameat2(RENAME_NOREPLACE)`、`mount tmpfs`、`set*uid`/`set*gid`/`*groups`、路径段 `ENAMETOOLONG` 及 `/proc` 动态扩展节点，补充用户态回归并同步 [CORE-001](../specs/CORE-001.md) | 单核 QEMU 8.2.2 通过完整 `make check`；2025 冻结比赛盘上 `lua`（musl/glibc 均 9/9）、`busybox`（musl/glibc 均 54/55，仅余 `hwclock`）、`unixbench`（musl/glibc 全部可执行子项通过）、`lmbench-musl`（全部 18 项通过）、核心系统调用类 LTP 240 项抽样从 0/240 提升至 152/240 PASS（剩余主要为 `getpwnam(nobody)`、loop 块设备与少量未实现 syscall）。VisionFive2 真板未运行。 |

## 后续怎样记

在上方表格末尾追加一行即可，写清“日期、辅助内容、实际验证与边界”。来源指向固定版本，证据指向对应提交或 PR；无需公开私人账户设置、完整聊天或无关个人资料。

# codex-usage-monit 精简重构执行方案

日期：2026-12-02（北京时间）  
仓库：https://github.com/ghostroller/codex-usage-monit  
审查基线：9af0ec94034c63ffe80bde9e6e459723b54d9c39，main，v0.7.4  
交付对象：在本地仓库执行修改的 agent  
建议放置位置：docs/codex-usage-monit-refactoring-plan-2026-12-02.md

## 1. 执行范围与完成目标

本轮完成 M0—M4：复核实际代码基线，移走 TUI 的目标阻塞 I/O，修复并收敛进程清理机制，清理 SQLite 唯一后端下已经失效的内部抽象，最后进行针对性验证与交付。第 8 节保留完整后续路线图，供下一轮使用。

本轮的目标是减少重复机制和隐式依赖，同时保持既有用量计算、跨来源去重、CLI/JSON、存储格式和平台功能。完成应体现在实际调用链、状态归属和旧实现退役上；拆文件、移动测试和改名分别记录，不计为净实现删减。

执行时以实际 HEAD 和用户在执行会话中的最新指令为准。审查基线用于定位证据，不要求回退到旧提交。发现某项已经被修复时，验证现状并标记已满足，继续其他任务。

### 1.1 保持的产品与数据约束

- 保留全部跨来源去重、分叉事件合并、按需 facts 补齐、来源选择和项目映射。仓库已记录此前保留完整去重的决定。[S02]
- 生产历史已经只有 SQLite。HistoryStore 是内存 observation 缓冲；MemoryFallback 是降级行为，不是需要再次删除的第二套持久化后端。[S21]
- 本轮保持磁盘目录、数据库 schema、namespace/state_key、序列化键、协议版本、revision/tombstone、CLI 参数、JSON 字段和退出码。
- 保留私有目录、锁文件、no-follow、取得锁后的文件身份验证、CAS、ownership/profile lease、原子发布、预算和失败诊断。
- 保留 poisoned history/cache 不再使用、不在退出时 flush 的恢复契约。[S03]
- 保持单 crate；使用具体 struct、enum 和函数组织职责。优先复用现有模块、线程与通道，不引入通用任务框架、事件总线、服务定位器或新的异步运行时。

这些约束服务于本次保持行为的重构。第 8 节中会改变失败展示、兼容期限或数据布局的工作单独标明，不混入第一轮。

### 1.2 第一轮任务表

| ID | 任务 | 核心完成条件 |
| --- | --- | --- |
| M0 | 基线与调用者复核 | 记录实际 HEAD、工作区、平台、现有测试和已满足项 |
| M1 | TUI 状态 I/O 与交互线程分离 | 目标锁被持有时，首帧、输入与退出仍能推进；异步结果不覆盖新状态 |
| M2 | 进程清理修复与底层机制收敛 | 精确 child、owned/inherited、取消、回收、管道与 handle 生命周期有统一保证 |
| M3 | SQLite 无效后端抽象清理 | 假 Option、重复构造器、单分支包装和失去用途的内部接口实际退役 |
| M4 | 集成验证与交付 | 改动对应测试通过；平台缺口如实记录；输出实际收益和后续建议 |

M1、M2、M3 可以由不同 agent 分析或开发，但共享文件的修改由一个整合者串行落地。M4 在代码批次稳定后进行。

## 2. 基线事实与优先级依据

### 2.1 当前规模

当前基线共有 161 个 Rust 文件、272,190 个物理行。其中 src 下为 149 个文件、262,265 行，tests 下为 11 个文件、9,828 行，build.rs 为 97 行。静态剔除测试文件和 cfg(test) 区域后，主实现约 14.6 万行；所有数字包含注释和空行，测试区分是静态估算。

| 文件 | 总物理行数 | 非测试区域约数 | 本次关注点 |
| --- | ---: | ---: | --- |
| src/tui.rs | 23,307 | 23,200 | App、存储调用、任务调度、领域投影、渲染混在一起 |
| src/rollout.rs | 7,646 | 7,100 | 后续再按职责收敛，本轮不全面改写 parser |
| src/cli.rs | 10,474 | 5,400 | 后续抽应用操作，本轮仅必要适配 |
| src/service.rs | 6,790 | 4,000 | 平台生命周期及回归测试 |
| src/source_history.rs | 5,744 | 3,300 | 唯一后端之后仍有旧抽象 |
| src/history_query.rs | 6,348 | 1,300 | 大量测试，不按总行数决定拆分 |

TUI 的 App 有 153 个字段，其中 25 个 bool，包含交互状态、存储对象、远端状态和任务状态。[S04]

### 2.2 事实、风险与验证边界

- **已确认调用链：**首帧准备和刷新完成路径可进入远端健康、带宽、配置或映射的同步访问；底层存在阻塞文件锁。[S05][S06]
- **已确认实现差异：**App Server 杀进程组成功后提前返回，而其他实现仍处理精确 child；随后 wait 可能在特定 wrapper 行为下阻塞。[S07][S08]
- **补充核对发现：**TUI 自身还维护一套进程目标和取消逻辑，存在没有显式 deadline 的退出轮询、pipe join 和 worker join。它必须纳入 M2 的调用者审计。[S09]
- **已确认失效形状：**sqlite_database() 永远 Some、new_sqlite() 是 new() 别名、HistoryRuntimeWriteReport 只有 V2 分支。[S10][S23]
- **尚未验证的内容：**本次审查没有运行 Rust 编译、项目测试或真实历史性能基准，没有测量实际卡顿时长，也未动态复现 wrapper 清理问题。
- 基线 SHA 已有成功的 Linux、macOS、Windows 验证及依赖审计记录。该记录仅属于原提交，不能作为新修改的验证结果。[S01]

## 3. M0 基线与工作方式

### 3.1 开工检查

1. 读取当前 AGENTS.md、docs/testing.md、docs/rust-style.md；若存在 .agent/environment.local.md，也先读取。
2. 记录当前分支、完整 HEAD、工作区修改、工具链及平台。保护用户已有修改，必要时使用隔离 worktree；不要覆盖或重置未提交内容。
3. 在可联网条件下核对远端 main，检查与审查基线的差异。已有适用修复直接复用，不机械照搬旧行号。
4. 按符号定位 M1—M3 的所有生产调用者、测试调用者和平台分支。建立简短的“现状—拟修改—验收”清单。
5. 用项目现有测试定位受影响行为。某个过滤命令匹配 0 个测试不算通过。
6. 选择实际可用的本地验证环境；先进行必要的工具链/runner 检查，不为每个小改动启动完整三平台流水线。

可用的只读检查：

~~~bash
git status --short
git branch --show-current
git rev-parse HEAD
git diff --stat
rg -n 'reload_remote_sources|reload_project_mappings|update_remote_config' src/tui.rs
rg -n 'ProcessTree|RemoteActionProcessTarget|terminate_and_reap' src
rg -n 'sqlite_database|new_sqlite|HistoryRuntimeWriteReport|reload_since_if_stale_with_staged' src tests
~~~

### 3.2 修改组织

- 每项任务形成可单独解释和回退的改动；移动代码与行为修复尽量分开提交。
- M1 的 TUI 业务 I/O 与 M2 的 TUI 进程代码共享 src/tui.rs，由整合者统一编辑或按明确时间顺序合入。
- M3 修改公共签名时先确定目标签名，再迁移调用者；其他 agent 不同时编辑相同调用点。
- 复用现有测试夹具。新增测试集中覆盖本轮真实风险，不为简单别名删除或改名编写镜像实现的测试。
- 遵守执行会话已有的提交、推送、CI 授权和仓库检查点流程。本文不要求发布 Release、修改版本号或创建 tag。

## 4. M1 将目标 I/O 移出 TUI 事件线程

### 4.1 问题与目标

当前远端状态读取会经过健康与带宽 store 的阻塞共享锁；设置修改会经过 remotes/project-mappings 的独占锁。首帧准备、周期刷新、重试与操作完成回调都需要检查，不能只修改一个周期刷新函数。[S05][S06]

本轮范围包括四类数据：远端配置、远端同步健康、远端带宽状态、项目映射，以及它们在已有 UI 流程中必要的来源 metadata 重新加载。其他 UI 偏好存储或打开配置的 I/O 可记录到后续任务，不将本轮表述为“所有 TUI I/O 均已异步化”。

### 4.2 实施步骤

1. **盘点所有入口。**至少覆盖 prepare_deferred_initial_tui、reload_remote_sources_with_history、retry_remote_config_if_due、reload_project_mappings、update_remote_config、项目合并/拆分操作、远端动作完成后的 reload，以及刷新 completion handler。
2. **建立专用请求与结果。**请求携带实际需要的对象 ID、目标值、expected revision、请求身份及范围信息；worker 返回数据和分类错误。TUI 在结果到达时合并当前交互状态。
3. **限定在途任务。**同类读取最多一个在途任务，额外读取请求合并成一次待刷新；force_history 意图不得被普通刷新覆盖。写操作串行或明确拒绝 busy，不能静默丢弃或合并。
4. **避免新瓶颈。**不要每次刷新都创建线程；不要让设置操作与长时间历史回填共用一个无差别的忙碌门。复用现有唤醒/轮询机制，使完成结果及时交付。
5. **保留现有存储入口。**继续使用 store 的 CAS、权限验证和原子发布；需要可取消等锁时，在同一锁文件和验证规则上增加或复用 try-lock/有界重试。不要绕过 store 直接读写 JSON。
6. **completion 只更新状态。**首次占位画面准备、结果应用、错误处理和重试回调均不执行目标阻塞 I/O。
7. **拒绝旧结果。**请求 ID 管任务先后，revision 管持久化版本。旧读结果不能覆盖已经应用的新写结果；已移除对象不能被迟到结果恢复。
8. **保持交互状态。**读取任务不复制整份 App。结果应用时保留当前选中项、滚动、输入和操作提示；对象消失时按现有规则选择有效位置。
9. **处理退出和不明结果。**未开始提交的排队写入在退出后不得继续执行；等锁过程能取消。已经进入原子提交的操作遵守原持久化契约，取消等待不等于回滚。退出不能无条件 join 一个阻塞等锁线程。
10. **处理 panic 和 channel 断开。**清理 in-flight 状态，保留已展示数据和适当诊断；修改结果不明时先重新读取确认，不自动重放 mutation。被 poison 的业务对象不能恢复后继续使用。

请求只携带 owned 数据及必要定位信息，不跨任务传递文件锁、mutex guard 或 &mut App。继续遵守已有锁顺序，不为多个 store 的“一致展示”引入新的跨 store 长持锁。

### 4.3 必须覆盖的验收场景

| 场景 | 期望行为 |
| --- | --- |
| 外部 helper 持健康、带宽、remotes 或映射锁 | 首次占位画面和按键处理可推进；包含恢复到 Settings 的启动方式 |
| 持锁期间连续刷新、切换页面 | worker/待办数量有固定上限；释放锁后状态追上最新请求 |
| 用户发出 mutation 后，另一进程先修改 revision | 原 mutation 冲突并提示/重读，不自动重定基，不覆盖外部修改 |
| 读 A 开始，写 B 完成，A 最后返回 | UI 保留 B，不用 A 覆盖新数据或新提示 |
| 等待期间编辑、滚动或改变选中对象 | completion 不覆盖等待期间的新交互状态 |
| mutation 等待锁时退出，随后释放锁 | 终端恢复不等待该锁；未开始的 mutation 不发生迟到写入 |
| 提交完成但 completion 丢失 | 不重复执行 mutation，不声称已取消磁盘提交 |
| worker panic、channel 断开 | 不永久 busy；不使用 poisoned 历史/缓存；仍能退出 |
| Busy、真实 I/O 错误、部分 store 失败 | 保持旧数据/错误提示的现有语义，不伪装成零用量、无来源或全部正常 |

优先用独立 helper 进程持锁和明确握手构造场景；不要依赖很短的 sleep 猜测时序。保留现有 CAS、选择恢复、poison、首帧和 PTY/ConPTY 测试的意图。

### 4.4 完成定义

- 上述目标 I/O 不再由首帧准备、事件循环、渲染或 completion handler 同步执行。
- 等锁、过期结果、退出和失败状态均有明确归属。
- 删除被替代的同步调用路径，避免新旧两套流程长期共存。
- 本轮只迁出必要职责，不顺带全面重写 App 或更换 TUI 框架。

## 5. M2 修复并收敛进程清理

### 5.1 问题与实施顺序

先修复 App Server 的精确 child 清理缺口，再收敛公共 OS 机制。调用者至少包括 bounded_process/process_tree、App Server、SSH remote_transport 和 TUI remote action。[S07][S08][S09]

四类 runner 的上层责任分别保留：短命令输出捕获、App Server RPC、SSH 协议与流控、TUI 动作编排。共用进程所有权、containment、退出观察和清理保证，不制造高参数量的通用执行器。

### 5.2 实施要求

1. **先建立 App Server 回归。**wrapper 先 fork 留下原组后代，再将主进程通过 setpgid 移到另一组，触发 RPC 超时，验证原组与直接 child 都被处理。刚启动的 child 是 group leader，直接 setsid 不能可靠构造这个场景。
2. **明确 Owned 与 Inherited。**只有 owner 能终止整组或关闭 owned Job。保留现有 TUI 继承授权、父 PID 和 OS containment 验证；无效授权继续采用独立 owned tree。
3. **保持 PID/PGID 生命周期。**向旧进程组发送信号的路径必须在 leader 被 reap 之前彻底结束。不要先 try_wait 回收，再对已释放的 PGID 发信号；取消 target 的注销和回收顺序必须可审计。
4. **杀组后仍处理直接 child。**即使杀组成功或组已不存在，也不能假定主进程已终止。把错误观察与后续回收结合，避免忽略真正的权限或清理错误。
5. **保留 Darwin 条件例外。**仅在 WNOWAIT 已证明 leader 退出且尚未回收时，处理已知的 zombie leader/EPERM 情形；不能全局忽略 EPERM。
6. **保留 Windows 顺序。**CREATE_SUSPENDED → 配置并绑定 Job → resume；绑定或恢复失败要清理 suspended child 和所有拥有的句柄。重复取消与正常完成竞态不能使用已经关闭的 Job handle。
7. **约束取消后的清理等待。**给 terminate、reap、pipe drain 和 worker completion 明确的清理边界。不得将无限 wait 移入一个最终仍被无条件 join 的线程。正常长时间远端任务继续使用自己的执行政策，不强加短超时。
8. **复用输出边界。**保留各 runner 的 framing、输出大小预算和错误分类；检查 TUI 当前 read_to_end 路径，避免绕过已有 bounded I/O 保证。新增限制要有清晰超限行为，不静默截断成功报告。
9. **保留诊断。**原始业务失败与清理失败应能同时反映；不能因为已请求终止就报告已实际回收。
10. **逐个迁移并删除重复 native 实现。**先确定公共底层契约，迁移一个调用者验证一个。若某个调用者的生命周期约束确实不同，保留薄适配，明确唯一差异，不能以复制整个底层模块解决。

普通文件锁的取消属于 M1，进程与管道取消属于 M2；两者在 TUI 退出路径集成验收。

### 5.3 回归清单

优先复用已经存在的相关测试，只为缺口补充定向回归：

- 原进程组仍有后代、直接 child 已离组时，App Server 超时能够返回。
- 正常退出但后代持有 stdout/stderr，清理不会等待永远不来的 EOF。
- 取消与正常退出交错时，不会在 reap 后向旧 PGID 发信号。
- Inherited 模式只清理自身拥有的 child，不终止 TUI、父 shell、harness 或父 Job。
- 有效继承、错误父 PID、伪造/缺失 capability 和缺失 containment 的路径符合现有契约。
- Darwin 的已退出未回收 leader 情形；Windows attach/resume 失败、子孙进程清理和重复取消。
- 超时、用户取消、stdout/stderr 超限、broken pipe 和 reader 失败均执行应有清理。
- TUI 退出时，wrapper 离组或后代持 pipe 不导致无限 worker join。

夹具必须有 readiness 握手、外层 watchdog 和最终清理。竞态测试验证可控的顺序条件，不依赖实际等待 PID 重用。不要为证明某个平台而把交叉编译当作原生运行。

### 5.4 完成定义

公共底层实现至少由两个实际生产调用者使用，其余调用者已迁移或有具体保留理由；重复 native 代码随迁移删除。四类调用者均经过所有权和清理边界审计，不能只修 App Server 后宣称整个进程子系统已经统一。

## 6. M3 清理 SQLite 唯一后端下的失效抽象

### 6.1 候选清单

| 候选 | 当前形状 | 目标 |
| --- | --- | --- |
| SourceHistoryStore::sqlite_database | Option，但始终 Some | 返回实际必有的数据库定位/句柄对象；删除无意义解包与假分支 |
| SourceHistoryStore::new_sqlite / new | 两者等价 | 合并构造入口，同步迁移内部和测试调用者 |
| HistoryRuntimeWriteReport | 只有 V2 分支 | 使用真实写报告类型或有意义的命名，去掉仅用于分派的包装 |
| HistoryStore | 实际是内存暂存 | 名称和 API 表达 observation buffer；保留暂存、redaction、节流和 revision 行为 |
| reload_since_if_stale_with_staged | 总返回 Some(load...) | 简化为实际语义；不要顺便发明新的缓存 |
| 无生产消费者的旧方法 | 只为旧包装或测试入口保留 | 核实后删除，测试转向实际生产接口 |

证据见 [S10][S21][S23]。不是所有 Option 或 V2 名称都能删除：数据库是否存在、初始化是否完成、内存降级、lease 是否取得、输出是否可用仍可能是真实状态。

### 6.2 实施要求

1. 全局列出每个候选的生产/测试调用者，再修改签名。
2. 先做行为等价的类型与接口收敛，借助编译错误迁移所有调用点；删除旧分支而不是长期加转发层。
3. 不因数据库定位对象必有，就假定数据库文件已经存在、可写或已初始化。
4. 不因只有 SQLite，就删掉只读降级、profile/ownership 验证或初始化回执检查。
5. 改名只影响内部符号，不改 history-v1/history-v2 目录、schema、namespace、持久化枚举值或 JSON 字段。
6. 本轮不修改 SCOPES 的事务机制、SQL 键结构、generation 语义或迁移状态机。这些放入 R3。
7. HistoryRuntime::load_v2_summary_backfill_attempt 在审查基线只有测试调用；若现状仍如此，可转向实际生产只读接口，不把它报告为已经发生的 UI 阻塞。
8. 对内部 API 的判断遵守仓库“库目标支持程序和测试，pub 不自动代表第三方 SDK”的规定。确有外部契约证据时保留所需兼容入口并说明，避免自行扩大 SDK 范围。[S03]

### 6.3 验证与完成定义

- 编译和相关存储测试通过；重点检查缺失数据库、只读降级、暂存 overlay、SQLite 初始化、redaction、revision 和写入失败。
- 对简单别名、单分支包装删除优先使用现有回归，不新增只证明签名改动的测试。
- 记录删除的接口与调用者数量、净代码变化、保留的真实可选状态。
- 没有引入新数据格式或需要真实用户数据迁移的变化。

## 7. M4 验证与交付

### 7.1 验证顺序

1. 每个行为修复先用受影响测试证明问题与修复；类型清理运行对应既有回归。
2. M1/M2 合入后统一检查 TUI 退出路径，不把两个任务各自通过当作集成通过。
3. 稳定批次运行格式、Clippy 和相关原生平台完整验证；遵守当前仓库脚本与 .agent 环境说明。
4. 无可用平台时记录 blocked/not run、具体错误、已有替代证据和剩余范围。继续其他可完成工作，不循环触发 hosted CI。
5. 若执行会话已授权提交、推送及集成检查点，按照 scripts/run-ci.py 及仓库流程执行一次对应 SHA 的检查点；重用适用的同 SHA 结果。版本 tag 只用于发布。

本轮修改涉及锁、进程及 Windows 原生代码时，应按项目要求覆盖相关 Linux、macOS、Windows 原生行为；没有修改到的平台代码也要说明实际判断依据。编译成功、Docker 构建或 VM 启动不等于对应运行测试通过。[S03]

### 7.2 命令参考

以下命令在仓库根目录执行。TEST_NAME 是需替换为实际测试名/模块过滤器的占位符，执行前核对当前脚本参数。

~~~bash
# Linux Docker：日常定向验证
sh scripts/test-linux-docker.sh --filter TEST_NAME

# macOS 原生；共享 Unix 脚本也被 Linux CI 使用
sh scripts/verify-unix.sh --filter TEST_NAME

# 批次稳定后的完整本地验证，按当前机器和仓库要求选择
sh scripts/test-linux-docker.sh
sh scripts/verify-unix.sh

# 直接使用 Cargo 的补充检查，不能替代必要平台行为测试
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
~~~

Windows 原生仓库入口是 scripts/windows/verify.ps1；支持 TestFilter。使用实际安装的 PowerShell，并遵循 docs/windows-testing.md。在 macOS 的既有 UTM 环境上，按 AGENTS.md 使用 scripts/macos/test-windows-utm.py 的 doctor/focused 流程；不要假定文档示例中的用户名就是本机账户。[S22]

如已进入获授权的 hosted 检查点：

~~~bash
python3 scripts/run-ci.py --dry-run --local-results '填写本次各平台结果、日志和缺口'
python3 scripts/run-ci.py --local-results '填写本次各平台结果、日志和缺口'
~~~

运行后核对返回的 run ID、完整 headSha 和实际 job/step 结果。原基线的绿色 CI 不证明新代码正确。失败先归类和定向复现，不反复重跑整个矩阵。[S03]

### 7.3 验收指标

| 指标 | 记录方式 |
| --- | --- |
| 目标 TUI I/O 的 UI 线程调用数 | 审计 M1 清单，结果应为 0；不夸大为所有 UI I/O |
| 读取并发和待办上限 | 记录实际限制；持锁压力场景验证不随请求数增长 |
| 取消/退出 | 记录项目测试采用的边界和实测结果，区分请求取消、提交完成、子进程回收 |
| 进程底层复用 | 列出调用者、删除的重复块、仍保留的具体平台差异 |
| SQLite 无效抽象 | 列出已删除接口、假分支及保留理由 |
| 主实现净变化 | 生产、测试、脚本分别统计；排除纯移动、改名和格式化 |
| 外部契约 | 列出 CLI/JSON、协议与磁盘格式保持情况及相关回归 |
| 验证证据 | 完整 SHA、dirty snapshot、平台/架构、工具链、命令、测试数量、结果和日志位置 |

不设“必须减少某个百分比”的硬指标，也不以删除测试达成行数目标。新防护可能增加少量代码，应同时报告实际退役的重复职责。

### 7.4 最终交付

在仓库中提供一份简短执行记录，建议路径为 docs/refactoring-round1-results-2026-12-02.md；若实际完成日期不同可调整文件名。至少包含：

- 实际起止 commit、工作区情况、各 M 任务完成状态；
- 每项问题的确认/修复/已不存在情况；
- 修改文件、关键接口和调用链变化；
- 新增或复用的行为测试及结果；
- 三平台已运行和未运行范围；
- 生产实现与测试的变化，纯移动另列；
- 未解决问题、具体原因及下一轮建议；
- 如已推送/运行 CI，附对应 commit/run 链接。

完成本轮后以事实汇报，不自动转入第 8 节全部后续任务。是否开展下一轮由后续实际任务范围决定。

## 8. 后续路线图

以下覆盖此前审查中的其余建议，保留为下一轮选择依据。

### R2 应用边界和展示投影

**目标：**CLI、TUI、recorder 共用业务操作；本地模型不依赖远端 wire DTO；一轮刷新只生成一次最终展示投影。

| 子任务 | 修改方向 | 验收 |
| --- | --- | --- |
| R2.1 CLI 变薄 | 参数、输出和退出码留在 CLI；手动同步、recorder 主循环迁入应用模块 | 手动/自动同步共用主流程，政策差异显式传参 |
| R2.2 TUI 业务状态迁出 | 将 TuiHistoryStore、调度和远端业务合并收进已有应用/投影边界 | App 按 UI owner 组合状态，不再直接编排存储与远端业务 |
| R2.3 一次 completion 一次投影 | 合并本轮本地、远端 live、远端历史更新后统一生成展示数据 | 同一交付最多一次最终合并，缓存失效和选择恢复集中 |
| R2.4 数据准备离开 render | OverviewRows、TrendsReport、PreparedSummary 按数据/选择变化更新 | 重绘不反复扫描完整任务树或重建报告 |
| R2.5 本地证据脱离 wire | 将摘要、事实、覆盖度和归属计算放入纯业务模块 | 本地采集无 RemoteSessionDigest 依赖，网络边界单独转换 |
| R2.6 内部命令类型化 | 轻量操作调用类型化应用函数；保留必要子进程隔离 | 内部结果使用明确 DTO/错误类别，减少依赖英文 stderr 的控制逻辑 |

现有 summary_report、trends、history_application 是可复用的基础，不再并行建设另一套大框架；本地证据对 wire DTO 的依赖也应在这轮收敛。[S11][S13][S24][S25]

当前 replace_displayed_collection、replace_remote_live_states 和 replace_remote_overview_history 分别复制并合并快照；优化必须保留本地 baseline 的幂等语义、partial 来源区分、generation/source selection 校验和选择位置恢复。[S12]

长历史回填先保留现有并发语义；只有测量证明明显阻塞实时刷新后，再考虑有界分批，让实时任务在批次之间执行，不立即引入多个并发写者。

### R3 存储调用方式与查询失败边界

**目标：**显式事务、业务化存储 API、更有效的热点查询；逐条调用链迁移。

1. 由业务编排显式建立各阶段所需的 HistoryRead/HistoryWrite 或现有数据库事务对象，内部显式接收上下文，逐步退役 thread_local SCOPES。[S14]
2. 从 commit_local_observation、apply_remote_page、activate_fact_batch、query_history 中选一条完整链路先做，先列明事务与锁边界，再逐段迁移。显式上下文不等于整个业务操作一个大事务：本地 revision high-water 预留与 observation 数据及 committed projection revision 发布，仍是两个独立持久提交，保留跨越它们的 source coordination lock；编号允许留空洞，不能因回滚而复用。差异准备、远端交换、配置发布和必要的 fsync 等阶段不得被整体包入长写事务；保留现有权限和“SSH 等待期间不持本地写事务”约束。[S26]
3. 上层用 source/generation 等业务标识访问存储，旧路径键格式留在存储内部。先不改磁盘格式。
4. 对热点 prefix 查询验证 query plan 和实际数据分布。当前 substr(state_key,1,length(?1))=?1 在隔离 SQLite 3.53.1 同 schema 实验中为 SCAN history_state；这不等于项目 bundled SQLite 或真实用户库的耗时测试。[S15]
5. 按收益选择正确的范围查询或有限的索引列；复杂 payload 可保留 JSON，不需要全面正规化或更换数据库。涉及 schema 变化时单列迁移和回退行为。
6. 将旧 recorder/服务注册与迁移的编排上移到启动用例，存储接收仍持有必要锁的已验证上下文，不能改成裸 bool。[S16]
7. 单独改进 quota 与 usage 的失败边界：额度失败时允许独立可读的 token/项目历史继续返回，依赖额度窗口的结果明确降级。此项改变失败展示，必须单独说明并验证 CLI/TUI/partial/退出码行为。[S17]

R3 不删除 facts、generation、revision/tombstone、来源身份或完整性验证；它们不是“用了 SQLite 就没有用途”的重复数据。[S02]

### R4 生命周期、启动成本和兼容边界

1. 将 BuildIdentity、ReleaseManifest、版本比较和公共验证归入发布身份模块。
2. 本地安装/激活归本地生命周期；remote_agent_manager 只负责 SSH 侧准备与调用；service 后端执行明确的服务规格。[S18]
3. 先将受管入口的整文件哈希改为流式哈希，保留权限、类型、大小和内容校验；用同一 Release 对比受管入口与直接版本程序的启动时间、I/O 和峰值内存。[S19]
4. 测量显示有必要后，再评估小 launcher 或运行时校验策略。调整校验保证属于明确行为决策，不作为默认删代码措施。
5. 梳理真正需要支持的旧版本、时间编码和数据格式。保留进入持久化键/指纹的稳定 codec；超宽年份、旧闰秒等兼容责任是否收窄，依据真实契约决定。[S20]
6. 对 CI 测试只收缩纯布局耦合；保留 SHA、发布 gate、触发器和实际验证契约，不为精简源码而改坏已有发布流程。[S03]

后续的轻量架构仍保持单 crate：核心计算、采集、存储、同步、应用编排、平台生命周期和 CLI/TUI 各有明确职责。未来是否拆 crate，以实际依赖方向和独立构建需求决定。

## 9. 常见误实施与纠正

| 容易出现的结果 | 应采取的做法 |
| --- | --- |
| 把同步文件锁移到线程，但退出无条件 join | 让等待支持取消/有界重试，明确尚未开始和已经提交的 mutation |
| 每个 UI 事件创建一个 worker | 同类读取限在途数量，合并读取意图，写操作独立有序 |
| worker 执行前重新读取最新 revision 再 toggle | 使用用户发出操作时捕获的对象、目标值和 expected revision |
| 只抽三个 ProcessTree，实现最短者作为标准 | 审计含 TUI 在内的四类调用者，吸收 owned/inherited、PID/handle 和平台保证 |
| 调用 kill 成功就报告清理完成 | 区分已请求终止、已观察退出、已回收以及清理失败 |
| 删除所有 Option 或 V2 名称 | 只移除已证明无选择意义的抽象，保留真实不可用状态和持久化标识 |
| 把 HistoryStore 认作旧磁盘后端 | 保留内存暂存和降级，只调整真实职责表达 |
| 将大量方法搬到 tui 子文件但继续共享整个 App | 按数据与副作用的 owner 收拢职责，缩小调用方可见接口 |
| 取消完整去重以快速减少行数 | 本轮保持既有产品能力；功能收窄不在此次执行范围 |
| 删除/忽略失败测试或反复重跑直到通过 | 定位产品、测试或环境原因，使用针对性证据 |
| 用旧 CI 或交叉编译宣称新平台运行通过 | 所有结果对应本次源码身份与真实运行平台 |

## 10. 可复制的本地交接提示词

在 ghostroller/codex-usage-monit 中按 docs/codex-usage-monit-refactoring-plan-2026-12-02.md 执行本轮 M0—M4：先核对实际 HEAD 和仓库规范，再处理 TUI 阻塞 I/O、进程清理与底层复用、SQLite 无效后端抽象。保留全部功能、跨源去重、CLI/JSON 和存储格式；可并行分工，由主 agent 整合共享文件。完成针对性回归及必要平台验证，交付修改、净删减、测试证据和剩余问题；后续 R2—R4 留作下一轮。

## 11. 固定基线证据

引用均指向本次审查提交；本地执行时按当前 HEAD 重新定位符号。

[S01]: https://github.com/ghostroller/codex-usage-monit/actions/runs/45098932119
[S02]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/docs/refactoring-proposal-2026-09-26.zh-CN.md#L3-L5
[S03]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/AGENTS.md
[S04]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/tui.rs#L3289-L3461
[S05]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/tui.rs#L9384-L9404
[S06]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/private_state_store.rs#L149-L202
[S07]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/app_server.rs#L222-L325
[S08]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/remote_transport.rs#L2465-L2508
[S09]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/tui.rs#L11820-L11924
[S10]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/source_history.rs#L1004-L1021
[S11]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/history_application.rs
[S12]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/tui.rs#L6348-L6488
[S13]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/source_export.rs#L111-L195
[S14]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/source_history/database.rs#L253-L339
[S15]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/source_history/database.rs#L1210-L1238
[S16]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/history_runtime.rs#L1013-L1086
[S17]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/history_query.rs#L562-L583
[S18]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/remote_agent_manager.rs#L625-L780
[S19]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/update.rs#L1867-L1908
[S20]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/time.rs
[S21]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/history.rs#L913-L984
[S22]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/docs/testing.md
[S23]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/history_runtime.rs#L93-L99
[S24]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/summary_report.rs#L623-L641
[S25]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/trends.rs
[S26]: https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/source_history/sqlite_local.rs#L122-L164

便于直接核对的入口：

- [审查基线提交](https://github.com/ghostroller/codex-usage-monit/commit/9af0ec94034c63ffe80bde9e6e459723b54d9c39)
- [测试流程][S22]
- [Rust 风格与 poisoned-state 规则](https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/docs/rust-style.md)
- [内存暂存实际定义][S21]
- [受管启动完整性校验](https://github.com/ghostroller/codex-usage-monit/blob/9af0ec94034c63ffe80bde9e6e459723b54d9c39/src/update.rs#L249-L270)


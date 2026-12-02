# R2—R4 重构记录

R2—R4 从 `7cd9ffe7c21a59c04c87a84f8fd63a34a393e6e7` 开始。实施分支为 `codex/refactor-r2-r4`，最终验证提交为 `d24294c2ea2a7d66ba51f031a7b4fc82bf5f643d`。此前 M0—M4 的同一 SHA 已推送，手动 CI 的 Linux、Apple Silicon macOS、Windows 和依赖审计均通过。原生 macOS 作业运行了离开原进程组的 wrapper、未回收组长、退出信号恢复 terminal modes 和真实 PTY 键鼠与缩放测试。[M0—M4 CI](https://github.com/ghostroller/codex-usage-monit/actions/runs/46718867584) · [macOS 日志](https://github.com/ghostroller/codex-usage-monit/actions/runs/46718867584/job/142898450129)

## 修改及兼容边界

| 范围 | 实际行为及验证点 |
| --- | --- |
| R2 应用入口 | 交互历史会话在 `history_application::interactive` 管理暂存、刷新期限和来源查询。CLI 的手动同步及 recorder 运行逻辑各有应用入口。手动和自动来源同步共用事实补录的带宽许可、执行及结算，保留各自的配置版本围栏与调度策略。TUI 增加和编辑主机与 CLI 使用同一个配置事务，保留 revision 和取消检查。 |
| R2 投影 | 每轮交付收齐本地结果、远端 live 和远端历史后才从本地基线投影一次。各来源读取告警可独立恢复。任务与轮次行、TrendsReport、PreparedSummary 在绘制前准备。来源或 generation 过期的交付仍由原有围栏丢弃。 |
| R2 数据契约 | 本地证据模块承担摘要、覆盖、归属、指纹及事实绑定验证；导出边界转换到远端协议。已有时戳字节和摘要指纹继续按原样生成。 |
| R3 存储 | 选取 `activate_fact_batch` 贯通显式 SQLite 连接。准备阶段完成后，预验证读、候选写、受配置锁保护的 nowait CAS 发布和清理保持独立。实测 1 次读事务、3 次写事务、0 次隐式嵌套复用。原有本地 high-water 预留、来源锁、回滚和持久化键格式继续有效。其余事务路径仍可使用原 scope。 |
| R3 失败及恢复 | 账户额度记录损坏时，Summary/Trends v1 JSON 返回可读的 token、项目及告警，CLI 使用 partial 退出码 2。依赖额度的周窗口与估算降级。跨源副本仍只计一次。TUI 不缓存此次 partial，修复原记录且 projection revision 未变化时也能重新查询。 |
| R3 启动 | 启动用例负责旧 recorder 与当前用户的服务注册检查。SQLite 切换须持有真实 recorder 单例、服务注册协调锁和 writer lease，已有快速回执路径继续校验。 |
| R4 生命周期 | 发布模块持有 build identity、manifest 与版本校验。本地准备、安装和激活在 update/installation，远端管理器负责 SSH 侧。受管入口在已验证并有大小上限的文件句柄上流式计算 SHA-256。 |
| R4 兼容及 CI | 继续支持已持久化的 v2 证据、来源水位、删除会话时戳、历史闰秒和有符号年份。保留 bootstrapping schema 1、协议 5 和服务升级最低版本约束。工作流测试放宽无语义的 YAML 键顺序，继续检验触发器、准确 SHA、依赖、发布闸门和 smoke 命令。 |

## 实测收益

bundled SQLite 3.54.1 的合成分布为 2,054 条状态键，查询命中 16 条。`EXPLAIN QUERY PLAN` 对新的两个范围查询均给出 `SEARCH history_state USING PRIMARY KEY (state_key>? AND state_key<?)`。键列表的 VM 指令由 10,313 降为 81，键与 payload 由 10,329 降为 97。这里的单位为 SQLite 指令数，数据来自具备干扰来源的 fixture。

Linux x86_64 使用产品提交 `129cb7f` 构建的同一 release 配对调用 `-V`。直接入口和受管入口的版本、build ID 和 SHA-256 一致。测试在隔离安装目录交替测量 31 对。其后 `d24294c` 只调整 Windows 集成测试的等待谓词，两者的 release 构建输入相同。二进制 23,034,104 字节，SHA-256 为 `8bcee95fa20929393cf864eef8ddd3b365e218005d0d28891b11858e5844f721`。时间单位为毫秒，RSS 为峰值 KiB，I/O 为中位数字节数。

| 条件和入口 | 耗时 p50 / p95 | RSS p50 | 逻辑读 | 内核记录的存储读 |
| --- | ---: | ---: | ---: | ---: |
| 热缓存，直接 | 1.43 / 1.93 | 5,324 | 9,286 | 0 |
| 热缓存，受管 | 32.63 / 36.28 | 5,684 | 46,086,952 | 0 |
| 请求丢弃文件页，直接 | 11.48 / 12.90 | 5,508 | 9,286 | 22,269,952 |
| 请求丢弃文件页，受管 | 49.00 / 56.96 | 6,208 | 46,086,952 | 46,071,808 |

测试只向内核请求丢弃两份私有可执行文件的文件页。托管入口仍须读取两份映像，流式哈希主要节省峰值内存。更换小 launcher 涉及各平台打包、签名和安装，缓存校验结果会改变每次启动的内容验证保证，本轮保留双份校验。使用相同 LF 源文件和构建环境，M0—M4 基线、仅叠加 R4、最终 R2—R4 三者受管热启动的 p50 分别为 46.05、31.95、32.63 ms，对应峰值 RSS 分别为 27,824、5,784、5,684 KiB。三种制品各测两种缓存条件，共 372 个独立样本，原始数据在 `r4/perf-final-comparison.json`。[复现命令及指标定义](testing.md)

## 变更量及回归修复

相对 M0—M4 检查点，截至最终验证提交共涉及 51 个文件，Git 计入新增 8,219 行、删除 6,692 行，净增 1,527 行。这一口径包括模块移动、测试、脚本和说明。按与首轮相同的 Rust 语法树分类计算，生产 Rust 净增 630 行，测试 Rust 净增 700 行。首轮单独核算的生产 Rust 净减 451 行。

原有 TUI 历史会话、刷新调度和远端叠加迁出 `tui.rs`；同步与 recorder 入口迁出 `cli.rs`；证据计算迁出 `source_export.rs`。三处边界的精简不能相加当作消失的实现。新增实现包括按输入复用的视图、显式事务和类型化配置操作，新增测试覆盖了原有测试没有区分的状态。

首个集成提交 `181c4f3` 暴露了历史桶更新后仍渲染旧计数的问题。修复后同时检查三个写时复制序列的共享身份、告警、只读状态与报告的时间边界，原用例继续要求 96 个桶变成 95 个时显示缺口。另以实际分类计数验证 128 个任务在仅改变焦点的重绘中不会为状态栏重扫。服务测试改用与启动入口一致的已持有 recorder 锁；计数测试同时覆盖嵌套读、写；CLI fixture 按已有的来源限定项目标签断言。原生 ConPTY 全套还捕捉到单次点击过早的问题。Windows fixture 现等待 Settings 同时显示新建控件和实际配置值再点击；鼠标、SSH 错误、事件日志和退出断言均保留。

## 验证输入和命令

以下本机日志相对工作区根目录位于 `target/verification/`。使用 Rust 1.97.0，Cargo 依赖及测试使用隔离的本地目录。Linux 已核对 301 个 Git 条目的内容和权限位，清单 SHA-256 为 `8e405f12b33d01394c40a15bec77509a1657aee44af13bbefd3ff0e721368d08`。macOS 交叉编译在 Windows 上使用既有 Apple SDK 和 Zig，命令为 `cargo-zigbuild check --offline --locked --all-targets --target aarch64-apple-darwin`，退出 0，耗时 0.74 秒（复用前一次全目标编译缓存），日志为 `r234/macos-cross-d24294c.log`。

Linux x86_64 用 `rust:1.97.0-bookworm`、非 root 用户、离线 Cargo 缓存和 PID 1 回收器运行 `sh scripts/verify-unix.sh`，返回 0。13 个 Rust 目标合计 2,289 通过、0 失败、3 个既有忽略，真实 PTY 3/3。Python 分别运行 86 项（6 项按平台跳过）和 10 项。fmt、Clippy、发布预览、安装器及离线 CLI smoke 全部通过。完整 Docker 命令、运行日志分别为 `r4/linux-integrated-d24294c-command.log` 和 `r4/linux-integrated-d24294c.log`。

Windows x86_64 使用 PowerShell 7.6.9 和本机专用的私有测试目录。两个命令分别产生 `r234/windows-full-d24294c.log` 和 `r234/windows-smoke-d24294c.log`。

```powershell
$env:CARGO_NET_OFFLINE = 'true'
$env:CARGO_BUILD_JOBS = '4'
$env:RUST_TEST_THREADS = '4'
$env:GIT_CONFIG_COUNT = '1'
$env:GIT_CONFIG_KEY_0 = 'safe.directory'
$env:GIT_CONFIG_VALUE_0 = (Get-Location).Path.Replace('\','/')
$targetDir = Join-Path (Get-Location) 'target/verification/subagent-output-speed/isolated-build'
$runner = @('-NoProfile', '-File', 'scripts/windows/verify.ps1',
    '-TestTempDir', (Join-Path $env:USERPROFILE 'mrt-round1'),
    '-CargoTargetDir', $targetDir, '-CargoBuildDir', $targetDir)
pwsh @runner -SkipSmoke
pwsh @runner -SkipTests -SkipFormat -SkipClippy
```

Windows 两个命令均返回 0。fmt、全目标 Clippy、13 个 Rust 目标全部通过，合计 2,244 通过、0 失败、5 个既有忽略；真实 ConPTY 3/3，版本和离线 JSON smoke 通过。同时使用已编译的最终测试二进制，将新建远端的鼠标单击、SSH 错误及日志断言连续重跑五次，五次全部通过，日志为 `r234/windows-conpty-repeat-d24294c.log`。

## 首次验证时的剩余范围

- 本轮原生 macOS 运行证据对应 M0—M4 的确切 SHA。R2—R4 在本机验证了 Darwin ARM64 的编译；最终提交的 Darwin 运行时验证留待相应集成检查点。本轮只对用户指定的 M0—M4 SHA 派发过一次托管 CI。
- Windows 的全量 Rust 运行与 smoke 使用独立入口。本机保护已有监视器进程的 ACL 修复脚本未在 R2—R4 全部重跑；M0—M4 的托管 Windows 作业已通过 10 项权限修复合约。Windows 忽略项涉及本地合成测量、真实用户历史、注册计划任务及另一个可信版本的二进制。
- 本轮选取事实发布完成显式事务迁移，其余业务链仍有 `SCOPES` 使用。前缀查询测量来自可重现的合成分布，启动测量来自 Linux x86_64，本报告未推算真实用户数据库的延迟或其他平台的启动耗时。

## 补充验证与事务迁移

在 Apple Silicon macOS 15.7.2 上对干净的 `d24294c` 运行了 `sh scripts/verify-unix.sh`。该次运行覆盖了子进程组退出、子孙进程持有管道、终端断开、信号退出恢复终端模式、真实 PTY 键鼠输入与调整窗口大小，并通过离线 CLI smoke。日志位于 `target/verification/close-gaps/mac-d24294c.log`。

后续补缺提交移除了保存 SQLite 连接的线程局部 `SCOPES`。统一历史查询及缓存版本检查显式共享只读快照；本地观测、远端页与游标、发布与回收、隐私资料切换、来源清除，以及初始化保留数据的写入都显式传递连接。数据库只在线程内记录活动数据库路径，用于拒绝同一数据库的根事务重入。源协调锁仍跨越独立的本地高水位预留和数据发布，失败留下的编号不能复用。远端旧代回收在新代及其游标持久提交后执行，重试回收时只修改持久状态里的回收队列。

Windows 原生回归比较了相同 fixture 的前后计数。空 digest 的首次本地观测原先重入 9 次，完整来源的重试原先重入 18 次；显式连接下两者均为零。每个场景仍需要一个用于准备的读连接和两个分别提交的写连接。基线与变更后的逐项日志位于 `target/verification/observation-gaps/`。真实用户历史基准仍由用户在选定的数据集上主动运行。

## 合并后补充实测

以合并提交 `a303825` 为基线，手动与自动同步现在由同一用例依次执行预检、预算预留、聚合交换、结算、事实补齐及最终发布。自动同步保留每个阶段的来源选择围栏，手动同步保留预算覆盖和独立健康提示。项目描述和 Git 证据使用来源模型，原有协议名称和序列化形式继续可读。远端 ingest 存储先将游标的持久化键与经过验证的内容绑定，再交给现有页提交事务。

在 Windows x64 上使用 bundled SQLite 3.54.1 测量一个只读的内存快照，其中有 2 个来源、22 个状态键、22,659 条记录和 9 个记录命名空间。每组查询交错执行 15 对，两种查询产生的聚合值及行数一致。

| 查询及有效范围 | VM 指令，原查询 → 范围查询 | 中位耗时，原查询 → 范围查询 |
| --- | --- | --- |
| 远端 generation 目录，命中 4 个键 | 129 → 33 | 6.8 → 3.6 µs |
| ingest 游标，命中 2 行 | 127 → 27 | 6.4 → 1.4 µs |
| facts 容量，来源有 1,309 行 | 7,882 → 22 | 2.706 ms → 24.4 µs |
| facts 容量，来源有 16,822 行 | 100,959 → 22 | 8.396 ms → 24.3 µs |

容量检查现在直接使用 `facts/` 子树的主键区间。样本中的两个来源均无 facts。另有非空夹具验证多行同代、相邻前缀和 GC 豁免。耗时反映该快照上的热查询。复现条件见[测试流程](testing.md)，本机匿名输出位于 `target/verification/r3/representative-prefix/windows-real-prefix.log`。

交互刷新现在共用初次与后续采集的历史交付路径。Overview 根据已发布快照建立窗口索引，折叠行的用量随数据、窗口或显示设置更新。含 128 个会话的测试在首次显示折叠根时访问 128 个节点，随后切换焦点并重绘时访问 0 个。Summary 复用项目排行、图表序列及当前终端尺寸的栅格。移动选择保留排行和栅格，调整窗口尺寸只重新栅格化，切换指标、时间粒度或项目范围则重新准备图表。

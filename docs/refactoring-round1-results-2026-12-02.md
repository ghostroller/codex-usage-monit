# 第一轮重构执行记录

2026-12-02。范围为[计划中的 M0—M4](codex-usage-monit-refactoring-plan-2026-12-02.md)。

## 基线和约束

开工时本地 `main` 干净，HEAD 为 `98abaf25bbd509de488854ba115044f756811990`。GitHub 的 `main` 指向审查基线 `9af0ec94034c63ffe80bde9e6e459723b54d9c39`。本轮修改在本地三个 Ultrafast 和输出速度相关提交之上完成，最终提交为 `7cd9ffe7c21a59c04c87a84f8fd63a34a393e6e7`，已推送到 `codex/refactor-m0-m4`。仓库原先没有计划文件，本轮按附件原文补入。核对了 `AGENTS.md`、Rust 风格和测试流程，以及指定直接使用 Windows 本机验证的 `.agent/environment.local.md`。

提交检查点只发起一次 CI，GitHub 记录的 head SHA 与提交一致。Linux、macOS、Windows 和依赖审计四项成功。下文的 `target/verification` 证据为工作区本地日志。[完整 CI](https://github.com/ghostroller/codex-usage-monit/actions/runs/46718867584)

## 修改

| 项目 | 实际调用链与行为 |
| --- | --- |
| M1 · TUI 设置和来源 | 首帧、进入 Settings、刷新交付、重试和远端操作完成后只登记读取意图。独立设置线程通过原有 store 读取配置、健康、带宽、映射和所需 metadata。UI 用当前选中项和当前对话框合并结果。这个线程独立于历史回填。 |
| M1 · 写入和退出 | 一个在途请求，至多一个待处理的远端读取、一个映射读取和一个控制操作。重复读取合并并保留强制重读 metadata 的意图。第二个写操作收到 busy 提示。提交携带用户操作时的对象、目标值和 revision。退出先标记取消，锁等待使用原锁文件的 try-lock 和取得锁后的身份验证。已进入提交的写操作遵守原有持久化约定。 |
| M2 · 进程 | `process_tree` 独占 child 和 Unix 进程组或 Windows Job。Unix owned 组在 reap 前完成最后一次组信号，随后单独处理直接 child。Windows 在挂起状态配置并加入 Job 后才恢复。Inherited 路径只清理直接 child。短命令、Git、App Server（含桌面代理）、SSH 和 TUI 远端动作使用这套机制，各自保留协议、错误分类及执行时限。 |
| M2 · TUI 退出 | TUI 不再跨线程保存裸 Job handle 或 PGID。远端 helper 复用有界命令的双管道读取，每条输出流上限 4 MiB，超限返回错误。正常执行由远端操作决定时长。退出留给动作线程最多 1 秒清理，公共 owner 对超时回收单独报告。 |
| M3 · 唯一后端 | `SourceHistoryStore::sqlite_database()` 返回必有的定位对象，文件存在性、权限和初始化回执仍单独检查。19 处重复构造器调用迁移到 `new`。移除单分支的运行时写报告、统一查询后端标记、重复的持久化读取和仅用于转发的回填接口。写入直接返回 `LocalObservationWriteReport`。 |
| M3 · 暂存 | `ObservationBuffer` 表达内存暂存职责。保留脱敏、revision、节流、只读降级、精确来源选择和已暂存 observation 的 overlay。持有锁的 worker panic 后，原有禁止重用及退出 flush 的契约继续适用。 |

按首帧、Settings 导航、重试、刷新交付和远端动作完成五条路径复查，事件线程直接调用目标 store 或读取来源 metadata 的次数为 **0**。UI 偏好保存和打开配置沿用原路径。新增主机时，配置读取成功后才同时发布完成提示、选择和可用的 `C` 操作。等待期间改选的主机优先。

进程所有权集中在 [process_tree.rs](../src/process_tree.rs)，非阻塞管道在 [bounded_process.rs](../src/bounded_process.rs)。短命令、Git 证据采集、SSH 和 App Server 共用底层读管道。Git 保留自己的 100 ms 排空期限。桌面代理在 stdin 写满时仍能响应取消。App Server 给读线程 250 ms 自然退出时间，超时后报告原因、发出停止信号，再等最多 250 ms 确认。Unix 在保留 leader 身份时发出最后一个组信号，Darwin 的 EPERM 例外仍要求先证明 leader 已退出且可回收。

[设置 worker](../src/tui/settings_io.rs) 和 [TUI](../src/tui.rs) 承担 M1，原有配置、映射、健康和带宽 store 继续负责文件身份、加锁和提交。M3 迁移了 146 个 `sqlite_database()` 的假可选调用点，包括 136 个解包、8 个错误分支和 2 个条件判断。`HistoryRuntimeWriteReport` 的 18 处引用和 `UnifiedHistoryBackend` 的 4 处引用已清理。[历史运行时](../src/history_runtime.rs)、[查询](../src/history_query.rs)、[来源历史](../src/source_history.rs) 及其调用者继续使用现有磁盘目录、schema 和持久化键。跨源 facts 去重、分叉合并、CLI 参数、JSON 字段、退出码和协议版本保留原契约。

## 验证证据

Windows x86_64 MSVC 使用 Rust 1.97.0、PowerShell 7.6.9 和私有临时目录。仓库入口分开执行格式、Clippy、全部 Rust 目标和 CLI smoke，两次退出码均为 0。13 个 Rust 目标合计 **2,234 通过、0 失败、5 项既有忽略**，含 3 项真实 ConPTY。忽略项为计划任务注册、3 项手工测量、需要另一可信版本的便携启动器用例。程序版本和离线 JSON smoke 通过。ACL 修复合约的环境限制见下节。[Windows 全目标日志](../target/verification/round1-20261202/windows-delivery.log) · [CLI smoke](../target/verification/round1-20261202/windows-smoke.log)

Linux x86_64 使用 `rust:1.97.0-bookworm`、非 root 用户和 PID 1 回收器，在离线容器中运行 `sh scripts/verify-unix.sh`，完整入口返回 0。13 个 Rust 目标合计 **2,279 通过、0 失败、3 项既有忽略**，其中 PTY 3 项全部通过。Python 两组分别运行 86 项和 10 项，6 项按平台跳过。格式、Clippy、发布预览比对、安装器、版本命令和离线 JSON smoke 均通过。输入 tar 的 SHA-256 为 `349982d9f941033d0e0bda884ced06d81d0daded0194f0e828e33ababa08c0c3`，包含路径、内容及权限位的清单 SHA-256 为 `ecf0cb4d2ee974f989b2987d451a7cb3c659aaead239b9d55a27faf94c6955a9`。[完整命令](../target/verification/round1-20261202/linux-delivery-command.log) · [Linux 日志](../target/verification/round1-20261202/linux-delivery.log)

在原 HEAD 上仅加入持锁 ConPTY 回归，健康锁在 TUI 启动前已由测试进程取得，8 秒内没有显示恢复的 Settings 首帧。日志为 `baseline-pty-private.log`。新回归分别持有健康、带宽、remotes 和项目映射的锁直到 TUI 确认退出。

Linux 基线用握手确认 wrapper 已离开原进程组、后代仍占据该组，再触发 App Server RPC 超时。原 HEAD 超过 2 秒的清理断言，12.15 秒后才由夹具 watchdog 收尾。日志为 `linux-red.log`。

Windows 单独验证 M3 的 147 项存储测试全部通过，用时 327.25 秒。这次隔离快照为 `9e857a15fcf63147f1c74cd1aeb11eaefb033497b196d28b000f81c5ae4f5b17`，命令和日志见 [M3 运行记录](../target/verification/round1-m3-98abaf2/run.txt)。覆盖内容包括 SQLite 初始化、真实缺失状态、staged overlay、只读降级、脱敏、写入 revision 和副本去重。

| 验收行为 | 对应回归 |
| --- | --- |
| 持锁时可操作，释放后追上新配置 | `restored_settings_handles_navigation_and_quit_while_store_is_locked` 和 `remote_config_busy_reload_keeps_snapshot_and_retries_without_blocking_actions`。前者依次持有四种锁直到退出，后者检查 remotes 释放后刷新。 |
| 有界读取、过期结果、CAS、输入和选中项 | [worker 测试](../src/tui/settings_io.rs) 覆盖合并、panic、丢回执及不重放。[设置交互测试](../src/tui/tests/settings_io.rs) 覆盖 revision 冲突、等待期间编辑、空值和失败状态，以及完成提示出现后的首个按键。每份读结果被消费后才允许派发下一项写操作。 |
| 取消时不迟到写入 | `settings_io_cancel_after_os_contention_does_not_enter_commit` 在操作系统报告锁争用后触发取消，再释放锁。`settings_io_held_lock_cancel_has_no_late_write_or_unbounded_join` 检查退出和磁盘内容。 |
| 终止、回收及有界 I/O | 基线 RPC 回归在修正后的 Linux 中 0.13 秒通过。另覆盖 leader 未回收时的组清理、Windows Job 赋值及恢复失败、管道写端由其他进程持有、桌面代理 stdin 饱和、SSH 取消和 TUI 输出超限。 |
| 存储与外部输出 | 复用 SQLite 初始化、ownership、redaction、staged overlay、只读和 poisoned history 测试。真实可执行文件的 `real_binary_exposes_summary_trends_and_unified_health_json` 与各平台离线 CLI smoke 覆盖 JSON 输出。 |

本地实现与验证以 `98abaf25bbd509de488854ba115044f756811990` 为基线。以下证据记录提交前的工作区快照。R2 的投影与业务迁移、R3 的事务和查询、R4 的生命周期与启动开销属于后续批次。

## 核算方式

相对上述 HEAD，按语法树把 Rust 测试模块、测试函数与独立测试文件从生产实现中分出，再对各文件逐行比对。净值抵消行的纯移动和等行重命名；没有单独的文件改名或全仓格式化变更。报告和计划文本单列，验证辅助文件在忽略的 `target/verification` 下。统计程序和逐文件内容哈希随本地日志保存。

| Rust 行数 | 新增 | 删除 | 净变化 |
| --- | ---: | ---: | ---: |
| 生产实现 | 2,132 | 2,583 | −451 |
| 测试 | 1,080 | 433 | +647 |
| 合计 | 3,212 | 3,016 | +196 |

仓库验证脚本净变化为 0。另有一份 Settings 测试快照替换两行、净变化为 0。稳定画面使用真实加载的默认配置，显示已有的 60 秒活跃间隔和 300 秒空闲间隔。M3 隔离快照的净删减是上述总量的一部分，不能重复相加。

M4 同步了已有的 Overview 文档预览，SVG 净增 1 行。此前的 `e9760ee` 已将速度模式的文字、颜色及字重写入 Overview 语义快照。原 HEAD 与本轮实际渲染的 SVG 逐字节一致，文档中两处更新均位于该标签。[Overview 预览](assets/tui/overview-dark-120x40.svg) · [原 HEAD 渲染比对](../target/verification/round1-20261202/linux-basepreview.log)

## 验证边界

指纹覆盖 289 个 Git 可见文件，排除执行记录本身。Windows 全套及 macOS 交叉检查使用的 SHA-256 为 `95b28f6c5d4971ec95c52e167da9c16ed76faa3359b6ac59b62be32416e8ae97`，统一 LF 后为 `e7f062078fcd0746f2d52387103a375e47f3b4c3945b33a04f55c4705beaeb86`。Windows 测试后再次核对指纹，再同步唯一不同的文件，即文档 SVG。[Windows 输入清单](../target/verification/round1-20261202/windows-verified-manifest.json) · [Rust 分类统计](../target/verification/round1-20261202/final-source.txt)

交付工作区 SHA-256 为 `0078daff2eefcd1f09739afb18d075d881965b204d897dfcc8251b4900a28804`，统一 LF 后为 `4092f5a9ed6f3661172ecace3b30588648babe5109026e2c14e989867385a440`。Linux 完整验证使用这份包含发布 SVG 的快照。[交付输入清单](../target/verification/round1-20261202/source-manifest.json) · [改动文件清单](../target/verification/round1-20261202/changed-files.txt)

Windows 的 16 项定向回归覆盖设置、截图、管道及交互，用时 2.29 秒，全部通过。全量运行也覆盖了四锁、键鼠、缩放、退出、远端测试按键和失败提示。[定向日志](../target/verification/round1-20261202/windows-targeted-delivery.log)

- 四锁的真实终端用例证明持锁期间可启动、导航和退出。释放 remotes 锁后重新读到新状态另有回归。健康、带宽和映射分别释放后追上最新状态没有逐项制作端到端用例。
- TUI 在 1 秒宽限期后可恢复终端。异常卡在系统启动调用或诊断输出的线程可能尚未结束。已请求取消、后台接手 reap 和已经回收是三种不同结果。逃到受管进程组之外的独立后代仍可能存活，持有管道会产生超时诊断。
- 当前主机为 Windows。macOS 使用已有 SDK 执行 `cargo-zigbuild check --offline --locked --all-targets --target aarch64-apple-darwin`，最终快照完成用时 1 分 48 秒，[编译日志](../target/verification/round1-20261202/macos-delivery.log)。随后在托管 Apple Silicon 上执行了 `sh scripts/verify-unix.sh`。原生测试通过了已退出但未回收的组长、离开原进程组的 wrapper、信号退出时恢复终端模式，以及键鼠和调整窗口大小的真实 PTY 回归。[macOS 原生日志](https://github.com/ghostroller/codex-usage-monit/actions/runs/46718867584/job/142898450129)
- Windows 完整入口先通过打包和安装器合约、78 个验证包装器用例及 17 个开发启动器用例，随后 ACL 修复脚本检测到本机已有监视器在运行并按保护条件退出。本轮保留用户进程，单独执行 Rust 套件和 CLI smoke。[完整入口日志](../target/verification/round1-20261202/windows-final.log)
- 初次 Linux 快照把所有文件的 mtime 设为 1970 年，导致按 mtime 筛选的两项 CLI 集成回归找不到 fixture。保留原始文件内容和测试二进制，只将 fixture 时间恢复到本地 HEAD 的提交时间后，3 项 CLI 集成回归全部通过。[复现实验](../target/verification/round1-20261202/linux-fixture-mtime.log) 最终 Docker 快照对所有源文件使用该提交时间 `1796144110`。

Windows 从仓库根目录执行以下命令。环境为 x86_64、`rustc 1.97.0`、`pwsh 7.6.9`，Cargo 使用离线缓存，构建并发和测试并发均为 4。

```powershell
$repoRoot = (Get-Location).Path
$targetDir = Join-Path $repoRoot 'target/verification/subagent-output-speed/isolated-build'
$env:CARGO_NET_OFFLINE = 'true'
$env:CARGO_BUILD_JOBS = '4'
$env:RUST_TEST_THREADS = '4'
$env:GIT_CONFIG_COUNT = '1'
$env:GIT_CONFIG_KEY_0 = 'safe.directory'
$env:GIT_CONFIG_VALUE_0 = $repoRoot.Replace('\', '/')
$runner = @('-NoProfile', '-File', 'scripts/windows/verify.ps1',
    '-TestTempDir', (Join-Path $env:USERPROFILE 'mrt-round1'),
    '-CargoTargetDir', $targetDir, '-CargoBuildDir', $targetDir)
pwsh @runner
pwsh @runner -SkipSmoke
pwsh @runner -SkipTests -SkipFormat -SkipClippy
```

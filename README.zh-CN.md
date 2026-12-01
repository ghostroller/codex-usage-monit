# codex-usage-monit

[English](README.md) · **简体中文**

[![CI](https://github.com/ghostroller/codex-usage-monit/actions/workflows/ci.yml/badge.svg)](https://github.com/ghostroller/codex-usage-monit/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/ghostroller/codex-usage-monit)](https://github.com/ghostroller/codex-usage-monit/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**完全运行在终端里的 Codex 用量监控工具。**

`codex-usage-monit` 用于监控 Codex 额度窗口、重置时间、重置机会、任务、turn、模型、本地可观察 token 用量、模型调用的 API 等价费用和历史走势。它既可以作为交互式 TUI 使用，也可以通过非交互式 CLI 输出纯文本或 JSON，供脚本、cron 和 CI 调用。

它以本地数据和终端为核心：不需要桌面程序、浏览器、外部数据库服务或监听端口。TUI 可以独立运行；也可以选择注册用户级后台记录服务，在 TUI 关闭后继续保存额度走势。预编译程序支持 Windows、macOS 和 Linux，也能通过 SSH 直接运行在没有桌面环境的开发服务器上。

## TUI 预览

[![120 × 40 深色终端中的 Codex 用量监控 TUI](docs/assets/tui/overview-dark-120x40.svg)](docs/assets/tui/overview-dark-120x40.svg)

_此图由集成测试夹具确定性生成；本地与远程验证均会检查预览图是否与当前 TUI 实现一致。_

## 主要特点

- **账户用量一目了然** — 查看已用/剩余额度、所有可用额度桶和服务端返回的重置时间。
- **重置机会详情** — 查看权威的可用数量，以及服务端返回明细时每次机会的获得和过期时间。
- **过期提醒** — 如果最早且信息完整的可用重置机会会在普通 Codex 周自然重置前过期，Overview 的周用量进度条会显示提醒和准确的本地过期时间。
- **本地用量拆分** — 按当前 5 小时或周重置周期查看 task、turn、模型、token 总量和 token 占比。
- **API 等价模型费用** — 使用精确定点计算按当前 API 费率换算本地模型 token，并显示长上下文区间与已计价覆盖率；不包含非模型工具费用。
- **用量走势** — 在本地记录服务端剩余额度、本地周 token、低置信度周估算，以及 15 分钟 token/估算桶。
- **项目用量汇总** — 按本周期、近 7 天或近 30 天排行项目；展开紧凑的项目/session/用户对话轮树，并通过项目排行柱状图和可从 1 天细化到 1 小时的项目着色堆叠面积图，比较 token、估算 credit 费率或 API 等价用量。能够精确关联的 subagent 子树用量会折叠到创建它的用户对话轮。
- **显式启用的多机器历史** — v0.4 可由一台中心机器从逐台加入 allowlist 的 SSH 主机拉取归一化用量增量，保留机器来源，并且只合并用户明确映射的项目和有证据支持的会话副本。
- **可选后台记录** — TUI 关闭后可由 launchd、systemd 用户服务或 Windows 任务计划程序继续采集，无需管理员权限。
- **交互式终端 UI** — 不离开终端即可筛选、搜索、切换用量范围、展开任务树、查看 turn/模型和恢复任务。
- **可脚本化 CLI** — 以便于阅读的文本或稳定 camelCase JSON 导出与 TUI 相同的 Summary、Trends 和统一健康数据，也可选择 snapshot section 或按 thread 筛选 turn。
- **适合服务器** — 支持 SSH、tmux 和 Zellij；Linux Release 是静态 musl 构建，不依赖宿主机 glibc。
- **只读采集、显式删除会话** — 读取本地 Codex 数据和账户用量指标，不读取 `auth.json`，也不会消耗重置机会。在会话详情中确认删除时，先保存用量，再调用 Codex 删除。
- **低开销刷新** — 使用持久化增量缓存和事件驱动的 TUI 更新，避免反复解析没有变化的 rollout。

## 安装

### 安装 Release 程序

Shell 安装器支持 x86_64 和 ARM64 架构的 macOS 与 Linux。它会校验 `SHA256SUMS` 和统一的 `release-manifest.json`，把完整程序放入受管版本目录；默认命令入口是 `~/.local/bin/codex-usage-monit`，无需 `sudo`。

```bash
curl --proto '=https' --tlsv1.2 -fsSLO \
  https://github.com/ghostroller/codex-usage-monit/releases/latest/download/install.sh
sh install.sh
```

运行前可以先检查 `install.sh` 的内容。安装器会在能够安全修改配置时，把安装目录加入常见 POSIX shell 的 PATH；否则会输出需要手动执行的准确 PATH 设置命令。

常用安装选项：

```bash
# 安装指定版本
sh install.sh --version vX.Y.Z

# 指定安装目录
sh install.sh --install-dir "$HOME/bin"

# 不修改 shell 配置
sh install.sh --no-modify-path
```

受管安装可以通过同一个命令更新 CLI 和已有的 recorder：

```bash
codex-usage-monit update
codex-usage-monit update --version X.Y.Z
codex-usage-monit update status --format json
```

`update` 默认下载最新正式 Release，范围默认为 `--scope node`。选择 `--scope sync` 时，只更新同步程序和已有 recorder，保留 CLI 入口。`--install-dir DIR` 指定首次建立受管 CLI 的目录；`--adopt` 明确迁移已有的手工安装 CLI。首次注册时会优先选择目标进程 PATH 中已有的 CLI，找不到时才使用默认目录。Cargo、Homebrew 等包管理器的安装位置即使使用 `--adopt` 也会被拒绝，应通过原包管理器更新。`--bundle-dir DIR` 使用明确受信任的本地发布包，不能与 `--version` 同时指定。

重新运行 Shell 安装器也会调用这套更新器，并迁移所选目录中的旧手工 CLI。它会保留 recorder 的采集参数、数据路径和启用状态，验证启用服务的新进程心跳；没有安装服务时不会自动创建。更新后重启已打开的 TUI。尚无 `update` 命令的旧版本，需要先使用新 Release 的安装器；已经发布的旧 Release 和安装器继续保留。

命令入口是读取 `installation.json` 版本选择的稳定启动器，不是供后台服务跟随的符号链接。recorder 固定使用某个不可变版本的绝对路径。Windows 后续升级只切换版本选择，无需覆盖正在运行的启动器；首次迁移旧 exe 时仍可能需要关闭旧进程。目录、PATH 检查和故障恢复见[应用更新说明](docs/remote-updates.md)。

64 位 Windows 用户可在 PowerShell 中运行用户安装器。它会校验发布清单和程序、建立受管安装，并将命令目录注册到用户 `PATH`，不需要管理员权限：

Windows PowerShell 安装器从 v0.5.2 起随 Release 提供。使用本地发布包安装时，安装器与应用程序的版本应匹配。

```powershell
Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/ghostroller/codex-usage-monit/releases/latest/download/install.ps1' -OutFile .\install.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
& "$env:LOCALAPPDATA\codex-usage-monit\bin\codex-usage-monit.exe" --version
```

重新打开终端应用后再使用不带路径的 `codex-usage-monit`。添加 `-Recorder on-logon` 可注册当前用户的后台 recorder；`-NoModifyPath` 可保持 PATH 不变。固定版本、离线安装、修复、卸载，以及需要管理员配置的独立服务器模式见 [Windows 安装指南](docs/windows-installation.md)。

### 从源码安装

仓库固定使用 Rust 1.97.0。

```bash
git clone https://github.com/ghostroller/codex-usage-monit.git
cd codex-usage-monit
cargo install --locked --path .
codex-usage-monit
```

如果只希望在仓库内构建：

```bash
cargo build --locked --release
./target/release/codex-usage-monit
```

Windows 下的仓库内构建产物位于 `.\target\release\codex-usage-monit.exe`。

## 快速开始

启动交互式 TUI：

```bash
codex-usage-monit
```

输出账户额度和重置时间：

```bash
codex-usage-monit limits
```

导出紧凑 JSON 快照：

```bash
codex-usage-monit snapshot --format json --compact
```

通过伪终端在远程开发服务器上运行：

```bash
ssh -t dev-server codex-usage-monit
```

为了读取本地历史，请使用运行 Codex 的同一个 Unix 用户启动监控程序。如果数据位于其他目录，请传入 `--codex-home`：

```bash
codex-usage-monit --codex-home /path/to/.codex
```

实时账户 gauge 需要已经安装并登录的 Codex CLI，本程序会查询它的 App Server。监控本地 rollout 不需要 Codex Desktop。如果 App Server 不可用，或希望主动禁用网络访问，可以使用离线模式：

```bash
codex-usage-monit --offline snapshot --format json --compact
```

离线额度来自本地 rollout 中最新的可用快照，并会在适当情况下标记为 stale/partial。

## 用法

不带子命令运行 `codex-usage-monit` 会启动 TUI。一次性子命令适合 shell 脚本和自动化。

| 命令 | 用途 |
| --- | --- |
| `snapshot` | 输出完整快照或指定 section。 |
| `limits` | 输出账户额度窗口和重置机会。 |
| `tasks` | 输出近期任务。 |
| `turns` | 输出 turn，也可以限定到一个 thread。 |
| `models` | 输出当前首选重置周期内的模型用量。 |
| `attribution` | 输出额度归因和数据质量详情。 |
| `windows` | 输出每个当前重置周期内 task、turn 和模型的用量。 |
| `summary` | 输出与 TUI 相同、由历史支持的项目/session/turn 汇总。 |
| `trends` | 输出与 TUI 相同的额度和本地用量走势序列。 |
| `health` | 统一输出 snapshot、历史、recorder 和后台服务健康状态。 |
| `record` | 不启动 TUI，持续记录本地和账户历史。 |
| `service` | 安装、升级、检查或删除可选的用户级后台记录服务。 |
| `update` | 更新受管应用和已有 recorder，或通过 `update status` 检查安装状态。 |
| `remote` | 配置、测试和同步显式加入 allowlist 的 SSH 机器；自 v0.4 起提供。 |
| `debug-startup` | 分析 TUI 占位首帧和初始数据就绪两阶段，但不进入交互模式。 |

一次性数据命令支持 `--format text|json` 和 `--compact`，后者会把 JSON 写成单行；`debug-startup` 则提供 `--width` 和 `--height` 来设置无界面渲染尺寸。snapshot 系列命令（`snapshot`、`limits`、`tasks`、`turns`、`models`、`attribution`、`windows`）以及 `summary`、`trends` 都接受 `--long-context`，只为本次调用选择可选 Longx 估算；默认仍为基础口径，API 等价费用不会随之改变。

```bash
# 只输出指定的 snapshot section
codex-usage-monit snapshot \
  --section limits \
  --section tasks \
  --format json

# 输出一个 Codex thread 的 turns
codex-usage-monit turns \
  --thread 019abcde-0000-7000-8000-000000000000 \
  --format json

# 在 shell 管道中处理账户额度
codex-usage-monit limits --format json | jq '.limits'

# 在输出和新的缓存条目中替换标题并省略消息摘要
codex-usage-monit --redact-content tasks --format json
```

`jq` 是可选工具，只用于上面的管道示例。

### 历史报告与健康报告

`summary` 和 `trends` 与对应 TUI 视图调用同一套报告构建逻辑，因此两个界面的范围边界、重置周期选择、估算、覆盖率和 partial 标记只有一套定义。`health` 把 Other 中的 snapshot 诊断与历史、recorder 和后台服务状态合并输出。

```bash
# 项目/session/turn 用量；下文列出所有标准参数值
codex-usage-monit summary \
  --range 30d \
  --grain 6h \
  --metric estimated \
  --long-context \
  --format json \
  --compact

# 当前对齐的 24 小时 Trends 窗口偏移为 0；1 表示前一个窗口
codex-usage-monit trends --day-offset 1 --long-context --format json

# 适合自动化读取的统一诊断与服务状态
codex-usage-monit health --format json --compact
codex-usage-monit service status --format json --compact
```

`summary --range` 接受 `cycle`、`7d`、`30d`；`--grain` 接受 `1d`、`12h`、`6h`、`3h`、`1h`；`--metric` 接受 `tokens`、`estimated`、`api-equivalent`。`trends --day-offset` 接受 `0` 到 `7`。`summary`、`trends`、`health` 都接受 `--history-dir <DIR>`，用于覆盖平台默认历史目录。Summary 日历桶会按每个时间戳对应的真实本地时区偏移计算，包括夏令时变化；其 JSON `window` 保持 RFC 3339 UTC，而桶的 `startsAt` 是本地墙上时间。Trends 的观测时间和 15 分钟区间边界仍为准确的 RFC 3339 时间戳，TUI 会把它们显示为本地时间。

有效的 `snapshot --section` 值包括 `limits`、`tasks`、`turns`、`models`、`attribution`、`windows` 和 `health`。snapshot 的 `health` section 只包含采集健康状态；如需统一的 snapshot/历史/recorder/服务报告，请使用独立的 `health` 命令。TUI 的顶层 tab 是 **Overview**、**Trends**、**Summary**、**Other** 和 **Settings**。

本地 rollout 有可用的请求计时证据时，`turns` 和 TUI Overview 的会话及对话详情会显示估算输出速度。如果子代理通信让请求起点变得不确定，该样本会跳过。关联的本机子代理有可用计时样本时，会话和对话详情还会显示合计输出速度。对话合计只纳入明确归属到该轮的子代理对话，并行请求的重叠时间只计算一次。

JSON 通过 `turns[].estimatedOutputSpeed` 提供对话自身速率，通过 `turns[].estimatedOutputSpeedWithSubagents` 和 `tasks[].estimatedOutputSpeedWithSubagents` 提供对话及会话的合计速率。这些字段包含参与计算的 `tokensPerSecond`、`requestCount`、`outputTokens` 和 `durationMs`。计时区间包含首 token 等待。

### 远程机器用量同步（v0.4）

v0.4 可由中心机器通过系统 OpenSSH 客户端，从另一台机器拉取归一化的聚合历史、有边界限制的 session facts 和紧凑的 Overview 快照。远端只需安装相同程序，并在同步时运行短生命周期 exporter；不需要监听端口、数据库或远端常驻服务，也不会把原始 rollout JSONL 复制到中心。账户额度 gauge 和重置机会仍只由中心机器采集一次。

远程同步采用 fail-closed 的双层显式 opt-in。程序不会枚举或连接 SSH config 中的全部主机。`add` 只创建一条 disabled、unpaired 的 allowlist 配置，不会连接；`pair`、`test` 和手工 `sync` 只会联系用户点名的一个 ID。只有主机已经配对、逐主机开关已开启且全局开关也已开启时，自动同步才会启动：

```bash
# 两台机器的 PATH 中都需要有兼容版本的 codex-usage-monit。
# dev-server 是系统 OpenSSH config 中已有的 alias。
codex-usage-monit --redact-content remote add buildbox --ssh-host dev-server
codex-usage-monit --redact-content remote pair buildbox
codex-usage-monit --redact-content remote test buildbox

# 单次拉取不会修改自动同步设置。
codex-usage-monit --redact-content remote sync buildbox

# 下面两个显式开关才会让 recorder 调度这一台主机。
codex-usage-monit remote enable buildbox
codex-usage-monit remote config --auto-sync true
codex-usage-monit --redact-content record
```

远端标题和消息预览默认脱敏；中心的 TUI、报表和 recorder 必须使用相同策略，因此上面的命令带有 `--redact-content`。仅打开 TUI 不会启动自动 SSH 采集。前置条件、后台运行、显式开启预览、来源选择与故障恢复见 [SSH 用量汇总指南](docs/remote-usage.md)。

`remote inspect HOST` 可以检查远端版本、build ID 和协议。Settings → **B Update node** 会打开范围选择：**Sync components** 更新 exporter 和已有 recorder，**Node application** 还会更新远端当前用户的受管 CLI。对应命令是 `remote deploy HOST --scope sync`（默认）和 `remote deploy HOST --scope node`。迁移手工 CLI 需要显式 `--adopt` 或启用 **Adopt manual CLI**；包管理器安装保持由原管理器负责。TUI 按主机保存范围，但每次都要重新授权接管手工入口。

两种范围都下载与当前中心精确匹配的正式构建，并调用本地 `update` 使用的同一个目标机器更新器，保留源身份和 recorder 配置。服务、CLI 和更新后同步的结果分别报告，恢复步骤见[应用更新说明](docs/remote-updates.md)。未发布开发构建必须通过 `remote deploy-dev HOST --bundle-dir DIR --scope sync|node` 显式部署；正式部署不会在下载失败时自动上传本地程序，详见[版本与部署策略](docs/remote-usage.md#version-policy-during-rapid-iteration)。

如果 recorder 使用非默认历史目录，所有会读写远程状态的命令都要指定同一个 source-aware 目录，例如 `codex-usage-monit --redact-content remote --history-dir /srv/codex-state/history-v1 sync buildbox`。这样配对、解绑/移除、保留来源管理与手工同步会进入 recorder 的同一个持久化域，不会静默落到平台默认目录。TUI 和服务命令应按指南配置相同的 state-root 环境变量。

历史生产后端统一为 SQLite；`history-v1` 是沿用的路径绑定名称，数据保存在同一 state-root 的 `history-v2/{profile}/history.sqlite3`。初始化只保留旧配额采样，以及来源策略、本地编号高水位和未完成的来源删除意图等控制状态；即使来源 metadata 已删除，中断的不可逆删除仍阻止重新配对；身份和配置原文件保持不动，其余旧派生历史由既有采集、Summary 有界回填与 SSH bootstrap 按需重建，不在启动时主动解析全部历史。已激活的数据库缺失、损坏或 receipt 不支持时明确报错，不自动丢库重建，也不退回旧文件历史；当前 schema 为 version 2；旧 schema 1 开发预览库及 full-migration receipt 不兼容，不自动删库；正常旧文件版本的配额采样保留不受影响。完整去重与远端协议继续保留，范围和当前验证状态见[存储执行方案](docs/storage-rewrite-execution-plan-2026-10-02.zh-CN.md#73-sqlite-唯一后端与按需重建)。

周历史会区分未使用窗口的滚动重置估计与已确定的重置时间，包括本地调用先于账户额度刷新到达的情况。重置安排可能在一周内多次变化，因此读取按实际投影工作量限额，不再限制固定周期数；这些修正保留原有历史记录。周投影无法完成时，会明确诊断周累计与配额估算不可用，同时保留账户配额、15 分钟 token 历史，以及独立完成去重的 Summary/Overview 总额。存储读取或副本去重失败仍会停止相应查询。

**Settings** 中也提供相同的逐主机控制和显式项目映射。Git 证据仍只是需要接受的建议；未映射 instance 会单独列出，可多选后明确执行手工 Merge，Split 则撤销 logical membership。同步完成后，Overview 使用两层本地数据：source-aware 统一历史独立于 Summary/Trends 的来源选择器，负责提供经过 replica 去重的 task/turn 行以及 5 小时/周窗口用量；有边界的 live 快照只负责近期状态和元数据。live 层包含活动/不确定任务以及最近 24 小时的终态记录，语义 revision 握手只在内容变化时发送完整快照，硬上限为 128 个 task、512 个 turn 和 64 KiB；没有变化时只发送 revision，本地 baseline 丢失时则强制补发完整 replacement。远端行只读，连续 15 分钟没有成功刷新后会变为 `STALE`。live 中的 task/turn 累计计数绝不会在历史缺失时冒充 5 小时或周窗口数据；历史覆盖不完整时会继续明确显示为下界。

滚动带宽预算按每个已配置 source 独立计算：自动 bulk 在 rolling 24 小时达到 150 MiB 时暂停，普通自动传输在 250 MiB 时暂停。调度器只有一个 worker，同一时刻最多连接一台主机；但如果显式启用多台主机，总预算仍会线性叠加，因此只应启用确实需要轮询的主机。Exclude 只会让保留 source 不再参与 **All** 和 replica authority 计算，不会删除数据；在 Summary 或 Trends 精确选中该 source 时仍可查看 inspect-only 数据，并明确标为 `EXCLUDED`。

如果程序无法证明某次 SSH 进程树及其继承管道已经完整回收，**Other** 会显示 `process-pause`，并跨重启持续停止这一台主机的自动同步；编辑该主机配置，或显式手工 test/sync 成功后才会解除。Unix 上用户自定义的 `ProxyCommand` 若主动逃出进程组，父进程可能无法保证杀死它；本程序仍会在固定时限内关闭自己的 reader，并停止自动重试。

删除 SSH 连接不会删除已经保留的历史；`remote source list/include/exclude/purge` 独立管理 detached source 数据。SSH 认证、host-key 策略、`IdentityFile`、端口和 `ProxyJump` 仍由系统 OpenSSH 负责。远程同步需要 v0.4 端点；使用和升级步骤见 [SSH 用量汇总指南](docs/remote-usage.md)，协议细节见 [v0.4 设计](docs/v0.4-remote-usage-sync-design.md)。

### 持续记录历史

TUI 打开时会记录历史。本地 token 桶通常可以在重启后从 rollout 文件回算，但服务端额度 gauge 无法事后恢复。如果希望 TUI 关闭后剩余额度曲线仍然连续，可以显式安装用户级记录服务：

```bash
codex-usage-monit service install
codex-usage-monit service status
```

macOS 使用 LaunchAgent，Linux 使用 `systemd --user`，Windows 使用最低权限的当前用户任务计划。在线记录时，注册项会固化当前监控程序和 Codex 可执行文件的绝对路径，保留安装时的采集选项、`PATH`，以及安装时实际选中的远程同步配置文件，并运行 `record --foreground`；因此安装 shell 退出后，`CODEX_USAGE_MONIT_CONFIG_DIR` 覆盖也不会丢失。程序自身不会 daemonize。可以在 `service install` 前传入 `--codex-bin <FILE>` 覆盖自动发现的 Codex；离线 recorder 不要求安装 Codex。Windows 任务按用户 SID 隔离，不受默认 72 小时运行上限影响，允许电池供电，并会在失败后重启。删除服务不会删除历史：

```bash
codex-usage-monit service uninstall
```

Windows 任务通过内嵌、与业务版本绑定的 GUI host 无窗口启动 recorder，并管理其进程树。`service start` 会启用自动启动并立即开始记录；`service stop` 会禁用自动启动并停止记录。`service restart` 要求注册项处于启用状态；`service repair` 保留原启用/停用状态，沿现有更新流程向前恢复。`service status --format json` 区分 manager 状态、心跳健康和 `waiting_for_logon`。默认 Windows 任务要求同一用户保持交互登录，仅有 SSH 会话不够；服务器模式和恢复步骤见 [Windows 安装指南](docs/windows-installation.md)。

应用升级使用 `update`，它会自动协调已有服务；只把已经准备好的程序应用到 recorder 时可以使用 `service upgrade`。需要明确修改 `--codex-home`、Codex 可执行文件位置或采集选项时，再运行 `service install`。由于每个平台对同一用户只有一个 recorder 注册项，即使使用不同的自定义 history 目录，服务变更与待执行的 SQLite history 初始化 也会共用一把当前用户全局 gate。安装器在触碰系统服务前先写入不会自动过期的 cutover blocker、移除旧 trust marker，再停用并停止原来的受管 recorder，同时验证没有独立前台 recorder 占用目标历史目录。每个新 definition 都带有 source-aware 协议，以及由可执行文件、完整 recorder 参数和安装时环境确定性生成的 identity；安装器把磁盘上的精确定义与 manager 已加载的 identity 绑定，并在清除 blocker 前立即再次复验，之后才允许 recorder 启动。Linux unit 和 Windows 任务在校验期间保持 inactive；launchd 必须先加载 job 才能暴露已加载参数，因此安装器会一直持有目标 history 的 recorder 单例锁，任何提前启动的尝试都会在写历史前失败。即使同一路径后来被换成旧 binary，旧程序也会拒绝新服务参数，而不会重新成为 legacy writer。替换失败时不会恢复可能在未来登录时再次启动的旧版注册；注册、trust 或 blocker 清理失败都会进入可验证的清理流程，无法确认清理成功时 blocker 会无期限保留。休眠的旧注册、被修改的注册或缺少匹配 trust record 的注册同样会阻止首次初始化和初始化恢复；已经处于 V2Active 的 history 则不会在每次启动时重复查询服务管理器。v0.4 以前的安装器或管理员与本次 cutover 并发修改 manager 不属于受支持场景；清除 blocker 前的最终复验会把这个无法跨旧版本完全消除的窗口压到最小，并在观察到变化时 fail closed。如果已没有受管注册，但仍存在近期前台 recorder 状态，安装和卸载同样会 fail closed，直到该进程停止。LaunchAgent 属于已登录的 macOS GUI 用户；systemd 用户服务通常只随用户登录会话运行，除非系统启用了 lingering；Windows 任务使用交互式用户令牌，因此只在该用户保持登录时运行。如果无界面主机不会保留用户会话，请启用对应平台支持的用户服务常驻方式，或使用已有 supervisor。

没有受支持服务管理器的环境，可以在 tmux、Zellij 或其他 supervisor 中运行：

```bash
codex-usage-monit record --foreground
```

### 常用选项

全局选项应放在子命令之前。

| 选项 | 含义 |
| --- | --- |
| `--codex-home <DIR>` | 读取自定义 Codex 数据目录，而不是 `$CODEX_HOME` 或 `~/.codex`。 |
| `--codex-bin <FILE>` | 使用指定的 Codex 可执行文件采集 App Server 数据；安装服务时会固化解析后的绝对路径。 |
| `--days <N>` | 扫描最近 N 天的 rollout；默认：`7`。 |
| `--max-files <N>` | 最多扫描 N 个 rollout 文件；默认：`500`。 |
| `--active-grace-minutes <N>` | 推断任务是否活跃时使用的时间阈值；默认：`5`。 |
| `--offline` | 不查询 App Server，使用本地降级数据。 |
| `--redact-content` | 把标题替换为 `[redacted]`、省略消息摘要，并使用独立的脱敏缓存和历史 namespace。 |
| `--no-rollout-cache` | 禁用持久化的 rollout 解析缓存。 |
| `--theme dark|light` | 选择 TUI 主题。也可以用 `bright` 作为 `light` 的别名。 |
| `--startup-log <FILE>` | 把启动计时事件写成 JSONL。 |
| `--perf-log <FILE>` | 把运行时性能事件写成 JSONL。 |
| `--trace-log <FILE>` | 把可选的单次操作诊断 trace 写成 JSONL。 |

运行 `codex-usage-monit --help` 或 `codex-usage-monit <command> --help` 可以查看完整选项。

## 交互式 TUI

**Overview** tab 把账户额度、Tasks、Turns、Models，以及所有已 included 来源中观察到的模型调用的纯 token API 等价费用放在同一页面。如果信息完整的可用 Codex 重置机会会在当前服务端周自然重置前过期，提醒会直接显示在周用量进度条内。**Trends** 显示剩余额度、本地周 token/估算走势和 15 分钟柱状图。**Summary** 按本周期、近 7 天或近 30 天排行项目，并提供默认收起的项目/session/用户对话轮树、项目柱状图，以及按项目着色的非累计堆叠面积图。每个对话轮显示根会话本轮自身的模型用量，加上能够确认由本轮创建的整个 subagent 分支；缺少精确关联的旧数据会集中显示为 `Unassigned delegated usage`，不会按时间猜测。宽屏布局把树和项目排行以 1:1 放在上方，图表在下方占满宽度；图表可在本地时间 `1d`、`12h`、`6h`、`3h`、`1h` 桶之间循环。图表默认显示 Top 6 + Other，也可切换到全部项目；所选时间范围、指标、图表粒度和项目集合会在重启后恢复。在未压缩的图内单击或拖动可查看准确时间桶，也可打开 Inspect 后用键盘切换；当长区间的细粒度点数超过终端绘图区时，精确 Inspect 会禁用，避免把压缩列冒充某个小时。每个项目的稳定颜色会复用于树中的色块、排行柱、图例标记和图表面积。`C`、`P`、`M` 分别表示完整、部分和缺失时间桶；缺少项目级历史的桶会留空，而不是绘制成零。**Other** 显示数据源健康状态、采集统计、诊断信息、额度窗口、重置机会详情和后台 recorder 状态。**Settings** 集中管理显示偏好和所有表格共用的指标列。

默认扫描最近 7 天、最多 500 个 rollout 文件。TUI 会增量刷新有变化的本地 rollout，并以较低频率刷新远程账户状态。

在 Tasks、Turns 或 Summary 会话/对话行按 `F2`，或点击 `[F2]Details`，即可查看详情。弹窗固定打开时的选中对象和采集时间，展示完整 ID 与路径、状态依据、Token 和计价覆盖、已知耗时及关联会话。会话合计纳入具有可信关联的完整子代理树，不受搜索过滤和树的展开状态影响；已观察对话的排行单独展示。本地日志在后台补充消息和附件元数据、工具参数与结果、命令结果、文件改动、压缩记录、失败原因、模型分布、每小时用量、精确子代理关联，以及日志记录的配置和 Git 信息；当前 Git 状态会单独标注。

从 Overview 打开的会话详情在 Usage 中并列比较所选额度周期的 `Own`（自身）、`Delegated`（子代理）和 `Total`（合计），窄屏按顺序排列。Token 组成分为六个互斥类别：未缓存输入、缓存读取、缓存写入、非推理输出、推理输出和未分类。每列的各类别占比统一以该列总 Token 为分母，小类别仍保留精确数字；缓存或输出数字不一致时明确提示，不推算虚假的组成。已采集 Token 的占比、带置信度的额度估算、API 等价费用分别显示，并说明各自的分母和覆盖情况。缺失 Token/样本证据及窗口不完整会明确提示，费用区间和部分小计保留对应标记。用量样本可能涵盖多次模型请求。跨周期累计用量和计算说明默认折叠。对话详情缺少精确关联时不分配子代理用量；Summary 详情使用所选历史范围。

Overview 和 Usage 保持展开，其余分组默认折叠。弹窗最大宽度为 140 列，并随终端宽度收缩。滚动展开内容时，对应分组标题固定在顶部；嵌套标题最多占三行，短窗口优先保留正文空间。用 `Tab` / `Shift+Tab` 选择标题，再按 `Enter` 或点击完整标题展开、收起。关联子代理、配置/Git、分析和执行证据按内容分层折叠。工具调用列表、每次调用、参数和输出都使用同样的回车或点击操作；收起的正文不占可见内容预算。支持键盘、鼠标滚轮和滚动条，按 `Esc`、`←` 或点击 `[←]Back` 返回。

对话详情中的 `Message preview` 默认折叠，Summary 中具有精确 turn ID 的对话也支持此入口。折叠时在标题下保留一行短预览，统一空白并按终端宽度截短。用 `Tab` 选择标题后按 `Enter`，或点击标题，可查看明确匹配到本地日志的用户消息全文。未启用内容脱敏且无法获取全文时，保留已采集的最多 72 字符短预览作为 fallback。远程来源、内容脱敏、日志缺失或已不再保留、无法确认本地关联时，会显示全文不可用；匹配有歧义或达到保留上限也会标明。经过验证的当前 turn 用户正文有总计 64 KiB 的独立保留预算，工具输出和其他证据不会耗尽它；读取和显示上限仍适用，只保留了前缀时会标明截断。其他 Messages 和上下文分组仍隐藏正文。

```text
[↵] ▸ Message preview
  Saved preview: 增加可滚动的会话详情弹窗。
```

日志读取有大小和数量上限，展开的消息正文只保存在内存中，不写入 rollout 解析缓存或历史缓存；启用内容脱敏时跳过补充读取。远程行或无法明确关联本地日志的行保留已有摘要，不会猜测日志归属。缺失字段和截断会明确提示。上下文容量只采用已记录的证据，匹配请求的输入比例描述该历史请求，不代表实时上下文占用。API 等价费用沿用现有计价规则并显示覆盖情况，仅计模型 Token，不代表订阅账单或工具费用。

在任意主视图按 `?`，或点击 **Settings** 中的 `[?]Version info`，即可查看当前运行程序的版本号、源码构建标识、目标平台，以及随程序附带的当前版本更新说明，无需联网。用 `↑` / `↓`、`PgUp` / `PgDn`、`Home` / `End` 或鼠标滚轮浏览，也可以点击或拖动右侧滚动条；按 `Esc` 或 `←`，或点击 `[←]Back`，返回原视图。

### 键盘操作

| 按键 | 操作 |
| --- | --- |
| Tasks、Turns 或 Summary 会话/对话行中的 `F2` | 打开选中会话或对话的可滚动详情。 |
| 详情中的 `↑` / `↓`、`PgUp` / `PgDn`、`Home` / `End` | 滚动详情；`Esc` / `←` 返回原来的选中位置。 |
| 详情中的 `Tab` / `Shift+Tab`、`Enter` | 选择分组并展开/收起，包括消息预览、工具调用、参数和输出。 |
| `Tab` / `→`、`Shift+Tab` / `←` | 在视图之间移动。 |
| `1`、`2`、`u`、`3`、`4` | 打开 Overview、Trends、Summary、Other 或 Settings。 |
| `?` | 查看当前版本的信息和随程序附带的更新说明。 |
| 版本信息中的 `↑` / `↓`、`PgUp` / `PgDn`、`Home` / `End` | 滚动版本信息；`Esc` / `←` 返回原视图。 |
| Summary 中的 `c`、`7`、`m` | 选择本周期、近 7 天或近 30 天。 |
| Summary 中的 `K`、`e`、`a` | 按 Tokens、估算 credit 费率等价值或 API 等价费用排行并绘图。 |
| Summary 中的 `b` | 在 `1d`、`12h`、`6h`、`3h`、`1h` 图表桶之间循环。 |
| Summary 中的 `g` | 在 Top 6 + Other 与全部项目的堆叠图之间切换。 |
| Summary 中的 `i` | 在序列未压缩时切换精确时间桶检查；启用后可用 `Left` / `Right`、`[` / `]`、`Home` 或 `End` 导航。 |
| Summary 中的 `Enter` / `Space`、`+` / `-`、`x`、`l` | 切换、展开/收起选中树节点、收起整棵树，或切换可选 Longx 估算。 |
| 紧凑 Trends 中的 `r`、`w`、`h` | 显示 Remaining、Weekly 或 15-minute 图表。 |
| Trends 中的 `[`、`]`、`n` | 把 24 小时图表窗口向前/向后移动，或回到 Now。 |
| Trends 中的 `i` | 切换 Inspect 模式。 |
| Inspect 模式中的 `←` / `→`、`Home`、`End` | 选择上一个/下一个、第一个或最后一个已记录数据点。 |
| Inspect 模式中的 `↑` / `↓` | 在当前可见图表之间移动。 |
| `5`、`w` | 选择 5 小时或周重置周期。 |
| `↑` / `k`、`↓` / `j`、`Home`、`End`、`PgUp`、`PgDn` | 在列表中导航。 |
| `Enter`、`Backspace` | 打开任务的 turns，或返回 Tasks。 |
| `/` 或 `f` | 筛选当前聚焦的 Tasks 或 Turns 列表。 |
| `r`、`E`、`-`、`+` | 切换平铺/树形模式，全部收起/展开，或收起/展开一个父任务。 |
| `a`、`d`、`s`、`c`、`[` / `]` | 筛选 All、Desktop、Subagent、CLI 来源，或循环切换来源。 |
| `v`、`m` | 显示/隐藏 Turns 或 Models。 |
| Overview 中的 `l` | 切换 TUI 额度 `~EST` 的可选长上下文倍率（`EST Longx`）。 |
| Settings 中的 `↑` / `↓`、`Enter` 或高亮字母 | 选择或切换显示/表格列偏好。 |
| `o` | 在新 Zellij pane 中打开选中的已停止 root task，或为其他终端提供 resume 命令。 |
| `t` | 切换深色/浅色主题。 |
| `q` | 退出；在详情中关闭弹窗。在主视图按 `Esc` 会打开退出确认。 |

文本输入框聚焦时，可打印字符会先由输入框处理，再考虑全局快捷键。控件、Tasks/Turns 行、tab 和滚动条也支持鼠标操作。在 Trends 中，点击图表可以检查最近的已记录数据点；按住鼠标左键拖动可以连续选择数据点。

`4 Settings` 页包含两组设置。**Display** 控制主题、Turns/Models 面板显隐和 `EST Longx`；**Table columns** 全局控制 Tasks、Turns 和 Models 表格中的 Tokens、Token share、Estimated quota 和 API equivalent 列。设置会在 TUI 进程之间持久化。Task/model 的身份列与 turn 的 model/effort/message 列始终保留；面板过窄时，布局可以按优先级临时省略较低优先级的已启用指标列，但不会改写已保存的选择。

## 字段含义

### 账户和重置字段

| 字段 | 含义 |
| --- | --- |
| `5h` / `Week` | 当前服务端定义的 5 小时或周重置周期。Week 不是滚动七天，也不一定是自然周。 |
| `USED` | App Server 用量指标返回的窗口内账户已用额度。 |
| `LEFT` | `100 - USED`，并限制在 0–100%。 |
| `ITEM` | 额度桶的 `limitId` 或重置机会标题；没有标题时，重置机会会回退显示 `resetType`。 |
| 额度窗口的 `RESET TIME` | 服务端返回的 `resetsAt` 时间。 |
| 重置机会可用数量 | 当前可用重置机会的权威数量。 |
| 重置机会的 `GRANTED` | 服务端返回时，表示该次重置机会的获得时间。 |
| 重置机会的 `RESET TIME` | 该机会的 `expiresAt`；`never` 表示服务端没有返回过期时间。 |
| `STATE` | 服务端返回的原始重置机会状态。 |
| JSON 中的 `resetType` | 服务端返回的原始重置机会类型。 |

服务端可能返回少于可用数量的明细行。这种情况下，`DETAILS n/N` 表示服务端只提供了 `N` 次可用机会中的 `n` 条详情；可用数量仍然是权威值。`SHOWING n/N` 表示当前终端高度不足，无法展示已经收到的所有机会详情；`WINDOWS n/N` 表示无法展示所有额度窗口行。

Overview 提醒采用保守规则：只使用完整且未过期的数据，其中机会状态必须为 `available`，`resetType` 必须为 `codexRateLimits`。程序会判断最早的未来过期时间是否严格早于普通 `codex` 周窗口的重置时间；明细被截断、标记为 partial 或 stale 时不显示提醒。

TUI 中的重置和 turn 时间使用本地时间；Collection/Snapshot 的 `asOf` 时间仍使用 UTC。一次性文本输出使用 UTC，但 Summary 中明确标注的图表桶使用本地墙上时间；JSON 的绝对时间使用 RFC 3339 时间戳。

### Task、turn 和模型字段

| 字段 | 含义 |
| --- | --- |
| `TOKENS` | 本地观察到的 token 总量。在带周期范围的 TUI 视图中，它表示所选普通 `codex` 重置周期内符合条件的非 Spark 用量；在一次性 `tasks`/`turns` 及其 JSON `tokenUsage` 中，它覆盖配置的扫描范围。 |
| `TOKEN5H%` / `TOKENWK%` / `TOKEN%` | 该实体在所选普通 `codex` 周期的本地可观察、符合条件的非 Spark token 中所占比例。它是 token 占比，不是账户额度百分比。 |
| `EST.Q5H` / `EST.QWK` / `EST.Q` | 归因到该实体的低置信度额度消耗估算，单位为百分点。`~` 表示近似值；`-` 表示无法计算。 |
| `API EQ.` / `API.EQ5H` | 按当前生效的 OpenAI API 费率目录换算本地模型 token。TUI 中每个 Tasks 和 Turns 行都显示当前所选 5 小时或周 scope 内的独立值；它不是 lifetime 总额，窗口缺失时显示 `-`，且不随 `EST Longx` 切换。一次性 task/turn 行固定使用当前 5 小时重置周期。区间表示请求边界可能是短或长上下文；末尾 `+` 表示这是下界，因为未计价 sample 或不完整的本地 rollout 覆盖可能遗漏额外费用；`-` 也表示没有可用本地数据或没有可应用的公开价格。 |
| Summary 中的 `~EST CR.` | 所选任意时间区间内可累加的 Codex credit 费率等价值；从估算权重归一化后以 credits 显示，适合比较相对消耗，但不是账户额度百分比或订阅账单。 |
| `EFFORT` | Codex 记录的 reasoning-effort 值。 |
| `F` | 黄色模型名和后缀表示 Fast（`serviceTier=fast` 或兼容的 `priority`）。可用 `fast` 筛选。 |
| `U` | 紫色模型名和后缀表示 Ultrafast（`serviceTier=ultrafast`）。可用 `ultrafast` 或 `ultra` 筛选。 |
| `MESSAGE` | turn 消息的本地短摘要，最多 72 个字符。对话详情折叠时仍保留一行预览；展开 Message preview 可查看匹配到的本地已保留用户正文。 |
| `SOURCE` | 记录的任务来源。TUI 筛选器包括 All（不限制来源）、Desktop（包含 `vscode`）、Subagent 和 CLI。 |

估算器依据 OpenAI 当前的 [Codex token-based rate card](https://learn.chatgpt.com/docs/pricing)。按 2026-11-18 官方价目表新增三个精确 ID：`gpt-6.2-astra`、`gpt-6.2-sol` 和 `gpt-6.1-terra`。Standard 每百万 input / cached input / output token 的费率分别为 `(200, 10, 1000)`、`(50, 2.5, 250)` 和 `(25, 1.25, 125)` credits。费率表也覆盖 GPT-6.1 Sol 和 GPT-6 Astra、Sol、Luna。见[各模型 credit 费率](docs/codex-data-capabilities.md#可以估算但不能精确归因)。

`gpt-5.6`（Sol 别名）、`gpt-5.6-sol` 和 Daybreak Blue 当前的 `daybreak-blue-latest` / `gpt-daybreak-blue-latest` 别名使用 `(100, 10, 500)`；OpenAI 说明该 Sol 促销费率至少持续到 2026-11-21。Daybreak Red 当前的 `daybreak-red-latest` / `gpt-daybreak-red-latest` 别名与 `gpt-5.6-cyber` ID 使用 `(312.5, 31.25, 1875)`，旧 `gpt-5.5-cyber` slug 仅为历史 rollout 兼容而继续映射到同一行。当前费率卡还提供 GPT-5.6 Terra 和 Luna 的 credit 费率。GPT-5.5、GPT-5.4、GPT-5.4 mini、GPT-5.3-Codex、GPT-5.2 和历史 `gpt-5.2-codex` slug 保留兼容旧 rollout 的 credit 权重。

对于识别为 ChatGPT Fast 的调用，EST 按订阅内含用量计价。GPT-6.2 Astra 和 Sol 使用 `2x`，GPT-6.1 Sol 和 Terra、GPT-6 Astra、Sol 和 Luna 使用 `2.5x`。这几款模型另购 credits 的 Fast 倍率为 `2x`。GPT-5.6 和 GPT-5.5 保留早期 `2.5x` 兼容倍率，GPT-5.4 保留早期 `2x` 兼容倍率。见[官方速度倍率](https://learn.chatgpt.com/docs/pricing#speed-multipliers)。

对记录为 Ultrafast 的调用，订阅内含额度估算对 GPT-6.2 Astra 和 Sol 使用 Standard 的 `6x`，对 GPT-6 Astra 和 GPT-6.1 Sol 使用 `8x`。符合条件的另购 credits 和按量付费用量采用各自费率。[Codex Ultrafast 费率](https://learn.chatgpt.com/docs/pricing#speed-multipliers)

本地登录态 rollout 中兼容的 `serviceTier=priority` 值在本归因中按 Fast 处理；它不是官方 Speed 页面另行说明的 API Priority 计费。精确匹配的 `gpt-5.3-codex-spark` 仍不参与归因，因为其 credit 费率尚处于 research preview；未列出或缺失的非 Spark 模型使用当前目录显式配置的 credit 后备模型，并把 scope 标为 partial。

可选 Longx 投影**默认关闭**。在 TUI 中可用 `[L]EST Longx` 持久开启，也可在某次 CLI 查询中传入 `--long-context`。开启后，程序才会对支持的模型在 Codex 额度 `~EST` 投影中额外套用 OpenAI API 公布的长上下文规则。OpenAI 的 Codex 订阅 credit 卡只说明 context 会影响 credits，并未公布完全相同的逐请求公式，因此 Longx 只是可选代理假设，不是订阅制计费事实。TUI 开关会随其他偏好保存；CLI 参数不会读取或改变该偏好。recorder 始终同时保存基础权重与可选附加权重，因此在任一界面切换都无需重装后台服务。

`API EQ.` 按内置 API 目录 revision 7 独立计算。目录包含 Standard、Fast，并为 GPT-6.2 Astra 和 Sol、GPT-6 Astra、GPT-6.1 Sol 提供 Ultrafast 费率。GPT-6.2 Astra 和 Sol 按用量记录时间选用费率，截至美国太平洋时间 2027-02-28 为 Standard 的 `3x`，从 2027-03-01 起为 `6x`。GPT-6 Astra 和 GPT-6.1 Sol 使用 `6x`。每次调用分别计算普通 input、cached input、30 分钟 cache write 和 output，其中 output 已含 reasoning token。[各模型 API 费率](docs/codex-data-capabilities.md#api-等价模型费用) · [OpenAI API 价格表](https://developers.openai.com/api/docs/pricing)

单次准确请求的 input 超过 272K 且官方公布长上下文价格时应用该价格；只有一套平价费率的模型在其支持的上下文内继续使用同一价格。较大的累计增量如果无法还原请求边界，则显示短/长上下文费用区间。对于当前结构化的普通 ThreadSpawn subagent，只有 spawn metadata 明确记录未使用自定义 role，且 child model 与经过 provenance gate 的 settings snapshot 完全匹配时，parser 才还原其有效 tier；较新 snapshot 总会覆盖旧状态，并且只有在这条路径中省略或 null tier 才表示 API `default`。内置目录把 `codex-auto-review` 作为明确的应用计价代理：使用 `gpt-5.6-luna` 费率，保留已记录的 Standard/Fast tier，tier 缺失时按 Standard，界面与 model breakdown 仍保留 `codex-auto-review`；只有活动目录中两者的 API 费率仍完全相同时才报告 `api_price_codex_auto_review_luna_proxy`。这是应用的路由假设，不是官方 API model alias。旧版或自定义 role 的 spawn、model 不匹配、其他缺失或未知 tier、模型未知、缺少所用服务层或长上下文费率、token breakdown 缺失，以及存在 cache write 但没有公开费率时，会降低已计价覆盖率，而不会套用后备价格。按次收取的工具费用及其他非模型费用不在计算范围；工具执行前后进入模型 input/output 的 token 仍按模型价格换算。因此它表示按当前 API 费率换算的等价值，不是 API 账单，也不是 Codex 订阅实际扣费。

GPT-Image-2.0 不会直接套用公告中的任一行：官方费率卡分别列出 image 和 text 两种计费，而 rollout 用量没有提供足够的模态信息来可靠选择。若普通 token 调用中出现该模型名，它会使用带 partial 标记的未知模型后备，而不会假装 image 费率是精确值。

任务树默认全部收起；可见的父任务行会汇总被隐藏后代的 token、占比、估算额度和 API 等价金额；展开后恢复各会话的独立行。

### 覆盖模型费率目录

每次进程启动时，程序会在常规配置目录查找 `model-catalog.json`：macOS 为 `~/Library/Application Support/codex-usage-monit`，Linux 为 `$XDG_CONFIG_HOME/codex-usage-monit` 或 `~/.config/codex-usage-monit`，Windows 为 `%LOCALAPPDATA%\codex-usage-monit`。`CODEX_USAGE_MONIT_CONFIG_DIR` 会和其他配置文件一样覆盖该目录。这个文件可选，程序不会自动创建：文件不存在时使用内置目录；文件存在但无法读取或校验失败时，需要计算价格或协商价格 revision 的命令会直接报错，不会静默切到另一套费率。

外部文件会完整替换内置目录，其中包括模型别名、Codex credit 费率、未知模型 credit 后备项、API 短/长上下文价格、cache-write 支持、元数据和长上下文阈值。Ultrafast 费率和 API 促销期可以单独配置。费率支持十进制字符串，从而精确表示 `31.25` 等数值。首次使用时，`estimatorRevision` 和 `apiPricingCatalogRevision` 必须高于内置 revision（目前分别为 10 和 7），之后每次修改对应映射或费率都必须递增相应 revision。编辑后重启 TUI 和 recorder 生效。参与同步的全部机器必须使用相同 revision 和规范化目录指纹，远程协议 v5 会在合并数据前拒绝任何不匹配。[完整示例目录](docs/model-catalog.example.json)

新模型或费率变更的维护步骤与官方来源见[模型目录维护流程](docs/model-catalog-maintenance.md)。Agent 按最新文档核实规则，并同步更新内置代码、完整示例和相关测试；本机程序更新另行执行。

### 状态标识

| 标识 | 含义 |
| --- | --- |
| `R RUN` | 运行中的任务或进行中的 turn。对于只来自 rollout 的任务，状态根据最近活动推断，并不能证明操作系统进程仍然存活。 |
| `W WAIT` | 当这些状态可用时，归并等待审批和等待输入状态。 |
| `D DONE` | 已完成的 turn/task，或空闲 task。 |
| `X STOP` | 已中断。 |
| `F FAIL` | 已失败。 |
| `? STALE` | 数据过期或状态未知。 |

Task 状态证据和置信度是两个独立的 JSON 字段。Task 的 `statusProvenance` 可以是 `live`、`server_snapshot`、`local_exact`、`inferred`、`estimated`、`stale` 或 `unknown`；`statusConfidence` 值包括 `high`、`medium`、`low` 和 `unknown`。Turn 记录目前只提供 `status`，没有这两个证据字段。

为了保持 schema 一致，额度归因 confidence 使用相同枚举，但当前估算器在能够计算时只输出 `low`，不能计算时输出 `unknown`。TUI 特意使用 `~` 或 `-` 传达这一点，而不是为每一行增加 confidence 列。

### 走势字段

| 图表 | 含义 |
| --- | --- |
| `Quota Remaining` | 持久化的服务端 `100 - usedPercent` 观察值。5 小时和周周期是独立序列；没有 recorder 运行时产生的缺口不会插值。 |
| `Weekly Local Tokens` | 当前服务端周周期内，符合条件的本地 token 增量累计值。 |
| `Weekly ~EST Usage` | 使用最新周 gauge，把额度按截至各时间点的本地 Codex credit 费率权重分配。它是低置信度分配，不是独立的服务端测量。 |
| `15m Local Tokens` | 按调用完成观察时间放入 UTC 对齐 15 分钟桶的本地 token 增量。 |
| `15m ~EST Usage` | 把同一周低置信度分配拆到这些 15 分钟 credit 费率权重桶。 |

历史使用 UTC 保存、按本地时间显示。周累计样本使用原始调用时间，因此可以精确切在服务端给出的任意重置分钟。Summary 的项目拆分从新版本开始向前记录，`1h` 到 `1d` 图表桶均由同一份持久化 15 分钟观察聚合而来；切换粒度不会重新扫描 rollout，也不需要另一种 recorder 模式。首次在 TUI 选择历史不完整的近 30 天范围，或运行 `summary --range 30d` 时，共享覆盖策略会执行一次仅扫描本地数据的 31 天回填，并临时扩大文件上限；TUI 在后台执行，一次性命令则在输出前完成。日常 recorder 仍保持已配置的轻量 lookback。按 history namespace 保存的标记会避免部分回填在每次启动或调用时重复运行；覆盖仍不完整时，七天后可再次自动尝试。无法重建的桶继续显示为 `PARTIAL`，总量会明确标为已知下限，未知时间桶留空而不会当成零。EST 聚合会携带估算器 revision，避免静默混用不同权重定义。内置双权重映射对应 estimator revision 10；外部目录使用它自己声明的更高 revision。每次新的本地观察都会同时保存基础 Codex credit 代理值与可选 API 长上下文附加值。Longx 关闭时，无法核实请求边界的大聚合不会影响完整性；开启时仍保留基础费率，并标记 `long_context_usage_unknown`，不会猜测。SQLite 初始化保留配额采样，不导入旧派生用量；需要的用量从现存 Codex 日志按当前估算器重建，不静默复用不兼容的权重定义。混合 estimator revision 仍不会合并。由于计算采用最新周 gauge 和完整周期分母，新增本地调用、服务端样本、切换估算口径或升级估算器后，之前绘制的 `~EST` 柱可能被修订。跨越周重置边界的 `15m ~EST` 桶会被排除并标记为 partial，而不会混入相邻周期。

Trends 的 Inspect 直接显示所选观测点原始保存的准确时间戳和值，而不是从图表坐标反推。对于 Trends 中的 15 分钟柱，读数会以本地时间显示其准确的 UTC 对齐桶区间。Summary 的 Inspect 则显示当前 `1h` 到 `1d` 粒度下所选派生本地聚合桶的起点、区间和值；它不是原始事件时间戳。

## 精度和限制

- **Token 是 rollout 观察值。** Task/turn/模型计数来自单调累计计数器的增量。在相关日志完整、计数器没有发生歧义重置时，它们在每个已扫描的本机或显式同步来源内是准确值。
- **账户用量指标是服务端数据。** 当前额度窗口百分比和重置时间来自 Codex App Server；离线或降级时则来自已过期（`stale`）的本地后备数据。
- **实体额度始终是估算。** Codex 不提供官方的每 task 或每 turn 额度账单。`EST.Q*` 将当前普通 `codex` 用量指标映射到已观察模型/服务层 Codex credit 费率权重上。可选 API 长上下文倍率默认关闭；无论选择哪种口径，尚未同步的机器或客户端活动都可能使结果失真。
- **API 等价费用只覆盖有观察证据的模型 token。** 它按当前生效目录的 API 价格换算本机观察到、或从显式 included 远程来源导入的模型调用。Models 面板会在 replica 去重后，按模型/服务层汇总全部来源；不会为单个 task、session 或 turn 猜测模型拆分。它不包含按次工具费、容器、存储、搜索调用、税费、区域加价或协商合同价格；未同步来源会保持缺失，不会被估算补齐。旧版远端历史尚未持久化逐模型 API 费用时，会明确保持为下限，直至通过回放或 bootstrap 补充更完整的数据。已摄取远端 generation 的目录指纹若不同，原始 token/call 证据仍显示，但旧目录生成的 EST/API 派生值会被屏蔽并标为 partial，直到完成兼容目录的重新同步。
- **需考虑 workspace 的费率卡迁移状态。** token-based 卡适用于绝大多数方案，但 OpenAI 说明仍有少量 Enterprise workspace 使用旧的按消息计费卡。监控器无法从本地 rollout 判断 workspace 是否已迁移，因此这些用户不应把 `~EST` 视为其适用计费卡的代表值。
- **`partial` 表示可用但不完整。** 较短的回溯范围、`--max-files`、无法读取/损坏的行、计数器重置、已过期的数据源或缺少周期边界，都可能把快照/窗口标为 `partial`。此时仍可能显示估算值。
- **归因只针对特定额度桶。** 所有额度桶都会显示，但 task/turn/模型归因目前使用普通 `codex` 桶。精确匹配的 `gpt-5.3-codex-spark` 用量不进入本地归因分母。
- **任务结束不等于账单精确。** 已结算任务可以拥有精确的本地可观察 token 总量，但其额度估算仍然是低可信值。
- **历史区分零值和缺失。** 程序停止会在服务端额度历史中留下缺口。SQLite 初始化保留旧配额采样，不导入旧周累计历史或本地聚合桶。所需用量根据仍可读取的 rollout，在配置的扫描天数、文件上限和既有 Summary 有界回填策略内按需重建；日志缺失或截断仍会明确显示 partial。旧 30 分钟桶不会近似拆成 15 分钟桶。

公式、费率卡后备规则、计数器处理和详细的不完整原因语义见[数据能力和限制](docs/codex-data-capabilities.md)。

## JSON 输出

JSON 输出使用稳定的 camelCase 字段名。snapshot 系列输出目前报告 `"schemaVersion": 2`。

| 字段 | 含义 |
| --- | --- |
| `asOf` | 快照时间。 |
| `apiPricing` | 当前生效的内置或外部 API 价格目录版本、费率日期、来源 URL，以及 `current_api_rates_model_tokens_only` 计算口径。 |
| `apiEquivalentCost` | 首选当前 5 小时周期的纯 token 总额、覆盖率和 partial reasons；没有当前 5 小时分析时省略。 |
| `partial` | 结果可用，但一个或多个数据源/周期不完整或处于降级状态。 |
| `sources` | 数据源是否为最新、来源证据和采集详情。 |
| `limits` | 所有额度窗口。 |
| `rateLimitResetCredits` | 权威的重置机会数量，以及可选的逐条详情。 |
| `tasks`、`turns`、`models` | 本地实体记录和首选窗口的兼容字段。 |
| `attribution` | 首选窗口归因摘要和数据质量详情。 |
| `windowAnalyses` | 每个当前重置周期独立的 task/turn/模型归因。 |
| `accountUsage` | App Server 可用时返回的累计、每日、最长 turn 和活动连续天数摘要。 |
| `stats` | 扫描和解析器统计。 |
| `warnings`、`errors` | 采集过程中的警告和错误诊断。单个数据源出错不一定会使整个快照不可用。 |

独立报告命令会序列化完整的共享数据对象，而不是抓取文本或 TUI 渲染结果：

- `summary` 输出查询条件、UTC 窗口、所选指标和可加总的精确总量、覆盖状态（`complete`、`partial`、`missing`）、`valueIsLowerBound`、partial reasons、本地墙上时间图表桶、稀疏逐项目桶，以及项目/session/turn 层级；精确的 `u128` 指标/值字段使用十进制字符串。它有独立的报告 `schemaVersion`。
- `trends` 输出 5 小时与周剩余额度点、周 token/估算点、`fifteenMinuteTokens` / `fifteenMinuteEstimated`、准确读数和区间、所选 24 小时边界，以及历史可用性/警告；精确 token 读数使用十进制字符串。
- `health` 把带版本的 snapshot、历史、recorder 和可选服务健康状态一起输出，也会报告 recorder/服务读取错误。它不包含 task 记录和专门的 `codexHome` 字段，但保留的诊断文本仍可能带来源路径；该报告有独立的 `schemaVersion`。
- `service status --format json` 输出 `platform`、`state`、`installed`、`running`、注册路径、最近历史 heartbeat、`heartbeatRecent` 和详情。

pretty 与 compact 模式只在空白格式上不同。`--long-context` 不会切换到另一套 schema，并会按命令在 `estimateProjection`、`apiLongContext` 或 `apiLongContextMultiplier` 中记录所选估算口径，消费者无需从数值反推。

Token 用量包含 `inputTokens`、`cachedInputTokens`、`cacheWriteInputTokens`、`outputTokens`、`reasoningOutputTokens` 和 `totalTokens`。不要把这些字段相加：cached input 与 cache write input 都是 input 的子集，reasoning output 是 output 的一部分，而 `totalTokens` 已经是总量。

`apiEquivalentCost` 使用精确十进制字符串输出 `minimumPicoUsd` 和 `maximumPicoUsd`，并附带已观察/已计价的 rollout usage sample 数和 token 数。一个非精确 sample 可能包含多个请求，因此 `observedSamples` 与 `pricedSamples` 不能当作请求数。`modelBreakdown` 包含所有已观察模型，包括额度估算排除且无法计价的模型。顶层值和 task/turn/model 投影固定使用首选当前 5 小时窗口；`windowAnalyses[]` 还提供周周期结果。按 thread 过滤的 Turns 响应会省略覆盖所有 thread 的顶层总额，但保留逐 turn 金额。金额只覆盖已计价模型调用；使用前应同时检查 `partialReasons` 和覆盖率。最小值与最大值相同表示单一价格，不同时表示短/长上下文请求边界尚未确定的区间。

对于重置机会，`availableCount` 是权威值。`credits: null` 表示只知道数量；`credits: []` 表示已经读取明细，并且返回的列表为空。如果服务端截断详情，非空列表仍可能短于 `availableCount`。

为了兼容，旧的逐实体归因字段会映射到首选的 5 小时窗口。需要同时使用 5 小时和周周期数据时，请读取 `windowAnalyses[]`。

### 退出码

| 代码 | 含义 |
| --- | --- |
| `0` | 结果完整。 |
| `1` | 无法生成有效结果。 |
| `2` | 结果可用但部分不完整。 |
| `64` | 命令行用法错误。 |

对数据报告而言，`1` 特指所请求数据没有可用结果，例如 Summary 覆盖完全缺失或 Trends 没有任何观察值；`2` 仍会返回已有数值、覆盖率和诊断。统一 `health` 命令正常只返回 `0` 或 `2`，因为它的用途就是报告降级组件，而不是丢弃这些状态。

## 隐私和本地数据

监控程序读取 `sessions` 和 `archived_sessions` 下的 Codex rollout，读取 `session_index.jsonl`，并查询本地 App Server。它不会读取 `auth.json`，监控操作也绝不会消耗重置机会。

打开任务是显式操作：`o` 可以在 Zellij 中启动 `codex resume`；选择 Copy 时，只会把恢复命令写入终端剪贴板。详情见[终端任务恢复行为](docs/codex-terminal-resume.md)。

会话详情还提供需要显式确认的本地会话删除操作。请求 Codex 删除会话及其生成的子代理会话前，monit 会持久保存各线程自身的用量事件，以及识别和项目归属计算所需的少量信息。用量账本不保存消息正文、工具参数和输出、Git 数据或会话配置。活动会话、目标身份不明确或用量采集不完整时，不能通过此入口删除。

删除操作通过 Codex 官方 proxy 和 Unix socket 上的 WebSocket 协议，连接 `$CODEX_HOME/app-server-control/app-server-control.sock` 对应的已有 App Server。服务必须已经运行；monit 不会启动替代服务，也不会静默回退到独立实例。预备与确认绑定同一个端点，删除成功同时要求 RPC 成功响应和全部已确认会话对应的 `thread/deleted` 通知，让连接该服务的桌面端收到同一删除广播。端点不可用或缺少通知时明确报错，不重试删除。账本中的 Deleted 表示本地数据已确认删除，不能代替对已断开桌面客户端侧栏状态的确认。

由 monit 确认删除的会话集中显示在 Overview 的 Tasks 列表 **由 monit 删除的会话** 根节点下，默认折叠，平铺和树形模式均保留该组。根节点按当前筛选所匹配子项中最近一次删除时间，与普通任务一起排序。回车或点击根节点展开；子项可查看已保存的用量详情。根节点只是展示分组，不算一条真实任务。原用量继续按发生时间参与当前窗口、模型和历史统计，并避免重复计数。在其他地方删除的会话不增加额外追踪。

删除用量账本属于长期用户数据，独立于 rollout 缓存和可重建历史，备份应用状态时应一并保留；原日志删除后，它提供已保存的用量依据。删除失败或中断时，保留操作记录供核实，不自动重试结果不明的删除。在线刷新会通过只读检查 Codex 的完整持久化会话索引和本地会话日志，核实这些已有操作；复核不会再次发送删除请求。即使对话轮次已经完成，其他进程仍持有会话写入器时，Codex 也可能拒绝删除。用量完整性以记录的采集时刻为界，无法保证其他 Codex 进程不会在采集和删除之间继续写入。

持久化缓存可能包含有限的任务标题和消息摘要。使用 `--redact-content` 可以把标题替换为 `[redacted]`、省略消息摘要，并把新数据写入独立的脱敏缓存；使用 `--no-rollout-cache` 可以禁用解析缓存。脱敏模式不会删除之前由非脱敏运行创建的缓存。

默认缓存位置：

- macOS：`~/Library/Caches/codex-usage-monit`
- Linux：`$XDG_CACHE_HOME/codex-usage-monit`；未设置 `XDG_CACHE_HOME` 时为 `~/.cache/codex-usage-monit`
- Windows：`%LOCALAPPDATA%\codex-usage-monit\cache`

设置 `CODEX_USAGE_MONIT_CACHE_DIR` 可以覆盖缓存目录。

历史和 recorder 状态属于用户数据，而不是可重建的解析缓存。默认位置为：

- macOS：`~/Library/Application Support/codex-usage-monit`
- Linux：`$XDG_STATE_HOME/codex-usage-monit`；未设置时为 `~/.local/state/codex-usage-monit`
- Windows：`%LOCALAPPDATA%\codex-usage-monit`

设置 `CODEX_USAGE_MONIT_STATE_DIR` 可以覆盖状态目录。source-aware 历史使用 `history-v2` 下的 SQLite，保留期为 90 天。独立的 `deleted-sessions-v1` 用量账本按 Codex home 隔离，不随历史过期或重建而删除。`--no-rollout-cache` 不会禁用历史或此账本，删除后台服务也不会删除它们。

## 故障排查和诊断

### `codex-usage-monit: command not found`

打开一个新 shell，或执行安装器输出的 PATH 命令。使用默认安装目录时：

```bash
export PATH="$HOME/.local/bin:$PATH"
```

### 账户额度缺失或过期

确认同一用户已经安装并登录 `codex`。只有本地 rollout 数据可用时，请使用 `--offline`。离线/stale 额度会按设计生成 partial 结果。

### 周总量不完整

扩大扫描范围和文件上限，确保覆盖完整的服务端重置周期：

```bash
codex-usage-monit --days 14 --max-files 2000
```

### 启动或运行时性能

```bash
codex-usage-monit debug-startup
codex-usage-monit --startup-log /tmp/codex-usage-startup.jsonl
codex-usage-monit --perf-log /tmp/codex-usage-perf.jsonl
codex-usage-monit --trace-log /tmp/codex-usage-trace.jsonl
```

首次运行、解析器版本变化或禁用缓存时，因为需要从头解析 rollout，耗时可能更长。
运行时日志会记录采集刷新、历史写入/读取耗时和分片数量、绘制聚合，以及周期性的 CPU、内存和 I/O 样本，不包含 session 内容。
trace 日志粒度更细并会增加少量诊断 I/O，因此默认关闭。启用后会记录高耗时操作和外部进程边界，包括 App Server RPC、有界 Git 探测和 SSH 交换的耗时、结果分类、字节数、限制参数，以及远端目标的单向指纹。它不会记录凭据、session 文本、原始主机名、文件路径、stderr 正文或完整命令行。Unix 上的 trace 文件会以私有权限创建；安装 recorder 服务时也会保留显式指定的 trace 路径。

## 文档

优先在本地验证：Linux 使用 Docker，Windows 使用 UTM 虚拟机，macOS 使用宿主机。
积累一批较大修改、需要集中验证时，再手动触发远程 CI；普通 push 和 PR 不会自动运行测试。
版本标签会在发布前执行完整验证。
TUI 交互测试使用 Unix PTY 或 Windows ConPTY；跨目标编译检查不代表 Windows 运行验证已经通过。

- [本地优先测试与手动 CI](docs/testing.md)
- [Linux Docker 测试](docs/linux-testing.md)
- [数据能力和限制](docs/codex-data-capabilities.md)
- [终端任务恢复行为](docs/codex-terminal-resume.md)
- [TUI 集成测试](docs/tui-integration-testing.md)
- [Windows 和 UTM 测试](docs/windows-testing.md)
- [更新日志](CHANGELOG.md)

## 许可证

[MIT](LICENSE)

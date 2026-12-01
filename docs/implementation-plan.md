# 实现路径

更新日期：2026-11-18

## 1. 技术选型

使用 Rust 构建单二进制：

- `ratatui` + `crossterm`：TUI 与终端事件；
- `clap`：CLI；
- `serde` + `serde_json`：rollout、App Server 与 JSON v2；
- `chrono`：窗口与时间；
- `walkdir`：受限目录发现；
- `anyhow`：错误边界。

v0.1 不引入 async runtime、文件 watcher 或 SQLite 索引。后台刷新使用一个受控 worker thread，rollout 缓存只存在于 TUI 进程内。

## 2. 实际架构

```mermaid
flowchart LR
  A["Codex App Server account reads"] --> D["Snapshot builder"]
  B["Rollout JSONL"] --> C["RolloutCache + reducer"]
  C --> D
  D --> E["Ratatui TUI"]
  D --> F["Text output"]
  D --> G["JSON schema v2"]
```

模块：

```text
src/
  app_server.rs   JSON-RPC stdio 只读客户端
  rollout.rs      文件发现、规范化事件、缓存、全局 reducer
  model_catalog.rs 内置/外部模型映射、credit 费率与 API 价格目录
  attribution.rs 当前 codex reset cycle 的 token 聚合与额度估算
  snapshot.rs    来源融合、partial 与账户快照历史
  domain.rs      统一 schema/provenance/confidence
  output.rs      text/JSON section 输出
  tui.rs         Overview/Other、reset 展示、筛选与焦点交互
  cli.rs         参数、子命令与退出码
```

## 3. 数据采集

### App Server

每次账户刷新启动 `codex app-server`（默认 stdio transport），执行：

1. `initialize`；
2. `initialized`；
3. `account/rateLimits/read`；
4. `account/usage/read`。

客户端有统一总超时和子进程回收，不读取 `auth.json`，不调用控制或写接口。`account/rateLimits/read` 除多桶窗口外还解析可空的 `rateLimitResetCredits`：`availableCount` 是权威数量，`credits` 使用 `Option<Vec<_>>` 保留“只知道数量”的 `null` 与“已获取且为空”的 `[]` 差异；每项保存原始 `status` / `resetType`、可选标题/描述、`grantedAt` 和可空 `expiresAt`，但不保留不透明 id。单条明细非法时丢弃该行并产生 warning/partial，保留 count、其他有效明细和同一响应中的 limits；汇总容器非法时也不能丢掉有效 limits。TUI 在内存中保留连续账户额度快照；一次性命令只拥有本次快照。监控器不会调用 `account/rateLimitResetCredit/consume`。

`limits` 子命令先走这条轻量路径。若无服务端额度，再执行本地 rollout 扫描做 stale fallback；fallback 按规范化 `limit_id` 各自保留最新观测，不能只取全局最新一条。

### Rollout

Token 与状态历史只扫描：

```text
CODEX_HOME/sessions/**/*.jsonl
CODEX_HOME/archived_sessions/**/*.jsonl
```

保留的规范化语义包括 session metadata、subagent 的直接 parent thread id、title preview、最多 72 字符的 turn 用户消息摘要、turn context、task start/finish、token counter、rate snapshot 和 subagent foreign baseline。只有 `thread_source=subagent` 或结构化 `source.subagent` 确认身份后才建立 parent link，优先取 `source.subagent.thread_spawn.parent_thread_id`，再兼容顶层 `parent_thread_id` 与旧日志 `forked_from_id` 的 snake/camel 变体；普通 resume/fork 也会带 `forked_from_id`，不得被误归为 subagent。`session_id` 是根会话，不能用于直接父子关系。未知记录忽略，坏行/不可读文件计入 partial。缓存层另外检查 `$CODEX_HOME/session_index.jsonl` 的文件指纹，仅在创建、修改或替换时重新读取，并按 `updated_at` 为每个 thread 选择最新非空 `thread_name`；materialize 使用缓存标题覆盖 title preview。文件缺失、删除、不可读或记录损坏时保留 rollout 回退值，读取失败不缓存为成功结果并在后续刷新重试，redact 模式完全跳过标题索引。单独重命名会在 TUI 下一次刷新生效而无需重解析 rollout。

subagent 文件可能先声明 child，再嵌入 parent 全历史，最后继续 child。Reducer 只把 parent 累计 token 当作 child counter baseline，不发出 parent turns/calls/rate observations。当前普通 ThreadSpawn 的官方实现从 parent turn config 启动 child；parser 只在结构化 metadata 明确带有 `agent_role=null` 时保存经过 provenance gate 的 settings snapshot，并且只在 child `turn_context.model` 完全匹配时还原服务层。较新 snapshot 总会覆盖旧状态；只有在这条路径中省略或 null tier 才规范化为 API `default`，损坏值会清空旧 tier 并保持未知。旧日志缺少该 gate、自定义 role 或 model override 时不继承，也不由 parser 猜测价格。API cost 层另有一个明确、可审计的产品策略例外：`codex-auto-review` 保持原始 label，内置目录为它提供与 Luna 相同的独立 API 价格 profile，tier 缺失时按 Standard；只有两者活动费率完全相同时才附加 proxy assumption reason。外部完整目录要保留该策略时也必须显式提供同样的独立价格项。

## 4. Rollout 缓存

每个 rollout 与 session title 索引的 fingerprint 包括 length、mtime，Unix 下再包含 dev、inode 与 ctime。rollout 缓存值是规范化事件，不是独立 token delta；这样重新归并时仍能正确处理跨文件累计 counter、reset 与 foreign baseline。标题索引缓存值是当前 thread title map，文件未变化时 materialize 只复用该 map。

刷新步骤：

1. WalkDir 与 metadata 重新发现候选；
2. 按 mtime 选取 `max_files`，再按时间顺序归并；
3. fingerprint 不变则复用规范化事件；
4. 变化文件完整重读，其他文件不 I/O；
5. 选择集或任一文件变化时重建 reducer；
6. 完全无变化时复用 reducer，只按 `now` 重算 Running/Stale。

最新真实 debug 基准：235 文件、约 232k 行，cold 约 5.7s，warm 约 55ms。

## 5. Token 重建

每个 thread reducer 维护：

```text
active_turn_stack
last_turn_id
previous_cumulative
turn/model metadata
```

相同累计值去重；每字段单调时计算 delta；嵌套 turn 完成后恢复父 turn；task finish 后的最终 delta 使用 `last_turn_id`。Counter 回退时只建立新的累计基线，不把回退样本重复计入，并增加 `ambiguousTokenResets`、把数据标为 partial。`totalTokens` 是总量，cached/reasoning 仅作为 breakdown。

用户消息有显式 `turn_id` 时直接归属对应 turn；缺失时只归入 `active_turn_stack` 顶部，没有 active turn 时不猜测归属。每个 turn 只保留首条摘要；`--redact-content` 在规范化阶段同时丢弃 task 标题与 turn 消息摘要。

Task 来源先识别 subagent，再使用 `originator` 区分 desktop/cli，最后回退到 rollout `source`。Turn 的 reasoning effort 从 `turn_context` 保留到 JSON、text 和 TUI。窄面板将 effort 前置合并到模型单元格。Turns 表格用黄色显示 Fast 的模型名称与 ` F` 后缀，用紫色显示 Ultrafast 的模型名称与 ` U` 后缀。详情底栏在模型名称后显示 ` Fast` 或 ` Ultrafast`。

Recent tasks 和 Turns 不使用独立状态列，而以轻量行背景色及单字符标记表达状态；Tasks 底部始终渲染统一图例，空间足够时在右侧保留选中 task 的状态证据，并增加消息摘要列。Tasks/Turns 的点击选择与滚轮 viewport 独立，滚轮按 btop 的面板路由习惯每格移动 3 行；turn 选择按 `turn_id` 跨刷新保持，详情面板使用已有 TurnRecord 展示时间、时长、token breakdown 和归因指标。一次性 text 输出显示消息摘要，JSON schema v2 使用 `messagePreview`。

Overview 维护独立 `WindowScope`，在最顶栏中用 `[5h]` / `[Week]`、键盘 `5` / `W` 或整块按钮点击切换；同一栏增加默认关闭的 `[L]EST Longx`，由 `L` 或整块按钮点击切换可选 API 长上下文口径。Tasks、Turns、Models、Models 内的 attribution 摘要和 turn detail 必须从同一 scope、同一估算口径读取，标题和列名不得硬编码成 5h。Tasks/Turns 行的 `API EQ.` 分别使用所选 5h/Week scope 的会话/对话独立值，不是 lifetime；窗口或本地数据缺失时显示 `-`，rollout/lookback 覆盖不完整时用末尾 `+` 标明金额下界，且不随 `Longx` 切换。Trends 的 Weekly/15m `~EST` 图跟随倍率开关，原始 token 图不跟随。切换 scope 或口径保留搜索、来源筛选、键盘焦点，以及新 scope 中仍存在的 `thread_id` / `turn_id` 选择。独立 Attribution TUI 面板删除，但一次性 text/JSON 的 attribution 数据结构保持兼容并保持基础口径。快捷键字符按仓库 btop 风格规则单独渲染，文本输入焦点继续先消费可打印字符。

TUI 单独维护 task 标题/项目名查询、`TaskSourceFilter` 和 `Focus` 状态，不写回 `Snapshot`。名称条件对 task 标题或 `cwd` basename 做大小写不敏感的子串匹配；过滤后的位置映射到 `snapshot.tasks` 的绝对索引，点击、滚动和键盘导航都经过同一映射，确保 Turns 始终绑定正确 thread。历史 `vscode` 来源作为 desktop-class 匹配 Desktop，其他未知来源只出现在 All；无匹配项时 selected thread 为空。顶部筛选控件复用 Tasks 面板边框，不占用 80x24 的数据行；长查询按 Unicode 显示宽度围绕光标水平裁剪。顶层视图 tab 每帧按 Ratatui 实际 padding/divider 计算鼠标 hitbox。

Tasks/Turns 分别维护 selection 与 viewport；键盘选择设置 reveal pending，滚轮只改变 viewport。刷新按 `thread_id` / `turn_id` 恢复仍满足筛选的选择；Recent tasks 偏移为 `0` 时保持顶部锚定，使刷新插入的最新 task 立即可见，非零偏移才按刷新前的首行 `thread_id` 锚定阅读位置。对象消失或被筛掉时回退到第一条匹配 task，并在必要时把焦点退回 Tasks。可执行焦点跳转时，Tasks/Turns 标题分别显示 `↵` / `←`；Tasks 标题始终预留固定提示宽度，避免筛选控件随焦点切换位移。可见按钮把真实快捷键拆为独立 accent/bold span，标签整体继续共享同一鼠标 hitbox；Tasks/Turns 右边框由共享几何函数绘制比例滚动条，Down/Drag/Up 状态只更新对应 viewport offset，轨道点击、滚轮与数据行选择保持独立。

Turns 使用自己的查询、光标、取消恢复状态和筛选后索引投影；模型、推理强度、消息、状态、turn ID 与 Fast、Ultrafast 标识共享同一匹配入口。查询非空时标题稳定保留 `[Del]` 命中区，仅在对应面板处于非编辑焦点时强调 `Del`；此时键盘 `Delete` 清空完整查询，编辑焦点中的 `Delete` 仍只删除光标字符。所有 Turns/TurnSearch 到 Tasks/TaskSearch 的焦点转换经过同一入口，先清除 Turns 查询、编辑恢复状态和过滤投影，Tasks 查询保持不变。`V` 控制默认显隐，默认隐藏时 `Enter` / 可点击 `↵` 只设置临时可见状态，`Backspace` / 可点击 `←` 返回 Tasks 并清除该状态。速度标识来自 `thread_settings_applied` 的 `service_tier`，在 turn 激活时快照，避免之后的设置变化回写历史 turn。

Recent tasks 默认 Flat；`R` / `[R]Tree` 切换 Tree。过滤仍先得到绝对 task index 集合，Tree 只在该集合内为 `source=subagent` 的节点解析 parent 链，再生成带 Unicode connector 前缀的扁平显示投影；缺失/被过滤 parent 成为 orphan root，自引用边和会形成循环的 parent 边在构图时直接拒绝。每个子树使用其中最小的原始 recency position 作为排序 key，使最新 child 把父分支带到前面；该排序在折叠前完成，隐藏后代仍能推动分支。App 以 thread id 保存折叠集合，并在刷新时剔除已消失的 id；投影 DFS 在父节点折叠时记录并跳过完整后代集合，selection、viewport、mouse hitbox、scrollbar 与刷新锚点继续消费同一可见投影。大写 `E` / `[E]Collapse` 以空折叠集合构造当前过滤条件下的完整展开投影，再把所有 `has_children` 节点加入折叠集合，因此不会漏掉嵌套在已折叠祖先下的父节点；若这些节点已经全部折叠，则固定宽度标签切为 `[E]Expand` 并只从集合中移除当前过滤树的父节点。渲染折叠父行时，用父节点及隐藏后代对 `TokenUsage` 与 `API EQ.` 分别求和，并按当前 `codex` scope 的非 Spark 本地 token/credit-rate 分母重算 `TOKEN%` 与 estimated quota。展开行恢复逐会话值，`Snapshot` 原始实体保持不变。拥有子节点的行保留固定宽度 `[-]` / `[+]` 区域，Tasks 焦点下由 `-` / `+` 操作，鼠标点击整块区域时先选择父节点再切换折叠状态。派生 depth 只属于投影，用于让真实 child 省略重复 project；被过滤 parent 的 orphan root 保持完整标签。

Turns 与 Models 首次启动默认可见，`V` / `[V]Turns` 和 `M` / `[M]Models` 在最顶栏共同切换对应面板显隐；隐藏时主布局接管释放的空间，顶栏恢复入口与 scope、`[L]EST Longx` 控件保持可用。Models 使用单一外框，内容先渲染当前 `codex` scope 的 gauge、本地非 Spark token、带 `~`/`-` 的 EST，以及方法、external activity 与具体 partial reasons，再渲染无嵌套边框且不含 confidence 列的模型表；开启倍率时标题明确标记 `EST Longx ON`，即使模型为空，unavailable/归因信息仍然存在。Other 保留 Sources、Collection 和 Diagnostics，并新增 `ITEM / STATE / GRANTED / RESET TIME` 表：先显示重置机会明细，再按 bucket 展开所有 primary/secondary 窗口；`RESET TIME` 使用本地完整日期、秒和 UTC offset，宽布局的 `GRANTED` 同样完整，窄布局只缩短 `GRANTED`。窗口缺值显示 unavailable，机会永不过期显示 never。标题单独显示 `availableCount`、provenance，以及 `DETAILS UNAVAILABLE`、正常截断的 `SHOWING n/N` 与异常 `PARTIAL` 状态。其他额度桶仍不进入 Models attribution。

TUI 增加 `4 Settings` 顶层页。Display 分组管理主题、Turns/Models 面板和 `EST Longx`；Table columns 分组以全局开关管理 Tasks、Turns、Models 的 Tokens、Token share、Estimated quota 和 API equivalent 列。Task/model 身份列及 turn model/effort/message 列始终保留。宽度不足时可按优先级临时省略低优先级指标列，但不改变已持久化的用户选择。

非搜索状态的 `Esc` 打开覆盖式退出确认弹窗，弹窗吞掉底层键鼠事件，`Enter` 确认、`Esc` 取消；`Ctrl-C` 和既有 `q` 仍直接退出。搜索输入状态继续优先消费 `Esc`，只恢复编辑前查询。

TUI 颜色集中到 dark/light palette；首次运行默认 dark，CLI 的 `--theme light`（别名 `bright`）只传入无子命令的 TUI 路径并优先于保存值，运行中按 `t` 切换。palette 不进入 `Snapshot`、采集配置或 `OutputRequest`，所以不会改变采集与一次性 text/JSON。

新增独立 `ui_state` 模块，把主题、View、WindowScope、默认 false 的 `apiLongContextMultiplier`、Turns/Models 显隐、全局 `tableColumns`、TaskListMode 和 TaskSourceFilter 映射为版本化 camelCase JSON。路径按 `CODEX_USAGE_MONIT_STATE_DIR`、`XDG_STATE_HOME`、平台用户级 state 目录依次解析；损坏/缺失字段回退默认值，未来 schema 禁止旧版本覆盖，写入使用私有目录和同目录原子替换。事件处理前后只比较上述稳定偏好，有变化时写回并在正常退出兜底；搜索、焦点、selection、viewport、Settings 选择行、临时 Turns 与 thread 折叠集合留在进程内。

## 6. 窗口和额度估算

窗口 key 为 limit id、duration 和容差内的 reset time。仅选择当前有效窗口。每个窗口的实际周期都是 `[resetsAt - windowDurationMins, resetsAt)`；因此 week 是服务端当前 `resetsAt - 10080m` 到 `resetsAt` 的 reset cycle，不是 `now - 7d`，也不是自然周。

每个 300/10080 分钟 duration 只选择规范化 `limit_id == codex` 的当前窗口作为可分析 scope；服务端优先于同桶的离线 stale fallback。`codex_bengalfox` 和其他桶继续进入 limits gauge/Other Resets，但不生成 `WindowAnalysis`。按所选窗口自身的 reset 边界过滤调用，模型名 trim 后与 `gpt-5.3-codex-spark` 大小写不敏感精确相等时排除；其他调用（包括 None/空模型）进入普通 `codex` 分母。

Exact 部分：按窗口时间筛选本地 token events，聚合到 model、turn、task。

Snapshot 增加 `windowAnalyses`，每项携带 descriptor、summary、独立 `partial` / `partialReasons`，以及按 task/turn/model 聚合的 usage；同一 duration 最多一个普通 `codex` 分析。`windows` 子命令和 `snapshot --section windows` 输出该结构。可用重置机会以可选的 `rateLimitResetCredits` 只随 Limits section 输出，保留 `availableCount`、`credits`、provenance 和 as-of；`credits: null` 与 `[]` 分别表示明细未知和已获取空列表，明细少于 count 表示服务端截断。整个账户刷新失败时旧 count 和明细一起保留并标为 stale；成功响应的 summary、`null` 或 `[]` 都是 fresh 事实，不回填旧 summary/明细。旧 summary JSON 缺少 `credits` 时按 `null` 反序列化兼容。为保持既有 JSON 消费者兼容，原有 task/turn 的 `windowTokenUsage`、`localTokenSharePercent`、`estimatedQuotaPercent`、`quotaConfidence`，以及顶层 `models`、`attribution` 和旧 summary 字段继续保留；首选字段固定投影 5h `codex` 分析，没有可用 5h 时保持 unavailable/empty，绝不投影 Week。schema v2 另增 `apiPricing` 与窗口/实体 `apiEquivalentCost`。TUI/text 的展示简化不改变 `statusConfidence`、各层 `quotaConfidence` 或 attribution `confidence` 的 JSON 字段名与枚举值。

本地可观察 token 占比只有在 rollout 扫描覆盖窗口起点且数据完整时才标为 exact。采集器除现有 truncated/unreadable/skipped/counter-reset 检查外，还比较 `--days` cutoff 与各 scope 的 `startsAt`；lookback 不足时只将对应分析标为 partial，limits gauge 仍可保持服务端完整。完整扫描下 `TOKENWK%` 可精确结算，quota share 仍走 estimated 口径。

Estimated 部分：

费率计算前通过 `model_catalog` 初始化一次不可变的进程内目录。路径与用户配置目录一致：macOS `~/Library/Application Support/codex-usage-monit/model-catalog.json`、Linux `$XDG_CONFIG_HOME/codex-usage-monit/model-catalog.json` 或 `~/.config/codex-usage-monit/model-catalog.json`、Windows `%LOCALAPPDATA%\codex-usage-monit\model-catalog.json`，且统一支持 `CODEX_USAGE_MONIT_CONFIG_DIR`。外部文件不存在时使用内置目录；文件存在但不是普通文件、超过 1 MiB、JSON/schema/费率/revision 校验失败或读取失败时，费率相关命令应立即返回错误，不静默改用内置目录。外部目录是完整替换，要求唯一的模型 ID/alias、可用的 Standard/Fast `creditFallbackModel`、精确小数费率、API long mode（published/flat/unavailable）、长上下文阈值与可追溯元数据。外部目录可配置 Ultrafast 及 API 促销的截止时刻与费率。修改文件后通过重启 TUI/recorder 重新加载。

1. 读取所选当前 `codex` 窗口的 `usedPercent`；
2. `TOKEN%` 对 task/turn/model 分别计算原始 `entity_non_spark_tokens / all_local_non_spark_tokens`；
3. EST 按激活模型目录映射 input、cached input、output credits / 1M tokens。内置目录精确支持 `gpt-6.2-astra` `(200,10,1000)`、`gpt-6.2-sol` `(50,2.5,250)`、`gpt-6.1-terra` `(25,1.25,125)`、`gpt-6.1-sol` `(50,2.5,250)`、`gpt-6-astra` `(250,25,1250)`、`gpt-6-sol` `(50,5,250)`、`gpt-6-luna` `(2.5,.25,12.5)`、`gpt-5.6`（Sol 别名）、`gpt-5.6-sol`、Daybreak Blue 的 `daybreak-blue-latest` / `gpt-daybreak-blue-latest`、`gpt-5.6-terra`、`gpt-5.6-luna`、`gpt-5.5`、Daybreak Red 的 `daybreak-red-latest` / `gpt-daybreak-red-latest` 与 `gpt-5.6-cyber`、历史兼容 `gpt-5.5-cyber`、`gpt-5.4` 和 `gpt-5.4-mini`；当前列出模型的费率按 2026-11-18 官方卡核对，未列出模型的 credit 权重保持历史兼容口径；GPT-5.6 Sol 使用 2026-08-21 起的 `(100,10,500)` 调整后费率，促销期按官方说明至少持续到 2026-11-21。当前 Codex 官方卡不再列出的 `gpt-5.5`、`gpt-5.4`、`gpt-5.4-mini`、`gpt-5.3-codex`、`gpt-5.2` 与历史 `gpt-5.2-codex` slug 仅保留早期兼容权重；精确 Spark 模型因 research-preview 费率而排除，未知非 Spark 模型使用目录声明的 `creditFallbackModel`（内置为 GPT-5.6 Luna）并标 partial；
4. `fast` 与本地登录态 rollout 中兼容的 `priority` service tier 都作为 ChatGPT Fast；按订阅内含用量的官方 Fast 倍率，GPT-6.2 Astra/Sol 使用 `2x`，GPT-6.1 Sol/Terra 和 GPT-6 Astra/Sol/Luna 使用 `2.5x`。GPT-5.6/GPT-5.5 保留早期 `2.5x`，GPT-5.4 保留早期 `2x`。未识别的服务层及不支持 Fast 的已知模型使用 Standard 估算。`ultrafast` 使用订阅内含额度倍率，GPT-6.2 Astra/Sol 为 Standard 的 `6x`，GPT-6 Astra 和 GPT-6.1 Sol 为 `8x`。缺少 Ultrafast 行时使用 partial 后备估算。API 按独立的服务层费率与用量记录时间计价，GPT-6.2 Astra/Sol 于 `2027-03-01T08:00:00Z` 由 `3x` 切为 `6x`。GPT-6 Astra 和 GPT-6.1 Sol 的 API Ultrafast 使用 `6x`。[官方速度倍率](https://learn.chatgpt.com/docs/pricing#speed-multipliers) · [API 价格表](https://developers.openai.com/api/docs/pricing.md)
5. 每次调用先计算不含 API 长上下文倍率的基础 credit units；再对内置目录中的 GPT-6.2 Astra/Sol、GPT-6.1 Sol/Terra、GPT-6 Astra/Sol/Luna、GPT-5.6 Sol/Terra/Luna/Cyber、GPT-5.5 与 GPT-5.4，或外部目录明确设置 `longContextPricing=true` 的模型，只在 `last_token_usage` 与安全累计 delta 完全相等且单次 input 严格超过目录 `longContextInputThreshold`（内置为 272K）时，另算 input/cached `2x` 与 output `1.5x` 产生的 optional extra。历史兼容 slug `gpt-5.5-cyber` 不启用 Longx。recorder 同时保存基础值与 extra，TUI `[L]EST Longx` 关闭时选基础值、开启时选两者之和；多个短请求的累计值不得误触发。只有可选口径开启时，单次边界未知且累计 input 超过阈值才增加 `long_context_usage_unknown`；Codex credit 卡未公布相同逐请求公式，界面与文档不得把它称为官方 credit 账单；
6. 解析并累计 `cache_write_input_tokens`，但它是 input 子集，不重复计入 token 或 credit。当前 Codex credit 卡没有 cache-write 行，因此公式不增加 API cache-write charge；reasoning 仍是 output 子集；
7. 将 rate card 按统一比例转为整数 credit units，计算 `estimatedQuotaPercent = usedPercent * entityCreditUnits / allCreditUnits`；
8. 所有可用实体结果在 Snapshot/JSON 中标为 Low；TUI/text 只用 `~`/`-`，不显示独立 quota confidence；
9. scope summary 统一显示方法、`externalActivityPossible` 与具体 partial reasons；partial、lookback 不完整与 stale 不清空仍可计算的 estimate；
10. 当前 `codex` 窗口或本地非 Spark 分母不存在时保持 unavailable；
11. 内置双口径 token-based 映射使用 estimator revision 10、API pricing catalog revision 7、history metric revision 5；外部目录的两个费率 revision 必须分别高于内置值，且费率或映射变更时递增。只从仍在配置扫描范围内的 rollout 调用重建重叠本地桶/周数据点，并在新点的未加权 token/call/cache-write 证据不差于旧点时通过 revision-aware upsert 替换；当前激活目录即使从高 revision 外部表回退到低 revision 内置表，也按同一证据约束替换。保留已发布 revision 3 的基础历史，但可选 extra 缺失时开启倍率必须 unavailable/partial；无法安全拆分的开发版 revision 4 历史直接丢弃；其他无法重建的旧 revision 保留并隔离，混合 revision 不得合并。远程端必须使用相同 revision 和规范化目录指纹，否则协议协商拒绝混用。

这不是官方逐 task/turn 配额账单。少量尚未迁移到 token-based 卡的 legacy Enterprise workspace 无法从本地 rollout 自动识别，其 EST 不能视为适用费率卡的代表值。

## 7. 刷新模型

- local refresh gate：2 秒；
- account refresh gate：45 秒；
- 同时只运行一个 worker；
- worker 复用 `Arc<Mutex<RolloutCache>>` 与最近 AccountSnapshot；
- UI thread 只绘制 immutable Snapshot 并处理键盘和鼠标事件。
- 查询、来源筛选和焦点属于 UI 生命周期状态，worker 替换 Snapshot 时不得清空它们。
- Overview scope 与 Turns/Models 显隐属于持久化菜单状态；worker 刷新不得擅自从 Week 切回 5h 或重新显示隐藏面板，当前 scope 消失时只显示 unavailable。

## 8. 测试

- App Server mock：多桶、legacy、nullable、错误、reset credits 的正数/零/缺值、`credits` 的 null/空/截断、`grantedAt` / `expiresAt`、未知状态、单条与汇总非法值的独立降级、可选 usage stall、timeout、child reap；
- rollout：duplicate/reset、嵌套 turn、消息归属、archive、redact、stale、parent replay、final token、truncate；
- cache：warm hit、单文件 append、fresh equivalence、foreign baseline、unreadable retry，以及账户刷新失败时 reset-credit 明细 stale 保留、成功 fresh null/空明细不回填旧数据；
- model catalog：内置 GPT-6.2 Astra/Sol、GPT-6.1 Sol/Terra、GPT-6 Astra/Sol/Luna credit/API 服务层费率、Ultrafast 及促销时间边界、estimator revision 10、API catalog revision 7、外部完整 JSON 覆盖、alias 去空格后大小写不敏感精确匹配、小数精确转换、`creditFallbackModel`、published/flat/unavailable long mode、阈值、重复 alias/旧 revision/超限文件拒绝，以及缺失文件才回退内置值；
- attribution：5h/Week reset-cycle 边界、排除滚动 `now-duration` 口径、reset drift、只选择 `codex`、含 GPT-6.2 Astra/Sol、GPT-6.1 Sol/Terra、GPT-6 Astra/Sol/Luna、`gpt-5.6` Sol 别名和当前 Daybreak aliases/IDs 的完整 token-based credit 费率矩阵、`fast`/`priority`、`ultrafast` 与 Standard、严格 `>longContextInputThreshold` 的逐请求可选长上下文倍率、基础/optional-extra 双投影、关闭时不传播长上下文未知 partial、cache-write 子集、Spark 精确模型名大小写不敏感排除、缺失模型的目录配置后备、task/turn/model 公式求和、激活 estimator revision（内置 10）、history metric revision 5、扫描范围内 rollout 重建与 revision-aware upsert、released revision 3 保留、development revision 4 丢弃及混合 revision 隔离、partial/stale 保留 Low estimate、无分母 unavailable，以及 `codex_bengalfox` gauge-only；
- output/CLI：`windows`、`snapshot --section windows`、`windowAnalyses` camelCase、Limits 范围内的 `rateLimitResetCredits` camelCase/section scoping、旧 summary 无 `credits` 兼容、null/空数组区分、`expiresAt: null` 文本显示 never、可用 EST 的 `~`、不可用的 `-`、无独立 quota-confidence 文本、scope 级 method/external/partial reasons、旧 confidence/5h attribution schema 兼容、section partial/failure、broken pipe、help/usage；
- TUI：dark/light 两套主题下状态背景色、图例、消息摘要和 turn 详情的 TestBackend；覆盖标题/项目名/source 组合筛选、非编辑态 `Delete` / `[Del]` 清空与编辑态按键隔离、Turns→Tasks 自动重置 Turns Filter、真实快捷键字符样式与直达键、四个顶层视图 tab 点击、Other 的多 bucket Resets、primary/secondary、完整本地 reset time 与缺失值、reset credits 的正数/零/unavailable/stale、null/空/截断明细、granted/reset time、never、未知状态与控制字符清洗、最顶栏 `[V]Turns` / `[M]Models` / `[5h]` / `[Week]` / `[L]EST Longx` 的键盘与整块鼠标 hitbox、默认 off 与状态 round-trip、Tasks/Turns 多会话逐行 API EQ 的 scope 切换与 Longx 独立性、扫描不完整的下界标识、折叠树 API 金额汇总、Settings 四个全局列开关在三张表中的实际效果及持久化、隐藏 Tokens 后状态标识、搜索输入优先消费可打印键、非 Overview 不误触发、scope/倍率切换同步 Tasks/Turns/Models/归因摘要和 Trends EST 图、原始 token 图不受倍率影响、Turns/Models 显隐与布局回收、Tasks 底部图例在 Turns 收起时仍可见、Models 无 CONF 列、turn 详情无 quota-confidence 文本、scope summary 在 compact/wide 下保留 method/external/partial reasons、scope 不可用、`codex_bengalfox` gauge-only、退出确认键鼠阻断、`E` 在 Collapse/Expand 间切换多层节点、折叠树隐藏后代 token/占比/额度汇总、Fast 位于模型名后、稳定菜单偏好 round-trip 与显式主题优先级、非连续绝对索引映射、空结果、Unicode 光标编辑、Tasks→Turns→Tasks 焦点转换、键盘 reveal、点击设置焦点、比例滚动条几何与 Down/Drag/Up、轨道点击、滚轮与选择独立、过滤后绝对索引映射、跨刷新 ID 保持、有效窗口无模型活动、模型按 token 排序与 `top N/M` 裁剪提示，以及极窄、60x24、80x24、100x30、120x40 顶栏 hitbox 和布局；并做真实 PTY smoke test。

## 9. 已完成阶段

- Phase 0：能力边界与估算口径；
- Phase 1：rollout parser 与一次性输出；
- Phase 2：App Server 额度和账户用量；
- Phase 3：TUI 基础视图（当前收敛为 Overview 与 Other）；
- Phase 4：状态 provenance 与 stale 降级；
- Phase 5：保守额度估算与来源校准；
- Phase 6：真实 subagent 兼容、缓存、partial 和审查修复。
- Phase 7：Recent tasks 标题/source 筛选与 Tasks/Turns 统一键鼠焦点。
- Phase 8：5h/Week 多窗口分析、Overview scope 切换、`windows` 输出与旧 5h schema 兼容。

后续路线见需求文档第 7 节。

# Codex 数据能力与边界

更新日期：2026-12-12

验证版本：`codex-cli 0.144.1`

## 结论

需求 1、2、4、5 可以实现。需求 3 可以实现“5 小时/周 reset cycle 内的精确本地 token 占比”和“基于当前账户 gauge 的额度代理估算”，但不能实现服务端意义上精确到任务或 turn 的配额贡献。

运行状态也有一个边界：连接到同一个 App Server 的线程可以获得精确状态；普通方式独立启动的 Codex CLI 属于不同运行时，只能从进程和持久化事件推断状态。

## v0.1 实现边界

当前工具启动独立 App Server，只调用账户额度与账户用量读取方法。这个新 runtime 无法提供其他已经运行的 CLI/IDE/Desktop task 的精确 active flags，所以 v0.1 的 task 状态来自 rollout turn 边界与文件新鲜度，并明确标为 `inferred` 或 `stale`。官方 thread status API 是未来统一 runtime 模式的数据能力，不是当前实现已经声称拥有的能力。

在线额度以 App Server 为准；rollout 中的额度快照用于离线 fallback。实体 EST 不再尝试从相邻整数快照重建严格 delta，而是始终使用当前普通 `codex` gauge 与同一 reset cycle 的 Codex token credit 费率加权用量占比做 Low-confidence 投影。主要显示口径 `TOKEN%` 是未加权的本地可观察 token 占比；一次性命令与 TUI 使用相同定义。

扫描不完整、lookback 不足或 task 状态 stale 会保留在 `partial` / `partialReasons` 和 provenance 中，但不会关闭仍可计算的 EST。只有没有当前 `codex` 窗口或窗口内没有本地非 Spark token 分母时，归因才不可用。

TUI 默认使用 dark 主题，可通过 `--theme light`（`bright` 为别名）启动浅色主题，并在运行中按 `t` 切换。主题属于渲染层，不影响数据采集、精度标记或一次性 text/JSON。

## 术语

- **任务 / Thread**：一条 Codex 会话，包含多个 turns。
- **对话 / Turn**：一次用户请求及随后发生的 agent 工作。
- **模型调用**：实际发给模型的一次请求。rollout 中的 token usage sample 并不总与调用一一对应；精确 sample 可对应单次请求，非精确累计增量可能覆盖多个模型请求。
- **额度窗口**：由服务端返回的 `windowDurationMins` 和 `resetsAt` 标识，周期为 `resetsAt - windowDurationMins` 到 `resetsAt`，不能用 `now - duration` 推导。
- **周 reset cycle**：`windowDurationMins == 10080` 的当前服务端周期，不是滚动过去 7 天，也不保证与日历自然周重合。
- **本地 token**：当前 `CODEX_HOME` 下可以从 rollout JSONL 观察到的 token。
- **API 等价费用**：把本地可观察的模型 token 按当前激活的 API 价格目录换算成美元；它不是 API 账单，也不是 Codex 订阅实际扣费。激活目录可以是程序内置版本，也可以是用户提供的完整覆盖。
- **配额占比**：OpenAI 服务端 `usedPercent`，不是 token 的同义词。

## 数据源矩阵

| 数据源 | 可提供数据 | 精度与时效 | 边界 |
| --- | --- | --- | --- |
| App Server `account/rateLimits/read` | 各额度桶的使用百分比、窗口时长、重置时间、计划、credits | 服务端当前快照，精确到返回的整数百分比 | 仅账户级，不含 thread/turn 明细 |
| App Server `account/rateLimits/updated` | 额度变化通知 | 实时、稀疏更新 | 需要与最近完整快照合并 |
| App Server `account/usage/read` | lifetime、daily token 活动、峰值、streak | 服务端账户级 | 日粒度，不能用于 5 小时任务归因 |
| App Server `thread/list` / `thread/read` | 线程元数据、标题、cwd、来源、runtime status | 元数据可靠 | 非本 App Server 加载的线程通常为 `notLoaded` |
| App Server `thread/status/changed` | `idle`、`active`、`systemError`、等待审批/输入 | 同一 App Server 内精确、实时 | 无法观察其他独立 CLI 运行时 |
| App Server `thread/tokenUsage/updated` | thread、turn、last/total token、上下文窗口 | 同一 App Server 内精确、实时 | 历史 turn 的 token 没有直接包含在 `Turn` 中 |
| Rollout JSONL | thread/turn 边界、用户消息摘要、模型、token、当时的额度快照、完成/中断 | 本地历史最细来源，可增量 tail | 内部格式；用户消息不一定带 `turn_id`，ephemeral、缺失日志或格式升级会造成不完整 |
| `session_index.jsonl` | 用户可见的 thread 标题与重命名时间 | 小型本地追加日志；可按 thread 取最新标题 | 可能缺失旧 thread；损坏或并发写入中的行需忽略并回退 rollout 摘要 |
| `state_5.sqlite` | thread 元数据和聚合 `tokens_used` | 快速、本地 | 内部 schema；没有 turn token 和跨进程 runtime status |
| 进程与文件新鲜度 | Codex 进程存活、最近写入 | 推断 | 无法可靠区分思考、等待审批和等待输入 |

## 已验证字段

### 额度

`account/rateLimits/read` 返回：

- `rateLimits`：兼容视图；
- `rateLimitsByLimitId`：多额度桶；
- `primary` / `secondary`：`usedPercent`、`windowDurationMins`、`resetsAt`；
- `rateLimitResetCredits`：可空汇总；`availableCount` 是可用重置机会的权威数量，不能用可能被服务端截断的 `credits` 详情数组长度代替；`credits: null`（或旧响应缺字段）表示只知道数量，`credits: []` 表示明细已读取且为空；
- `rateLimitResetCredits.credits[]`：每项保留原始 `status`、`resetType`、可选 `title` / `description`，以及 `grantedAt` / 可空 `expiresAt`；输出将时间规范化为 RFC 3339，`expiresAt: null` 表示不会过期。服务端的不透明 `id` 只做输入校验，不进入 Snapshot 或输出；
- `planType`、`credits`、`individualLimit`、`rateLimitReachedType`。

工具必须按 `windowDurationMins == 300` 和 `10080` 识别 5 小时/周窗口。若服务端返回其他时长，应显示通用窗口名称，而不是把 primary/secondary 硬编码为 5 小时/周。

单条 reset-credit 明细非法时，采集器保留 `availableCount` 和其他有效明细，丢弃坏行并把 Limits 标为 partial；汇总容器或 `availableCount` 非法时才丢弃整个 reset-credit 汇总，已解析的额度窗口仍然保留。服务端允许限制返回的明细数，因而数组长度小于 `availableCount` 只表示明细截断，不改变权威数量。整个账户刷新失败时，缓存的 count 和明细一起保留并标为 stale；成功刷新明确返回 `credits: null` 或 `credits: []` 时以新值为准，不回填旧明细。

同一 duration 的多个账户百分比不能混合。额度列表继续保留 App Server 返回的全部桶，并在 TUI Other 的 Resets 分组逐项显示 primary/secondary 的具体 reset time；同一张表还显示已返回的重置机会明细，分组标题独立显示 `availableCount` 及 provenance。归因只选择规范化 `limit_id == codex` 的当前 5 小时或周窗口。模型名去除首尾空白后与 `gpt-5.3-codex-spark` 大小写不敏感精确相等的调用从归因中排除；其他调用（包括缺失或空模型名）都进入普通 `codex` 的本地 token 分母。`codex_bengalfox` 和其他桶只用于 gauge/Other，不生成 task、turn 或 model attribution。监控器只读取 reset credits，不调用 consume 接口。

### Thread 与 Turn 状态

Thread 状态：

- `notLoaded`
- `idle`
- `systemError`
- `active`

`activeFlags` 当前包括：

- `waitingOnApproval`
- `waitingOnUserInput`

Turn 状态：

- `inProgress`
- `completed`
- `interrupted`
- `failed`

### Token

Token breakdown 包括：

- `inputTokens`
- `cachedInputTokens`
- `cacheWriteInputTokens`
- `outputTokens`
- `reasoningOutputTokens`
- `totalTokens`

`cachedInputTokens` 与 `cacheWriteInputTokens` 都是 input 的子集，`reasoningOutputTokens` 是 output 的相关细分；展示时不能把所有字段再次相加。

### API 等价模型费用

当前 5 小时和周 reset cycle 会独立计算 `API EQ.`。内置价格目录来自当前公开的 [OpenAI API pricing](https://developers.openai.com/api/docs/pricing)，当前为 API catalog revision 8、费率日期 2026-12-12。运行时使用的目录 revision、费率日期和来源 URL 一并输出。该结果与 Codex 额度 `~EST` 是两套互不影响的指标。计算只覆盖模型 token，不包含按次收取的工具调用费、容器、存储、搜索调用、税费、区域加价或协商合同价格；工具执行前后已经进入模型 input/output 的 token 仍按模型费率计算。

内置目录按精确 ID 匹配下列模型。费率依次为 input / cached input / 30 分钟 cache write / output，单位为美元 / 1M tokens。单次 input 严格大于 272000 tokens 时使用 long-context 费率。

| 模型 ID | Standard short | Standard long | Fast short | Fast long |
| --- | --- | --- | --- | --- |
| `gpt-6.3-astra` | 8 / 0.4 / 10 / 40 | 16 / 0.8 / 20 / 60 | 16 / 0.8 / 20 / 80 | 32 / 1.6 / 40 / 120 |
| `gpt-6.2-astra` | 8 / 0.4 / 10 / 40 | 16 / 0.8 / 20 / 60 | 16 / 0.8 / 20 / 80 | 32 / 1.6 / 40 / 120 |
| `gpt-6.2-sol` | 2 / 0.1 / 2.5 / 10 | 4 / 0.2 / 5 / 15 | 4 / 0.2 / 5 / 20 | 8 / 0.4 / 10 / 30 |
| `gpt-6.1-sol` | 2 / 0.1 / 2.5 / 10 | 4 / 0.2 / 5 / 15 | 4 / 0.2 / 5 / 20 | 8 / 0.4 / 10 / 30 |
| `gpt-6.1-terra` | 1 / 0.05 / 1.25 / 5 | 2 / 0.1 / 2.5 / 7.5 | 2 / 0.1 / 2.5 / 10 | 4 / 0.2 / 5 / 15 |
| `gpt-6-astra` | 10 / 1 / 12.5 / 50 | 20 / 2 / 25 / 75 | 20 / 2 / 25 / 100 | 40 / 4 / 50 / 150 |
| `gpt-6-sol` | 2 / 0.2 / 2.5 / 10 | 4 / 0.4 / 5 / 15 | 4 / 0.4 / 5 / 20 | 8 / 0.8 / 10 / 30 |
| `gpt-6-luna` | 0.1 / 0.01 / 0.125 / 0.5 | 0.2 / 0.02 / 0.25 / 0.75 | 0.2 / 0.02 / 0.25 / 1 | 0.4 / 0.04 / 0.5 / 1.5 |
| `gpt-6-cyber` | 20 / 2 / 25 / 100 | 40 / 4 / 50 / 150 | — | — |
| `gpt-5.6-sol` | 5 / 0.5 / 6.25 / 30 | 10 / 1 / 12.5 / 45 | 10 / 1 / 12.5 / 60 | 20 / 2 / 25 / 90 |
| `gpt-5.6-terra` | 2 / 0.2 / 2.5 / 12 | 4 / 0.4 / 5 / 18 | 4 / 0.4 / 5 / 24 | 8 / 0.8 / 10 / 36 |
| `gpt-5.6-luna` | 0.2 / 0.02 / 0.25 / 1.2 | 0.4 / 0.04 / 0.5 / 1.8 | 0.4 / 0.04 / 0.5 / 2.4 | 0.8 / 0.08 / 1 / 3.6 |

GPT-6.3 Astra 仅支持 Standard 和 Fast。GPT-6 Cyber 仅支持 Standard。表中 `—` 表示没有可用价格。历史模型和别名的完整映射见[示例目录](model-catalog.example.json)。

Ultrafast 同样按 input / cached input / 30 分钟 cache write / output 计价。GPT-6.2 的促销在美国太平洋时间 2027-03-01 零点结束，此时 UTC 为 `2027-03-01T08:00:00Z`。API 等价值根据用量记录时间选择费率，截止时刻起使用常规价。累计增量里的单次请求时间可能未知，仍以该条用量记录的时间选择费率。下表的常规价也适用于没有促销的 GPT-6 Astra 和 GPT-6.1 Sol。[API 费率表](https://developers.openai.com/api/docs/pricing.md) · [Ultrafast 支持型号](https://developers.openai.com/api/docs/guides/ultrafast-mode)

| 模型 ID | Ultrafast 促销 short | Ultrafast 促销 long | Ultrafast 常规 short | Ultrafast 常规 long |
| --- | --- | --- | --- | --- |
| `gpt-6.2-astra` | 24 / 1.2 / 30 / 120 | 48 / 2.4 / 60 / 180 | 48 / 2.4 / 60 / 240 | 96 / 4.8 / 120 / 360 |
| `gpt-6.2-sol` | 6 / 0.3 / 7.5 / 30 | 12 / 0.6 / 15 / 45 | 12 / 0.6 / 15 / 60 | 24 / 1.2 / 30 / 90 |
| `gpt-6-astra` | — | — | 60 / 6 / 75 / 300 | 120 / 12 / 150 / 450 |
| `gpt-6.1-sol` | — | — | 12 / 0.6 / 15 / 60 | 24 / 1.2 / 30 / 90 |

未配置 Ultrafast 费率的调用保持未计价。rollout 的 cache-write token 数不含缓存时长，所以 API 等价值采用 30 分钟费率。GPT-5.6 Sol 的促销已结束，官方未给出精确切换时刻。重建旧 rollout 时，Sol 和 Daybreak Blue 的 API 费用与积分均按当前目录估算，结果可能与促销期账单不同。[核价记录](model-catalog-maintenance.md#pricing-audit-on-december-12-2026)

TUI 中的 Tasks 会话行与 Turns 对话行分别从当前选中的 5 小时或周 `WindowAnalysis` 取得独立 `API EQ.`，不是 lifetime 金额。所选普通 `codex` 窗口不存在或本地扫描完全不可用时显示 `-`，不得借用另一 scope 或把未知默认值显示成真实 `$0.0000`；完整窗口内已观察的零值仍明确显示 `$0.0000`。rollout 扫描或 lookback 覆盖不完整时，金额末尾追加 `+` 表示可能遗漏额外调用的下界。这套金额始终使用 API 价格目录，不随 `[L]EST Longx` 额度估算开关变化。

每次调用按 `普通 input = input - cached input - cache-write input`、cached input、cache-write input 和 output 分项计价。`reasoningOutputTokens` 已包含在 output 中，不重复收费。金额以 pico-USD 整数累计并在 JSON 中序列化为十进制字符串，避免浮点和 JavaScript 大整数精度损失。

准确的单次请求 input 严格大于 272K 时使用公开的 long-context 价格；只有一套平价费率的模型在其支持的上下文内继续使用同一价格。若累计增量大于阈值但无法确认请求边界，并且该模型同时有完整的 short/long 费率，则输出两种解释形成的金额区间。当前结构化的普通 ThreadSpawn subagent 只有在 metadata 明确记录 `agent_role=null`，且 child model 与经过 provenance gate 的 settings snapshot 完全匹配时，才还原其有效服务层；较新 snapshot 总会覆盖旧状态，并且只有在这条路径中省略或 null tier 才规范化为 API `default`。内置目录把 `codex-auto-review` 作为唯一明确的模型计价代理：为该独立 label 配置与 `gpt-5.6-luna` 相同的费率、保留已记录的 Standard/Fast tier、缺失 tier 按 Standard；只有活动目录中两者费率仍完全相同时才加入 `api_price_codex_auto_review_luna_proxy`。该代理是应用假设，不是官方 API alias。旧版或自定义 role 的 spawn、model 不匹配、其他缺失或未知的服务层、其他未知模型、缺少所用服务层或长上下文费率、缺少或互相矛盾的 token breakdown，以及出现 cache write 但该模型没有公开写入费率时，对应 token 保持未计价，并降低 `pricedTokens / observedTokens` 覆盖率，不会套用其他后备价格。`observedSamples` / `pricedSamples` 统计 rollout usage delta；非精确 sample 可能包含多个请求，不能解释为请求数。`modelBreakdown` 保留包括 Spark 在内的所有观察模型，使总覆盖率可以按模型对账。未计价 sample 或本地 rollout 覆盖不完整时，小计末尾显示 `+` 作为下界；极小正金额显示 `<$0.000001`，已知金额为零与完全无法计价分别显示为 `$0.0000` 和 `-`。

GPT-5.6 Cyber 的长上下文说明存在冲突。GPT-5.6 Cyber 模型页写有 `>272K` 的倍率说明，但通用价格表的 GPT-5.6 Cyber long-context 单元格仍为 `-`，且模型页同时列出 272K maximum input。实现以通用价格目录为准，将这种长调用保持未计价并降低 coverage，不猜测一个无法由公开价目表完整支持的金额。

当前版本从仍可读取的 rollout 请求计算 API 等价金额，并把已计算金额及 coverage 按项目/会话轮写入 15 分钟历史桶；每个桶携带价格目录 revision，Summary 不会混合不同 revision 的金额。价格变化后，现有聚合没有保存足够的逐请求 short/long 与服务层证据，因此旧金额只能由仍保留的 rollout 重建，不能直接按新价格重估。外部目录必须在费率或映射变更时递增对应 revision，避免新旧口径被当作同一目录。

### 模型目录加载

启动时程序会在常规配置目录中查找可选的 `model-catalog.json`：macOS 为 `~/Library/Application Support/codex-usage-monit`，Linux 为 `$XDG_CONFIG_HOME/codex-usage-monit` 或 `~/.config/codex-usage-monit`，Windows 为 `%LOCALAPPDATA%\codex-usage-monit`；`CODEX_USAGE_MONIT_CONFIG_DIR` 会覆盖该目录。文件不存在时才使用内置目录；文件存在但无法读取、过大或校验失败时，需要费率的命令直接报错，不得静默回退到内置值。

外部文件会完整替换模型目录，包括模型 ID / aliases、Codex credit 费率、`creditFallbackModel`、API 短/长上下文费率、cache-write 支持、长上下文阈值和目录元数据。首次外部覆盖的 `estimatorRevision` 和 `apiPricingCatalogRevision` 必须分别大于内置的 11 和 8，后续修改对应口径时也必须递增。编辑后重启 TUI 和 recorder 生效。远程协议 v5 同时比较 revision 与规范化目录 SHA-256 指纹，两者都一致才能同步。[完整示例目录](model-catalog.example.json)

可选的 `credit.ultrafast` 与其他 credit 服务层使用同一种 input、cachedInput、output 结构。可选的 `api.ultrafast.rates` 使用 API tier 的 `short`、`long` 结构。需要促销价时，在 `api.ultrafast.promotion` 中定义 `endsAt` 和同结构的 `rates`。`endsAt` 接收 RFC 3339 时间并规范化为 UTC。用量记录早于该时刻时使用促销价，从该时刻起使用 `api.ultrafast.rates`。[完整示例目录](model-catalog.example.json)

Rollout JSONL 中可利用以下事件重建历史：

- `task_started`：turn id 和开始时间；
- `user_message`：用户消息正文，以及部分版本可选的 turn id；
- `turn_context`：turn id、模型、reasoning effort；
- `token_count`：last/total token 和额度快照；
- `token_usage_record`：带有 owner thread、turn 与 response id 的逐请求 token，以及可选的 turn 累计值；
- `task_complete`：完成时间和耗时；
- `turn_aborted`：中断原因和时间。

近期 rollout 的 `turn_context.effort` 通常可提供 `low/medium/high/xhigh/ultra`，缺少该字段的旧版本显示 unknown。Turns 表格根据该轮生效的 `thread_settings_applied.thread_settings.service_tier` 显示速度标识。`fast` 或兼容的 `priority` 对应黄色模型名和 `F` 后缀，`ultrafast` 对应紫色模型名和 `U` 后缀。轮次详情底栏使用全称 `Fast` 和 `Ultrafast`。Desktop 的 `session_meta.source` 当前仍可能是底层兼容值 `vscode`，具体客户端应优先读取 `originator=Codex Desktop`，子代理角色则优先由结构化 source/thread source 判断。

subagent 的 owning `session_meta` 通常提供直接父 thread：新版位于 `source.subagent.thread_spawn.parent_thread_id`，旧版可回退到顶层 `parent_thread_id` / `forked_from_id`。`forked_from_id` 也可能出现在普通 resume/fork，因此只有 metadata 已确认 subagent 身份时才能建立父子关系；`session_id` 表示根会话，不可代替直接父节点。旧日志缺少父标识、父 rollout 不在扫描范围或父任务被 TUI 过滤时，只能把该 subagent 作为当前视图的根节点。Tree 模式收起父节点时，父行会在渲染层汇总当前过滤树内隐藏后代的 token、所选 reset cycle `TOKEN%`、estimated quota 与 `API EQ.`；展开后恢复逐会话值。该显示层汇总不改变底层 task/turn 归属，也不会影响一次性输出。

Summary 的用户轮次归属采用更严格的事件外键：父 rollout 中 `spawn_agent` 的 `function_call.call_id` 同时携带父 `turn_id`，随后 `sub_agent_activity(kind=started)` 的 `event_id` 与该 `call_id` 相同，并提供真实的 `agent_thread_id`。只有这条等值连接完整且无冲突时，一级 subagent 分支才绑定到创建它的根会话用户轮；嵌套 subagent 沿已确认的直接父链继承该根轮次。Summary 因而显示 `project → session → turn`，turn 数值等于根会话本轮自身调用与该分支全部后代调用的加总，底层每条调用仍只计一次。缺少事件外键的 delegated 用量集中到 `Unassigned delegated usage`，根会话自身缺少 turn id 的用量则单独进入 `Unassigned session usage`；两者都不会用时间邻近、消息文本或 subagent 名称猜测。

工具最多保留每个 turn 首条用户消息的 72 字符摘要。有显式 `turn_id` 时直接归属；没有时只归入当前 active turn，若当前没有 active turn，则不猜测归属。部分 subagent turn 没有明文 `user_message`，摘要显示 `-`，不会从注入上下文反推。

优先使用 owner thread 一致且 breakdown 有效的 `token_usage_record`，按 thread + response id 去重，包括重复 rollout 文件。同一请求身份出现冲突时排除该请求并报告 partial。原生请求的 turn 累计值能证明完整前缀覆盖，或原生请求明确匹配后续计数的 last usage 时，跳过对应的旧 `token_count` 镜像。

若累计增量恰好覆盖尚未确认的多笔原生用量和本次 last usage，先确认已覆盖的部分。重复的响应 ID 不会再次增加待确认用量。末次请求的原生记录也可能晚于计数写入，包括旧格式前缀后的首笔原生请求。配对要求同一轮次、用量一致、响应 ID 未重复，且原生记录的显式时间戳在计数时间戳之后 0 至 100 毫秒内，保留亚毫秒精度。中间可插入纯配额记录或归属相同的重复计数。缺少轮累计时，可用下一次累计计数变化之前补报的轮累计复核配对。查询截止时间之后的记录不参与判断。未覆盖的旧格式仍使用累计计数的安全单调增量。

原生记录兼容 `turn_token_usage` 和 `turnTokenUsage`。同一用量字段的多个别名必须一致。原生用量至少要提供输入、输出、总量三者之一，仅有缓存或推理子项不足以结束继承段。只有总量的请求中，未分类用量省略或显式为零时都按总量处理。

比较活动文件和归档副本时，忽略两个相同事件之间按时间顺序写入且不影响请求配对的心跳。是否隐藏消息预览不改变用量归属。

解析 fork 日志时，显式 thread ID 优先于 turn 的 UUIDv7 时间，只有两者都无法判定归属时才回退到启动时间。原生请求必须有有效的轮次、响应 ID 和用量才能结束继承段。缺省的用量分项可以按零处理，已提供的非法数字会使该请求失效。复制来的父计数可作为累计基线。子代理没有可信父计数基线时，只计入明确报告且有效的 last request。

对话详情中的 `Estimated output speed` 用可确认的单次请求用量和估算时间窗计算。起点来自该轮的请求上下文、用户输入或工具结果，终点优先用逐请求用量记录。旧版 `token_count` 如果紧随工具结果在 100 毫秒内写入，使用工具结果之前记录的最后一个模型输出时间。只纳入输出至少 200 token、耗时至少 1 秒且速率不超过 10,000 tok/s 的样本。输出 token 用量可能包含推理 token。

对话和本机会话各自按 `Σ 样本输出 token ÷ Σ 样本耗时` 展示带 `≈` 的速率和样本请求数。请求耗时包含首 token 等待，无法从普通日志中分辨的重连时间也可能留在估算区间内。上下文压缩或子代理消息打断请求后，需要新的请求上下文、用户输入或工具结果才能继续计时。内层轮次结束或中止后，恢复外层轮次也需要新的计时起点。缺少可用样本时显示不可用。 [CC Switch 的历史请求计时](https://github.com/farion1231/cc-switch/blob/main/src-tauri/src/services/session_usage_codex.rs#L303-L325)

会话详情还会在有子代理样本时显示 `Combined output speed (incl. subagents)`。它使用已关联的本机子代理及其后代的独立请求样本，分子汇总本会话和子代理的样本输出，分母使用这些请求时间窗的并集。并行重叠区间只计算一次，日志中可以分辨的请求间空档不会进入分母。合计速率衡量整个协作的吞吐量，并行时可以高于单个代理的速率。

对话详情的合计速率使用子代理 `task_started.turn_attribution.parent_turn_id` 在本机父子会话关系中建立回合关联。缺少明确的回合关联或关联冲突时，这些样本仍可计入子回合自身和已确认的会话合计，但不会归入某一父回合。后续指派可以把同一子代理的新回合归到另一条父回合。已归属的子回合继续执行到父回合结束之后时，仍按完整请求时间窗汇总对应 token。合计速率只覆盖计时样本，因此详情可以显示合计速率，同时将缺少完整用量的 `Delegated token total` 标为不可用。 [Codex 回合事件](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/protocol/src/protocol.rs#L2357-L2372)

只有 total 而没有 input/output 的用量保存为 `unclassifiedTokens`。它与已知 breakdown 混合后仍满足 input + output + unclassified = total，不再使整批会话摘要校验失败；单个会话/日期的坏摘要也不会丢弃其他有效摘要。此类扫描保持 incomplete，不能据此删除暂未生成的历史证据。EST 对 unknown 部分保留既有 uncached-input 降级与 partial 标记，API 等价费用不猜测 unknown 的价格。

## 当前窗口归因的硬边界

OpenAI 当前没有暴露类似以下字段：

```text
thread_quota_units
turn_quota_units
request_rate_limit_cost
```

服务端只提供账户级 `usedPercent`，而本地提供 token。二者不能直接等同，原因包括：

- 百分比是整数，存在取整；
- 即使公开 Codex credit 费率可以计算本地调用的相对权重，账户 gauge 仍没有逐 task/turn 扣费明细；
- cached input、output、reasoning 或特殊工具的额度影响不一定线性；
- 多个本地线程可能并发；
- 其他设备、IDE、桌面端或云任务可能共享额度；
- 快照通知可能延迟或缺失；
- reset credit 会改变窗口边界。

### 可以精确提供

当前额度窗口内，本地可观察 token 的占比：

```text
turn_token_share = turn_total_tokens / observed_local_window_total_tokens
```

该值在界面中标记为 `TOKEN%` / `TOKEN SHARE`，含义是本地可观察 token 占比，不能称为官方额度贡献。

同一公式同时适用于当前 5 小时和周 reset cycle。周周期只有在本地扫描覆盖服务端周期起点，且没有 `max-files` 截断、坏行、不可读文件或歧义 counter reset 时才能标为本地精确。`--days 7` 表示本地扫描 lookback，不定义周窗口；若配置的 `--days` 不足以覆盖 `resetsAt - 10080m`，只有周分析标为 partial，完整的 5h 分析不受污染。每项 `windowAnalyses` 通过自己的 `partial` / `partialReasons` 表达这一点；额度 gauge 仍可保持服务端完整，因为它不依赖 rollout lookback。

### 可以估算但不能精确归因

内置目录使用 Codex 官方费率及历史 rollout 的兼容权重。Standard 列为每百万 token 的积分。Fast 列使用通用订阅内含用量倍率，GPT-6.3 Astra、GPT-6.2 Astra 和 Sol 为 `2x`，GPT-6.1 Sol 和 Terra、GPT-6 Astra、Sol 和 Luna 为 `2.5x`。这些模型另购积分的 Fast 倍率通常为 `2x`。EST 不套用 ChatGPT Business 截至 2026-12-31 的 Fast 按 Standard 计价优惠。GPT-5.6 和 GPT-5.5 保留早期 `2.5x` 倍率，GPT-5.4 保留早期 `2x` 倍率。合法的 `model-catalog.json` 会完整替换下表的内置值。[Codex 费率表与速度倍率](https://learn.chatgpt.com/docs/pricing.md)

订阅内含用量的 Ultrafast 倍率对 `gpt-6.2-astra` 和 `gpt-6.2-sol` 为 `6x`，对 `gpt-6-astra` 和 `gpt-6.1-sol` 为 `8x`。符合条件的另购 credits 与 PAYG 对 GPT-6.2 Astra 和 Sol 在促销期用 `3x`，在美国太平洋时间 2027-03-01 起用 `6x`。后两款的另购 credits 与 PAYG 为 `6x`。EST 使用订阅内含用量倍率。[Codex 速度倍率](https://learn.chatgpt.com/docs/pricing#speed-multipliers)

| model id | Standard input | Standard cached input | Standard output | Fast multiplier (included usage) |
| --- | ---: | ---: | ---: | ---: |
| `gpt-6.3-astra` | 200 | 10 | 1,000 | 2x |
| `gpt-6.2-astra` | 200 | 10 | 1,000 | 2x |
| `gpt-6.2-sol` | 50 | 2.5 | 250 | 2x |
| `gpt-6.1-sol` | 50 | 2.5 | 250 | 2.5x |
| `gpt-6.1-terra` | 25 | 1.25 | 125 | 2.5x |
| `gpt-6-astra` | 250 | 25 | 1,250 | 2.5x |
| `gpt-6-sol` | 50 | 5 | 250 | 2.5x |
| `gpt-6-luna` | 2.5 | 0.25 | 12.5 | 2.5x |
| `gpt-6-cyber` | 500 | 50 | 2,500 | — |
| `gpt-5.6` (Sol alias), `gpt-5.6-sol`, `daybreak-blue-latest`, `gpt-daybreak-blue-latest` | 125 | 12.5 | 750 | 2.5x (legacy) |
| `gpt-5.6-terra` | 50 | 5 | 300 | 2.5x |
| `gpt-5.6-luna` | 5 | 0.5 | 30 | 2.5x |
| `gpt-5.5` (historical compatibility) | 125 | 12.50 | 750 | 2.5x (legacy) |
| `daybreak-red-latest`, `gpt-daybreak-red-latest`, `gpt-5.6-cyber`, legacy `gpt-5.5-cyber` | 312.5 | 31.25 | 1,875 | 2.5x |
| `gpt-5.4` (historical compatibility) | 62.50 | 6.250 | 375 | 2x (legacy) |
| `gpt-5.4-mini` (historical compatibility) | 18.75 | 1.875 | 113 | 2x (legacy) |
| `gpt-5.3-codex` (historical compatibility) | 43.75 | 4.375 | 350 | — |
| `gpt-5.2`, `gpt-5.2-codex` (historical compatibility) | 43.75 | 4.375 | 350 | — |
| `gpt-5.3-codex-spark` | research preview | research preview | research preview | excluded |

`gpt-6.3-astra` 与 `gpt-6.2-astra` 的 Standard 和 Fast 费率相同，Ultrafast 支持情况不同。`gpt-6-cyber` 使用[企业费率卡](https://help.openai.com/en/articles/11481834-chatgpt-rate-card-business-enterpriseedu-credit-based-pricing)单列的 GPT-6 Cyber 行。Daybreak Red 旧别名仍指向 `gpt-5.6-cyber`，Daybreak Blue 旧别名指向 `gpt-5.6-sol`。实际路由可能随账户权限变化。未知模型的积分后备和 `codex-auto-review` 的 API 代理仍使用 `gpt-5.6-luna`。官方说明通过 ChatGPT 登录时自动安全检查不消耗积分，当前 EST 对 `codex-auto-review` 仍使用标记为 partial 的后备估算。

Longx 对 GPT-6.3 Astra、GPT-6.2 Astra 和 Sol、GPT-6.1 Sol 和 Terra、GPT-6 Astra、Sol、Luna 和 Cyber、GPT-5.6 Sol、Terra、Luna 和 Cyber、GPT-5.5 及 GPT-5.4 使用可选的 API 长上下文规则。单次请求的完整 input 严格大于 `272000` token 时，整次请求的 input 与 cached input 使用 `2x`，output 使用 `1.5x`。当前映射中的 `gpt-5.6` 与 Daybreak Blue/Red aliases 跟随各自的同一模型 profile；GPT-5.4 mini、旧 `gpt-5.5-cyber` slug 与 GPT-5.3/GPT-5.2 历史兼容 profile 没有套用该规则。Longx 是可选估算。Codex 官方明确指出，GPT-6.1 Sol 的订阅内含用量以及通过 ChatGPT 登录的 Enterprise Codex 用量不收取长上下文附加费。外部目录可通过每个模型的 `longContextPricing` 与 API long mode 明确覆盖这一能力。[Codex 订阅用量](https://learn.chatgpt.com/docs/pricing#included-usage)

公告中的 GPT-Image-2.0 同时给出 image 与 text 两套计费行；当前 rollout `UsageCall` 不暴露足以区分这两种计费模态的字段，因此实现不会仅凭模型名套用其中任意一行。若该模型名出现在普通 token 调用中，EST 会使用激活目录的 `creditFallbackModel`（内置目录为 `gpt-5.6-luna`）并标记 partial；API 等价费用仍保持未计价，不会伪装成精确的 GPT-Image 费率。

模型名采用去除首尾空白后的大小写不敏感精确匹配，不从未知后缀猜测基础模型。在额度 EST 中，`serviceTier=fast` 与本地登录态 rollout 中兼容的 `serviceTier=priority` 值都使用该模型适用的 ChatGPT Fast 倍率；缺失、`default` 或其他未识别的 service tier 使用 Standard。识别为 `serviceTier=ultrafast` 时读取对应 Ultrafast 费率。这里的 `priority` 是 rollout 兼容映射，不代表官方文档中另行计费的 API Priority。API 等价费用采用更严格的证据口径：只有按上述 ThreadSpawn 规则可靠还原后才把省略/null 字段解释为 `default`；除上述 `codex-auto-review` 策略例外外，其余缺失或未知 service tier 不假定 Standard，而是降低已计价覆盖率。GPT-5.3-Codex 和 GPT-5.2 没有列在 Speed 支持范围内，因此即使遇到异常的 Fast 标识，额度 EST 仍保留 Standard 费率。实现将表中小数按统一比例转成整数 credit units，比例在相对占比中抵消，避免浮点累计误差：

```text
local_share_percent = entity_non_spark_tokens / all_local_non_spark_tokens * 100
cached = min(call_cached_input_tokens, call_input_tokens)
uncached = call_input_tokens - cached
long_context = verified_request_input_tokens > 272000
base_call_credit_units = uncached * input_rate
                       + cached * cached_rate
                       + call_output_tokens * output_rate
api_long_context_call_units = if long_context
    then uncached * input_rate * 2
       + cached * cached_rate * 2
       + call_output_tokens * output_rate * 1.5
    else base_call_credit_units
selected_credit_units = if TUI_Long_multiplier_enabled
    then api_long_context_call_units
    else base_call_credit_units
estimated_quota_percent = codex_used_percent * entity_selected_units / all_selected_units
```

长上下文判断只使用与安全累计 delta 完全相等的 `last_token_usage`，不会把 turn、thread 或同一采样间隔内多个请求的累计 input 误当成一个请求。recorder 对每次观察同时保存基础 units 与可选 API 长上下文 extra，不根据当前 TUI 偏好改变采集结果。`[L]EST Longx` 默认关闭；关闭时使用基础口径，且无法核实请求边界的大聚合不会仅因该假设降低完整性。开启时，聚合 input 不超过 272K 可以证明所有组成请求都属于短上下文；聚合 input 超过 272K 则保留基础费率并增加 `long_context_usage_unknown` partial reason，不猜测附加倍率。`reasoning_output_tokens` 是 output 的子集，不能再次相加。`cache_write_input_tokens` 也已解析、累计并参与单次请求一致性校验，但它本身是 input 子集，不能再次加到 token 总数。当前 Codex credit 卡没有 cache-write 行，因此 credit 代理不额外增加 API 文档中的 cache-write charge；开启可选倍率且发生可核实的长上下文时，它作为 input 的一部分自然包含在 input `2x` 中。只有 `total_tokens` 而缺少 input/output breakdown 的旧记录按 uncached input 降级，并增加 `token_breakdown_missing` partial reason。

非 Spark 调用缺失模型、模型未映射或 Fast / Ultrafast 无对应费率时，仍保留 `TOKENS` / `TOKEN%`，并使用激活目录的 `creditFallbackModel`（内置为 `gpt-5.6-luna`）保留估算分母。Fast 使用后备模型的 Fast 费率，其他档位使用它的 Standard 费率。后备估算不启用 Longx。该窗口增加兼容的 `unpriced_model_rate_fallback` partial reason，不能把 fallback 解释为已识别实际基础模型。API 等价费用不使用该 credit fallback；外部目录未明确定义 API 费率的模型仍然未计价。原始 token 与 `TOKEN%` 应用同一个未加权分母，EST 则对 task、turn 和 model 使用同一个 credit-rate 分母；task/model EST 合计等于当前 `codex` 的 `usedPercent`，缺少 turn id 的调用会使 turn 行合计低于该值。所有可计算结果在数据模型/JSON 中仍标记为 Low；TUI/text 的实体行只用 `~` 表示近似、用 `-` 表示不可用，不再重复 confidence 标签。估算方法、`externalActivityPossible` 与具体 partial reasons 在每个 scope 摘要中统一展示。扫描不完整、lookback 不足、费率后备或状态 stale 只会降低可信度并标记 partial/stale，不会清空仍有分母的 EST。

内置双口径 token-based credit 映射定义为 estimator revision 11，API 价格目录为 revision 8，历史文件使用 metric revision 5。外部目录使用其声明的更高 revision。程序不会对任意持久化聚合直接重新定价；它只从仍处于配置扫描范围内的 rollout 调用重建重叠的本地桶与周数据点。revision-aware upsert 在新点的未加权 token/call/cache-write 证据不差于旧点时优先使用当前激活的 estimator revision，避免旧 `estimated_cost_units` 的大小阻止替换。已发布的 estimator revision 3 基础历史继续保留，但在重建前没有可选 API extra；短暂开发版本的 revision 4 把倍率混在单一值中，无法安全拆分，因此升级时丢弃。其他无法重建的旧 revision 继续隔离；包含混合 estimator revision 的窗口不得合并 EST，而是让 `~EST` unavailable 并报告 `estimator_revision_changed` partial reason。开启 `[L]EST Longx` 时，缺少 optional extra 的旧点还会报告 `api_long_context_history_unavailable`，不会把缺值当成零。已摄取远端 generation 的目录指纹若与当前目录不一致，查询仍保留其 token、call 和 observed coverage，但屏蔽旧目录生成的 EST/API 金额与 priced coverage，并报告 `remote_model_catalog_fingerprint_mismatch:<source-id>`，直到使用一致目录重新同步。

该公式仍隐含“本机看到了足够多的账户活动”这一强假设。其他设备或云 task、特殊工具、服务端取整、窗口重置与缺失日志都可能让 EST 偏离真实贡献，所以它只能称为 `estimated quota share`，不能称为官方逐任务 credit 账单。Help Center 还说明少量 Enterprise workspace 尚未从 legacy 按消息费率迁移到 token-based 卡；工具无法从 rollout 判断 workspace 的迁移状态，这些 workspace 的 EST 不代表其适用费率卡。JSON v2 为兼容旧消费者保留既有 attribution 汇总字段，同时新增 `apiPricing` 和各窗口/实体的 `apiEquivalentCost`；后两者不会驱动当前实体 EST。

## 多窗口输出与交互

TUI 提供 Overview、Trends、Summary、Other 与 `4 Settings` 五个顶层视图。Other 保留数据健康信息，并新增 Resets 分组：同一张 `ITEM / STATE / GRANTED / RESET TIME` 表先显示重置机会，再按 bucket 展开所有 primary/secondary 窗口。`RESET TIME` 使用本地 `YYYY-MM-DD HH:MM:SS ±HH:MM`，宽布局的 `GRANTED` 使用相同格式，窄布局缩短为 `MM-DD HH:MM`。窗口缺少 `resetsAt` 时显示 unavailable，机会的 `expiresAt` 为 `null` 时显示 never；标题显示权威的可用数、provenance，并区分 `DETAILS UNAVAILABLE`、正常截断的 `SHOWING n/N` 与解析异常的 `PARTIAL`。明确的零显示 `0 available`，整个刷新失败保留的旧汇总和明细都标为 stale。Overview 最顶栏提供 `[V]Turns`、`[M]Models`、`[5h]`、`[Week]` 与 `[L]EST Longx`，分别由 `V`、`M`、`5`、`W`、`L` 或鼠标左键操作；Turns 首次启动默认显示，长上下文倍率首次启动默认关闭。Tasks、选中 task 的 Turns、Models 及 Models 内的 attribution 摘要必须在一次 scope 或倍率切换中使用同一套估算口径；Trends 的 Weekly/15m `~EST` 图也同步切换，而原始 token 图和 API 等价费用不受影响。Tasks/Turns 每行的 `API EQ.` 使用所选 5 小时/周 scope 的独立非 lifetime 值，窗口缺失时显示 `-`，不随 `Longx` 切换。不可用的 scope 显示 unavailable，不能借用另一时长或 `codex_bengalfox` 的数据。Models 先显示当前 `codex` scope 的 gauge、本地非 Spark token、带 `~`/`-` 的 EST、API 等价费用与已计价覆盖率，再显示模型表。Turns 或 Models 隐藏后顶栏恢复入口和 scope/倍率控件仍然可达，归因信息不再占用独立 TUI 面板。

`4 Settings` 页分为 Display 与 Table columns。Display 管理主题、Turns/Models 显隐和 `EST Longx`；Table columns 以全局开关管理 Tasks、Turns、Models 中的 Tokens、Token share、Estimated quota 和 API equivalent 列。Task/model 身份列和 turn 的 model/effort/message 身份列不可关闭。窄面板可按布局优先级临时省略较低优先级的已启用指标列，但不得改写用户保存的开关。

TUI 将主题、顶层视图、window scope、API 长上下文倍率开关、Turns/Models 显隐、全局 table-column 开关、Flat/Tree 和来源筛选保存为版本化的用户级 JSON。读取失败或内容损坏时回退到默认值；开关字段缺失时回退安全默认值。搜索、选择、滚动位置和具体 thread 折叠集合不持久化。写入采用同目录临时文件替换，未来版本文件不会被旧程序覆盖；`--theme` 显式值优先于保存值。CLI 一次性输出默认使用基础口径且不参与此状态生命周期；显式 `--long-context` 只切换当前命令的投影，不读取或改写 TUI 偏好。

一次性输出通过 `windows` 子命令或 `snapshot --section windows` 暴露全部 `windowAnalyses`。独立 TUI Attribution 面板的删除不影响 CLI/JSON attribution 能力；旧 JSON 的 task/turn `windowTokenUsage`、`localTokenSharePercent`、`estimatedQuotaPercent`、`quotaConfidence` 与顶层 `models`、`attribution` 固定保留首选 5h 语义，新增 Week 分析不能静默改变这些字段，避免旧消费者把周数据误认为 5h。默认使用基础 EST，`--long-context` 可把同一 5h 数据投影为 Longx 并显式写入 `estimateProjection`，但不改变 token 或 API 等价费用。schema v2 新增顶层 `apiPricing`、可选的首选 5h `apiEquivalentCost`、task/turn/model 投影，以及各窗口总额和实体定点金额；pico-USD 使用字符串编码。没有当前 5h 分析时省略顶层和 task/turn 金额，周数据仍可从 `windowAnalyses` 读取。此次展示简化不改变 `statusConfidence`、task/turn/model/窗口 usage 的 `quotaConfidence` 或 attribution `confidence` 的 JSON 字段名与枚举值。

`summary` 与 `trends` 一次性命令直接序列化对应 TUI 使用的共享派生报告，而不是各自重新计算。Summary 的 Cycle/7d/30d、`1d` 至 `1h` 本地墙上时间桶、Tokens/Estimated/API-equivalent、覆盖率和 project/session/turn 层级因而与 TUI 相同；每个 UTC 时间戳分别转换真实本地 offset，DST 边界不会用单一固定 offset 近似。覆盖不完整的 30 天查询复用同一 namespace-scoped local-only 31 天回填与七天重试策略，CLI 在返回前完成该次尝试；写入未完全落盘时仍保存未完成尝试的冷却标记，七天内不会反复扫描。Summary 的 `valueIsLowerBound` 与文本 `[LOWER BOUND]` 明确标识已知下限，精确 `u128` 值使用十进制字符串。Trends 保留 5h/Week quota、周 token/EST、15 分钟 token/EST 的准确 sample/readout/interval，精确 token readout 同样使用十进制字符串；`--day-offset 0..7` 选择对齐的 24 小时窗口。`health` 把 snapshot、history、recorder、service 和读取错误合并为一个稳定 camelCase 报告；`service status --format json` 单独提供结构化服务状态，并用 `heartbeatRecent` 区分服务管理器状态与近期 recorder heartbeat。完整/可用但部分/无可用数据分别返回 `0`/`2`/`1`，health 正常报告只使用 `0`/`2`。

## 状态可信度

所有状态记录都应带 provenance：

| provenance | 含义 |
| --- | --- |
| `live` | 来自拥有该 thread 的 App Server runtime |
| `inferred` | 来自 JSONL turn 边界、进程存活和文件新鲜度 |
| `stale` | 存在未闭合 turn，但进程或日志长期无活动 |
| `unknown` | 数据不足，不能可靠判断 |

独立 CLI 的 `waitingOnApproval` 和 `waitingOnUserInput` 不能从持久化日志百分百恢复。若用户需要所有任务都具备精确 live 状态，需要让这些 Codex TUI 统一通过 `codex --remote ...` 连接同一个 App Server。

## 所有任务结束后的精度

当没有 active 或 stale task 时，最终服务端快照可以把 `settled` 标为 true。此时：

- task/turn/model token 可以精确结算；
- 扫描完整的当前 5 小时或周 reset cycle `TOKEN%` 可以精确结算；
- 按当前 `codex` gauge 与 Codex credit 费率加权用量占比得到的 estimated quota share 仍保持 Low；
- 服务端 task/turn quota 仍然不能精确计算。

取整、模型隐藏权重、快照间隙和外部活动不会因为本地任务停止而消失，所以 idle 不是把 estimated 变成 exact 的条件。

## 稳定性和安全

- 使用默认 stable API surface；MVP 不依赖 `thread/turns/list` 等 experimental 方法。
- 启动时检测 Codex 版本，并为协议解析保留兼容层和未知字段容忍。
- 可用 `codex app-server generate-json-schema` 生成与安装版本严格匹配的 schema。
- 只读 Codex JSONL 与 App Server，不写入或修改其状态；reset-credit 明细也只通过 `account/rateLimits/read` 获取，不调用 consume；v0.1 不查询 SQLite。
- 不直接读取、复制或缓存 `auth.json`，App Server 自行处理认证。
- 默认索引聚合字段，不持久化提示词、回复、工具输出或 secrets。
- TUI 的 Recent tasks 与 Turns 使用轻量背景色及单字符标记表达状态，Tasks 底部始终显示统一图例，Turns 收起时仍可见；一次性 text 输出包含消息摘要，JSON 使用 `messagePreview`。
- `--redact-content` 不保留 task 标题或 turn 消息摘要。

## 官方依据

2026-12-12 通过 OpenAI Docs 和官方帮助中心核对了 GPT-6.3 Astra、GPT-6 Cyber 和 GPT-5.6 Sol 的定价与适用档位。四款支持 Ultrafast 的模型继续使用公开的短、长上下文价格及促销规则。详见[本次核价记录](model-catalog-maintenance.md#pricing-audit-on-december-12-2026)。

- [Codex pricing and token-based credit rate card](https://learn.chatgpt.com/docs/pricing.md)
- [OpenAI API pricing and long-context rules](https://developers.openai.com/api/docs/pricing.md)
- [GPT-6.3 Astra model pricing](https://developers.openai.com/api/docs/models/gpt-6.3-astra)
- [GPT-6 Cyber model pricing](https://developers.openai.com/api/docs/models/gpt-6-cyber)
- [GPT-6.2 Astra model pricing](https://developers.openai.com/api/docs/models/gpt-6.2-astra)
- [GPT-6.2 Sol model pricing](https://developers.openai.com/api/docs/models/gpt-6.2-sol)
- [GPT-6.1 Sol model pricing](https://developers.openai.com/api/docs/models/gpt-6.1-sol)
- [GPT-6.1 Terra model pricing](https://developers.openai.com/api/docs/models/gpt-6.1-terra)
- [GPT-6 Astra model pricing](https://developers.openai.com/api/docs/models/gpt-6-astra)
- [GPT-5.6 Sol model pricing](https://developers.openai.com/api/docs/models/gpt-5.6-sol)
- [Codex Fast 与 Ultrafast](https://learn.chatgpt.com/docs/agent-configuration/speed)
- [Daybreak Blue aliases](https://developers.openai.com/api/docs/models/gpt-daybreak-blue-latest)
- [Daybreak Red aliases](https://developers.openai.com/api/docs/models/gpt-daybreak-red-latest)
- [Codex App Server](https://developers.openai.com/codex/app-server)
- [OpenAI Codex app-server source](https://github.com/openai/codex/tree/main/codex-rs/app-server)
- [App Server protocol README](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md)

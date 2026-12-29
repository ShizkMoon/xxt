# xxt 架构（v2 实现结构）

- 日期：2026-12-29。状态：描述当前 v2 实现结构。设计契约见 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)，实现状态与验证证据见 [implementation-status.md](implementation-status.md)，历史决策见 [decisions.md](decisions.md) / [roadmap-prd.md](roadmap-prd.md)。与源码不一致处以源码为准。
- 取代 R3 的 architecture.md（Agent-first 单线 CLI）；旧 R3 模块已从 v2 路径移除。`src/proto` 保留为学习通协议层（端点常量、模型、解析器、会话与 transport，不持有业务状态或数据库）。

## 1 形态与模块

2 个 package（`Cargo.toml:2`）：纯库 `crates/xxt-core` 与运行时根 package `xxt`；1 个 bin `xxt`（`src/main.rs:14`）。

| 单元 | 路径 | 拥有 | 边界 |
|---|---|---|---|
| `xxt-core` | `crates/xxt-core/src/` | 契约类型、JSON Schema 派生、run / challenge 状态、错误码 / 退出码 / HTTP 映射、manifest 结构 | 无 tokio / reqwest / rusqlite / fs；本地附件 IO 在 `src/kernel/artifact.rs` |
| `kernel` | `src/kernel/` | Store、Gate / Permit、runs、challenge、Solver 链、CAS、TempRoot、events / outbox、config、secrets、registry / dispatcher；`Context` 以 `Arc<dyn Any + Send + Sync>` 槽位注入可选服务 | 不依赖 packs / chaoxing / serve / control / cli / agent / mcp / services（`tests/architecture_boundaries.rs`） |
| `proto` | `src/proto/` | 学习通端点常量、页面模型、解析器、登录加密与会话传输类型、采集 fixture 索引 | 不依赖 kernel / packs / serve，不读文件系统 |
| `chaoxing` | `src/chaoxing/` | 在 `proto` 之上实现 `Platform`（会话池 + 加密 cookie + 验证码校验）、本地 cookie 导入（Netscape 解析、探测 `i.chaoxing.com/base` 核对 uid、轮换 CAS 写回）、GateTransport、任务卡与资产下载 | 不写库、不拼 CLI 输出、不调通知 |
| `services` | `src/services.rs` | 组合根构造的 `RuntimeServices`（Gate、Secrets、SolverChain、Platform）与 `require_services(ctx)` 类型化取用 | 由外层注入 `Context`，不进入 kernel 依赖 |
| `packs` | `src/packs/` | account / library / answer / study / captcha / checkin 六个能力包；共享工具在 `src/packs/shared/`（course / pagination / question / artifact / form / media / tx / validation / read_challenge） | 只经 `Context` 与 shared 读写；各包互不 import，shared 不引用任何包（`tests/architecture_boundaries.rs`） |
| `control` | `src/control/` | `run status/resume`、`events wait`、`temp clean`、隐藏 `__worker` 与后台 detach 拉起；编排 answer / library / study 的续跑函数 | 位于 packs 之上；隐藏命令不进 manifest |
| `agent` | `src/agent/` | `xxt agent run` runner、端口、工作区、Pi / Codex / command driver | 不直连平台、不写库、不 import packs 内部 |
| `serve` | `src/serve/` | HTTP 路由与连接管理、鉴权与限流、worker supervisor、GC、锁、远程客户端库 | 复用同一 dispatcher，无第二套命令实现 |
| `mcp` | `src/mcp/` | MCP stdio 服务端：一行一条 JSON-RPC 2.0、`tools/list` / `tools/call`、本机 / 远程命令面、并发与队列上限 | 复用 Dispatcher / RemoteClient，无第二套命令实现；不新增 HTTP 路由 |
| `cli` | `src/cli/` | clap 参数树、30 条 id / args 映射、本机 / 远程分发、管理面（含 `mcp` 与 `login --cookie-file`）、唯一 stdout 出口 | 业务判断在 packs / kernel |

请求路径只有一条：

- **本机 CLI**：`Cli` 解析（`src/cli/mod.rs:39`）→ `execute::run` 映射为命令 id + JSON args（`src/cli/execute.rs:9`）→ `local::invoke` 打开 `Locations`、Store、解析 profile、构造 `Registry::builtin_with(crate::commands())` 与 `Dispatcher`（`src/cli/local.rs:26`、`src/cli/local.rs:56`）→ `Dispatcher::invoke`。
- **HTTP**：`serve/http.rs` 校验 Bearer key、限流、profile 与 scope（`src/serve/http.rs:512`、`src/serve/http.rs:200`、`src/serve/http.rs:582`、`src/serve/http/commands.rs:38`）→ 同一 `Dispatcher::invoke`，参数先按派生 JSON Schema 校验（`src/kernel/dispatcher.rs:141`）。
- **远程 CLI**：`--server` 时先取 `/v1/manifest` 判断命令是否对当前 key 可见，再走专用 GET 或 `POST /v1/commands/{id}`（`src/cli/remote.rs:18`、`src/cli/remote.rs:121`）；`xxt.asset-manifest/v1` 的 blob 下载到调用端 TempRoot 并本地化 `path`。
- **MCP stdio**：`xxt mcp`（可选 `--server` 远程）从 stdin 每行读一条 JSON-RPC 2.0 请求，`tools/list` 来自本机 registry 或远程 `/v1/manifest`，`tools/call` 映射到同一 dispatcher / `RemoteClient`；stdout 只写协议响应，诊断走 stderr。
- **`--detach` 后台推进**：本机 CLI 与本地 MCP 共用 `local::invoke_with_services`（`src/cli/local.rs:80`）。`study.start` / `course.download` / `homework.files` 且 `detach=true` 成功返回非终态 `xxt.job-status/v1` 时，`detached_worker_target`（`src/control/worker.rs:301`）仅对 `running` 或 `waiting(captcha|rate|window)` 返回 run id，再由 `spawn_detached_worker` 以同 bin 拉起 `__worker <run-id>`（`src/control/worker.rs:271`）；`waiting(answer|manual|auth)` 与终态不拉起。显式 `--data-dir` / `--config` 作为全局参数放在 `__worker` 前；子进程 stdin / stdout / stderr 为 null，后台线程回收；spawn 失败返回 `Internal`，非法 run id 拒绝。

`src/cli/output.rs` 是 CLI 唯一写 stdout 的地方；stderr 只放诊断。`xxt agent run` 的 stdout 只写 `xxt.agent-pass/v1` NDJSON（`src/agent/runner.rs:24`）。`--json` 是隐藏空操作，v2 始终输出 JSON；隐藏 `whoami` 只是旧脚本兼容占位，不在 manifest。

## 2 存储

SQLite 单文件 `xxt.db`，WAL；连接级 PRAGMA：`journal_mode=WAL`、`synchronous=NORMAL`、`temp_store=MEMORY`、`busy_timeout=5000`、`foreign_keys=ON`；迁移按 `PRAGMA user_version`（当前 `SCHEMA_VERSION = 2`，v1→v2 新增 `checkin_locations`），遇到更高版本报 `SchemaTooNew`（`src/kernel/store/schema.rs:12`、`src/kernel/store/schema.rs:120`）。

9 张表、8 个索引，DDL 只有一份（`src/kernel/store/schema.rs:15`、`src/kernel/store/schema.rs:28`、`src/kernel/store/schema.rs:39`）：

| 表 | 关键列与约束 | 用途 |
|---|---|---|
| `profiles` | `phone UNIQUE`、`cookie_blob_enc`、`uid`、`fid` | 账号与加密 cookie；不存密码 |
| `runs` | `kind IN (study,submit,materialize)`、`state IN (running,waiting,done,failed,dead,cancelled)`、`waiting_reason`、`not_before`、`checkpoint`、`result`、`input_digest`、`lease_owner`、`lease_until` | 所有 durable 执行；部分唯一索引 `runs_active(profile_id, kind, input_digest) WHERE state IN ('running','waiting')` 复用活跃 run |
| `gates` | 主键 `(profile_id, scope, class)`，`next_at` / `backoff_until` / `strikes` | 跨进程共享节奏预算；时间列是 Unix 毫秒 |
| `captchas` | `purpose IN (platform,login)`、`state IN (pending,solving,consumed,failed,expired)`、`payload`、`context_enc`、`solver`、`attempts`、`expires_at`、`lease_until` | 统一 challenge；`profile_id NULL` 仅首登 |
| `write_intents` | 主键 `(profile_id, business_key)`，`state IN (intent,confirmed,unknown,failed)`，`request_digest`、`response_ref` | 跨 run 写幂等账本；不含答案字节 |
| `api_keys` | `id`、`key_prefix`、`key_hash UNIQUE`、`profile_id`、`scopes`、`revoked_at`、`last_used_at` | API key；只存哈希与前缀 |
| `events` | `seq AUTOINCREMENT`、`profile_id`、`run_id`、`type`、`payload`、`created_at` | 事件日志；保留 7 天或每 profile 10000 行 |
| `outbox` | `event_seq`、`channel`、`state IN (pending,delivering,delivered,dead)`、`attempts`、`next_at`、`lease_until`、`last_error`；`UNIQUE(event_seq, channel)` | 每事件 × 匹配通道的投递队列 |
| `checkin_locations` | `profile_id` 主键外键 `profiles(id) ON DELETE CASCADE`、`latitude`、`longitude`、`address`、`updated_at` | 当前 profile 的签到位置；坐标与地址不外泄、不进日志或事件 |

索引：`runs_active`、`runs_due(state,not_before)`、`runs_profile_state(profile_id,state)`、`events_profile_seq`、`events_run_seq`、`outbox_due(state,next_at)`、`captchas_state(state,expires_at)`、`captchas_profile_state`。读快照缓存表不存在。

写入规则：

- 状态迁移、`events` 与匹配的 `outbox` 行在同一 `BEGIN IMMEDIATE` 事务；迁移用条件 `UPDATE` 拒绝并发丢更新（`src/kernel/runs.rs`、`src/kernel/events.rs:246`）。
- run checkpoint 上限 1 MiB，写入前递归拒绝敏感键：`password`、`cookie`、`token`、`claim_token`、`secret`、`answer`、`answers`、`options`、`stem`、`text` 等（`src/kernel/runs.rs:38`、`src/kernel/runs.rs:41`）。
- 答案、验证码答案、密码不写库；`write_intents.request_digest` 由题目集摘要与 gen 派生。
- `run_waiting` / `run_done` 等事件载荷仅含 id、状态、计数与下一步命令，不含题干、选项、cookie、答案、令牌。
- `checkin.list` / `checkin.answer` / `checkin.location` 不写 `events` / `outbox`；位置只存 `checkin_locations`，按 profile 隔离并随 profile 级联删除。
- quiz checkpoint 不再保存题干 / 选项 / 答案文本：`QuizState.question_set_sha256` 指向 CAS，恢复时复核 `question_set_digest`；旧 checkpoint 的 `quiz.question_set` 明文仅在反序列化时读入 `legacy_question_set`（`skip_serializing`，永不回写），写路径先调用 `migrate_legacy_question_set` 写入 CAS 并清空旧字段，未迁移时拒绝写回（`src/packs/study/state.rs:231`、`src/packs/study/state.rs:270`）。

## 3 内核机制

### 3.1 Gate 与 Permit

- 六类请求与默认预算（最小间隔 ms / burst / 抖动 ms，`src/kernel/gate.rs:65`）：

| 类别 | 预算 | 类别 | 预算 |
|---|---|---|---|
| `Auth` | 2000 / 1 / 0 | `Binary` | 400 / 2 / 0 |
| `Page` | 900 / 2 / 360 | `Write` | 3000 / 1 / 0 |
| `List` | 600 / 3 / 240 | `Media` | 2100 / 1 / 840 |

- 退避按 `(profile_id, scope)` 跨 class 生效；`Wait` 与 `Backoff` 不睡眠，由调用方映射 `not_before`、429 + `Retry-After` 或错误 `next`。

### 3.2 runs、租约、写幂等与恢复

- worker 租约 15 秒，心跳每 5 秒（`src/kernel/runs.rs:34`、`src/kernel/runs.rs:36`）；`runs_active` 保证同一 `(profile, kind, input_digest)` 只有一个活跃 run，重复启动返回已有 run（`src/kernel/runs/ops.rs:13`）。
- `waiting(answer)` 的自动认领租约复用 `runs.lease_owner`（前缀 `claim:`）与 `lease_until`，不新增表或列；`--lease` 60–3600 秒，默认 600（`src/packs/study/commands.rs:333`）。有效 claim 必须匹配 token，否则 `ClaimExpired` / `ClaimHeld` / `RunBusy`（409）。
- `failed` 唯一可 `run resume` 的情形是 `failed(WriteUnknown)`：只读回查平台，不重发旧写；`waiting(window/rate/manual/auth)`、到点的 `waiting(captcha)` 与过期租约的 `running` 可续跑。`waiting(captcha)` 仍存在开放 challenge（`open_challenge_for_run`：`pending` / `solving` 且未过期）时 `run resume` 返回 409 `Conflict`（`next` 指向 `captcha pending --run <id>`），仅消费、失败或过期后可续跑。
- worker 推进 `running` run 前先 `acquire_worker_lease`；同一 owner 的有效租约沿用，若认领窗口内 run 已被其他 worker 置为 `waiting` 并清租约，则归还本次租约并重新观察，绝不把 `waiting` 的旧 checkpoint 当 `running` 推进（`src/packs/study/worker.rs:382`）。discovery 翻页、media 状态与上报、quiz 读页 / 提交 / 回查均通过 `LeaseHeartbeat`（独立 Store 连接，按 worker 租约间隔续租）在等待期间续租，心跳失败即取消等待并返回错误。
- 写幂等：`write_intents` 状态 `intent → confirmed / unknown / failed`；写请求单发，超时或 5xx 为 `WriteUnknown`，不自动重放；quiz 确认失败转只读对账恢复，无第二次 POST。study 确认通过时 `commit_pass` 在同一 `BEGIN IMMEDIATE` 事务完成 intent `Confirmed` + checkpoint 推进 + 清 waiting/not_before/lease + run `Running` 或 `Done` + `RunDone` 事件；事务失败后 `recover_commit_pass_unknown` 将 intent 置 `Unknown`（`response_ref=commit:unknown`）、保留当前 quiz、phase 置 `QuizCaptcha`、run 保持 `Running` 且清租约，不置 `failed`；恢复写失败则保持 `Intent` + `QuizSubmit` 并返回原错误。只读对账接受 `QuizSubmit` 与 `QuizCaptcha`，租约过期后 `run resume` / `__worker` 回查任务卡：确认通过则 `Confirmed` 并推进 checkpoint / `Running` 或 `Done`，明确未通过则 `Failed` + `waiting(answer, cause=reconciled)`，无法判读保持未知等待，全程无第二次平台 POST。
- study quiz 策略（`src/packs/study/state.rs:395`）：题集含 `unsupported` 题型时 `blocked_reason=unsupported`；含音频且 `[study] listening_auto=false` 时 `listening_auto_disabled`；自动尝试达到上限（首次认领写死 `auto_attempts_limit`）时 `exhausted`。`study pending` 仍返回题目集与原因；`question.unsupported` / `study.claim_exhausted` 每任务点发一次。
- discovery 任务卡固定全量扫描 `num = 0..=6` 共 7 页（`src/proto/endpoints.rs:281`、`src/chaoxing/study.rs:309`），按 `dedupe_key` 去重，翻页等待期间每 5 秒写租约心跳；达到 256 张后继续扫描剩余页检测新唯一卡，超过 `MAX_KNOWLEDGE_CARDS=256` 返回 `Conflict`（details 含 `knowledge_id` / `limit` / `page`），重复卡跳过，不提前结束翻页、不静默截断；响应「章节未开放」报 `ParseDrift`（`src/proto/parse/cards.rs:10`），协议错误 / 心跳失败 / 取消立即 fail-closed。
- 视频任务点 `[study.video]` 默认 `mode="fast"`、`speed_min=1.6`、`speed_max=2.0`、`hop_min_secs=30`、`hop_max_secs=90`、`jitter_ms=2000`、`auto_solve=true`、`instant_probe=false`；范围 `speed 1.0..=64.0`、`hop 1..=90`、`jitter 0..=3000` 且 `min <= max`。只有显式 `mode="instant"` 且 `instant_probe=true` 才发一次 `isdrag=4` 全时长探针；探针前持久化 `instant_probed`，失败回退 `fast` 并重置进度基线。`instant_probe=false` 直接走 `fast`；instant 上报间隔 500–2000 ms。`fast` 按 30–90 秒 hop 与 1.6–2.0x 倍速推进，`auto_solve=true` 仅在 Solver 链可自动解时自动处理 403/9010 挑战。
- 媒体上报严格恢复：遇 `403` / `status=9010` 最多 `MAX_TASK_RECOVERIES=2` 次，记录被拒摘要（`dtoken|duration|status|本地 playing`）并暂停处理 challenge；解完重新读取 `media_status` 拿新 `dtoken` 比较摘要，变化才继续且不重放旧上报，未变则恢复计数加一、`RateLimited` 等待 60 s；401 / 登录失效归 `Auth`，429 / 5xx 暂停 `RateLimited` 60 s，其他非 200 归 `Transport`，200 形状不符 `ParseDrift`，只有严格确认 `isPassed` 才记通过。
- quiz 缺 `jtoken` 或提交后回查时，`TaskPoint.card_page` 记录卡片来源页（旧 checkpoint 无该字段时为 `None`）：有页号先请求目标页 `num <= 6` 并按 `card_matches` 匹配，未命中再回退整章扫描，旧 checkpoint 直接整章扫描；确认通过时 `commit_pass` 单事务提交；`study.files` 同一次调用中相同 `objectid` 复用已物化资产；连续 `Passed` 任务点合并为一次 checkpoint 持久化。

### 3.3 challenge 生命周期与 Solver 链

- `Challenges`（`src/kernel/challenge.rs`）管理 `pending → solving → consumed`（失败 `failed`、到期 `expired`）；认领是条件 UPDATE，30 秒尝试租约，并发只有一个成功；默认错答上限 3。成功 / 失败 / 过期清空 `context_enc`。
- 通用 antispider / 9010 图形挑战（协议来自公开参考实现，未在现网实测）：study 写路径遇 9010 / antispider 时规划绑定 run 的 platform challenge（scope `study.antispider:<run_id>:<task_point_key>`，TTL 300 秒，同一 run 至多一条开放 challenge 并复用已有）；取图 `GET <host>/processVerifyPng.ac?t=<epoch_ms>` 主 / 备 host 为 `https://mooc1.chaoxing.com` 与 `https://mooc1-api.chaoxing.com`，带固定 Referer，仅 HTTP 200、非空、≤2 MiB 且 PNG 签名匹配才入 CAS 以 `role=image` 返回；3xx 不跟随，401 归 `Auth`，5xx 或非 Auth / Risk 传输错误回退备用 host，其他状态直接失败。交码走 `/html/processVerify.ac` 主 POST / 备 GET 端点：302 仅在未指向登录页或风控页时记 `Accepted`（跳登录归 `Auth` 且不计 attempts，跳 antispider 归 `Captcha`）；202 记 `Rejected` 并 `attempts+1`（未达上限回 `pending`，达上限 `failed`）；404 / 405 / 5xx 才回退备用端点，传输错误 / `Auth` / `Risk` 直接返回，不重发同一 ucode；其他状态 fail-closed 为 `Captcha`。
- 作业图形验证码 `work/verify/code` 沿用既有校验路径；登录二次校验（短信 / 图形续跑）明确返回 `Unsupported`（`src/chaoxing/platform.rs:158`），`purpose=login` challenge 不能自动续跑登录。
- materialize run（`--detach` 的 `course download` / `homework files`）遇 antispider / 418 时以同一模型绑定 `materialize.antispider:<run_id>` 的 image challenge（TTL 300 秒），同一事务写 `challenge.pending` 与 `waiting(captcha)`，`context_enc` 存 `{"verifier":"antispider"}`；同一 run 已有开放 challenge 时复用不再取图；同步物化遇 antispider 直接返回 `Captcha`，不建 run / challenge。取图失败按 401 / 登录页 → `Auth`、风控 / 限流 → `Rate` 转等待，其余 fail-closed 失败并清租约，不留空 challenge 或无 challenge 的 `waiting(captcha)`。
- 8 条纯读命令（`course.list/show/materials`、`homework.list/show/questions/result`、`checkin.list`）遇读路径 antispider `Captcha` 时，由 `src/packs/shared/read_challenge.rs` 创建 profile 级无 run challenge（scope `read.antispider:<command_id>`，TTL 300 秒，`pending` 开放行按 profile+scope 去重，不含 URL query）；`solving` 行不直接返回，取图 / CAS / 建行失败回退原始 `Captcha` 错误。命令输出为 untagged `ReadOutput<T>`（`Data(T)` 或 `Challenge(ChallengeResponse)`），不写 `challenge.pending` 事件，`next` 指向 `captcha answer`，解后由调用方重跑原读命令。默认 Solver 链 `["agent"]` 仍人工交码；仅当首个策略不是 `agent`（即 `http` / `command`）时启用自动链路：claim→solve→verify→consume 成功后返回 `Retry`，调用方最多重放原读一次，失败回退 challenge。
- supervisor 200 ms 轮询到期 waiting 与 stale-running run，并发 `limits.workers`（默认 4）；跳过仍有开放 challenge 的 run，challenge 消费、失败或过期后重新入候选；`waiting(captcha)` 的 409 不自唤醒，退回 200 ms 轮询；GC 每 3600 秒一次。

### 3.4 CAS、TempRoot 与主密钥

- **TempRoot**：根固定 `std::env::temp_dir()/xxt`，不读应用级覆盖（`src/kernel/temp.rs:18`）；子目录 `assets/<scope>/`（`scope` 为 profile id 或首登 `_login`）、`staging/<profile>/`、`agent/<profile>/<run>/<attempt>/`；Agent 残留固定 24 小时 TTL（`src/kernel/temp.rs:24`）。Unix 目录 `0700`、文件 `0600`。
- **CAS**（`src/kernel/cas.rs`）：`assets/<scope>/<sha256>.<ext>`；边读边算 sha256、嗅探前 512 字节 mime；先落 `staging` 再原子 rename；同内容复用；读前复算 sha256，损坏报 `BlobCorrupt`。单文件 200 MiB（`src/kernel/cas.rs:23`），每 scope 配额 2 GiB（`src/kernel/cas.rs:25`），写前检查配额。answer-set 的 `blob:<sha256>` 只按当前 profile 命名空间解析（§3.8）。
- **主密钥**（`src/kernel/secrets.rs:23`）：`master.key` 32 字节，首次使用原子生成（临时文件 `0600` + hard link），权限过宽或长度不符显式报错；密文格式 `[version=1][nonce=12][ciphertext||tag]`，AES-256-GCM，每次随机 nonce，AAD 绑定行上下文。cookie 加密的 AAD 为 `xxt.profile.cookies/v1/<phone>`（`src/chaoxing/platform.rs:77`）。
- `temp clean` / GC 保护集：未消费未到期 challenge 引用的 blob、非终态 run checkpoint 引用的 blob、活跃 `write_intents` 引用的 blob、有效 `study claim` 引用的 blob 与工作区；`--older-than` 支持 `h` / `d` / `w`，默认 7 天（`src/control/temp_clean.rs:34`）。

### 3.5 events、outbox 与 Webhook

- 10 种事件：`run.waiting`、`run.done`、`run.failed`、`run.dead`、`run.cancelled`、`challenge.pending`、`challenge.expired`、`session.expired`、`question.unsupported`、`study.claim_exhausted`（`crates/xxt-core/src/contract/v2/events.rs:16`）。
- `events wait`：`--after` 回放并按游标续等；省略 `--after` 带 `--run` 时回放该 run 保留窗口；都无则从当前时刻等新事件；默认 30 秒，最大 60 秒；每页最多 100 条，保留窗口 7 天或 10000 行（`src/control/events_wait.rs:38`）。游标过旧返回 `EventsTruncated` 与 `details.latest_cursor`。
- Outbox dispatcher 每 200 ms 兜底轮询，事件写入事务提交后经同进程通知立即唤醒，单次认领一条；租约 30 秒，单次请求超时 10 秒、不跟重定向；失败约 1 秒起指数退避、上限 1 小时、带抖动，次数 `notify.max_attempts`（默认 8，范围 1–100）；耗尽记 `dead` 并保存脱敏限长 `last_error`（`src/kernel/notify.rs:26`–`32`）。
- `events wait` 同进程事件提交后即时唤醒，未收到通知时每 100 ms 兜底回查；跨进程事件在 200 ms 内可见，不依赖外部通知（`src/kernel/events.rs:10`、`src/kernel/notify.rs:37`）。
- Webhook 请求头：`X-XXT-Event`、`X-XXT-Delivery`、`X-XXT-Timestamp`、`X-XXT-Signature: v1=<hex HMAC-SHA256(secret, "<timestamp>.<delivery_id>.<raw_body>")>`（`src/kernel/notify.rs:64`、`src/kernel/notify.rs:204`）。body 为 `xxt.webhook/v1`；secret 为 `secret_file` 原始字节（保留末尾换行）或 `secret_env` UTF-8 字节。
- `xxt notify test [<channel>]` 直接投递一条测试事件一次，不写 `events` / `outbox`；未投递退出码 1（`src/kernel/notify.rs:452`）。

### 3.6 文档、阅读与签到

- `document` / `reading` 任务点由 worker 单发完成上报 `ananas/job/document`、`ananas/job/readv2`（`src/packs/study/worker.rs`、`src/proto/endpoints.rs:278`），不重放；响应由 `parse_job_response` 严格分类（`src/proto/parse/cards.rs:78`）：仅 `status` / `success` / `isPassed` 为真或 `code` 为成功码（数字 0 / 200 或字符串 `0` / `200` / `success` / `ok`）才记通过；`error` 非空或任一成功标志为假按平台拒绝；空响应、非 JSON 对象、无可判定真假的值或缺少显式正向标志（包括仅 `msg` / `message`）报 `ParseDrift`。
- 签到只有三类服务端动作：`checkin.list` 实时拉取 `activelist` 不缓存，只保留签到类且 `status` 活跃的活动（`src/proto/parse/checkin.rs:111`）；`checkin.answer` 重新拉列表校验 `active_id`，只允许（a）`otherId=0` 且签到信息严格确认 `ifphoto=0`（存在 `ifNeedVCode` / `openCheckFaceFlag` / `ifopenAddress` 时也须为 0）的直接点击签到，（b）`otherId=4` 使用当前 profile 已保存位置的定位签到；`otherId` 2 / 3 / 5 / 未知、`ifphoto=1` 或无法确认、人脸 / 拍照 / 二维码 / 手势 / 密码一律返回 `PhoneOnly` 不提交；定位未保存返回 `LocationRequired`。
- 签到写请求单发不重放，超时或 5xx 为 `WriteUnknown`；`PhoneOnly` / `LocationRequired` 归入 `InputInvalid`（HTTP 422）。位置由 `checkin.location` 按 profile 保存或读取，经纬度范围校验、地址 ≤200 字符非空且不含控制字符；位置不回显到事件、日志或错误，随 profile 级联删除。

### 3.7 homework.result 与 homework.list

- `homework.result` 只读，不写库，契约 `xxt.homework-result/v1`（`crates/xxt-core/src/contract/v2/library.rs:159`）：顶层字段 `schema_version`、`course`、`index`、`status`、`title`、`declared_count`、`full_score`、`window`、`score`、`sections`（`title`、`count`、`full_score`）、`questions`（`number`、`qid`、`kind`、`stem`、`options`（`key`、`label`、`text`）、`my_answer`、`correct_answer`、`score`）。
- 满分与得分为规范化十进制字符串（如 `"100"`、`"87.5"`），不截断小数；多空答案以 `\n` 分隔并保留空位，无答案为 `null`。
- 作业未提交返回 `Conflict`；待批阅页或旧版只读查看页不提供评分标记时返回 `Conflict`。
- `homework.list`：按 `pending || include_finished` 过滤后按列表页 `item.index` 稳定排序，先按 `limit` / `cursor` 分页（默认与上限 50，游标 `v1:` + base64url(offset)）；只对当前页 `pending` 项请求详情补 `deadline`，页内重复 URL 只查一次并缓存结果；不再跨页按 deadline 全局排序，输出字段与游标保持不变（`src/packs/library/homework.rs`）。

### 3.8 题型启用、D60 附件与 answer-set blob 契约

- 启用 raw `0..=10`、`14`、`15`、`16`、`18`、`19`：`0` 单选、`1` 多选、`3` 判断、`4/5/7/8/18` 文本（`short`）、`6` 文本（`long`）、`2/9/10` 填空、`14/15/16/19` 组合题；单题空位 `MAX_BLANK_SLOTS=128`，从 1 连续编号；其余 fail-closed。组合题 children 仅 `0..=4` 且无嵌套；raw `22` 附件题没有答案字段证据，保持 `unsupported`（`crates/xxt-core/src/contract/v2/question_set.rs:27`）。
- D60 附件：`TextAnswer.artifacts` 在文本作答（顶层 raw `4/5/6/7/8/18`）与组合题文本子题可用；空 `artifacts` 与省略字段的 digest 等价。提交前重新获取作答页确认 `uploadEnc` 且题集未变（`src/packs/answer/submit.rs`）；上传 `POST /upload-ans/ueditorupload/attachment`，带 `uploadtype`、`source=1`、`enc2`、`t`、`uid` 五个 query 与 multipart `upfile` / `name` / `type` / `lastModifiedDate`、200 MiB、固定 Referer、单次不重试。上传成功后持久化上传记录，intent 仅在此之后写入；`--dry-run` 对平台只调用 `/work/validate`，不上传不提交（远程 CLI 仍校验并改写为 `blob:<sha>`，但不上传 blob 字节）。3xx 登录返回确定未写；`Accepted` 只有在回读确认后才转 `Submitted`，否则为 `Unknown`。quiz 每次附件上传成功写 checkpoint，重试复用 `objectid`，上传失败返回 `waiting(answer)` 且不判通过。真实上传、`Accepted` 后回读与嵌入 HTML 接受未验证。
- answer-set `artifacts[].path`：schema 只接受绝对路径或 `blob:<64hex>`（大小写不敏感，规范为小写；其他 scheme 为 `UnsupportedScheme`、相对路径为 `Relative`）；只有 `Local` 来源允许绝对路径，`Http` / `Agent` 来源拒绝文件系统路径；附件校验非空、≤200 MiB、sha256 匹配、blob 必填 `filename`、MIME / 扩展名（`crates/xxt-core/src/contract/v2/answer_set.rs`、`src/packs/shared/artifact.rs`、`src/kernel/artifact.rs`）。blob 经当前 profile CAS `verify` 解析：缺失 `ArtifactMissing` → `InputMissing`（422），损坏或摘要不符 → `ValidationFailed`（422）；错误与日志不回显服务器路径。
- 上传路径：remote CLI 对 `homework.submit` / `study.answer` / `study.start` 的 answer-set 在发送前校验、重读比对并改写 path 为 `blob:<sha>`；`homework.submit --yes`、`study.answer`、`study.start` 再经 `PUT /v1/blobs/{sha256}`（`act` scope、300 s、200 MiB，流式落临时文件后入当前 profile CAS）上传。`homework.submit --dry-run` 只改写声明、不上传 blob 字节；已是 `blob:` 只规范化不重传。Agent runner 经 port `put_blob` 上传本地附件后改写 path（本地 dispatcher 写当前 profile CAS，远程 HTTP dispatcher 走同一 PUT 路由），默认 port 不支持时返回 `Unsupported`。

### 3.9 本地登录 cookie 导入

- `src/chaoxing/cookies.rs` 只接受 Netscape `cookies.txt`，去 BOM、`#HttpOnly_`、域过滤、过期过滤，上限 1 MiB / 4096 数据行，拒绝目录与符号链接，校验 7 个制表符字段与控制字符；`src/cli/cookie_import.rs` 读取文件或 `-`（stdin），`resolve_target` 要求 `--profile` 或 `--phone`（两者互证）；`src/chaoxing/platform.rs` 探测 `i.chaoxing.com/base` 并核对 uid 后写入复用加密 cookie 存储，已有会话需 `--replace`，轮换写回使用 CAS 避免覆盖并发导入（`src/kernel/store/profiles.rs`）。`--server` 拒绝，不新增 Agent 命令。真实浏览器导出格式与真实账号导入未验证。

### 3.10 资产下载错误分级

- 文本与二进制资产响应统一分级（`src/chaoxing/assets.rs`）：401、登录跳转或登录页 → `Auth`（run 转 `waiting(auth)`，保留 checkpoint、清租约，无 `not_before`）；`is_antispider_response` 或 418 / antispider Location → `Captcha`（materialize run 绑定 run challenge 转 `waiting(captcha)`）；429 → `RateLimited`（`details.status` / `retry_after_s=60`，`next` 为 retry；未解析上游 `Retry-After` 头，固定 60 s 兜底）；5xx 只读 GET 首次 + 最多 2 次退避重试（500 ms / 1 s），耗尽后 `RateLimited`（60 s 兜底）→ `waiting(rate)`，`not_before` 至少 now+1 s；404 / 410 及其他未分级状态仍按单项失败写入 manifest（`status=failed`），run 完成。
- 二进制 CDN 403 带 `pan-yz.chaoxing.com` Referer 重试一次，202 等待 1500 ms 重试一次，重定向上限 6 跳；重试仍失败按单项失败。

## 4 本地 Agent 解题

- 触发：本机 `xxt agent run [--once]`；或本机 `xxt serve` 在 `[agent] enabled = true` 时以内嵌 runner 常驻；或 `xxt agent run --server ...` 走远程 HTTP。`xxt serve` 默认不拉起模型进程。
- 流程：`study pending` / `study claim` → 在 `TempRoot/agent/<profile_id>/<run>/<attempt-id>/` 建工作区（0700 / 0600）→ 写 `task.json`（`xxt.agent-task/v1`）、`question-set.json`、`answer.schema.json`、`prompt.md`、`assets/` → 调 driver → 读 `out/answers.json` 并按 schema 校验 → `study answer --claim-token` → 失败 `study claim --release`。
- 工作区边界：不写 `claim_token`、cookie、API key、`objectid`、签名 URL；`task.json` 只带 qid、资产 sha256、字节数、mime 与相对路径（`src/agent/workspace.rs:21`）；`out/answers.json` 上限 8 MiB（`src/agent/workspace.rs:23`）；工作区 RAII 在成功、失败或取消时删除，残留按 24 小时 TTL 清。工作区文件通过 `write_private_file` 覆写：同目录 `create_new` 临时文件（`0600` / Windows 仅当前用户 ACL）、写完 flush 后原子 rename。
- 子进程边界（`src/agent/driver.rs`）：固定非交互参数并在启动前探测 driver `--help` 所需旗标；env 清空后只透传基础变量与显式 `pass_env`，`XXT_*` / `CHAOXING_*` 被配置校验拒绝（`src/agent/driver.rs:463`）；子进程截止时间为租约到期前 30 秒（`src/agent/driver.rs:18`）；Unix 独立进程组 SIGTERM→SIGKILL，Windows Job Object 杀整棵树。driver 探测结果按指纹缓存（规范化路径、文件长度、mtime；`src/agent/driver.rs:41`）。
- runner 调度（`src/agent/runner.rs:40`）：`Submitted` 成功后立即重查队列，不等 `poll_interval`；失败与瞬时错误按 200 ms 起指数退避，上限 `max(poll_interval, 2s)`，成功后重置退避。每轮一条 `xxt.agent-pass/v1` NDJSON，仅含 `profile_id`、`run_id`、`outcome`、`error_code`；不含答案与令牌。
- 音频转写（`src/agent/transcribe.rs:1`）：`[agent] audio_mode` 默认 `transcribe`，`native` 当前对所有驱动在配置与启动预检拒绝（Pi 1.10.0 只有 text/image 输入），保留 Pi 驱动接缝。`[agent.transcribe].provider` 默认 `none`，可选 `http` 或 `command`：`http` 为 OpenAI 兼容 multipart `POST /audio/transcriptions`（`response_format=text`，字段 `url` / `model` / `language` / `timeout_ms` / `max_output_bytes`，`api_key_env` 与 `api_key_file` 至多一个（都不配置则不发 Authorization），非回环必须 HTTPS，不跟重定向，失败 / 超时 / 超限 / 空输出失败，密钥不写工作区、日志或错误）；`command` 为无 shell argv（必须含 `{audio}`，可选 `{workspace}`，stdout 为转写文本）。`provider = "none"` 时非音频题照常，音频题在调用 driver 前失败、释放 claim 且不写答案；转写文本只写当前 attempt 工作区 `transcripts/<sha256>.txt`（`0600`，随工作区清理）并写入 `task.json` 的 `assets[].transcript` 与 prompt，不进 CAS、DB、事件或 `agent-pass` 输出；`listening_auto = true` 且 `provider = "none"` 在 Agent 启动预检失败。HTTP 转写最多 3 路并发、按唯一 sha256 去重，整批受绝对 deadline 约束（`timeout_at`）；`command` 转写超时杀进程树（`src/agent/transcribe.rs:90`）。
- 提交状态机（`study answer`）：在单事务内校验 claim、answer-set 与限额，登记 `write_intents`、把 run 置回 `running` 并写 worker 租约，出网提交后回查平台 `isPassed`；答案字节不进入 checkpoint、`write_intents`、事件、错误或日志。答错回到 `waiting(answer)` 并递增自动尝试次数。
- 附件：Agent 提交的 answer-set 只接受 `blob:<sha256>`；runner 在提交前把本地附件校验、重读比对，经 dispatcher port `put_blob` 上传到当前 profile CAS 并改写 path（本地 dispatcher 写 CAS，远程 `RemoteHttpPort` 走 `PUT /v1/blobs/{sha256}`）；已是 blob 只规范化，错误不回显路径（`src/agent/port.rs`）。
- 人工与自动共用同一入口：`study answer` 不要求 claim token，但存在有效 claim 时必须匹配；含 `unsupported` / 未开启听力自动 / 次数耗尽的题目仍可由人提交。

## 5 CLI、HTTP 与错误契约

### 5.1 30 条 Agent 命令（来自 `xxt manifest`，`scope` 按 manifest 精确匹配）

| 命令 id | CLI | scope | effect | durable | pauses |
|---|---|---|---|---|---|
| `account.doctor` | `doctor` | read | read | 否 | |
| `account.login` | `login` | act | write | 否 | |
| `account.status` | `account status` | read | read | 否 | |
| `course.list` | `course list` | read | read | 否 | |
| `course.show` | `course show` | read | read | 否 | |
| `course.materials` | `course materials` | read | read | 否 | |
| `course.download` | `course download` | read | materialize | 是 | rate,captcha,window,auth |
| `homework.list` | `homework list` | read | read | 否 | |
| `homework.show` | `homework show` | read | read | 否 | |
| `homework.questions` | `homework questions` | read | read | 否 | |
| `homework.result` | `homework result <course> <n>` | read | read | 否 | |
| `homework.files` | `homework files` | read | materialize | 是 | rate,captcha,window,auth |
| `homework.submit` | `homework submit` | act | write | 是 | captcha |
| `study.start` | `study start` | act | write | 是 | answer,captcha,rate,window,manual,auth |
| `study.pending` | `study pending` | read | read | 否 | |
| `study.claim` | `study claim` | act | write | 是 | |
| `study.answer` | `study answer` | act | write | 是 | captcha,rate,auth |
| `study.files` | `study files` | read | materialize | 否 | |
| `study.pause` | `study pause` | act | write | 是 | manual |
| `run.status` | `run status` | read | read | 否 | |
| `run.resume` | `run resume` | act | write | 是 | answer,captcha,rate,window,manual,auth |
| `events.wait` | `events wait` | read | read | 否 | |
| `captcha.pending` | `captcha pending` | read | read | 否 | |
| `captcha.answer` | `captcha answer` | act | write | 否 | |
| `checkin.list` | `checkin list <course_id> <class_id>` | read | read | 否 | |
| `checkin.answer` | `checkin answer <course_id> <class_id> <active_id>` | act | write | 否 | |
| `checkin.location` | `checkin location [--latitude <lat> --longitude <lon> --address <addr>]` | act | write | 否 | |
| `manifest` | `manifest` | read | read | 否 | |
| `schema` | `schema <id>` | read | read | 否 | |
| `temp.clean` | `temp clean` | act | write | 否 | |

`requires_profile=false` 的命令：`account.doctor`、`account.login`、`captcha.pending`、`captcha.answer`、`manifest`、`schema`、`temp.clean`；其余必须解析出 profile。管理命令 `serve`、`key create/list/revoke`、`notify test`、`agent run` 与 `mcp` 以及隐藏 `__worker` 不在 manifest，HTTP `/v1/commands/{id}` 不提供。本机 `--profile` 接受数字 id、名称或手机号（`src/cli/input.rs:149`）；HTTP `X-XXT-Profile` 只接受数字 id 或名称（`src/serve/http.rs:582`）。本机 `login` 可为新手机号建 profile；HTTP 的 `account.login` 必须已解析 profile，`act` key 不能新建或接管手机号（`src/packs/account.rs:131`）。`login --cookie-file <PATH>|-` 仅本机执行（`--server` 拒绝），不新增命令 id。

### 5.2 HTTP API

默认监听 `127.0.0.1:7777`（`src/kernel/config.rs:90`）；非回环监听未显式 `--allow-insecure` 时启动失败；xxt 不内置 TLS，由本机反代终止。

| 方法与路径 | 鉴权 | 语义 |
|---|---|---|
| `GET /v1/manifest` | 任意 key | 按 key scope 过滤的 manifest |
| `GET /v1/schema/{id}` | 对应 scope | JSON Schema |
| `POST /v1/commands/{id}` | scope 匹配 | 与 CLI 同一 args / output / error；admin 命令 403 |
| `GET /v1/events?after=&run=&wait=&stream=` | read | 事件长轮询；`stream=1` 输出 NDJSON |
| `GET /v1/runs/{id}` | 任意 key | `job-status`；跨 profile 404 |
| `GET /v1/blobs/{sha256}` | 任意 key | 当前 profile 命名空间 CAS 字节；支持 Range |
| `PUT /v1/blobs/{sha256}` | act | 流式上传到临时文件，校验 sha256、大小（≤200 MiB）与 profile 后入当前 profile CAS，计入配额 |
| `GET /healthz`、`GET /readyz` | 无 | 存活 / 就绪（DB 健康同时探测） |
| `GET /metrics` | 回环或 admin key | Prometheus 文本；`--metrics off` 时 404 |

- key 形如 `xxt_<prefix>_<secret>`，库中存 SHA-256 与前缀，常量时间比较；吊销立即失效；认证刷新 `last_used_at`（`src/serve/keys.rs`）。每 key 令牌桶默认 120 req/min，超限 429 + `Retry-After`。
- 所有 `/v1` 响应带 `X-XXT-Request-Id`；请求 body 不写日志。
- 连接与请求上限：命令 body 1 MiB、读取总超时 15 s（`src/serve/http.rs:62`）；blob 上传总超时 300 s；同时 64 个连接，超出 503 + `Retry-After`（`src/serve/http.rs:58`）；请求头读取 10 s；停机排空连接 2 s。
- `POST /v1/commands/{id}` 在读请求 body 前用短生命周期只读连接完成 profile 解析与校验（`resolve_profile`，`src/serve/http/commands.rs:48`）；profile 错误立即返回并在后台排空 body，读 body 后才打开可写连接。`/readyz` 由轻量只读连接执行 `SELECT 1` 并核对 `user_version`（`check_db_health_readonly`，`src/serve/http.rs:378`）。
- 生命周期：启动自检（配置校验、`serve.lock` 单实例、数据目录、DB 可写探测、TempRoot 可写探测、主密钥加解密探测、可选内嵌 agent 预检）→ 拉起 HTTP / worker / outbox / GC / 可选 agent 角色；任一角色异常退出即置 `/readyz` 不可用并触发优雅停机；停机等待上限 8 秒（`src/serve/mod.rs:154`）。
- worker supervisor 200 ms 轮询到期 waiting 与 stale-running run，并发 `limits.workers`（默认 4）；跳过仍有开放 challenge 的 run，challenge 消费、失败或过期后重新入候选；`waiting(captcha)` 的 409 不自唤醒；GC 每 3600 秒一次。

### 5.3 错误信封、退出码与输出

- 失败输出 `xxt.error/v1`：`{schema_version, ok:false, error:{code, message, retryable, next?}}`，`next` 为 `{kind:"command"|"retry"|"fix", ...}`；`code` 是稳定字符串（33 个，`crates/xxt-core/src/contract/v2/error.rs:161`）；`PhoneOnly` / `LocationRequired` 归入 `InputInvalid`（HTTP 422）。
- HTTP 状态：400 用法 / 参数 / 缺 profile / 配置无效；401 鉴权；403 作用域 / profile；404 未知命令 / 资源；409 冲突 / 歧义 / claim / 租约 / 事件截断 / challenge / 等答案；422 校验 / 输入缺失 / 不支持 / blob 大小或摘要；429 限流 / 风控；502 解析漂移 / 写不确定 / 传输；500 内部 / 部分结果 / blob 损坏；503 中断（`crates/xxt-core/src/contract/v2/error.rs:280`）。
- 仅 `Transport`、`RateLimited`、`RiskControl` 标记 `retryable=true`；`WriteUnknown` 不重试（`crates/xxt-core/src/contract/v2/error.rs:313`）。
- answer-set 附件：`ArtifactMissing` → `InputMissing`（422），句法 / 摘要不符 / 损坏 → `ValidationFailed`（422）；错误信息不回显服务器路径（`src/packs/shared/artifact.rs`）。
- 退出码沿用 11 个非零数值（12 个非 Ok 类别，用法与输入同为 2；`crates/xxt-core/src/contract/v2/error.rs:142`）：1 传输 / 内部、2 用法 / 输入、3 鉴权、4 解析漂移、5 写不确定、6 目标歧义 / 冲突、7 部分结果、8 平台挑战、9 等外部答案、10 风控 / 限流、130 中断。

### 5.4 MCP stdio 服务（`xxt mcp`）

- 传输：stdin / stdout 每行一条 JSON-RPC 2.0，单行上限 8 MiB；stdout 只写协议响应，诊断与错误写 stderr。不是 HTTP 路由，管理命令不在 manifest，不暴露为工具。
- 工具：`tools/list` 来自本机 registry 或远程 `/v1/manifest`；工具名 `xxt_<命令 id 中 . 换 _>`，共 30 个；`description` 保留命令 id，`inputSchema` 为命令 args schema，`annotations` 带 `readOnlyHint` / `destructiveHint` / `idempotentHint`。
- 协议版本：支持 `2025-11-25`（最新，未知版本回退到此）、`2025-06-18`、`2025-03-26`、`2024-11-05`；方法含 `initialize`、`ping`、`tools/list`、`tools/call` 与空 notification。
- 运行模式：本机复用同一 dispatcher / Store / RuntimeServices；`--server` 复用 `RemoteClient`，`--key-file` 只与 `--server` 搭配；全局选项（`--profile`、`--data-dir`、`--config`、`--server`、`--key-file`）启动时生效，工具 `arguments` 只是命令参数。
- 并发与退出：在途 `tools/call` 上限 16，待调度顶层调用上限 256，超出返回 JSON-RPC `-32603`「服务繁忙：待处理的 tools/call 已达上限」；stdin EOF 后宽限 200 ms 再取消剩余任务；stdout 写失败中止并退出非零。
- 错误：未知工具返回 `-32602`；命令错误以 `tools/call` result 的 `isError: true` + `xxt.error/v1` JSON 文本返回，不回显密码、手机号等敏感参数。

## 6 配置与运行目标

| 节 | 字段与默认值 |
|---|---|
| `[server]` | `listen="127.0.0.1:7777"`、`data_dir` 可选 |
| `[limits]` | `workers=4`（1–64）、`api_rate_per_min=120`（1–60000） |
| `[solver]` | `chain=["agent"]`；`http.<name>`（`url`、`timeout_ms≤20000`、可选 `secret_file`/`secret_env`）；`command.<name>`（`argv`、`timeout_ms≤60000`、`max_output_bytes≤8MiB`） |
| `[notify]` | `max_attempts=8`（1–100）；`webhooks.<name>`（`url`、`secret_file` 或 `secret_env` 二选一、非空 `events`） |
| `[study]` | `listening_auto=false`；设为 `true` 且 `[agent.transcribe].provider=none` 时 Agent 启动预检失败 |
| `[study.video]` | `mode="fast"`（`fast` / `instant` / `standard`）；`speed_min=1.6`、`speed_max=2.0`（`1.0..=64.0`，`min<=max`）；`hop_min_secs=30`、`hop_max_secs=90`（`1..=90`）；`jitter_ms=2000`（`0..=3000`）；`auto_solve=true`；`instant_probe=false`（仅显式 `mode="instant"` 且为 `true` 才发 `isdrag=4` 探针，失败回退 `fast`） |
| `[agent]` | `enabled=false`、`driver=pi`、`profile=default`、`max_attempts=3`（1–10）、`claim_lease_s=600`（60–3600）、`pass_env=[]`、`audio_mode=transcribe`、`command.argv` |
| `[agent.transcribe]` | `provider=none`（`none` / `http` / `command`）；`http` 配 `url` / `model` / 可选 `language` / `timeout_ms=60000`（1–300000）/ `max_output_bytes=1048576`（1–8388608）/ `api_key_env` / `api_key_file` 至多一个（可都不配）；`command` 配 `argv`（须含 `{audio}`） |

`mcp`、签到与 `homework.result` 没有独立配置项；MCP 使用全局 CLI 选项与同一数据目录。配置加载拒绝未知字段（`#[serde(deny_unknown_fields)]`）并一次收集全部字段错误；`secret_file` 在 Unix 要求权限 `0600`（`src/kernel/config.rs:293`）。数据目录解析顺序：`--data-dir` > `XXT_HOME` > `[server].data_dir` > 平台默认（`src/kernel/config/locations.rs:44`）；配置文件路径：`--config` 否则 `<data_dir>/config.toml`，默认路径缺文件用默认配置，显式路径缺文件报错。数据目录只放 `xxt.db`、`master.key`、`config.toml`、`serve.lock`（`src/kernel/config.rs:85`）。

运行目标与边界：单节点 SQLite（WAL + 事务 + 租约）允许本机 CLI 与 serve 并存，serve 自身由 `serve.lock` 单实例；HTTP 默认只监听回环；body 日志脱敏；答案与验证码答案只在内存；不提供多租户或跨机共享临时目录。产品边界：手机端只做手机专属签到、位置选择与上传、向服务器派发刷课任务 / 查看状态 / 处理人工与验证码；手机不在本地执行刷课，刷课 worker 只在电脑或服务器运行。

## 7 实现状态与验证入口

真实账号验证、未验证项、配置样例与运维入口见 [implementation-status.md](implementation-status.md) 与 [../operations.md](../operations.md)。质量门禁与测试计数以该状态文档为准。

边界约束由 `tests/architecture_boundaries.rs` 固定：kernel 不依赖 packs / chaoxing / serve / control / cli / agent / mcp / services；packs 各包互不 import，shared 只依赖 kernel / proto / chaoxing 与 xxt-core；xxt-core 不访问文件系统与网络；全部源码模块带文件级文档；unsafe 仅允许出现在 4 个平台 FFI 白名单文件。

## 8 关键引用

- 设计契约：[ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)
- 配置样例：[../../deploy/xxt.toml.example](../../deploy/xxt.toml.example)
- 部署指南：[../../deploy/README.md](../../deploy/README.md)
- 运维速查：[../operations.md](../operations.md)
- 实现状态：[implementation-status.md](implementation-status.md)
- 历史决策：[decisions.md](decisions.md)、[roadmap-prd.md](roadmap-prd.md)、[m1-spike.md](m1-spike.md)、[implementation-plan.md](implementation-plan.md)

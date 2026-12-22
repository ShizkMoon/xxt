# xxt 架构（v2 实现结构）

- 日期：2026-12-22。状态：描述当前 v2 实现结构。设计契约见 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)；本文描述已落地的模块、接口、存储与边界，两者不一致处以源码为准并记录在 [implementation-status.md](implementation-status.md)。
- 取代 R3 的 `architecture.md`（Agent-first 单线 CLI）。R3 的旧模块已从 v2 路径移除；`src/proto` 保留为学习通协议层（端点常量、模型、解析器、会话与 transport，不持有业务状态或数据库）。

## 1 形态与模块

2 个 package（`Cargo.toml:2`）：纯库 `crates/xxt-core` 与运行时根 package `xxt`；1 个 bin `xxt`（`src/main.rs:14`）。

| 单元 | 路径 | 拥有 | 边界 |
|---|---|---|---|
| `xxt-core` | `crates/xxt-core/src/` | 契约类型、JSON Schema 派生、run / challenge 状态、错误码 / 退出码 / HTTP 映射、manifest 结构 | 无 tokio / reqwest / rusqlite / fs |
| `kernel` | `src/kernel/` | Store、Gate / Permit、runs、challenge、Solver 链、CAS、TempRoot、events / outbox、config、secrets、registry / dispatcher | 不依赖 packs / chaoxing / serve |
| `proto` | `src/proto/` | 学习通端点常量、页面模型、解析器、登录加密与会话传输类型、采集 fixture 索引 | 不依赖 kernel / packs / serve，不读文件系统 |
| `chaoxing` | `src/chaoxing/` | 在 `proto` 之上实现 `Platform`（会话池 + 加密 cookie + 验证码校验）、GateTransport、任务卡与资产下载 | 不写库、不拼 CLI 输出、不调通知 |
| `packs` | `src/packs/` | account / library / answer / study / captcha / checkin / control 七个包的命令与推进逻辑 | 只经 `Context` 读写；互不 import |
| `agent` | `src/agent/` | `xxt agent run` runner、端口、工作区、Pi / Codex / command driver | 不直连平台、不写库、不 import packs 内部 |
| `serve` | `src/serve/` | HTTP 路由与连接管理、鉴权与限流、worker supervisor、GC、锁、远程客户端库 | 复用同一 dispatcher，无第二套命令实现 |
| `mcp` | `src/mcp/` | MCP stdio 服务端：一行一条 JSON-RPC 2.0、`tools/list` / `tools/call`、本机 / 远程命令面、并发与队列上限 | 复用 Dispatcher / RemoteClient，无第二套命令实现；不新增 HTTP 路由 |
| `cli` | `src/cli/` | clap 参数树、30 条 id / args 映射、本机 / 远程分发、管理面（含 `mcp`）、唯一 stdout 出口 | 业务判断在 packs / kernel |

请求路径只有一条：

- **本机 CLI**：`Cli` 解析（`src/cli/mod.rs:39`）→ `execute::run` 映射为命令 id + JSON args（`src/cli/execute.rs:9`）→ `local::invoke` 打开 `Locations`、Store、解析 profile、构造 `Registry::builtin_with(packs::commands())` 与 `Dispatcher`（`src/cli/local.rs:29`、`src/cli/local.rs:58`）→ `Dispatcher::invoke`。
- **HTTP**：`serve/http.rs` 校验 Bearer key、限流、profile 与 scope（`src/serve/http.rs:387`、`src/serve/http.rs:648`）→ 同一 `Dispatcher::invoke`，参数先按派生 JSON Schema 校验（`src/kernel/dispatcher.rs:157`）。
- **远程 CLI**：`--server` 时先取 `/v1/manifest` 判断命令是否对当前 key 可见，再走专用 GET 或 `POST /v1/commands/{id}`（`src/cli/remote.rs:18`、`src/cli/remote.rs:121`）；`xxt.asset-manifest/v1` 的 blob 下载到调用端 TempRoot 并本地化 `path`。
- **MCP stdio**：`xxt mcp`（可选 `--server` 远程）从 stdin 每行读一条 JSON-RPC 2.0 请求，`tools/list` 来自本机 registry 或远程 `/v1/manifest`，`tools/call` 映射到同一 dispatcher / `RemoteClient`；stdout 只写协议响应，诊断走 stderr。
- **`--detach` 后台推进**：本机 CLI 与本地 MCP 共用 `local::invoke_with_services`（`src/cli/local.rs:100`）。`study.start` / `course.download` / `homework.files` 且 `detach=true` 成功返回非终态 `xxt.job-status/v1` 时，`detached_worker_target`（`src/packs/control/worker.rs:294`）仅对 `running` 或 `waiting(captcha|rate|window)` 返回 run id，再由 `spawn_detached_worker` 以同 bin 拉起 `__worker <run-id>`（`src/packs/control/worker.rs:240`）；`waiting(answer|manual|auth)` 与终态不拉起。显式 `--data-dir` / `--config` 作为全局参数放在 `__worker` 前；子进程 stdin / stdout / stderr 为 null，后台线程回收；spawn 失败返回 `Internal`，非法 run id 拒绝。真实账号 `study start --detach` 已验证：返回 `xxt.job-status/v1` `state=running`，无需手动 `__worker`，`tasklist` 出现新 `xxt.exe` 子进程、租约 `worker:*` 写入；自动通过 11 个 document 任务点（进度 0/20→11/20）；暂停后 worker ≤5 秒退出、无遗留进程。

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

- `Gate::reserve`（`src/kernel/gate.rs:269`）在事务里判断退避、推游标并返回 `Permit`（`src/kernel/gate.rs:551`）：字段私有、不可 `Clone`，只能由 Gate 产生；名额立即消费，失败不退。`GateTransport` 是平台出网的唯一入口（`src/chaoxing/transport.rs:1`）。
- 退避按 `(profile_id, scope)` 跨 class 生效；`Wait` 与 `Backoff` 不睡眠，由调用方映射 `not_before`、429 + `Retry-After` 或错误 `next`。

### 3.2 runs、租约与 checkpoint

- worker 租约 15 秒，心跳每 5 秒（`src/kernel/runs.rs:34`、`src/kernel/runs.rs:36`）；`runs_active` 保证同一 `(profile, kind, input_digest)` 只有一个活跃 run，重复启动返回已有 run（`src/kernel/runs.rs:564`）。
- `waiting(answer)` 的自动认领租约复用 `runs.lease_owner`（前缀 `claim:`）与 `lease_until`，不新增表或列；`--lease` 60–3600 秒，默认 600（`src/packs/study/commands.rs:333`）。有效 claim 必须匹配 token，否则 `ClaimExpired` / `ClaimHeld` / `RunBusy`（409）。
- `failed` 唯一可 `run resume` 的情形是 `failed(WriteUnknown)`：只读回查平台，不重发旧写；`waiting(window/rate/manual/auth)`、到点的 `waiting(captcha)` 与过期租约的 `running` 可续跑。
- worker 推进 `running` run 前先 `acquire_worker_lease`；同一 owner 的有效租约沿用，若认领窗口内 run 已被其他 worker 置为 `waiting` 并清租约，则归还本次租约并重新观察，绝不把 `waiting` 的旧 checkpoint 当 `running` 推进（`src/packs/study/worker.rs:219`）。discovery 翻页、media 状态与上报、quiz 读页 / 提交 / 回查均通过 `LeaseHeartbeat`（独立 Store 连接，按 worker 租约间隔续租）在等待期间续租，心跳失败即取消等待并返回错误。
- study quiz 策略（`src/packs/study/state.rs:395`）：题集含 `unsupported` 题型时 `blocked_reason=unsupported`；含音频且 `[study] listening_auto=false` 时 `listening_auto_disabled`；自动尝试达到上限（首次认领写死 `auto_attempts_limit`）时 `exhausted`。`study pending` 仍返回题目集与原因；`question.unsupported` / `study.claim_exhausted` 每任务点发一次。
- 启用的原码集合为 `{0,1,2,3,4,6,19}`（`crates/xxt-core/src/contract/v2/question_set.rs:24`）：0 单选、1 多选、2 填空、3 判断、4 简答（`text(short)`）、6 论述（`text(long)`）、19 组合（听力父子题，`composite`）。19 仅当 children raw 0/1/3 且非空、子题 qid 唯一非空、无嵌套时启用；children 2/4、未知、空或重复一律整题 fail-closed 为 `unsupported`。其余已知码（10/11/13/14/15/16/17/20/21/22/24/26 等）与表外未知码全部 fail-closed 为 `unsupported`，不猜测响应形态。答案契约 `CompositeAnswer`（`crates/xxt-core/src/contract/v2/answer_set.rs:361`），提交按页面子题顺序编码为原生 JSON 字符串（0 为提交值字符串，1 为排序后拼接字符串，3 为 bool，`src/packs/answer/mod.rs:436`）。生产解析器 `src/chaoxing/dowork.rs:399` 与 proto 解析器 `src/proto/parse/dowork.rs:159` 题型语义统一：隐藏 `answertype` 键存在但值为空 / 仅空白时优先返回空串，即使存在 `reading_answer` 子题也经库路径映射 `RAW_ANSWER_TYPE_MISSING=-1`（未知 / `unsupported`）；只有隐藏键完全缺失且存在 `reading_answer` 子题才推断 raw `19`；键缺失且无子题 → `ParseDrift`；非空值直接取该值。测试：`tests/answer_types.rs` 覆盖移除隐藏域的 `synthetic-dowork-listening.html` 推断 raw 19，以及双解析器键存在但空且带 `reading_answer` 子题时仍返回空串、经 `build_question_set` 映射 `-1` / `unsupported`。
- 章节完成状态由 `parse_chapter_entries` 只从页面明确标记判定（`src/proto/parse/chapters.rs:36`）：`icon_yiwanc` 或文本精确为 `0` 的 `span.catalog_points_yi` 记 `Completed`；其余 `catalog_points_yi`（数字 1 以上或未知文本）与「暂未开放 / 待完成 / 未完成 / 待学 / 未开始」记 `Unfinished`，同一条目完成与未完成并存时未完成优先；缺少标记、一个条目含多个 knowledgeid 或合并冲突记 `Unknown`。worker 只跳过 `Completed` 且无未完成的章节，其余保持全量扫描（fail-closed）。真实只读验证见 §7。
- discovery 任务卡固定全量扫描 `num = 0..=6` 共 7 页（`src/proto/endpoints.rs:281`、`src/chaoxing/study.rs:309`），按 `dedupe_key` 去重，翻页等待期间每 5 秒写租约心跳；达到 256 张后继续扫描剩余页检测新唯一卡，超过 `MAX_KNOWLEDGE_CARDS=256` 返回 `Conflict`（details 含 `knowledge_id` / `limit` / `page`），重复卡跳过，不提前结束翻页、不静默截断（此前 dev 实测在空页 / 无新卡时早停可到 67.93 秒，该策略已取消，不再作为默认保证；正确性优先）。响应「章节未开放」报 `ParseDrift`（`src/proto/parse/cards.rs:10`），协议错误 / 心跳失败 / 取消立即 fail-closed。
- 视频任务点 `[study.video]` 默认 `mode="fast"`、`speed_min=1.6`、`speed_max=2.0`、`hop_min_secs=30`、`hop_max_secs=90`、`jitter_ms=2000`、`auto_solve=true`、`instant_probe=false`；范围 `speed 1.0..=64.0`、`hop 1..=90`、`jitter 0..=3000` 且 `min <= max`。只有显式 `mode="instant"` 且 `instant_probe=true` 才发一次 `isdrag=4` 全时长探针；探针前持久化 `instant_probed`，失败回退 `fast` 并重置进度基线。`instant_probe=false` 直接走 `fast`；instant 上报间隔 500–2000 ms。`fast` 按 30–90 秒 hop 与 1.6–2.0x 倍速推进，`auto_solve=true` 仅在 Solver 链可自动解时自动处理 403/9010 挑战。
- 媒体 403/9010 严格恢复（`src/packs/study/worker.rs:720`、`src/packs/study/state.rs:34`）：最多 `MAX_TASK_RECOVERIES=2` 次；403/9010 时保存 `rejected_observation` 摘要（`dtoken|duration|status|local playing`），暂停到 challenge 并交 `captcha answer`（链可自动解且 `auto_solve=true` 时才自动解）；解后重试先重新读取媒体状态获取新 `dtoken`，摘要未变则计数递增并暂停 `Rate`（`not_before=now+60s`），摘要变化才继续，不重放旧上报载荷。401 跳登录归 `Auth`，429/5xx 记 `Rate` +60 秒，其他非 200 归 `Transport`；200 由 `parse_report` 判定，`ParseDrift` 原样传播，只有 `isPassed` 才算完成。
- quiz 缺 `jtoken` 或提交后回查时，`TaskPoint.card_page` 记录卡片来源页（旧 checkpoint 无该字段时为 `None`）：有页号先请求目标页 `num <= 6` 并按 `card_matches` 匹配，未命中再回退整章 `knowledge_cards_with_heartbeat`，旧 checkpoint 直接整章扫描；读取错误原样传播（`src/packs/study/worker.rs:592`）。确认通过时 `commit_pass` 在同一个 `BEGIN IMMEDIATE` 事务中完成 intent `Confirmed` + checkpoint 推进 + 清 `waiting/not_before/lease` + run `Running`（有后续任务点，清租约待重新认领）或 `Done` + result（全部通过）+ `RunDone` 事件（提交后 `notify_event_written`）；`finish_after_submit` 确认分支不再独立 `runs.complete` / `continue_running`，也不再确认后 `fail_prepared`；事务失败后 `recover_commit_pass_unknown` 在独立 best-effort 事务把 intent（仅 `Intent` / `Unknown`）置 `Unknown`（`response_ref=commit:unknown`）、保留当前 quiz、phase 置 `QuizCaptcha`、run 保持 `Running` 且清租约，不置 `failed`；恢复写失败则保持 `Intent` + `QuizSubmit` checkpoint 并返回原错误。只读对账接受 `QuizSubmit` 与 `QuizCaptcha`，租约过期后 `run resume` / `__worker` 回查任务卡：确认通过则 `Confirmed` 并推进 checkpoint / `Running` 或 `Done`，明确未通过则 `Failed` + `waiting(answer, cause=reconciled)`，无法判读保持未知等待，全程无第二次平台 POST。`reconcile_running_unknown_quiz` / `resume_study_run` / worker waiting(captcha) 对账确认 `Running` 后直接继续执行，避免第二次 resume（worker waiting(captcha) 同轮推进下一题有直接测试）。`study.files` 同一次调用中相同 `objectid` 复用已物化资产；连续 `Passed` 任务点合并为一次 checkpoint 持久化。

### 3.3 challenge 与 Solver

- `Challenges`（`src/kernel/challenge.rs`）管理 `pending → solving → consumed`（失败 `failed`、到期 `expired`）；认领是条件 UPDATE，30 秒尝试租约，并发只有一个成功；默认错答上限 3。成功 / 失败 / 过期清空 `context_enc`。
- `purpose=login` 的续跑上下文在入库前用主密钥 AES-256-GCM 加密，AAD 绑定 `challenge id + purpose`；`platform` challenge 不接受登录上下文（`src/kernel/challenge.rs:245`、`src/kernel/challenge.rs:519`）。
- Solver 链（`src/kernel/solver.rs`）按 `solver.chain` 顺序尝试：`agent` 不自动解，交回 Agent / 人；`http:<name>` POST `xxt.solver-request/v1`、读 `xxt.solver-answer/v1`，资产 base64 内联总量 ≤ 1 MiB（`src/kernel/solver.rs:36`），非回环必须 HTTPS，超时 ≤ 20 s，不跟随重定向；`command:<name>` 无 shell，stdin/stdout JSON，超时 ≤ 60 s，输出 ≤ 8 MiB。`builtin:<name>` 在配置校验阶段即拒绝。答案只在内存经过，不写库或日志。
- 通用 antispider / 9010 图形挑战（协议来自公开参考实现，未在现网实测）：study 写路径遇 9010 / antispider 时规划绑定 run 的 platform challenge（scope `study.antispider:<run_id>:<task_point_key>`，TTL 300 秒，同一 run 至多一条开放 challenge 并复用已有）；取图 `GET <host>/processVerifyPng.ac?t=<epoch_ms>` 主 / 备 host 为 `https://mooc1.chaoxing.com` 与 `https://mooc1-api.chaoxing.com`，带固定 Referer，仅 HTTP 200、非空、≤2 MiB 且 PNG 签名匹配才入 CAS 以 `role=image` 返回；3xx 不跟随，401 归 `Auth`，5xx 或非 Auth / Risk 传输错误回退备用 host，其他状态直接失败（`src/chaoxing/platform.rs:849`、`src/proto/endpoints.rs:370`）。交码走 `/html/processVerify.ac` 主 POST / 备 GET 端点（错误注册表 id `antispider/html/processVerify` / `antispider/html/processVerify-get`）：302 仅在未指向登录页或风控页时记 `Accepted`（跳登录归 `Auth` 且不计 attempts，跳 antispider 归 `Captcha`）；202 记 `Rejected` 并 `attempts+1`（未达上限回 `pending`，达上限 `failed`）；404 / 405 / 5xx 才回退备用端点，传输错误 / `Auth` / `Risk` 直接返回，不重发同一 ucode；其他状态 fail-closed 为 `Captcha`。challenge 加密 context 为 `{"verifier":"antispider"}`（`src/kernel/challenge.rs:116`、`src/chaoxing/platform.rs:770`）。
- 8 条纯读命令（`course.list/show/materials`、`homework.list/show/questions/result`、`checkin.list`）遇读路径 antispider `Captcha` 时，由 `src/kernel/read_challenge.rs` 创建 profile 级、无 run 的 platform challenge：scope 固定 `read.antispider:<command_id>`，TTL 300 秒，`pending` 开放行按 profile+scope 去重，不含 URL query；`solving` 行不直接返回，取图 / CAS / 建行失败回退原始 `Captcha` 错误。命令输出为 untagged `ReadOutput<T>`（`Data(T)` 或 `Challenge(ChallengeResponse)`），不写 `challenge.pending` 事件，`next` 指向 `captcha answer`，解后由调用方重跑原读命令；读路径内嵌 Solver 链自动解尚未实现（`crates/xxt-core/src/contract/v2/challenge.rs:125`）。
- 作业图形验证码 `work/verify/code` 沿用既有校验路径；登录二次校验（短信 / 图形续跑）明确返回 `Unsupported`（`src/chaoxing/platform.rs:134`）。

### 3.4 CAS、TempRoot 与主密钥

- **TempRoot**：根固定 `std::env::temp_dir()/xxt`，不读应用级覆盖（`src/kernel/temp.rs:18`）；子目录 `assets/<scope>/`（`scope` 为 profile id 或首登 `_login`）、`staging/<profile>/`、`agent/<profile>/<run>/<attempt>/`；Agent 残留固定 24 小时 TTL（`src/kernel/temp.rs:24`）。Unix 目录 `0700`、文件 `0600`。
- **CAS**（`src/kernel/cas.rs`）：`assets/<scope>/<sha256>.<ext>`；边读边算 sha256、嗅探前 512 字节 mime；先落 `staging` 再原子 rename；同内容复用；读前复算 sha256，损坏报 `BlobCorrupt`。单文件 200 MiB（`src/kernel/cas.rs:23`），每 scope 配额 2 GiB（`src/kernel/cas.rs:25`），写前检查配额。
- **主密钥**（`src/kernel/secrets.rs:23`）：`master.key` 32 字节，首次使用原子生成（临时文件 `0600` + hard link），权限过宽或长度不符显式报错；密文格式 `[version=1][nonce=12][ciphertext||tag]`，AES-256-GCM，每次随机 nonce，AAD 绑定行上下文。cookie 加密的 AAD 为 `xxt.profile.cookies/v1/<phone>`（`src/chaoxing/platform.rs:42`）。
- `temp clean` / GC 保护集：未消费未到期 challenge 引用的 blob、非终态 run checkpoint 引用的 blob、活跃 `write_intents` 引用的 blob、有效 `study claim` 引用的 blob 与工作区；`--older-than` 支持 `h` / `d` / `w`，默认 7 天（`src/packs/control/temp_clean.rs:34`）。

### 3.5 events、outbox 与 Webhook

- 10 种事件：`run.waiting`、`run.done`、`run.failed`、`run.dead`、`run.cancelled`、`challenge.pending`、`challenge.expired`、`session.expired`、`question.unsupported`、`study.claim_exhausted`（`crates/xxt-core/src/contract/v2/events.rs:16`）。
- `events wait`：`--after` 回放并按游标续等；省略 `--after` 带 `--run` 时回放该 run 保留窗口；都无则从当前时刻等新事件；默认 30 秒，最大 60 秒；每页最多 100 条，保留窗口 7 天或 10000 行（`src/packs/control/events_wait.rs:33`）。游标过旧返回 `EventsTruncated` 与 `details.latest_cursor`。
- Outbox dispatcher 每 200 ms 兜底轮询，事件写入事务提交后经同进程通知立即唤醒，单次认领一条；租约 30 秒，单次请求超时 10 秒、不跟重定向；失败约 1 秒起指数退避、上限 1 小时、带抖动，次数 `notify.max_attempts`（默认 8，范围 1–100）；耗尽记 `dead` 并保存脱敏限长 `last_error`（`src/kernel/notify.rs:26`–`32`）。
- `events wait` 同进程事件提交后即时唤醒，未收到通知时每 100 ms 兜底回查；跨进程事件在 200 ms 内可见，不依赖外部通知（`src/kernel/events.rs:10`、`src/kernel/notify.rs:37`）。
- Webhook 请求头：`X-XXT-Event`、`X-XXT-Delivery`、`X-XXT-Timestamp`、`X-XXT-Signature: v1=<hex HMAC-SHA256(secret, "<timestamp>.<delivery_id>.<raw_body>")>`（`src/kernel/notify.rs:64`、`src/kernel/notify.rs:204`）。body 为 `xxt.webhook/v1`；secret 为 `secret_file` 原始字节（保留末尾换行）或 `secret_env` UTF-8 字节。
- `xxt notify test [<channel>]` 直接投递一条测试事件一次，不写 `events` / `outbox`；未投递退出码 1（`src/kernel/notify.rs:452`）。

### 3.6 文档、阅读与签到

- `document` / `reading` 任务点由 worker 单发完成上报 `ananas/job/document`、`ananas/job/readv2`（`src/packs/study/worker.rs:520`、`src/proto/endpoints.rs:278`），不重放；响应由 `parse_job_response` 严格分类（`src/proto/parse/cards.rs:78`）：仅 `status` / `success` / `isPassed` 为真或 `code` 为成功码（数字 0 / 200 或字符串 `0` / `200` / `success` / `ok`）才记通过；`error` 非空或任一成功标志为假按平台拒绝；空响应、非 JSON 对象、无可判定真假的值或缺少显式正向标志（包括仅 `msg` / `message`）报 `ParseDrift`。
- 签到只有三类服务端动作：`checkin.list` 实时拉取 `activelist` 不缓存，只保留签到类且 `status` 活跃的活动（`src/proto/parse/checkin.rs:111`）；`checkin.answer` 重新拉列表校验 `active_id`，只允许（a）`otherId=0` 且签到信息严格确认 `ifphoto=0`（存在 `ifNeedVCode` / `openCheckFaceFlag` / `ifopenAddress` 时也须为 0）的直接点击签到，（b）`otherId=4` 使用当前 profile 已保存位置的定位签到；`otherId` 2 / 3 / 5 / 未知、`ifphoto=1` 或无法确认、人脸 / 拍照 / 二维码 / 手势 / 密码一律返回 `PhoneOnly` 不提交；定位未保存返回 `LocationRequired`。
- 签到写请求单发不重放，超时或 5xx 为 `WriteUnknown`；`PhoneOnly` / `LocationRequired` 归入 `InputInvalid`（HTTP 422）。位置由 `checkin.location` 按 profile 保存或读取，经纬度范围校验、地址 ≤200 字符非空且不含控制字符；位置不回显到事件、日志或错误，随 profile 级联删除。

### 3.7 homework.result（只读结果页）

- `homework.result` 只读，不写库，契约 `xxt.homework-result/v1`（`crates/xxt-core/src/contract/v2/library.rs:159`）：顶层字段 `schema_version`、`course`、`index`、`status`、`title`、`declared_count`、`full_score`、`window`、`score`、`sections`（`title`、`count`、`full_score`）、`questions`（`number`、`qid`、`kind`、`stem`、`options`（`key`、`label`、`text`）、`my_answer`、`correct_answer`、`score`）。
- 满分与得分为规范化十进制字符串（如 `"100"`、`"87.5"`），不截断小数；多空答案以 `\n` 分隔并保留空位，无答案为 `null`。
- 作业未提交返回 `Conflict`（`作业 N 尚未提交，不能查看批阅结果`）；待批阅页或旧版只读查看页（evalview / biz2）不提供评分标记时返回 `Conflict`（`作业 N 尚未批阅或页面不提供批阅结果（旧版查看页）`）。
- `homework.list` 同一次列表内重复作业 URL 的待办 deadline 只查一次并缓存结果（含失败后的 `None`），不重复请求（`src/packs/library/homework.rs:230`）。

## 4 本地 Agent 解题

- 触发：本机 `xxt agent run [--once]`；或本机 `xxt serve` 在 `[agent] enabled = true` 时以内嵌 runner 常驻；或 `xxt agent run --server ...` 走远程 HTTP。`xxt serve` 默认不拉起模型进程。
- 流程：`study pending` / `study claim` → 在 `TempRoot/agent/<profile_id>/<run>/<attempt-id>/` 建工作区（0700 / 0600）→ 写 `task.json`（`xxt.agent-task/v1`）、`question-set.json`、`answer.schema.json`、`prompt.md`、`assets/` → 调 driver → 读 `out/answers.json` 并按 schema 校验 → `study answer --claim-token` → 失败 `study claim --release`。
- 工作区边界：不写 `claim_token`、cookie、API key、`objectid`、签名 URL；`task.json` 只带 qid、资产 sha256、字节数、mime 与相对路径（`src/agent/workspace.rs:21`）；`out/answers.json` 上限 8 MiB（`src/agent/workspace.rs:23`）；工作区 RAII 在成功、失败或取消时删除，残留按 24 小时 TTL 清。工作区文件通过 `write_private_file` 覆写：同目录 `create_new` 临时文件（`0600` / Windows 仅当前用户 ACL）、写完 flush 后原子 rename，失败清理临时文件，旧文件在全量写入完成前保持完整。
- 子进程边界（`src/agent/driver.rs`）：固定非交互参数并在启动前探测 driver `--help` 所需旗标；env 清空后只透传基础变量与显式 `pass_env`，`XXT_*` / `CHAOXING_*` 被配置校验拒绝（`src/agent/driver.rs:463`）；子进程截止时间为租约到期前 30 秒（`src/agent/driver.rs:18`）；Unix 独立进程组 SIGTERM→SIGKILL，Windows Job Object 杀整棵树。driver 探测结果按指纹缓存（规范化路径、文件长度、mtime；`src/agent/driver.rs:41`），每轮仅比较元数据；条件不满足或 `DriverFailed` / `DriverUnavailable` 时清缓存并重新探测。
- runner 调度（`src/agent/runner.rs:40`）：`Submitted` 成功后立即重查队列，不等 `poll_interval`；失败与瞬时错误按 200 ms 起指数退避，上限 `max(poll_interval, 2s)`，成功后重置退避。
- 输出：每轮一条 `xxt.agent-pass/v1` NDJSON，仅含 `profile_id`、`run_id`、`outcome`、`error_code`；不含答案与令牌。
- 音频转写（`src/agent/transcribe.rs:1`）：`[agent] audio_mode` 默认 `transcribe`，`native` 当前对所有驱动在配置与启动预检拒绝（Pi 1.10.0 只有 text/image 输入，`src/kernel/config.rs:78`、`src/kernel/config.rs:589`），保留 Pi 驱动接缝。`[agent.transcribe].provider` 默认 `none`，可选 `http` 或 `command`：`http` 为 OpenAI 兼容 multipart `POST /audio/transcriptions`（`response_format=text`，字段 `url` / `model` / `language` / `timeout_ms` / `max_output_bytes`，`api_key_env` 与 `api_key_file` 二选一，非回环必须 HTTPS，不跟重定向，失败 / 超时 / 超限 / 空输出失败，密钥不写工作区、日志或错误）；`command` 为无 shell argv（必须含 `{audio}`，可选 `{workspace}`，stdout 为转写文本）。`provider = "none"` 时非音频题照常，音频题在调用 driver 前失败、释放 claim 且不写答案；转写文本只写当前 attempt 工作区 `transcripts/<sha256>.txt`（`0600`，随工作区清理）并写入 `task.json` 的 `assets[].transcript` 与 prompt，不进 CAS、DB、事件或 `agent-pass` 输出；`listening_auto = true` 且 `provider = "none"` 在 Agent 启动预检失败。HTTP 转写最多 3 路并发、按唯一 sha256 去重，整批受绝对 deadline 约束（`timeout_at`），每个并发槽用剩余 deadline 计算超时；`command` 转写超时杀进程树（`src/agent/transcribe.rs:90`）。
- 提交状态机（`study answer`）：在单事务内校验 claim、answer-set 与限额，登记 `write_intents`、把 run 置回 `running` 并写 worker 租约，出网提交后回查平台 `isPassed`；答案字节不进入 checkpoint、`write_intents`、事件、错误或日志。答错回到 `waiting(answer)` 并递增自动尝试次数。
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

`requires_profile=false` 的命令：`account.doctor`、`account.login`、`captcha.pending`、`captcha.answer`、`manifest`、`schema`、`temp.clean`；其余必须解析出 profile。管理命令 `serve`、`key create/list/revoke`、`notify test`、`agent run` 与 `mcp` 以及隐藏 `__worker` 不在 manifest，HTTP `/v1/commands/{id}` 不提供。本机管理面示例见 README 与 [../operations.md](../operations.md)。本机 `--profile` 接受数字 id、名称或手机号（`src/cli/input.rs:149`）；HTTP `X-XXT-Profile` 只接受数字 id 或名称（`src/serve/http.rs:583`）。本机 `login` 可为新手机号建 profile；HTTP 的 `account.login` 必须已解析 profile，`act` key 不能新建或接管手机号（`src/packs/account.rs:131`）。

### 5.2 HTTP API

默认监听 `127.0.0.1:7777`（`src/kernel/config.rs:37`）；非回环监听未显式 `--allow-insecure` 时启动失败；xxt 不内置 TLS，由本机反代终止。

| 方法与路径 | 鉴权 | 语义 |
|---|---|---|
| `GET /v1/manifest` | 任意 key | 按 key scope 过滤的 manifest |
| `GET /v1/schema/{id}` | 对应 scope | JSON Schema |
| `POST /v1/commands/{id}` | scope 匹配 | 与 CLI 同一 args / output / error；admin 命令 403 |
| `GET /v1/events?after=&run=&wait=&stream=` | read | 事件长轮询；`stream=1` 输出 NDJSON |
| `GET /v1/runs/{id}` | 任意 key | `job-status`；跨 profile 404 |
| `GET /v1/blobs/{sha256}` | 任意 key | 当前 profile 命名空间 CAS 字节；支持 Range |
| `PUT /v1/blobs/{sha256}` | act | 流式上传到临时文件，校验 sha256 与大小后入 CAS，计入配额 |
| `GET /healthz`、`GET /readyz` | 无 | 存活 / 就绪（DB 健康同时探测） |
| `GET /metrics` | 回环或 admin key | Prometheus 文本；`--metrics off` 时 404 |

- key 形如 `xxt_<prefix>_<secret>`，库中存 SHA-256 与前缀，常量时间比较；吊销立即失效；认证刷新 `last_used_at`（`src/serve/keys.rs`）。每 key 令牌桶默认 120 req/min，超限 429 + `Retry-After`。
- 所有 `/v1` 响应带 `X-XXT-Request-Id`；请求 body 不写日志。
- 连接与请求上限：命令 body 1 MiB、读取总超时 15 s（`src/serve/http.rs:45`）；blob 上传总超时 300 s；同时 64 个连接，超出 503 + `Retry-After`（`src/serve/http.rs:51`）；请求头读取 10 s；停机排空连接 2 s。
- `POST /v1/commands/{id}` 在读请求 body 前用短生命周期只读连接完成 profile 解析与校验（`resolve_profile_readonly`，`src/serve/http.rs:686`）；profile 错误立即返回并在后台排空 body，读 body 后才打开可写连接。`/readyz` 由轻量只读连接执行 `SELECT 1` 并核对 `user_version`（`check_db_health_readonly`，`src/serve/http.rs:379`）。
- 生命周期：启动自检（配置校验、`serve.lock` 单实例、数据目录、DB 可写探测、TempRoot 可写探测、主密钥加解密探测、可选内嵌 agent 预检）→ 拉起 HTTP / worker / outbox / GC / 可选 agent 角色；任一角色异常退出即置 `/readyz` 不可用并触发优雅停机；停机等待上限 8 秒（`src/serve/mod.rs:154`）。
- worker supervisor 200 ms 轮询到期 run，并发 `limits.workers`（默认 4）；GC 每 3600 秒一次。

### 5.3 错误信封、退出码与输出

- 失败输出 `xxt.error/v1`：`{schema_version, ok:false, error:{code, message, retryable, next?}}`，`next` 为 `{kind:"command"|"retry"|"fix", ...}`；`code` 是稳定字符串（33 个，`crates/xxt-core/src/contract/v2/error.rs:161`）；`PhoneOnly` / `LocationRequired` 归入 `InputInvalid`（HTTP 422）。
- HTTP 状态：400 用法 / 参数 / 缺 profile / 配置无效；401 鉴权；403 作用域 / profile；404 未知命令 / 资源；409 冲突 / 歧义 / claim / 租约 / 事件截断 / challenge / 等答案；422 校验 / 输入缺失 / 不支持 / blob 大小或摘要；429 限流 / 风控；502 解析漂移 / 写不确定 / 传输；500 内部 / 部分结果 / blob 损坏；503 中断（`crates/xxt-core/src/contract/v2/error.rs:215`）。
- 仅 `Transport`、`RateLimited`、`RiskControl` 标记 `retryable=true`；`WriteUnknown` 不重试（`crates/xxt-core/src/contract/v2/error.rs:246`）。
- 退出码沿用 12 个非零码（`crates/xxt-core/src/contract/v2/error.rs:83`）：1 传输 / 内部、2 用法 / 输入、3 鉴权、4 解析漂移、5 写不确定、6 目标歧义 / 冲突、7 部分结果、8 平台挑战、9 等外部答案、10 风控 / 限流、130 中断。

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
| `[agent.transcribe]` | `provider=none`（`none` / `http` / `command`）；`http` 配 `url` / `model` / 可选 `language` / `timeout_ms=60000`（1–300000）/ `max_output_bytes=1048576`（1–8388608）/ `api_key_env` 或 `api_key_file`；`command` 配 `argv`（须含 `{audio}`） |

`mcp`、签到与 `homework.result` 没有独立配置项；MCP 使用全局 CLI 选项与同一数据目录。配置加载拒绝未知字段（`#[serde(deny_unknown_fields)]`）并一次收集全部字段错误；`secret_file` 在 Unix 要求权限 `0600`（`src/kernel/config.rs:242`、`src/kernel/config.rs:804`）。数据目录解析顺序：`--data-dir` > `XXT_HOME` > `[server].data_dir` > 平台默认（`src/kernel/config.rs:901`）；配置文件路径：`--config` 否则 `<data_dir>/config.toml`，默认路径缺文件用默认配置，显式路径缺文件报错。数据目录只放 `xxt.db`、`master.key`、`config.toml`、`serve.lock`（`src/kernel/config.rs:28`）。

运行目标与边界：单节点 SQLite（WAL + 事务 + 租约）允许本机 CLI 与 serve 并存，serve 自身由 `serve.lock` 单实例；HTTP 默认只监听回环；body 日志脱敏；答案与验证码答案只在内存；不提供多租户或跨机共享临时目录。产品边界：手机端只做手机专属签到、位置选择与上传、向服务器派发刷课任务 / 查看状态 / 处理人工与验证码；手机不在本地执行刷课，刷课 worker 只在电脑或服务器运行。

## 7 实现状态与未验证项

已实现且有离线测试覆盖（fixture、fake / replay transport、脚本化 HTTP mock；具体数量与最近一次运行见 [implementation-status.md](implementation-status.md)）：9 表 schema 与 v1→v2 迁移、Gate 六类预算与退避、runs 租约 / checkpoint / 写幂等与 worker 租约重新观察、challenge 生命周期与 Solver 链、通用 antispider / 9010 挑战与 8 条纯读命令的无 run challenge 交接、CAS / TempRoot / 主密钥、旧 quiz checkpoint 题干迁移 CAS、events / outbox / Webhook 签名与重试、30 条命令与 manifest / schema、HTTP 鉴权 / 作用域 / 限流 / 长轮询 / blob Range 与上传、本机与远程 CLI、MCP stdio 服务端、Agent runner 工作区、音频转写与 driver 进程树清理、文档 / 阅读完成上报、签到三类命令、`homework.result`、study.video 新模式与恢复、discovery 全量 7 页扫描与 256 溢出 Conflict、章节完成状态跳过、quiz 确认单事务原子收尾、失败转只读对账恢复与定点回查、双解析器题型语义统一、`--detach` 拉起隐藏 `__worker`、租约心跳与媒体 403/9010 严格恢复。最近一次全量：35 个测试目标合计 721 passed / 0 failed / 1 ignored（`perf_budget` 手工性能基线；另 2 个 0 用例 doc-tests 套件，共 37 个 `test result` 行）；`cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 通过。

未验证或明确降级：

- 真实学习通账号只做有限验证：Document 2 个任务点写后卡片 `job` 字段消失；`--detach` 自动通过 11 个 document 任务点；`checkin list` 只读 8 个 course / class 均成功但当前无活动；`homework.result` 3 个已批阅样本成功解析（单选、多选、听力各 1，听力样本答案字段为空），另 2 个只读 / 待批阅样本返回 `Conflict`，1 次读请求遇 Captcha；20 门课程 535 条章节全量 GET 验证完成状态（`Completed` 188 条真实无未完成，危险误判 0；`Unfinished` 且真实有未完成 147 条，`catalog_points_yi` 1–9；`Unfinished` 但真实无未完成 200 条，`catalog_points_yi` 文本 "0"；`Unknown` 0）；视频 2901s、91s 与 99s / 339s / 552s 样本上报试验见下条；`study start --detach` 真实账号已验证（返回 `state=running`、自动拉起 `__worker`、自动通过 11 个 document 任务点 0/20→11/20、暂停后 worker ≤5 秒退出无遗留进程）；另一门首次复用过期 running run 的课程因首个任务点 quiz 快速失败（未提交，正常安全停止）；>552s 长视频与完整 20 点课程未跑完（当前 13/20，剩余 7 video pending）。`study claim/answer`、`checkin answer` 未真实提交，其余写提交、验证码验证与风控退避只有 fixture / mock 证据。
- 视频快进 `[study.video]` 默认（`fast` 1.6–2.0x、hop 30–90s、jitter 2000ms、`auto_solve=true`、`instant_probe=false`）已在真实账号 99 秒、339 秒、552 秒视频验证通过：99s 为 3 次上报、约 81–103 秒、课程进度 1/27→2/27；339s 为 `playing_secs=309/339`、`reports=5`（恢复前 1 次 + 续跑新增 4 次）、`card_page=2`、续跑观察约 86–148s；552s 为 `playing_secs=520/552`、`reports=6`、约 ≤4 分 47 秒；后两者所在课程进度 11/20→13/20（剩余 7 video pending），>552s 长视频与完整 20 点课程未跑完；执行期间无 `waiting(answer)` / `Captcha` / `Risk` / `Auth` / `ParseDrift` / `Unsupported` 错误。手动暂停后前台 `run resume` 以 `Conflict(lease_heartbeat: lost)` 退出（暂停回收租约的预期结果），最终 run `waiting(manual)`、租约清空、无遗留 `xxt.exe`。旧证据：2901s 视频用旧默认 `instant` + `fast` 8–16x 共 30 次上报（`instant` 1 次 + `fast` 29 次），约 390 秒 worker 时间后 `playing_secs` 达 2901/2901，平台仍未返回 `isPassed`，最终 `Conflict`；91s 视频 `standard` 1x 4 次上报通过；参考实现 2x 稳定、3/4x 被播放器重置。
- 章节跳过只对明确 `Completed` 且无未完成标记的章节生效；`Unfinished` 与 `Unknown` 保持全量扫描，危险误判 0。其他真实页面模板形态与 `toOld` DOM 的全量对应未在所有账号验证。
- 视频 403/9010 触发 `MAX_TASK_RECOVERIES=2` 的恢复链、摘要比较、自动解挑战与租约心跳只有离线测试 / mock；真实账号仅验证了旧默认与 99s / 339s / 552s `fast` 默认的上报结果，403/9010 实际恢复链未现网验证。
- 真实听力页 fixture 缺失，类型 19 组合题仅由合成 fixture 与页面 JS 覆盖；`listening_auto` 默认 `false`，带音频题不自动认领但可人工作答。真实外部转写服务与 Pi 原生音频未打通：Pi 1.10.0 只有 text/image，`audio_mode = "native"` 对所有驱动拒绝，`http` / `command` 转写只有离线 mock / helper 验证。
- 通用 antispider / 9010 图形挑战的 302 通过、202 错答与 302 跳登录归 `Auth` 的现网交互未实测（仅离线 mock）；8 条纯读命令的读 challenge 取图 / 交码 / 重跑也未现网实测；登录二次校验协议未取证：`purpose=login` 的 challenge 校验返回 `Unsupported`，不能自动续跑登录。
- `document` / `reading` 完成上报已实现；Reading 只有离线 fixture，未在真实页验证；未知类型 fail closed（`src/packs/study/worker.rs:299`），完成响应无正向标志按 `ParseDrift`。
- `xxt mcp` 仅由本机与脚本化 HTTP mock 测试覆盖；真实 MCP 客户端、真实账号与外网远程未验证。
- 旧 quiz checkpoint 题干迁移 CAS 与明文清理有回归测试；未在真实旧库上执行迁移。
- 历史 work/view 结果页题目未解析；考试、AI 实践等核心外项保持原状。
- M1 上报协议未决：`isdrag=3` 不翻 `isPassed`，`isdrag` 最终取值与 `multimedia/log` 全部必需参数未完全实证；`MAX_MEDIA_REPORTS=64` 上报仍未通过即失败，不冒充完成。
- Pi / Codex 真机端到端未验证：driver 探测参数与隔离有假 driver 测试，未在真实 Pi / Codex 上跑完整认领 → 作答 → 提交。
- Linux systemd / Docker 未在实机运行；`deploy/xxt.service` 未做 `systemd-analyze verify` 或启动验证，`Dockerfile` 未实际构建。
- TLS 不在进程内：`xxt serve` 只支持回环监听或被显式 `--allow-insecure` 放行的非回环监听，生产依赖反代。
- 跨进程配额与限流压测未做：200 MiB / 2 GiB CAS 配额、Gate 并发与令牌桶只有单进程测试；多进程共享 `gates` 的正确性由事务语义与单库测试保证，未做负载压测。
- 旧 R3 模块已从 v2 路径移除；历史文档 [decisions.md](decisions.md) 与 [roadmap-prd.md](roadmap-prd.md) 保留原文并加实现后变更提示，仅供追溯。

## 8 关键引用

- 设计契约：[ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)
- 配置样例：[../../deploy/xxt.toml.example](../../deploy/xxt.toml.example)
- 部署指南：[../../deploy/README.md](../../deploy/README.md)
- 运维速查：[../operations.md](../operations.md)
- 实现状态：[implementation-status.md](implementation-status.md)
- 历史决策：[decisions.md](decisions.md)、[roadmap-prd.md](roadmap-prd.md)、[m1-spike.md](m1-spike.md)

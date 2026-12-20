# xxt AI 核心架构方案（定稿）

- 日期：2026-12-19。状态：方案定稿。四项取舍按 §12 定案；未回写 `architecture.md`，正本按本文重写时生效，被取代的 D 条目记进 `decisions.md`。
- 基线：`main` 309808f，工作树干净；`cargo test --workspace` 27 个 suite、269 个测试全过。代码 19,662 行（含测试），3 个 package、2 个 bin。
- 材料：`architecture.md`（1,565 行）、`roadmap-prd.md`（942 行）、`implementation-plan.md`（426 行）、`decisions.md`（594 行）、`implementation-status.md`；代码与 fixture 审计；参考实现 `C:\Repos\xuexitong-submit`；2025–2026 外部实践调研（§9）。

## 1 结论

把 xxt 收成 AI 的操作基质：agent 负责看、听、理解、出答案；xxt 负责会话、协议、取文件、节奏风控、状态与证据。骨架收到下面这一组东西：

| 维度 | 当前 R3（文档 / 实现） | 提案 |
|---|---|---|
| 形态 | 3 个 package、2 个 bin（xxt、xxtd） | 2 个 package：纯 `xxt-core` + 运行时 `xxt`；1 个 bin `xxt`（隐藏 worker 同 bin） |
| 执行核心 | 读、写、物化、刷课、探针各一条路径；AccountGate 无调用方；engine 只接了 `hop_wait` / `Clock` | 一个出网通道（Gate → Permit → Transport）；durable run 只有 study / submit / materialize 三种，状态只存在 `runs` |
| 持久化 | 7 张表（`src/store/schema.rs:25`） | 5 张表：`profiles` / `runs` / `gates` / `captchas` / `write_intents`；资产在磁盘 CAS |
| 契约 | Rust 类型、11 份手写 `schemas/*.json`、golden 三处同步 | Rust 类型是唯一源，JSON Schema 由类型派生；`xxt manifest` + `xxt schema`；`schemas/` 是生成物 |
| 命令面 | 设计 39 条 + 旧名 alias，`--json` 可选，默认人读 | 25 条核心命令 + 1 条隐藏 worker；stdout 只有 JSON；无 alias |
| AI 适配 | 契约、拒收、退出码齐全；无自描述、无 next 动作、无 brief/full / 游标 | manifest 自描述、错误带结构化 next、brief/full + 游标、可选 MCP 投影 |
| 资产 / 音频 | 能解析 `role=audio`；Rust 无 objectid 下载路径；无真实听力 fixture；mime 只认 `audio/mpeg` | 一个 Resolver + CAS；音频 objectid 路径移植参考实现；真实 fixture 是硬门槛；考试听力同原语取证 |
| 刷课 | engine 8 态完整但未接线；study 命令未实现；xxtd 空壳 | 5 类任务点作为 study run 接入同一内核；同 bin worker + 租约；quiz / captcha / window 暂停后可恢复 |
| 范围 | 课表、通知、云盘、资料、考试 assist 都在正本里 | 核心只保“看、取、做”；人类面删除；外围后置为同契约只读包；exam assist 永久删除 |

保留不动的部分：不在 xxt 内置模型、转写、OCR（D52）；答案只来自外部且不落库（D62）；验证码只做交接（D63）；`schema_version`、拒收、退出码分类；FakeTransport + fixture + 仅 debug 的 replay；Gate 六类预算与端点级退避；内容寻址与大小上限；`--dry-run` / `--yes` 两段式。

## 2 现状审计

### 2.1 六个事实

1. **Gate 与 engine 没进真实路径。** `src/run/gate.rs:63` 的 `AccountGate` 有完整语义，仓库里没有调用方；根对 engine 的调用只有 `src/app/probe.rs:365` 的 `hop_wait` 和 `src/run/clock.rs:10` 的 `Clock`；`crates/xxt-engine/src/state.rs` 的 8 态状态机没有生产调用方；`src/bin/xxtd.rs` 只做自检。设计里“写请求只从 `src/app/write.rs` 发出”“engine 与 IO 隔离”都还没成立。
2. **边界不变量已被源码违反。** `crates/xxt-proto/src/transport.rs:253`、`:270` 直接 `std::fs::File::create` / `remove_file`，违反 architecture.md §1.2 第 1 条；`src/contract/answer_set.rs:5` 引入 `std::fs`，违反第 3 条；写侧代码在 `crates/xxt-proto/src/session/write.rs`，不在 `src/app/write.rs`，违反第 4 条。architecture.md §13.1 说当前代码是五张表，实际 `SCHEMA_VERSION = 5` 的库是七张（`src/store/schema.rs:17,25`）。
3. **同一语义有三份副本，已经漂移。** `AssetRole` 在 `crates/xxt-proto/src/model/asset.rs:26` 有 4 个值，在 `src/contract/question_set.rs:137` 有 8 个值；proto 的 `Question` 有 `attachment`（`crates/xxt-proto/src/model/question.rs:24`），contract 对应类型没收；11 份 JSON schema 手写在 `schemas/`，类型在 `src/contract/`，golden 在测试里，三处靠人同步。现有 fixture 覆盖不到这些分支，测试因此是绿的。
4. **音频主线没有实现证据。** 解析能产出 `role=audio`，但 Rust 侧没有 objectid → 文件的解析、下载、物化路径；`fixtures/pages` 没有真实听力页（`architecture.md:493` 自述样本为零）；临时层只列了 `audio/mpeg` 一种音频 mime；golden 无 audio 样本。参考实现里有完整协议路径：`xuexitong_submit/audio.py:92-159`（校验 32 位 hex objectid → `GET /ananas/status/<objectid>` → 取 `http` → 每一跳校验官方域名 → 流式落盘，拒绝 text/html），测试样本在 `tests/test_listening.py:29`（`iframe.ans-insertaudio-module`，objectid 在 `data` 属性）。这部分工作可以移植；新仓尚无真实账号证据。
5. **AI 适配停在 `--json` 开关。** 默认输出人读文本，加 `--json` 才出契约对象；`src/cli/mod.rs:52` 的 `Command` 有 24 个分支、是旧名字（`courses` / `progress` / `hw` / `brush` …）；设计命令表 39 条（`architecture.md:1408-1454`）还带 alias 迁移期。没有命令自描述、没有 schema 查询、错误没有 next、列表没有 brief/full 与游标。Agent 要调用它，得先读 1,565 行 architecture.md。
6. **文档与实现双轨。** 架构 1,565 行、PRD 942 行、计划 426 行、决策 594 行，合计 3.5k 行；不变量靠三行 `grep` 口头执行。Wave3 四路（B1/B2/B4/B6）实现完停在分支上未合入（`implementation-status.md:5`）。文档本身没有错，但靠更多文档条款维持一致，和“精简”背道而驰。

### 2.2 可复用的资产

不是推倒重写。可以直接搬进新骨架的有：

- 契约语义：`schema_version`、字段只增不改、拒收规则、`xxt.error/v1`、12 个非零退出码与 13 个 `error.type` 的映射（`src/cli/exit.rs:18`）。
- 传输与证据体系：`Transport` trait、`FakeTransport`、29 份采集 fixture（26 HTML + 3 JSON）、insta 快照、仅 debug 的 `--replay`；M1 探针的实测记录（`m1-spike.md`）。
- 风控实现：六类预算、`rate_state` 原子预占、端点退避与 strikes（`src/store/rate.rs`、`src/run/gate.rs`）。
- 状态机与并发：`crates/xxt-engine` 的 8 态、pool、orphan 认领、时钟注入及 52 个测试。
- 契约类型：question-set / asset-manifest / answer-set / write-preview / write-result / captcha / job-status 的字段定义与校验逻辑。
- 物化规则：内容寻址路径、200 MiB 单文件 / 2 GiB 总量上限、`temp clean`。
- Wave3 分支 B1/B2/B4/B6 的题目、资产、上传、验证码实现与测试。

## 3 目标与边界

### 3.1 分工

| 角色 | 负责 | 不负责 |
|---|---|---|
| Agent（任意外部模型 / ASR / 看图的模型） | 看题、听音频、理解、生成答案、决定优先级 | 平台协议、cookie、节奏、重试、落盘 |
| xxt | 唯一的平台协议出口：会话、读、物化、写、节奏、风控、验证码交接、持久状态、证据 | 模型推理、转写、OCR、答题、判断题目对错 |
| 操作者（人） | 首次登录提供密码；解验证码；运行 `temp clean` | 日常调用 |

### 3.2 AI 的三条动作

1. **看**：拿到课程、章节、任务点、作业题目（question-set）及其中引用的资产。
2. **取**：把任何被引用的文件物化成本地路径：`path`、`sha256`、`bytes`、`mime`、`role`。音频排第一。
3. **做**：交出 answer-set（preview → commit → 回查），或跑 study 把章节任务点做完：可暂停、可恢复、完成判据只有服务端 `isPassed`。

进核心的判据：服务这三条动作，或属于资产获取（含考试听力的取证）。其余一律不进核心。

### 3.3 非目标

- 不在 xxt 内做模型调用、语音转写、OCR、答题；答案与理解永远由外部 agent 给出（延续 D52、D62）。
- 不做人类界面：没有默认文本排版、没有 TUI、没有浏览器辅助（考试 assist 永久删除）、没有旧名 alias。
- 不做常驻系统服务、不做多租户、不做通用学习通全功能客户端。
- 课表、通知、云盘等只读功能及考试读写命令不进核心；需要时以同契约的独立只读包补，不改内核。考试听力页与音频下载与作业共用物化原语，列入取证。

## 4 目标架构

### 4.1 总图

```mermaid
flowchart TB
  subgraph surface["surface/（xxt）"]
    CLI["cli：clap，stdout 只有 JSON"]
    MAN["manifest / schema"]
    MCP["mcp：可选 feature"]
  end
  subgraph packs["packs/（xxt）"]
    ACC["account"]
    LIB["library"]
    ANS["answer"]
    STU["study"]
    CAP["captcha"]
  end
  subgraph kernel["kernel/（xxt）"]
    REG["registry：CommandSpec"]
    RUN["runs：Store / Lease / WriteIntent"]
    GATE["Gate / Permit"]
    BLOB["blobs：CAS"]
    DRV["driver：按 kind 分派 + Ctx"]
  end
  subgraph adapter["chaoxing/（xxt）"]
    EP["endpoints"]
    PARSE["parsers / models"]
    PLAT["Platform impl"]
  end
  subgraph core["xxt-core（纯库，无 IO）"]
    CON["contract 类型 + JSON Schema"]
    SM["run / step 状态与转移"]
    ERR["错误分类 / 退出码 / manifest / 预算算术"]
  end
  NET["学习通 HTTP"]
  CLI --> packs
  CLI --> RUN
  MAN --> REG
  MCP --> REG
  packs --> DRV
  packs --> PARSE
  packs --> CON
  DRV --> GATE
  DRV --> RUN
  DRV --> BLOB
  DRV --> PLAT
  PLAT --> NET
  EP --> PLAT
  REG --> CON
  RUN --> SM
```

一个二进制 `xxt`。`xxt study start --detach` 或 `homework files --detach` 由同一可执行文件以隐藏子命令 `__worker <run-id>` 拉起后台进程，租约与心跳写 `runs`；不再有 `xxtd`。

### 4.2 模块与依赖规则

| 单元 | 拥有 | 禁止 |
|---|---|---|
| `xxt-core`（库） | 契约类型与校验（纯内存，不读文件）、JSON Schema 派生、run / step 状态枚举与转移规则、预算与退避算术、错误分类与退出码映射、manifest 结构 | 任何 IO：tokio、reqwest、rusqlite、std::fs 写、std::net、clap |
| `kernel/`（xxt） | CommandSpec 注册表、driver 与 Ctx、Gate / Permit、runs 仓储与租约、write_intents、blobs CAS、Platform trait | import packs / chaoxing / surface |
| `chaoxing/`（xxt） | 全部端点 URL 与分类、HTML/JSON 解析、enc / 签名 / AES、`Platform` 实现（HTTP 与资产解析） | 业务编排、数据库、CLI 输出 |
| `packs/`（xxt） | 5 个能力包的推进函数、命令定义、把 proto model 映射成契约类型 | 能力包互引；直接构造 HTTP；直接写库或文件；直接打印 |
| `surface/`（xxt） | clap 参数树、唯一的 JSON 序列化出口、manifest / schema 输出、可选 MCP 适配 | 任何业务判断 |
| `main.rs`（xxt） | 组装：配置 → 运行时 → 注册 5 个包 → CLI | 业务逻辑 |

六条方向规则：

1. `xxt-core` 不依赖本仓任何运行时模块；`kernel` 不依赖 `packs` / `chaoxing` / `surface`；它定义 `Platform` trait，`chaoxing` 去实现。
2. `Platform::send(req, &Permit)` 必须带 `Permit`。`Permit` 不实现 `Clone`、字段私有，只能由 driver 内的 `Gate::reserve` 产生；driver 与 Gate 不对 packs 公开。
3. `packs` 只通过 driver 给的 `Ctx` 工作：`ctx.read`（无状态）、`ctx.send`（仅 run 上下文，无 run 调用直接报错）、`ctx.materialize`（CAS，幂等）、`ctx.checkpoint`。包拿不到 `Platform`、`Gate`、`rusqlite`。
4. `packs` 之间不互相 import。跨包共享的契约类型（`AssetRole`、`Question`、`AnswerSet` 等）只存在 `xxt-core`，全仓一份。
5. `surface` 只调用注册表；所有 stdout 由 `surface::render` 一处写出；其他模块 grep 不到 `println!`。
6. `main` 知道所有模块；运行时模块之间按依赖方向只朝内核。`cargo test` 里有一条扫 `src/` 的 `use` 边断言这六条。

### 4.3 为什么是 2 个 package

- **xxt-core 保留为独立库**：契约与状态机需要编译期无 IO 的单元。现有 `AssetRole` 4 vs 8、`src/contract/answer_set.rs:5` 引 `std::fs` 正是没有纯核心的结果；库边界让这类漂移编译不过，状态机测试不需要数据库、网络和运行时。
- **xxt-proto / xxt-engine 两个 crate 收回运行时**：它们只有一个内部消费者，独立 crate 换来的是从未兑现的 `CheckpointStore` / `EventSink` / `AnswerSource` 接口；engine 的 8 态与 pool 代码直接成为 `packs/study` 与 `kernel` 的模块。
- 代价：多一个 `Cargo.toml` 与一层 core→runtime 的公开 API；换来契约/状态的纯度由编译器守住。

## 5 内核

### 5.1 操作与步骤

删除按操作种类分叉的路径，所有平台交互走同一模型：

- **durable run 只有三种**：`study`（章节任务点）、`submit`（作业提交）、`materialize`（批量资产物化）。每种一个持久状态结构（`StudyState` / `SubmitState` / `MaterializeState`）和一个普通推进函数；driver 是 `match kind` 分派加循环，不做通用 recipe trait。第四种 durable 用例出现再抽象。
- **无状态读**：读命令一个 step 完成，不落 `runs`，只消耗 Gate 的预占与时间。
- **run 状态**：`running | waiting | done | failed | dead | cancelled`，`waiting_reason ∈ {answer, captcha, rate, window, manual}`。study 的 8 态映射进来：`queued` 是 `running` 未认领，`paused` 是 `waiting`，`skipped` 记在任务点层；`unconfirmed` 下沉为写步骤的 `unknown`。
- **步骤级副作用安全**：写步骤发送前把 `intent`（步骤名、请求摘要、业务键）写进 run 的 checkpoint 与 `write_intents` 表，再发；返回后写 `done`。进程在两者之间死掉，重启后该步骤是 `unknown`，先跑该 kind 声明的回查，再决定是否重发。非幂等写不自动重放。`write_intents` 以 `(profile, business_key)` 为主键，跨 run 挡住重复提交（例如两次 `homework submit` 带同一份 answer-set）。
- **租约**：worker 认领 run 写 `lease_owner` / `lease_until` 并周期续租；进程死掉后租约过期，下一次 study / run 调用可接管。`runs_active` 部分唯一索引（profile、kind、input_digest，限 running / waiting）让重复的 `study start` / 重复的 `homework files` 返回已有 run。
- **答案不落库**：`--input answers.json` 的答案只在当次进程内存里；`study answer` 认领租约后在同一次调用里完成 quiz 的写入与回查，不把答案写进 checkpoint 或数据库。`--detach` 不允许携带答案；后台 worker 遇 quiz 只能停 `waiting(answer)`，等 `study answer` 现场提交。进程若死在 quiz 写入中途，答案丢失，run 回到 `waiting(answer)`，已发出的写由 `write_intents` 回查。
- **等待与唤醒**：`waiting(answer)` 由 `study answer --input` 恢复；`waiting(captcha)` 由 `captcha answer` 消费挑战后在同一调用推进绑定的 run；worker 遇 `rate` 在进程内睡眠重试；`window` 或长时间等待写 `waiting_reason=window` 与 `not_before`，释放租约退出，之后由 `run resume` 或下一次 `study start` 扫到期 run 重新认领。没有常驻进程，也没有“到点自动”的隐含承诺。

### 5.2 Gate 与 Permit

保留六类预算（Auth、Page、List、Media、Binary、Write）与端点级退避，规则继续按 architecture.md §12 与 D47；改变的是它们挂在唯一通道上：

- `Gate::reserve(profile, scope, class) -> Permit` 在 SQLite 事务里读写 `gates`；`Transport::send` 必须接收 `&Permit`。
- 读页面、取图、音频 / 资料下载、上传、提交、multimedia/log 上报全部先拿 Permit；没有按路径豁免的“只读快通道”。
- 响应由适配层归成 `Signal`：`Ok` / `Captcha` / `AuthExpired` / `RateLimited` / `ProtocolDrift` / `Transport`，driver 统一更新 strikes、退避和 run 的 `waiting_reason`。9010 进验证码包；3xx 到登录页判为确定未写入；ParseDrift 不重试。
- 并发池只在 worker 内部，多个 worker 共享同一张 `gates` 表；两个进程不会同时认为“可以发”。

### 5.3 资产物化与 CAS

一个原语 `ctx.materialize(AssetSource) -> AssetEntry`，三个入口（`homework files`、`study files`、`course download`）共用：

- **来源**：`direct_url`（图片 CDN）、`objectid`（音频 / 附件，先 `GET /ananas/status/<objectid>` 取 `http`）、`material_id`（资料区 data_id 的签名跳转）。
- **安全**：objectid 必须匹配 `^[0-9a-f]{32}$`；每一跳 URL 校验官方域名（`chaoxing.com` / `chaoxingcdn.com` 及子域，端口只允许默认），禁止跟随到站外；响应是 text/html / json / xml 直接判失败。移植自 `xuexitong-submit/xuexitong_submit/audio.py:92-159`。
- **落盘**：流式下载到临时文件 → 边下边算 sha256 与前 512 字节 → 嗅探 mime → 校验大小上限 → 原子 rename 到 `<temp>/xxt/assets/<sha256>.<ext>`。同一份字节重复物化直接复用已有路径。`mime` 以字节嗅探为准，不靠后缀；音频覆盖 mp3 / m4a / aac / wav / ogg / flac 等，未知按 `application/octet-stream` 并显式标失败状态。
- **manifest**：`asset-manifest` 列每一行的 `role`、`qid`、`child_id`、`source`、`path`、`sha256`、`bytes`、`mime`、`status`；失败项保留并带 `error`，不静默丢。stdout 永不放字节。
- **音频是一等角色**：解析、契约、物化、测试四层用同一个 `role=audio`；真实听力页（含 `iframe.ans-insertaudio-module`，objectid 在 `data` 属性）必须有 fixture，否则不能宣称支持。考试听力页与音频下载纳入同一取证。
- **批量**：`homework files` / `course download` 默认同步；加 `--detach` 变成 `materialize` run，完成结果（asset-manifest）写入 `runs.result`，由 `run status` 取回，避免 agent 工具调用超时。
- 不做转写、不做转码、不做视频抽帧。

### 5.4 契约与自描述

- **一份源**：所有输入输出类型定义在 `xxt-core` 的 contract（serde + JsonSchema derive）；`xxt schema <id>` 输出 JSON Schema；`schemas/` 由生成器产出并做差分检查，删掉手写 JSON 与三处同步。文件读取（如 `--input answers.json`）留在运行时，core 只校验内存对象。
- **一份自描述**：`xxt manifest` 输出 `xxt.manifest/v1`，逐条列出命令的 `name`、`summary`、`args` schema 引用、`output` schema 引用、`effect`（`read` / `materialize` / `write`）、`idempotent`、`durable`、`requires_auth`、`pauses`。Agent 启动后只读 manifest，用到哪条再取哪份 schema（渐进披露）。
- **输出规则**：每条命令 stdout 恰好一个 JSON 对象，`schema_version` 标识其类型；失败时是 `xxt.error/v1` 且退出码非零；`run watch` 输出 NDJSON（每行 `xxt.event/v1`，末行终态事件）。stderr 不承载契约，只放诊断。`--json` 保留为隐藏空操作，不进 manifest 与帮助。
- **错误可操作**：`error` 增加结构化 `next`：`{kind:"command", command:"..."}` 或 `{kind:"retry", after_ms}` 或 `{kind:"fix", field}`。每个 waiting 状态同样在 payload 里给出解除命令。退出码沿用现有 12 个非零码。
- **窗口与 token**：列表命令默认 `--view brief`，只回摘要字段、`items` 有默认上限（如 50）、携带 `next_cursor`；`--view full` 或 `--cursor` 取全量。数据对象先给索引再给明细；二进制只给路径与摘要。
- **非交互**：密码只从 stdin 读；答案、验证码答案通过 `--input <file>`；任何命令在非 TTY 下都不提示、不等待输入。
- **MCP**：`xxt mcp` 是可选 feature 的 stdio 适配层，把 manifest 命令投影成 MCP 工具（`inputSchema` / `outputSchema` 取自派生 schema，注解取自 `effect` / `idempotent`），不复制业务逻辑。不依赖实验性的 MCP Tasks；长任务就是返回 run 句柄，宿主用 `run status` / `run watch` 轮询。

### 5.5 存储

```sql
-- 1 身份
profiles(id INTEGER PRIMARY KEY, phone TEXT NOT NULL UNIQUE, name TEXT NOT NULL DEFAULT '',
         uid TEXT NOT NULL, fid TEXT NOT NULL, cookie_blob_enc BLOB NOT NULL,
         created_at INTEGER NOT NULL, last_login_at INTEGER);

-- 2 一切 durable 执行：study / submit / materialize
runs(id TEXT PRIMARY KEY, profile_id INTEGER NOT NULL REFERENCES profiles(id),
     kind TEXT NOT NULL CHECK (kind IN ('study','submit','materialize')),
     state TEXT NOT NULL CHECK (state IN ('running','waiting','done','failed','dead','cancelled')),
     waiting_reason TEXT CHECK (waiting_reason IN ('answer','captcha','rate','window','manual')),
     checkpoint TEXT NOT NULL, result TEXT, input_digest TEXT NOT NULL,
     attempts INTEGER NOT NULL DEFAULT 0, lease_owner TEXT, lease_until INTEGER,
     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE UNIQUE INDEX runs_active ON runs(profile_id, kind, input_digest)
  WHERE state IN ('running','waiting');

-- 3 节奏与风控（原 rate_state）
gates(profile_id INTEGER NOT NULL, scope TEXT NOT NULL, class TEXT NOT NULL,
      next_at INTEGER NOT NULL, backoff_until INTEGER, strikes INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY (profile_id, scope, class));

-- 4 验证码挑战：一次性、可过期、绑定触发它的请求与 run
captchas(id TEXT PRIMARY KEY, profile_id INTEGER NOT NULL, run_id TEXT,
         scope TEXT NOT NULL, class TEXT NOT NULL,
         image_path TEXT NOT NULL, image_sha256 TEXT NOT NULL,
         created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL,
         consumed_at INTEGER, result TEXT);

-- 5 跨 run 的写幂等账本：业务键唯一，答案内容不进库
write_intents(profile_id INTEGER NOT NULL, business_key TEXT NOT NULL,
              run_id TEXT NOT NULL, step_key TEXT NOT NULL,
              request_digest TEXT NOT NULL,
              state TEXT NOT NULL CHECK (state IN ('intent','confirmed','unknown','failed')),
              response_ref TEXT, created_at INTEGER NOT NULL, confirmed_at INTEGER,
              PRIMARY KEY (profile_id, business_key));
```

- 7 张表 → 5 张：`jobs` / `pending_writes` / `control` 并入 `runs`；`rate_state` 更名 `gates`；删 `cache_page` / `cache_negative`（不再有 stale 读：限流时读直接失败并给 retry after，不用旧数据冒充当前状态）；新增 `captchas` 与 `write_intents`。schema 版本继续用 `PRAGMA user_version`。
- 资产字节不进库，只走 CAS 文件；答案不落库（D62）；不存转写、抽帧产物。

## 6 模块与命令面

5 个能力包：

| 包 | 负责 | 命令 |
|---|---|---|
| `account` | profile、登录、会话状态、自检 | `login`、`account status`、`doctor` |
| `library` | 课程结构、任务点、资料区、作业与题目；`files` / `download` 调内核 `materialize` | `course list`、`course show`、`course materials`、`course download`、`homework list`、`homework show`、`homework questions`、`homework files` |
| `answer` | answer-set 校验、preview、commit、回查 | `homework submit` |
| `study` | 5 类任务点推进、quiz 停顿、worker | `study start`、`study pending`、`study answer`、`study files`、`study pause` |
| `captcha` | 挑战物化、一次性消费、唤醒绑定 run | `captcha image`、`captcha answer` |

通用 run 控制（内核提供）：`run status`、`run watch`、`run resume`。meta（surface 直接提供）：`manifest`、`schema`、`temp clean`。共 25 条；另有隐藏的 `xxt __worker <run-id>`，不进 manifest。

| # | 命令 | 输出类型 | 备注 |
|---|---|---|---|
| 1 | `xxt login --phone <p>` | `xxt.result/v1` | 密码从 stdin 读一行 |
| 2 | `xxt account status [--probe]` | `xxt.account-status/v1` | 合并 whoami；含登录态、gates 摘要、active runs |
| 3 | `xxt doctor` | `xxt.diagnostic/v1` | 本地自检 |
| 4 | `xxt course list` | `xxt.course-list/v1` | |
| 5 | `xxt course show <course>` | `xxt.course-detail/v1` | 合并 progress / chapters / plan：章节、任务点、进度、完成策略 |
| 6 | `xxt course materials <course>` | `xxt.material-list/v1` | 资料区列表 |
| 7 | `xxt course download <course> [--material <id>] [--detach]` | `xxt.asset-manifest/v1` 或 `xxt.job-status/v1` | 资料物化（音频在这里也有入口） |
| 8 | `xxt homework list <course>` | `xxt.homework-list/v1` | |
| 9 | `xxt homework show <course> <n>` | `xxt.homework-detail/v1` | 合并 info |
| 10 | `xxt homework questions <course> <n>` | `xxt.question-set/v1` | 不下载字节 |
| 11 | `xxt homework files <course> <n> [--detach]` | `xxt.asset-manifest/v1` 或 `xxt.job-status/v1` | 物化题目引用资产 |
| 12 | `xxt homework submit <course> <n> --input answers.json [--dry-run\|--yes]` | `xxt.write-preview/v1` / `xxt.write-result/v1` | 两段式；写走 `write_intents` |
| 13 | `xxt study start <course> [--input answers.json\|--detach]` | `xxt.job-status/v1` 或 `xxt.question-set/v1` | `--input` 与 `--detach` 互斥；活跃 run 复用 |
| 14 | `xxt study pending` | `xxt.study-pending/v1` | 列出 waiting(answer) 的 run 与 question-set |
| 15 | `xxt study answer <run> --input answers.json [--detach]` | `xxt.job-status/v1` | 不落答案；当场认领并写 quiz、回查 |
| 16 | `xxt study files <run>` | `xxt.asset-manifest/v1` | 物化待答题目的音频 / 图片 / 附件 |
| 17 | `xxt study pause [<run>] --reason manual\|window` | `xxt.job-status/v1` | 不带 run 暂停全部 |
| 18 | `xxt run status [<run>]` | `xxt.job-status/v1` | 任意 durable run；完成时带 `result` |
| 19 | `xxt run watch [<run>]` | NDJSON `xxt.event/v1` | 本地尾随 run 状态，不发网络 |
| 20 | `xxt run resume <run>` | `xxt.job-status/v1` | 只接受 waiting(window / rate / manual)；answer / captcha 会指向对应命令 |
| 21 | `xxt captcha image` | `xxt.captcha-challenge/v1` | 挑战图物化到 CAS，写 `captchas` |
| 22 | `xxt captcha answer --input captcha-answer.json` | `xxt.captcha-result/v1` | 原子消费挑战；绑定 run 时当场推进 |
| 23 | `xxt manifest` | `xxt.manifest/v1` | 自描述 |
| 24 | `xxt schema <id>` | `xxt.schema/v1` | JSON Schema |
| 25 | `xxt temp clean [--older-than 7d] [--dry-run]` | `xxt.result/v1` | 清 CAS 与 staging |

删除与后置：

| 对象 | 处置 | 理由 |
|---|---|---|
| 24 个旧名与设计表 39 条里的迁移项（`courses` / `progress` / `chapters` / `hw` / `hw-ls` / `hw-info` / `notice` / `today` / `pan` / `brush` / `tmp gc` / `auth *` / `status` / `task resume` …） | 删除，不做 alias | 新二进制没有旧调用方；alias 只服务旧脚本 |
| 人类排版、`xxt ui`、考试 assist | 删除 | AI-only；人类需要时用 `jq` 或旧实现 |
| `schedule`、`notice`、`cloud-drive`、`exam list/questions/files/submit` | 不进核心；考试听力页与音频下载列入取证；命令后续以同契约只读包加（考试提交协议未验证） | 不直接服务三条动作 |
| `study probe` | M1 五个未决项收口前保留在 dev 构建（不进 manifest）；收口后删除 | 刷课协议实测还需要它 |
| `--replay`、`account migrate` | dev feature 或独立脚本 | 开发 / 一次性工具 |
| `course progress` / `chapters` / `study plan` / `homework info` / `task resume` | 合并进 `course show` / `homework show` / `study pending` / `run resume` | 同类信息一个入口 |
| `--json` | 隐藏空操作，不进帮助与 manifest | 少改现有验收脚本 |
| `xxtd` | 删除；同 bin `__worker` 取代 | 一个二进制；租约解决多进程 |

## 7 两条主线的端到端

### 7.1 获取音频文件

```mermaid
sequenceDiagram
  participant A as Agent
  participant X as xxt
  participant P as 学习通
  A->>X: xxt homework questions <course> <n>
  X->>P: GET 作答页（Gate: Page）
  P-->>X: HTML
  X-->>A: question-set（audio 引用：qid、objectid、role=audio）
  A->>X: xxt homework files <course> <n>
  loop 每个 asset
    X->>X: Gate.reserve(Binary) → Permit
    X->>P: GET /ananas/status/<objectid>
    P-->>X: {"http": ".../x.mp3"}
    X->>P: GET 音频（官方域名白名单，逐跳校验）
    P-->>X: 字节流
    X->>X: 嗅探 mime、sha256、原子写 CAS
  end
  X-->>A: asset-manifest（path、sha256、bytes、mime、role、qid）
```

资料区音频走 `course materials` → `course download`；刷课 quiz 的听力音频走 `study pending` → `study files`；考试听力音频共用同一 resolver 与 manifest 契约（切片 3 取证）。四条路径共用同一个 `materialize` 原语。

### 7.2 刷课

```mermaid
stateDiagram-v2
  [*] --> running: study start / __worker 认领
  running --> waiting: quiz 无答案 / captcha / rate / window / manual
  waiting --> running: study answer / captcha answer / run resume
  running --> done: 所有任务点 isPassed
  running --> failed: 可恢复错误耗尽
  failed --> dead: attempts 达上限
  running --> cancelled
```

- `study start <course>` 从 `course show` 同源的任务点列表建 `StudyState`（每个任务点一条：`pending | running | passed | skipped | blocked | failed`）。worker 逐个处理 video / audio / document / read / quiz 五类，按 Media 与 Page 节奏经 Gate 上报，完成后以服务端 `isPassed` 为准写回 checkpoint。本地 checkpoint 只回答“下次从哪继续”，真实起点以服务端 `PlayTime` 为准（沿用 architecture.md §9.3）。
- 无预载答案遇 quiz：物化该任务点 question-set（资产引用不下载），run 置 `waiting(answer)`；`study pending` 暴露它，agent 用 `study answer` 现场喂 answer-set（不落库），同一次调用完成写入与回查后继续。`study files <run>` 按需取音频。
- 遇验证码：run 置 `waiting(captcha)`，挑战写 `captchas`、图物化进 CAS；`captcha image` / `captcha answer` 交接，挑战一次性消费；写请求不自动重放。
- `--detach`：同 bin 隐藏 worker 后台跑；没有 daemon、没有内存状态；kill -9 后下一次 study / run 调用接管租约并续跑，写步骤的 unknown 先回查。
- window / rate：worker 短等（rate）在进程内睡眠；window 释放租约写 `waiting(window)` + `not_before`，agent 到点调 `run resume`。

### 7.3 提交

`homework submit --dry-run` 校验 answer-set，回 `write-preview`（planned uploads 与字段，无写请求）；`--yes` 建 `submit` run：`validate → upload artifacts → submit → verify`。每一步发送前写 intent，返回后写 done；`write_intents` 以 `(profile, business_key)` 挡住重复提交；崩溃或超时落在 unknown 时先回查已提交状态，确认未写入才允许重发。同一 `(course, homework, input_digest)` 的重复提交返回该 run 的结果。答案同样只在当次进程内存，不写库。

## 8 备选方案

| 方案 | 形状 | 优点 | 失败点 | 结论 |
|---|---|---|---|---|
| A 本提案：xxt-core + 运行时单 bin + 操作内核 + 5 能力包 | 见 §4–§7 | 一条出网通道；一套状态；公开面可自描述；命令面 39 → 25 | 要动现有骨架；需重写正本与部分测试 | 采用 |
| B 沿用 R3 三包 + 把 Gate / engine 接上 | 当前骨架小步补线 | 改动小；契约与测试资产直接继承 | 六条执行路径、三份契约副本、7 表、2 bin、39 命令与 alias、human 输出都保留；靠更多 grep 和文档纪律对齐 | 作为迁移期中间态，不作为终态 |
| C 声明式流程 DSL（端点流程写成数据，解释执行） | 所有能力由 YAML/JSON 流程描述 | 加端点是加数据；极限精简 | 签名、隐藏字段、多跳跳转、会话耦合、HTML 解析仍需 Rust；类型与可调试性下降 | 只借“端点是数据表”，不做 DSL |
| D 无状态工具，agent 自己编排循环 | 只有原子读写命令 | 最薄 | 跨小时刷课、节奏、风控、写幂等、验证码等待全落给 agent；agent 崩溃即丢进度、重复写 | 读路径保留无状态；写与 study 必须 durable |
| E daemon 优先（常驻服务 + IPC） | 本地服务进程，CLI 只是客户端 | 并发、状态集中 | 安装 / 生命周期 / 跨平台（Windows）负担；SQLite + 同 bin worker 已够 | 不采用 |
| F MCP 优先 | 只做 MCP server | 宿主接入方便 | shell agent 与脚本不可用；调试与分发绑定宿主 | 作为可选适配层，不做主面 |

## 9 外部依据

| 结论 | 来源 | 证据级别 | 用在哪 |
|---|---|---|---|
| 工具接口按工作流目标切分，不按底层端点薄封装；返回语义字段 | Anthropic《Writing effective tools for agents》2025-09-11，`https://www.anthropic.com/engineering/writing-tools-for-agents` | 官方文档（基于其内部评测） | §3.2 三条动作与 §6 的 25 条命令 |
| 输入输出都要 JSON Schema；effect / 幂等性显式暴露；执行错误可操作 | MCP Specification 2025-11-25 Tools，`https://modelcontextprotocol.io/specification/2025-11-25/server/tools` | 官方规范 | §5.4 manifest 字段与 `xxt mcp` 投影 |
| 渐进披露：先给元数据，再按需取 schema | Anthropic《Code execution with MCP》2025-11-04，`https://www.anthropic.com/engineering/code-execution-with-mcp` | 官方文档 | `manifest` + `schema <id>` 两段式；brief/full |
| 长任务给显式任务句柄（task id + 轮询），不挂长连接 | MCP 2025-11-25 Tasks（experimental），`https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks` | 官方规范（实验，不依赖） | `--detach` + `run status` / `run watch` |
| 可恢复执行 = 完成步骤从记录取结果、不重跑；副作用必须幂等 | AWS Lambda durable functions 文档（2025-12-02），`https://docs.aws.amazon.com/lambda/latest/dg/durable-functions.html`；Temporal durable execution | 官方文档 | `runs` 检查点、步骤 intent、回查 |
| 写操作带幂等键；先占位、存首个结果；参数变化报错 | Stripe《Idempotent requests》，`https://docs.stripe.com/api/idempotent_requests` | 官方文档 | `write_intents` 与 `input_digest` |
| 资产内容寻址，模型只拿引用与摘要 | OCI Image Spec Descriptor；Anthropic Files API | 规范 / 官方文档 | §5.3 CAS 与 manifest（`path` + `sha256`，不内联） |
| 大输出要可裁剪：视图、上限、游标 | Anthropic《Writing effective tools for agents》；MCP 2025-11-25 `tools/list` cursor | 官方文档 / 规范 | §5.4 `--view brief\|full` 与 `next_cursor` |

## 10 验收与证据门槛

| # | 断言 | 验收方式 |
|---|---|---|
| 1 | manifest 与 CLI 命令一一对应 | 测试遍历 clap 叶子节点与 `xxt manifest` 的 `name` 集合，双向 diff 为空；每个 schema 引用能被 `xxt schema` 解析并 validate 一份 fixture |
| 2 | stdout 只有 JSON | 每条命令在 FakeTransport 下跑一次：stdout 恰为一个合法 JSON 或 NDJSON；`println!` 只出现在 `surface::render` |
| 3 | 错误可操作 | 错误类型逐一如一映射到退出码；每个 `error.code` 带 `next` 或 `retryable`；waiting payload 里给出解除命令 |
| 4 | token 有界 | 大列表 fixture：brief 默认 ≤ 50 项、`next_cursor` 可续页；`--view full` 与 brief 字段集差异有 schema 断言 |
| 5 | 出网只有一条路 | `Platform::send` 签名要求 `&Permit`；`trybuild` 编译失败用例证明无 Permit 不能发；Permit 不实现 Clone；FakeTransport 记录每请求前都有 gate 预占 |
| 6 | 写安全与跨 run 幂等 | 故障注入：intent 落库后、发送后、记录前三个位置各杀一次；重启后 unknown → 回查 → 不重复提交；两个独立 submit run 带同一 answer-set 只发一次；FakeTransport 计数 |
| 7 | 崩溃可续 | 每个 run 的每个 step 后杀进程；重启后从 checkpoint 继续，最终状态与不杀一致；租约过期后另一 worker 接管不重复执行；`runs_active` 挡住重复 start |
| 8 | 音频端到端 | 真账号抓一份听力页 fixture（作业 + 考试）；`questions` 产出 `role=audio`、`homework files` 产出路径 / sha256 / bytes / mime；再跑一次复用同路径；站外重定向与 text/html 响应被拒；mime 嗅探覆盖至少 mp3 与 m4a；`--detach` 的 materialize run 可经 `run status` 取回 manifest |
| 9 | 刷课端到端 | 真账号低风险课程一个任务点达到服务端 `isPassed`；quiz 无答案 → waiting(answer) → `study answer` 当场提交 → done，且库中无答案内容；captcha 一次性消费 → 恢复；`--detach` 与 kill -9 续跑；window 到点 `run resume` |
| 10 | 范围收敛 | 默认命令树 25 条 + 1 条隐藏 worker；无 alias、无人类渲染；`xxtd` 删除，`xxt-proto` / `xxt-engine` 并入 `xxt`；workspace 两个 package（`xxt-core` + `xxt`）；单 `cargo test --workspace` 全绿 |
| 11 | 单一契约源 | `schemas/` 由生成器覆盖，CI 重生成 diff 为空；`AssetRole` 等共享类型全仓只有一份；`xxt-core` 的依赖里没有 tokio/reqwest/rusqlite/clap/fs IO |

不宣称的部分：真实学习通账号上的全部端点行为；考试提交与 AI 实践任务类型（协议未验证，不进核心）；任何识别率、成功率承诺。

## 11 落地切片

按风险排序；每片都能独立交付与验收。工期是单人粗略估计，未验证。

| 片 | 内容 | 交付物 | 验收 / 解锁 |
|---|---|---|---|
| 0 | 决策与正本重写 | 采纳本提案；重写 architecture.md（目标 <700 行）；被取代 D 记 decisions.md；roadmap 按 §6 核心面重排；锁定真账号与抓包窗口 | 文档不再含 39 命令表、三包与七表；核心范围冻结 |
| 1 | 骨架收敛（2–3 天） | 3 包 → 2（`xxt-core` 纯库 + `xxt` 运行时）；删 `xxtd`；把 Wave3 B1/B2/B4/B6 的代码、fixture、测试搬进 library / answer / captcha；CLI 只留 canonical 名；删 alias 与人类渲染 | 两包一 bin；Wave3 资产不丢；`cargo test --workspace` 全绿；无 alias 与人类渲染；未实现的命令缺席，不挂假命令 |
| 2 | 内核接线与自描述（2–3 天） | 5 张表、driver / Ctx、Gate / Permit、runs 租约、write_intents、blobs CAS、captchas；`manifest` / `schema` / `run status` / `run watch` / `run resume`；迁 `course list` 与一次图片物化 | 验收 1、2、3、5、6、7、11 |
| 3 | 音频主线（2–3 天） | 真账号抓作业与考试听力页、音频 metadata fixture；移植 `audio.py:92-159` 的 resolver；`homework questions` → `homework files` / `course download` 端到端；mime / 角色收敛；批量 `--detach` | 验收 8；第一份真实音频 manifest（只读，无写请求） |
| 4 | 刷课（2–4 天） | study 推进函数与 worker；`study start/pending/answer/files/pause`；quiz 现场提交、captcha 一次性消费、window / rate 恢复；同 bin 隐藏 worker + 租约 | 验收 6、7、9；一个真账号任务点 isPassed；kill -9 续跑 |
| 5 | 提交与收尾（1–2 天） | answer-set 校验进 core；`homework submit` preview / commit / 回查 + write_intents；删残留与旧开关；文档同步 | 验收 4、6、10；一次低风险真提交往返 |

## 12 定案

以下四项按推荐值定案，不再等待确认：

1. 两包方案：`xxt-core` 纯库（契约 + 状态 + 算术）+ `xxt` 运行时单 bin；旧 proto / engine 两个 crate 收回；`xxtd` 删除，`__worker` 取代。
2. 五张表：profiles / runs / gates / captchas / write_intents；删掉读快照缓存，限流时读直接失败并给 retry after。
3. 核心范围：25 条命令 + 隐藏 worker；课表 / 通知 / 云盘 / 考试命令移出核心（考试听力音频纳入物化取证）；exam assist 与旧 alias 永久删除；`study probe` 在 M1 收口前保留 dev 构建。
4. 输出只留 JSON；`--json` 作为隐藏空操作；人类排版取消。
5. 顺序：先骨架收敛（切片 1），再内核（2）与音频（3）；切片 3 需要真账号与抓包窗口，可与 2 并行。

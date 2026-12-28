# xxt 架构方案 v2：AI 核心、服务化与多端

- 日期：2026-12-21。状态：方案定稿 v2，取代本文件 2026-12-19 的 v1；已回写 [architecture.md](architecture.md) 与 [implementation-status.md](implementation-status.md)。本文件保留设计契约、关键理由、不可逆边界与验收门槛；与源码不一致处以源码与现行实现文档为准。
- 基线：代码 `main` 309808f（审计时全量测试通过；当前测试计数与门禁以 [implementation-status.md](implementation-status.md) 为准）；v1 提案提交 182e3b4。

## 1 结论

- **形态**：2 个 package（纯库 `crates/xxt-core` + 运行时 `xxt`）、1 个 bin `xxt`；本机一次性 CLI 与常驻 `xxt serve` 两种模式共用同一 dispatcher、manifest 与状态。
- **一个平台出口**：xxt 负责会话、读、物化、写、Gate 节奏、挑战编排、状态、证据、通知派发与 HTTP API；看题、理解、出答案交给 Agent。xxt 不内置模型、OCR 或答题。
- **契约先行**：所有输入输出定义在 `xxt-core::contract`（serde + JsonSchema derive），`xxt schema <id>` 输出派生 schema；30 条 Agent 命令从同一 manifest 生成 CLI 与 HTTP。
- **持久状态**：单节点 SQLite（WAL + 事务 + 租约）存 9 张表；临时资产进固定 TempRoot 的内容寻址 CAS；答案、验证码答案、密码只在内存。
- **端到端交付**：本机 / 远程 CLI、MCP stdio 服务端、`xxt agent run`、本地 / 容器部署、Docker 实机验证与部署文档均纳入本轮；9 表 schema、33 个错误码与 D60 附件等边界见 [architecture.md](architecture.md)。

## 2 现状审计（历史基线）

基线 `309808f`（R3 实现）全量测试通过。R3 的契约语义（错误分类、两段式写、question-set / answer-set、TempRoot / CAS）可保留；骨架问题集中在：命令面膨胀与别名、引擎状态机与表数量、TUI 与 AI 适配层耦合、无统一 HTTP / 远程调用、无跨 run 写幂等与 challenge 生命周期。v2 架构与 decisions D52–D68 给出重写方向，现行实现见 [architecture.md](architecture.md)。

## 3 目标与边界

### 3.1 六件事

| 面 | 做什么 |
|---|---|
| 看 | 课程、章节、任务点、作业、question-set、资料列表；稳定 id、分页游标 |
| 取 | 任何引用资产物化为 `path` + `sha256` + `bytes` + `mime` + `role`；音频优先；批量可 `--detach` |
| 做 | answer-set 两段式提交；study 五类任务点推进（video / audio 认服务端 `isPassed`，document / reading 认严格完成响应，quiz 认领与提交）；`checkin` 列表与有限服务端签到（点击 / 定位）；可暂停恢复 |
| 过 | 验证码 / 人机挑战 / 登录二次校验统一 challenge；Solver 链或 Agent 解；Gate 节奏、退避、风控、会话失效处理 |
| 报 | 事件表 + 事务 outbox + Webhook；Agent 用 `events wait` 长轮询；可回放 |
| 接 | `xxt serve` 常驻 HTTP `/v1` + Bearer 密钥 + 作用域；本机 CLI、远程 CLI、Agent、未来手机 / 平板都走同一 manifest |

进核心的判据：服务「看、取、做」，或属于「过、报、接」的公共设施；其余不进核心。

### 3.2 分工

| 角色 | 负责 | 不负责 |
|---|---|---|
| Agent | 看题、理解、出答案、定优先级；可经 `captcha pending` / `answer` 解挑战 | 平台协议、cookie、节奏、重试、落盘、通知送达 |
| 转写服务（可选外部） | 按部署配置的 OpenAI 兼容 HTTP 或本地命令把音频转为文本 | 直接访问平台；把转写文本写入 CAS / DB / 事件 |
| xxt | 唯一平台出口：会话、读、物化、写、Gate 节奏、挑战编排、状态、证据、通知派发、HTTP API；按配置调用外部转写 | 模型推理、OCR、答题；不内置转写模型；不存密码、答案、验证码解 |
| Solver（可选外部服务） | 按 Solver 契约解 challenge（HTTP / 命令）；由部署者配置 | 直接访问平台；答案不落库不写日志 |
| 操作者（人） | 首次登录、部署、写配置、解验证码兜底、清临时文件 | 日常调用 |
| 服务器 | 常驻承载 `serve`，对内嵌 worker、outbox、HTTP 负责 | SaaS 多租户 |

### 3.3 非目标与大边界

- 不在 xxt 内放模型权重、OCR 或答题；外部转写是可选适配器（`[agent.transcribe]` 的 `http` / `command`，默认 `none`），Solver 未配置时就是 `agent` 交接。
- 不存账号密码；cookie 加密存库；答案与验证码答案只过内存。
- 不提供公共多租户 SaaS / 代刷平台；服务器是个人或团队自托管，单节点 SQLite（按 profile 隔离，留未来余地）。
- 签到只实现服务端直连允许的点击与定位签到；人脸 / 拍照、二维码、手势、密码等手机专属类型返回 `PhoneOnly`，由手机端完成。手机不在本地执行刷课；刷课 worker 只运行在电脑或服务器。scheduler 与推送通道后续加，不动内核。
- 不做读快照缓存：限流时直接失败并给 `Retry-After`，不用旧数据冒充当前状态。
- 课表、通知、云盘、考试命令不进核心；考试听力页与音频下载与作业共用物化原语，列入取证；考试 assist 永久删除。
- 人类界面取消；`xxt login` 允许 TTY 隐藏提示密码（stderr），其余命令在非 TTY 下不交互。

## 4 目标架构

### 4.1 模块与方向规则

- 依赖方向单向：`xxt-core` 无 I/O 依赖；`proto` 不依赖 `kernel` / `packs` / `serve`；`kernel` 不依赖 `packs` / `chaoxing` / `serve` / `control` / `services`；`packs` 经 `Context` 与 `packs/shared` 共享代码，各能力包互不 import；控制面在顶层 `control`，运行时服务在 `services`；`serve` / `mcp` 复用同一 dispatcher 与 `RemoteClient`，无第二套命令实现；`agent` 不直连平台、不写库。
- 模块表与请求路径见 [architecture.md §1](architecture.md)；核心是 thin orchestrator：dispatcher 按 manifest 分发，业务在 `packs` / `kernel`。

### 4.2 两种模式与跨端同构

- 本机 CLI 直接打开 Store、解析 profile、调用 `Dispatcher`；`xxt serve` 在同一进程内叠加 HTTP、worker supervisor、outbox dispatcher、GC 与可选内嵌 agent。
- 远程 CLI / MCP 经 `/v1/manifest` 判断可见命令，再走专用 GET 或 `POST /v1/commands/{id}`；较本机只多一层 HTTP，schema、错误与退出码不变。
- `xxt.asset-manifest/v1` 的 blob 下载到调用端 TempRoot 并本地化 `path`；服务端路径不出现在响应里。

## 5 内核契约

### 5.1 操作、步骤与唤醒

- **durable run 三种**：`study`、`submit`、`materialize`；各有持久状态结构（`StudyState` / `SubmitState` / `MaterializeState`）与推进函数，driver 按 kind 分派，不做通用 recipe trait。
- **无状态读**：读命令一步完成，不落 `runs`，只消耗 Gate 预占。
- **等待原因**：`answer`（等外部答案）、`captcha`、`rate`、`window`、`manual`、`auth`；显示时按 `reason(cause)` 展示具体子因。`waiting(answer)` 用 `runs.lease_owner`（`claim:` 前缀）+ `lease_until` 作自动认领租约，不新增表列（`--lease` 60–3600 s，默认 600）。
- **租约**：worker 租约 15 s、心跳 5 s；续跑 `failed(WriteUnknown)` 只读回查、不重发；已有开放 challenge 的 `waiting(captcha)` 不可 resume（409）。
- **唤醒**：worker supervisor 200 ms 轮询 + 事件提交即时通知；同机事件 200 ms 内可见，跨进程不依赖外部通知。看作 `runtime(kind, wake)` 的注册表超集：worker、quiz 外部答案、materialize、outbox、GC 各一条。

### 5.2 验证码、登录校验与风控

- **统一 challenge**：一个模型覆盖平台图形校验、antispider / 9010、登录二次校验；状态 `pending → solving → consumed`，另有 `failed` / `expired`；认领 30 秒租约、条件 UPDATE 保证并发只有一个成功，默认错答上限 3；解析交给 Solver 链（`agent` / `http:<name>` / `command:<name>`），默认 `agent` 人工交接。
- **绑定与恢复**：challenge 可用 `run_id` + scope + `task_point_key` 绑定 run；消费后解除等待，由 `serve` / `run resume` / 下一次写调用重规划；开放 challenge 未解除时 `run resume` 返回 409。
- **纯读/物化**：8 条纯读命令遇 antispider 建 profile 级无 run challenge（`read.antispider:<command_id>`，TTL 300 s，不写 `challenge.pending`）；物化 run 绑定 `materialize.antispider:<run_id>`，同事务落 challenge 与 `waiting(captcha)`，supervisor 跳过开放 challenge 的 run。
- **登录二次校验**：无协议证据前 `purpose=login` 校验返回 `Unsupported`，不自动续跑。
- **Gate 与风控**：六类预算（`Auth` 2000/1/0、`Page` 900/2/360、`List` 600/3/240、`Binary` 400/2/0、`Write` 3000/1/0、`Media` 2100/1/840，最小间隔 ms / burst / 抖动 ms）；退避按 `(profile_id, scope)` 跨 class 生效；`Wait` / `Backoff` 不睡眠，由调用方映射 `not_before`、429 + `Retry-After` 或错误 `next`。429 / 5xx / 401 / 418 分级与 `write_intents` 幂等见 architecture §3。

### 5.3 题目契约与本地 Agent 解题

- **题型**：启用 raw `0..=10`、`14`、`15`、`16`、`18`、`19`；单题空位上限 `MAX_BLANK_SLOTS=128` 从 1 连续编号；组合题 children 仅 `0..=4` 且无嵌套；raw `22` 附件题缺答案字段证据保持 `unsupported`；其余 fail-closed。
- **字段级契约**：question-set（`xxt.question-set/v1`，含题号 / 题型 / stem / options / blanks / children / assets 引用）、asset-manifest（`xxt.asset-manifest/v1`，项含 path / sha256 / bytes / mime / role）、answer-set（`xxt.answer-set/v1`，answer + artifacts，`artifacts[].path` 仅本地绝对路径（Local）或 `blob:<64hex>`（Http / Agent））。输入输出只由 `xxt-core::contract` 定义，schema 派生而非手写。
- **本地 Agent**：`xxt agent run [--once]` 认领 `study claim`，在 `TempRoot/agent/<profile_id>/<run>/<attempt-id>/` 建工作区（0700 / 0600），写 `task.json`、`question-set.json`、`answer.schema.json`、`prompt.md`、`assets/`，调 Pi / Codex / command driver，读 `out/answers.json` 校验后 `study answer --claim-token`；失败 `study claim --release`。工作区不写 claim_token、cookie、API key、objectid、签名 URL；`answers.json` 上限 8 MiB；退出即删，残留 24 h TTL；stdout 仅 `xxt.agent-pass/v1` NDJSON。子进程 env 白名单，禁用 `XXT_*` / `CHAOXING_*` 透传，Unix 进程组 / Windows Job Object 杀树。
- **转写边界**：`audio_mode` 默认 `transcribe`，`native` 拒绝（Pi 1.10.0 只有 text / image）；`[agent.transcribe]` 默认 `provider=none`，可选 `http`（OpenAI 兼容 multipart、非回环 HTTPS、不跟重定向、密钥只写 env / 0600 文件）或 `command`（无 shell argv，含 `{audio}`）；转写文本只写当前 attempt 工作区 `transcripts/<sha256>.txt`，不进 CAS / DB / 事件 / pass 输出；整批最多 3 路并发、sha256 去重、绝对 deadline，command 超时杀树。

### 5.4 资产、临时目录与跨端文件

- **TempRoot**：固定 `std::env::temp_dir()/xxt`，无应用级覆盖；`assets/<scope>/`、`staging/<profile>/`、`agent/<profile>/<run>/<attempt>/`；Unix 目录 0700 / 文件 0600；Agent 残留 24 h TTL。
- **CAS**：`assets/<scope>/<sha256>.<ext>`，流式算 sha256、嗅探前 512 字节 mime、先 staging 再原子 rename；单文件 200 MiB、每 scope 2 GiB，写前检查配额；读取复算，损坏报 `BlobCorrupt`。
- **同机共用**：同机 CLI 与 serve 用同一用户与同一系统临时目录，systemd unit 不开 `PrivateTmp`；只用 API 的部署不读该目录。数据目录只放 `xxt.db`、`master.key`、`config.toml`、`serve.lock`。

### 5.5 契约、manifest 与参数语法

- 一份源：所有输入输出类型在 `xxt-core::contract`；`xxt schema <id>` 输出；不手写 schema 文件。v2 已删除旧手写 schema 与 v1 契约。
- 失败信封 `xxt.error/v1` 固定；33 个稳定错误码；仅 `Transport`、`RateLimited`、`RiskControl` 标 `retryable=true`；退出码与 HTTP 映射见 architecture §5.3。
- 参数：全局 `--profile` / `--data-dir` / `--config` / `--server` / `--key-file` 与子命令参数分离；非交互（密码 TTY 从 stderr 提示隐藏读，非 TTY 读 stdin 首行；其余敏感输入走 `--input` 文件）；列表默认 `--view brief`、上限 50、带 `next_cursor`。

### 5.6 存储（9 张表）

`profiles`、`runs`、`gates`、`captchas`、`write_intents`、`api_keys`、`events`、`outbox`、`checkin_locations`（v2 在 R3 七表上新增 `api_keys` 与 `checkin_locations`；`ui_state` 与读缓存表删除）。`PRAGMA user_version` 当前 2，v1→v2 自动新增 `checkin_locations`，更高版本报 `SchemaTooNew`。完整列约束、8 个索引与写入规则见 [architecture.md §2](architecture.md)；要点：状态迁移 + 事件 + outbox 同事务；checkpoint 上限 1 MiB 且拒敏感键；答案 / 验证码答案 / 密码不落库；签到位置按 profile 隔离、不写事件；旧 quiz checkpoint 题干先迁移 CAS 再允许写回。

### 5.7 事件与通知

- 10 种事件；`events wait` 最长 60 秒、每页最多 100 条、保留窗口 7 天或每 profile 10000 行；游标过旧返回 `EventsTruncated` 与 `details.latest_cursor`。
- Outbox 与事件同事务写入；dispatcher 200 ms 兜底轮询 + 提交后即时唤醒；租约 30 s、请求超时 10 s、不跟重定向；失败约 1 s 起指数退避、上限 1 h、带抖动，`notify.max_attempts` 默认 8（1–100），耗尽 `dead` 存脱敏 `last_error`。
- Webhook 签名 `v1=<hex HMAC-SHA256(secret, "<timestamp>.<delivery_id>.<raw_body>")>`，带 Event / Delivery / Timestamp 头；接收端按 Delivery 去重、时间戳 300 s 内。`notify test [<channel>]` 发一条测试事件，不写 events / outbox，未投递退出码 1。

### 5.8 `xxt serve` 与部署

- 单进程承载 HTTP API、worker supervisor、outbox dispatcher、GC、`serve.lock` 单实例与可选内嵌 agent；启动自检（配置、锁、数据目录、DB 可写、TempRoot 可写、主密钥加解密、agent 预检）任一失败即退出；角色异常则 `/readyz` 503 并优雅停机（上限 8 s）。
- 默认监听 `127.0.0.1:7777`；非回环需显式 `--allow-insecure`；不内置 TLS，由 Caddy / Nginx 终止。管理命令（`serve`、`key`、`notify test`、`agent run`、`mcp`）不进 manifest，HTTP 不提供。
- 连接 / 请求上限：body 1 MiB、读取总超时 15 s、blob 上传 300 s、64 并发（超出 503）、每 key 默认 120 req/min、请求头 10 s、停机排空 2 s；`/v1/commands/{id}` 在读 body 前完成只读 profile 解析，body 读完后才开可写连接。
- 鉴权：Bearer `xxt_<prefix>_<secret>` 只存 SHA-256 + 前缀，常量时间比较，吊销立即生效；scope 精确匹配、不继承；绑定 profile 的 key 固定该 profile，未绑定 key 每次带 `X-XXT-Profile`（只接受数字 id 或名称）；`act` key 不能新建或接管手机号。`/metrics` 回环或 admin key，反代场景须屏蔽或 `--metrics off`。
- 部署：Linux systemd unit 与 Docker 多阶段镜像（`rust:1.89-bookworm` → `debian:bookworm-slim`、非 root uid 10001、`/data`、`Dockerfile.dockerignore`）；Docker 已实机验证构建 / 非 root / 持久化 / health / metrics / 优雅停机，systemd 未实机验证。部署步骤与密钥 / 转写 / 视频配置见 [../deploy/README.md](../../deploy/README.md)。

## 6 模块与命令面

7 个能力包：`account`（login / account status / doctor）、`library`（course list / show / materials / download；homework list / show / questions / files / result）、`answer`（homework submit）、`study`（study start / pending / claim / answer / files / pause）、`captcha`（captcha pending / answer）、`checkin`（checkin list / answer / location）；通用控制（`run status` / `run resume` / `events wait` / `manifest` / `schema` / `temp clean`）由内核与 surface 提供，共 30 条 Agent 命令 + 隐藏 `__worker <run-id>`。逐命令的 id / CLI / scope / effect / durable / pauses 见 [architecture.md §5.1](architecture.md)。

删除与后置（已由 v2 执行）：

| 对象 | 处置 |
|---|---|
| 旧命令名与 39 条 alias（`courses` / `progress` / `chapters` / `hw` / `hw-ls` / `hw-info` / `notice` / `today` / `pan` / `brush` / `tmp gc` / `auth *` / `status` / `task resume` 等） | 删除，不做 alias |
| 人类排版、`xxt ui`、考试 assist | 删除 |
| `schedule`、`notice`、`cloud-drive`、`exam questions/files/submit` | 不进核心；考试听力页与音频下载纳入物化取证 |
| `study probe`、`--replay`、`account migrate` | 只留 dev feature（不进 manifest） |
| `course progress / chapters / study plan / homework info / task resume` | 合并进 `course show` / `homework show` / `study pending` / `run resume` |
| `--json` | 隐藏空操作，不进帮助与 manifest |
| `xxtd` | 删除；`__worker` 与 `serve` 取代 |

## 7 质量与验收

### 7.1 性能与质量目标（均为目标，尚未实测；落地用基准脚本按「改一变量→复测」保住）

| 维度 | 目标 |
|---|---|
| 本机 CLI 开销 | `manifest` / `schema` p50 ≤ 15 ms、p95 ≤ 40 ms；开库命令 p50 ≤ 40 ms、p95 ≤ 100 ms（4 核 SSD） |
| HTTP 服务开销 | 不含上游与平台等待 p50 ≤ 5 ms、p95 ≤ 20 ms；事件提交到长轮询唤醒 ≤ 200 ms |
| 播放 / 上报调度 | 到期扫描抖动 ≤ 1 s；租约 15 s、心跳 5 s；崩溃后 ≤ 20 s 恢复 |
| 下载与内存 | 流式不整文件入内存；每传输缓冲 ≤ 2 MiB；sha256 边下边算；吞吐 ≥ 同链路 curl 90%；serve 空闲 RSS 目标 ≤ 50 MB（未验证） |
| 写吞吐与安全 | 每状态转换 1 个事务；WAL 并发读；事务提交到事件可见 ≤ 50 ms |
| 准确 | 所有输出过 schema；未知写 100% 先回查再重发；重复 start / submit 不产生第二次写 |
| 通知 | Webhook 提交后首次尝试 p95 ≤ 1 s；失败退避、耗尽死信；至少一次 |
| Token 效率 | 列表 brief 默认 ≤ 50 项；二进制只给引用；典型流程 ≤ 2 次 manifest / schema 获取 |
| 可观测 | gate 等待直方图、run 各状态数、outbox 延迟 / 重试、租约过期、请求 p95；日志过滤敏感字段 |
| 依赖与产物 | 单 bin 发布；release LTO / strip；不引入外部 DB / MQ / 缓存 |

### 7.2 验收与证据门槛

- 离线：fixture / fake / replay transport / 脚本化 HTTP mock；每个 MUST 有可观察验收与测试；`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --no-fail-fast` 通过。
- 真账号纪律沿用 roadmap §12.3：dry-run 先行、低风险单课、一次一个变量、写后 24 h 回查、9010 即停、写请求不重放、验收留档。
- 真实账号证据、未验证项、质量门禁与逐目标测试计数集中记在 [implementation-status.md](implementation-status.md)。

### 7.3 定案与未决

- 已定案：D52–D68 及 v2 架构（两包一 bin、同构 CLI / serve、30 条命令、9 表、33 错误码、challenge 交接、Agent runner、MCP、D60 附件、cookie 导入、部署）。现行实现结构见 [architecture.md](architecture.md)。
- 未决 / 待真实验证：M1 刷课未决项（`isdrag` 最终取值与 legacy 前缀等，由 dev probe 收口）；真实账号签到写提交（当前仅只读 `checkin list` 8 个 course / class，无活动）；手机专属签到（人脸 / 拍照 / 二维码 / 手势 / 密码）协议与移动端推送通道选型；登录二次校验协议；多节点扩展是否换存储（当前单节点 SQLite，接口边界留好）。

## 8 外部依据与关联

- 现行实现结构：[architecture.md](architecture.md)
- 当前实现状态与验证证据：[implementation-status.md](implementation-status.md)
- 决策编号与理由：[decisions.md](decisions.md)
- 历史路线与协议 spike：[roadmap-prd.md](roadmap-prd.md)、[m1-spike.md](m1-spike.md)
- 部署与运维：[../../deploy/README.md](../../deploy/README.md)、[../operations.md](../operations.md)

# xxt 架构方案 v2：AI 核心、服务化与多端

- 日期：2026-12-21。状态：方案定稿 v2，取代本文件 2026-12-19 的 v1；未回写 `architecture.md`。采纳后按本文重写正本，被取代的 D 条目记进 `decisions.md`。
- 基线：代码 `main` 309808f（审计时 27 suites / 269 tests 全过）；v1 提案提交 182e3b4；工作树干净。
- 材料：`architecture.md`（1,565 行）、`roadmap-prd.md`、`implementation-plan.md`、`decisions.md`、`implementation-status.md`；代码与 fixture 审计；参考实现 `C:\Repos\xuexitong-submit`；外部调研（§10）。

> **实现后变更（2026-12-22）：** 本文是 v2 设计契约，以下正文保留原文；已落地实现与原文不一致处以 [architecture.md](architecture.md) 与 [implementation-status.md](implementation-status.md) 为准。当前实现：2 package（`xxt-core` / `xxt`）+ 1 bin，30 条 Agent 命令 + 隐藏 `__worker`，9 张表（schema v2 新增 `checkin_locations`），33 个错误码；Document / Reading 完成上报并严格确认响应；quiz 启用 raw `0/1/2/3/4/6/19`（4 short / 6 long / 19 组合题 children 仅 raw 0/1/3，其余 fail-closed）；Agent 音频默认 `audio_mode = "transcribe"`，`[agent.transcribe]` 可选外部 `http` / `command`，`native` 对所有驱动拒绝；签到 `checkin.list/answer/location` 仅服务端点击与定位签到，手机专属类型返回 `PhoneOnly`。产品边界：手机端只做手机专属签到、位置选择与上传、向服务器派发刷课任务 / 查看状态 / 处理人工与验证码；手机不在本地执行刷课，刷课 worker 只运行在电脑或服务器。2026-12-22 同步新增：`xxt mcp` stdio 服务端（30 个工具）、`homework.result` 只读结果页、通用 antispider / 9010 图形挑战、旧 quiz checkpoint 题干迁移 CAS 与 worker 租约重新观察。本轮同步：`[study.video]` 默认 `mode="fast"`、`speed_min=1.6`、`speed_max=2.0`、`hop_min_secs=30`、`hop_max_secs=90`、`jitter_ms=2000`、`auto_solve=true`、`instant_probe=false`（仅显式 instant 且 instant_probe=true 探测，失败回退 fast）；默认 `fast` 已在真实账号 99 秒、339 秒、552 秒视频验证通过（99s：3 次上报、约 81–103 秒、进度 1/27→2/27；339s：playing_secs=309/339、reports=5（恢复前 1 + 续跑新增 4）、card_page=2、续跑约 86–148s；552s：playing_secs=520/552、reports=6、约 ≤4 分 47 秒；后两者所在课程 11/20→13/20，剩余 7 video pending，>552s 长视频与完整 20 点课程未跑完）；真实只读章节验证 20 门课程 535 条（Completed 188 条误判 0，Unfinished 147 + 200 条，Unknown 0）；discovery 固定全量 7 页扫描、达 256 后继续检测新唯一卡，超过 256 返回 Conflict；quiz 确认通过 `commit_pass` 单事务原子提交 intent / checkpoint / run / 事件，事务失败转只读对账恢复（intent Unknown + QuizCaptcha、run 保持 Running 清租约，不置 failed；恢复写失败保持 Intent + QuizSubmit；回查确认/未通过/未知三分支，无第二次 POST）；双解析器题型语义统一（隐藏 answertype 键空 / 仅空白优先返回空串并映射 RAW_ANSWER_TYPE_MISSING=-1 / unsupported，即使有 reading_answer 子题；仅键完全缺失且有 reading_answer 子题才推断 raw 19；键缺失且无子题 → ParseDrift；非空值取该值；`tests/answer_types.rs` 覆盖移除隐藏域推断 raw 19，以及空值带 reading_answer 子题时双解析器保持空串并映射 -1 / unsupported）；`--detach` 在本机命令成功返回非终态 job-status 时仅对 running 或 waiting(captcha|rate|window) 拉起隐藏 `__worker`，waiting(answer|manual|auth) 不拉起，真实账号已验证自动拉起、11 个 document 任务点 0/20→11/20、暂停后 worker ≤5 秒退出无遗留；当前测试 35 个测试目标合计 721 passed / 0 failed / 1 ignored（另 2 个 doc-test 套件，共 37 个 `test result` 行）。

## 1 结论

xxt 是 AI 的学习通操作基质：agent 负责看、听、理解、出答案；xxt 负责会话、协议、文件、节奏风控、挑战、状态、证据与送达。v2 在 v1 的 AI 核心之上加入三面：**过验证码与风控、常驻服务与远程接入、Webhook 通知**；签到已落地服务端允许的点击与定位签到，手机端只做手机专属签到、位置上传与向服务器派发 / 查看任务。

| 维度 | 定案 |
|---|---|
| 形态 | 2 个 package：纯库 `xxt-core` + 运行时 `xxt`；1 个 bin `xxt`；两种运行模式：本机 CLI 与 `xxt serve` 常驻服务，共用同一 dispatcher |
| 内核 | driver / Ctx、Gate / Permit、runs + lease、write_intents、challenge、CAS、events / outbox、API key 鉴权都在同一内核；7 个能力包（含 `checkin`） |
| 契约 | Rust 类型 → JSON Schema；`xxt manifest` / `xxt schema`；CLI、HTTP、MCP 共用同一 manifest 与同一 dispatcher；stdout 只有 JSON |
| 存储 | 5 张核心表（profiles / runs / gates / captchas / write_intents）+ 3 张服务表（api_keys / events / outbox）+ `checkin_locations`，共 9 张表；schema v2；配置在 `config.toml`；无读快照缓存 |
| 命令面 | 30 条 Agent 命令 + 隐藏 `__worker`；本机管理面 `serve` / `key` / `notify` / `agent run` 与 MCP stdio 服务端 `mcp` 不进远程 manifest；本地解题执行器 `xxt agent run` 也只在本机 |
| 验证码与风控 | 统一 challenge 生命周期 + Solver 链：`agent`（默认）、`http`、`command`，未来 `builtin`；登录二次校验共用；登录态过期进 `waiting(auth)` |
| 题目与自动解题 | `quiz` 任务点物化 `question-set`，题型按原始码归一，未知或未取证码 fail closed；Document / Reading 完成上报并严格确认；`study claim` 租约后由同机 `xxt agent run` 触发 Pi / Codex / command；音频默认外部转写（`provider=none` 时音频题 fail-closed），答案只经 `study answer` 内存提交、不落库 |
| 登录 | `xxt login` 在 TTY 隐藏输入或从 stdin 读密码；Agent 经 CLI / HTTP 提交账号密码，只存加密 cookie，不存密码 |
| 临时文件 | 全部在系统临时目录 `std::env::temp_dir()/xxt`（Windows `%TEMP%\xxt`）；不设应用级覆盖；资产、staging、挑战图都在此；数据目录只放持久状态 |
| 通知 | 事务 outbox；v1 只做 Webhook（HMAC 签名、重试、死信），`events wait` 给 Agent 长轮询，事件表按 seq 回放 |
| 服务化 | `xxt serve` 单进程：HTTP `/v1`（Bearer key、作用域、限流）、内嵌 worker、outbox 派发、GC、优雅停机；SQLite WAL 单节点；单二进制 + systemd / Docker 部署 |
| 多端与产品边界 | 手机端只做手机专属签到、位置选择与上传、向服务器派发刷课任务 / 查看状态 / 处理人工与验证码；手机不在本地执行刷课，刷课 worker 只运行在电脑或服务器；scheduler 与推送通道后续加，不改内核 |

决策去留：

- **D52 修订**：保留“不内置模型权重、OCR 或答题”；外部转写由部署者可选配置（`http` / `command`，默认关闭，密钥仅用 env / 文件引用）；新增的 `xxt agent run` 只是本地执行器，触发用户安装的 Pi / Codex / 外部命令，由外部 Agent 出答案；删除“外部 Agent 与 xxt 只有 CLI 一条通道”（`architecture.md:31`、`decisions.md:446`），改为 CLI / HTTP / 可选 MCP 共享一个 dispatcher 与一份 manifest。
- **D63 修订**：验证码从“只交接、不识别”改为 challenge + Solver 链（交接仍是默认策略）；保留“写请求不盲目重放、按 write_intents 回查”；登录二次校验共用同一张表。
- **D62 修订**：保留“答案只来自外部、不写库”；废止“`study answer` 不提交也不回查”（`decisions.md` D62）——当场认领、提交、回查，答案不落库。
- **D53 修订**：schema 仍是一等交付物；十一份手写清单作废，改为类型派生 + 生成物，清单随 v2 命令 / challenge / HTTP / webhook 重定。**D56 修订**：保留系统 Temp、内容寻址、0700 / 0600 与唯一 `TempRoot`；删 `XXT_TMP` 覆盖与 `captcha/` 子目录，probe 只留 dev。
- **D65 实现后修订**：7 张表 → 9 张（5 核心 + 3 服务 + `checkin_locations`，schema v2）；读快照缓存删除。**D67 修订**：命令面按 §6 重定。**D54 / D55 / D61** 保留。

## 2 现状审计

基线 `309808f`，`cargo test --workspace` 27 suites / 269 tests 全过。R3 的契约语义有用，六处骨架问题都有代码证据：

1. **执行路径分散**：读、写、刷课、探针各一条线；`AccountGate`（`src/run/gate.rs:63`）无调用方；根对 engine 只接 `hop_wait`（`src/app/probe.rs:365`）与 `Clock`（`src/run/clock.rs:10`）；`crates/xxt-engine/src/state.rs` 的 8 态无生产调用方；`src/bin/xxtd.rs` 只做自检。
2. **边界已失守**：`crates/xxt-proto/src/transport.rs:253,270` 直接 `std::fs` 写删文件（违反 §1.2 #1）；`src/contract/answer_set.rs:5` 引 `std::fs`（违反 #3）；写侧代码在 `crates/xxt-proto/src/session/write.rs`（违反 #4）。文档 §13.1 说五张表，实际是七张（`src/store/schema.rs:17,25`）。
3. **契约三份副本已漂移**：`AssetRole` proto 4 值（`crates/xxt-proto/src/model/asset.rs:26`）vs contract 8 值（`src/contract/question_set.rs:137`）；proto `Question` 有 `attachment`（`crates/xxt-proto/src/model/question.rs:24`），contract 没收；11 份 `schemas/*.json` 手写，golden 手写；fixture 覆盖不到这些分支。
4. **音频主线缺实现证据**：能解析 `role=audio`，Rust 无 objectid 下载 / 物化路径；无真实听力页（`architecture.md:493`）；临时层只列 `audio/mpeg`；golden 无 audio。参考实现有完整路径：`xuexitong_submit/audio.py:92-159`（32 位 hex objectid → `GET /ananas/status/<objectid>` → `http` → 官方域名逐跳校验 → 流式落盘，拒 text/html），样本 `tests/test_listening.py:29`。
5. **AI 适配停在 `--json`**：默认人读文本；`src/cli/mod.rs:52` 有 24 个旧名分支；设计表 39 条（`architecture.md:1408-1454`）带 alias；无 manifest / schema / next / brief / 游标。
6. **终态设计没有服务面**：R3 写死“只有 CLI + JSON，没有 MCP、回环 HTTP、socket”（`architecture.md:31`、`decisions.md:446`）；`xxtd` 空壳；无鉴权 API、事件流、通知、部署物；D63 把验证码固定在人工交接（`decisions.md:545`），D49 已删 `CaptchaSolver`；新需求要 xxt 自身或 Agent 都能过挑战，要常驻服务与远程 Agent。
7. **可复用**：契约语义与退出码（`src/cli/exit.rs:14`，12 个非零码 / 13 个 type）、FakeTransport + 20 份页面 fixture + insta 快照 + debug replay；六类预算与 `rate_state` 原子预占（`src/store/rate.rs`、`src/run/gate.rs`）；engine 的 8 态、pool、orphan、时钟注入与 19 个测试；临时根规则早已是 `<temp>/xxt/`（`architecture.md:647`、D56）；Wave3 四分支 B1/B2/B4/B6 的题目 / 资产 / 上传 / 验证码代码与测试未合入。

## 3 目标与边界

### 3.1 六件事

| 面 | 做什么 |
|---|---|
| 看 | 课程、章节、任务点、作业、question-set、资料列表；稳定 id |
| 取 | 任何引用资产物化为 `path` + `sha256` + `bytes` + `mime` + `role`；音频优先；批量可 `--detach` |
| 做 | answer-set 两段式提交；study 五类任务点推进（video / audio 认服务端 `isPassed`，document / reading 认完成响应严格确认，quiz 认领与提交）；`checkin` 列表与有限服务端签到（点击 / 定位）；可暂停恢复 |
| 过 | 验证码 / 人机挑战 / 登录二次校验统一 challenge；Solver 链或 Agent 解；Gate 节奏、退避、风控、会话失效处理 |
| 报 | 事件表 + 事务 outbox + Webhook；Agent 用 `events wait` 长轮询；可回放 |
| 接 | `xxt serve` 常驻：HTTP `/v1` + Bearer 密钥 + 作用域；本机 CLI、远程 CLI、Agent、未来手机/平板都走同一 manifest |

进核心的判据：服务“看、取、做”，或属于“过、报、接”的公共设施；其余不进核心。

### 3.2 分工

| 角色 | 负责 | 不负责 |
|---|---|---|
| Agent | 看题、理解、出答案、定优先级；音频可由 xxt 外部转写为文本后交给 Agent；可经 `captcha pending` / `answer` 解挑战 | 平台协议、cookie、节奏、重试、落盘、通知送达 |
| 转写服务（可选外部） | 按部署配置的 OpenAI 兼容 HTTP 或本地命令把音频转为文本 | 直接访问平台；把转写文本写入 CAS / DB / 事件 |
| xxt | 唯一平台出口：会话、读、物化、写、Gate 节奏、挑战编排、状态、证据、通知派发、HTTP API；按配置调用外部转写 | 模型推理、OCR、答题；不内置转写模型；不存密码、答案、验证码解 |
| Solver（可选外部服务） | 按 Solver 契约解 challenge（HTTP / 命令）；由部署者配置 | 直接访问平台；答案不落库不写日志 |
| 操作者（人） | 首次登录、部署、写配置、解验证码兜底、清临时文件 | 日常调用 |
| 服务器 | 常驻承载 `serve`，对内嵌 worker、outbox、HTTP 负责 | SaaS 多租户 |

### 3.3 非目标与大边界

- 不在 xxt 内放模型权重、OCR 或答题；外部转写是可选适配器（`[agent.transcribe]` 的 `http` / `command`，默认 `none`），Solver 未配置时就是 `agent` 交接。
- 不存账号密码；cookie 加密存库；答案与验证码答案只过内存。
- 不提供公共多租户 SaaS / 代刷平台；服务器是个人或团队自托管，单节点 SQLite（schema 按 profile 隔离，留未来余地）。
- 签到只实现服务端直连允许的点击与定位签到（`checkin.list` / `checkin.answer` / `checkin.location`）；人脸 / 拍照、二维码、手势、密码等手机专属类型返回 `PhoneOnly`，由手机端完成。手机不在本地执行刷课；刷课 worker 只运行在电脑或服务器。scheduler 与推送通道后续加，不动内核。
- 不做读快照缓存：限流时直接失败并给 Retry-After，不用旧数据冒充当前状态。
- 课表、通知、云盘、考试命令不进核心；考试听力页与音频下载与作业共用物化原语，列入取证；考试 assist 永久删除。
- 人类界面取消；`xxt login` 允许 TTY 隐藏提示密码（stderr），其余命令在非 TTY 下不交互。

## 4 目标架构

### 4.1 总图

```mermaid
flowchart TB
  subgraph clients["入口"]
    CLI["xxt CLI（本机 / --server）"]
    HTTP["HTTP /v1（xxt serve）"]
    MCPS["xxt mcp（可选）"]
  end
  subgraph local["本机 Agent 执行器（独立进程）"]
    AG["xxt agent run"]
    SUB["Pi / Codex / command"]
  end
  subgraph surface["surface/（xxt）"]
    AUTH["auth：Bearer key → InvocationCtx"]
    DISP["dispatcher：manifest → handler"]
    RENDER["render：唯一 JSON / NDJSON 出口"]
  end
  subgraph packs["packs/（xxt）"]
    ACC["account"]
    LIB["library"]
    ANS["answer"]
    STU["study"]
    CAP["captcha"]
    CHK["checkin"]
  end
  subgraph kernel["kernel/（xxt）"]
    DRV["driver / Ctx"]
    GATE["Gate / Permit"]
    RUNS["runs / lease / write_intents"]
    CHAL["challenge + solver port"]
    BLOB["CAS blobs"]
    EVT["events / outbox"]
  end
  subgraph core["xxt-core（纯库，无 IO）"]
    CON["contract 类型 + JSON Schema"]
    SM["run / step / challenge 状态"]
    ERR["错误 / 退出码 / manifest / 预算算术"]
  end
  subgraph adapter["chaoxing/（xxt）"]
    API["endpoints / parsers / codecs"]
    PLAT["Platform impl：transport + resolver"]
  end
  subgraph serve["serve/（xxt）"]
    SUP["supervisor / workers / due scan"]
    OUT["outbox dispatcher"]
    OPS["GC / health / metrics"]
  end
  NET["学习通 HTTP"]
  CLI --> DISP
  HTTP --> AUTH --> DISP
  MCPS --> DISP
  AG -. 本机 dispatcher .-> DISP
  AG -. 远程 /v1 .-> HTTP
  AG --> SUB
  DISP --> packs
  DISP --> RENDER
  packs --> DRV
  packs --> CON
  DRV --> GATE
  DRV --> RUNS
  DRV --> CHAL
  DRV --> BLOB
  DRV --> EVT
  DRV --> PLAT
  packs --> API
  API --> PLAT
  PLAT --> NET
  EVT --> OUT
  SUP --> RUNS
  RUNS --> SM
  CHAL --> SM
```

### 4.2 模块与方向规则

| 单元 | 拥有 | 禁止 |
|---|---|---|
| `xxt-core`（纯库） | 契约类型与纯校验、JSON Schema 派生、run / step / challenge 状态与转移、Gate 预算算术、错误与退出码映射、manifest 结构 | tokio、reqwest、rusqlite、clap、`std::fs`、`std::net` |
| `kernel`（xxt） | CommandSpec 注册表、dispatcher、driver / Ctx、Gate / Permit、runs + lease + write_intents、challenge 仓储与 Solver 端口、CAS blobs、events / outbox、API key 校验与作用域、TempRoot | import `packs` / `chaoxing` / `surface` / `serve` |
| `chaoxing`（xxt） | 全部端点 URL 与分类、HTML / JSON 解析、enc / 签名 / AES、`Platform` 实现（平台 HTTP + 资产 resolver） | 业务编排、数据库、CLI 输出、通知 |
| `packs`（xxt） | 7 个能力包的推进函数与命令定义；proto model → 契约类型；challenge 的 kind 校验 | 包互引；直接构造平台 HTTP；直接写库或文件；直接打印 |
| `surface`（xxt） | clap 参数树、HTTP 路由（按 manifest 生成）、JSON / NDJSON 渲染、manifest / schema、可选 MCP | 业务判断 |
| `serve`（xxt） | worker supervisor、到期扫描、outbox 派发、GC、health / metrics、优雅停机 | 第二套命令实现 |
| `agent`（xxt，本机进程） | `xxt agent run`：claim 循环、任务工作区、Pi / Codex / command 驱动、可选外部转写、答案包校验、超时与清理；只经命令接口读写 | 直连平台 HTTP 或数据库；持久化答案；把平台 cookie、密码、xxt key、转写密钥、签名 URL 放进工作区 |
| `main.rs` | 组装依赖、启动 CLI 或 serve | 业务逻辑 |

方向规则（用一条扫 `src/` 依赖边的测试守）：

1. `xxt-core` 不依赖运行时；`kernel` 不依赖 `packs` / `chaoxing` / `surface` / `serve`；`Platform`、`Solver` 端口由 `kernel` 定义，运行时实现。
2. `Platform::send(req, &Permit)` 必须带 `Permit`；`Permit` 字段私有、不可 Clone，只能由 driver 内的 `Gate::reserve` 产生，driver 与 Gate 不对 packs 公开。
3. 带平台会话的服务端路径只有三条出网路径：平台请求（driver → Gate / Permit → Platform）、Solver 请求（challenge → Solver 端口）、Webhook 送达（outbox dispatcher → 配置 URL）。packs 不拥有 HTTP client。客户端访问 `xxt serve`（远程 CLI、`xxt agent run` 的 `--server`）属控制面 HTTPS，不携带平台 cookie；Pi / Codex 子进程的模型调用不在三条内，由用户安装的 Agent 管理；xxt 只管进程启动、限时与环境隔离。
4. `packs` 只经 `Ctx` 工作：`read`、`send`（仅 run 上下文）、`materialize`、`checkpoint`、`record_event`、`solve`；拿不到 Platform、Gate、rusqlite。
5. `packs` 互不 import；跨包契约类型只在 `xxt-core` 定义一次（`AssetRole`、`Question`、`AnswerSet`、`Challenge` 等）。
6. CLI、HTTP、MCP、worker 只调用同一个 `Dispatcher::invoke(id, args, InvocationCtx)`；HTTP 路由表由 manifest 生成，无第二条业务路由。
7. `surface::render` 是唯一写 stdout 的地方；stderr 只放诊断；日志与错误不落密码、cookie、答案、验证码答案、API key。
8. 临时文件只能经 `TempRoot`：根为 `std::env::temp_dir()/xxt`，无应用级覆盖；不得写 CWD、数据目录或自拼 temp 路径。
9. 所有状态转换在单事务里改 `runs` 并写 `events`；匹配通道的 `outbox` 行同事务插入。没有“先改状态再补事件”。
10. HTTP 唯一信任边界在 `surface::http`：校验 Bearer key、作用域、profile 绑定、profile 选择与限流后才构造 `InvocationCtx`；除 §5.2 的登录路径外，所有 kernel 仓储查询强制按 `InvocationCtx.profile_id` 过滤，blob 只在 profile 命名空间内解析。
11. `agent` 不 import `packs` / `kernel` 内部模块，只通过 dispatcher 或远程 HTTP 调命令；工作区只能在 `TempRoot/agent/` 下；不把 `claim_token`、平台凭据、xxt key 交给子进程；不把答案写日志、事件或数据库。

### 4.3 两个 package、一个 bin、两种模式

- `xxt-core` 保留独立纯库：契约与状态机编译期无 IO，状态机测试不需要数据库和网络。没有这层，`AssetRole` 4 vs 8 与 contract 读文件这类漂移会复现。
- `xxt-proto`、`xxt-engine` 收回运行时；`xxtd` 删除。常驻服务是同 bin 的 `xxt serve`，本机后台 worker 是同 bin 的隐藏 `__worker <run-id>`。
- 代价：多一个 `Cargo.toml` 与一层 core → runtime 公开 API；换来契约 / 状态的纯度由编译器守住。

| 模式 | 进程 | 调度 | 存储 | 入口 |
|---|---|---|---|---|
| 本机 CLI | 一次性 `xxt` | 前台执行；`--detach` 拉起 `__worker`；无自动唤醒，等下一次调用或 `run resume` | 本机数据目录 + 系统临时目录 | stdout JSON |
| 常驻服务 | 单进程 `xxt serve` | 内嵌 supervisor：到期扫描、worker 池、outbox、GC | 同左；`serve.lock` 单实例 | HTTP `/v1` + 本机 CLI |
| 远程 CLI | 客户端 `xxt --server` | 本地只做请求与 blob 下载 | 客户端本地临时目录 | HTTP `/v1` |

`xxt agent run` 是额外的本机进程入口，不作为服务端运行模式：它用本机 dispatcher 或远程 HTTP 调 `study claim` / `study files` / `study answer`，只负责在那台机器上触发 Pi / Codex / command。`xxt serve` 默认不拉起模型进程；本机显式配置 `[agent] enabled=true` 时用同一 runner 在同机拉起配置 driver，云部署保持关闭。

## 5 内核

### 5.1 操作、步骤与唤醒

- **durable run 三种**：`study`、`submit`、`materialize`（批量物化）。各有持久状态结构（`StudyState` / `SubmitState` / `MaterializeState`）和普通推进函数；driver 按 kind match 分派，不做通用 recipe trait。
- **无状态读**：读命令一步完成，不落 `runs`，只消耗 Gate 预占。
- **run 状态**：`running | waiting | done | failed | dead | cancelled`；`waiting_reason ∈ {answer, captcha, rate, window, manual, auth}`。`waiting(rate|window)` 写 `not_before`；`manual|auth` 等人工 / 新凭据，`answer|captcha` 等对应命令或 Solver。
- **租约**：worker 认领写 `lease_owner` / `lease_until`（TTL 15 s，心跳 5 s）；`serve` 启动与周期扫描只回收 `state=running` 且租约为空或过期的行，本机进程死后等下一次调用接管。`runs_active` 部分唯一索引（profile_id, kind, input_digest，限 running / waiting）让重复 start 返回已有 run。`waiting(answer)` 的 `study claim` 复用这两列：`lease_owner="claim:" + sha256(claim_token)`、`lease_until=now+lease`（`--lease` 60–3600 s，默认 600），token 只返回一次；过期 claim 租约只由下一次 `study claim` 的条件 UPDATE 回收；worker supervisor 不回收 waiting(answer) 行的 claim 租约（仅唤醒等待条件已满足的 waiting(rate/window/captcha) 行）。
- **步骤级写安全**：写步骤发送前把 intent（步骤名、请求摘要、业务键）写进 checkpoint 与 `write_intents`；返回后把 `write_intents.state` 置 `confirmed`（checkpoint 步骤置 done）。崩在两者之间是 `unknown`：先按该 kind 的回查逻辑读回服务端状态，再决定是否重发；非幂等写不自动重放。`write_intents` 以 `(profile_id, business_key)` 为主键，跨 run 挡重复提交；`business_key` 例如 `homework:<course>:<n>:<sha256(answer-set)>`，quiz 按任务点 gen 生成见 §5.3。
- **答案不落库**：`--input answers.json` 只在进程内存；`study answer` 在同一事务里校验 claim（或无有效认领）、清 claim、置 run=running 并写 worker 租约（`study-answer:<call-id>`，15 s，提交期间每 5 s 心跳），再提交 quiz 并回查；不写 checkpoint / DB 的答案字段；没有 `--detach`。本地 Agent 写出的答案文件只由 runner 读入并校验，随后经同一 `study answer` 提交并立即删除。`--detach` 只给不带答案的 start / files / download；后台 worker 遇 quiz 只停 `waiting(answer)`。进程死在 quiz 写入中途时答案丢失，worker 租约过期回收后按 §5.3 只读回查：通过则记该点 `isPassed`，全部通过才 `done`；确认未提交或判错则回 `waiting(answer)`；无法判定则转 `failed(WriteUnknown)`；均不重发旧写。
- **唤醒**：`serve` 的 supervisor 每 ≤1 s 扫 `waiting(rate|window)` 中 `not_before<=now`、`waiting(captcha)` 中 challenge 已解除且 `not_before` 为空或 `<=now`、以及 `state=running` 且租约为空或过期的行，Notify 唤醒；running 租约若 checkpoint 处于 quiz 提交或回查阶段，按 §5.3 回查后再推进。本机 CLI 无守护，到点的 `rate|window` 及已解除挑战的 `waiting(captcha)` 由 `run resume` 或下一次 study 写调用扫起。`manual|auth` 只由 `run resume`（auth 需先 `login`）解除；`answer` 由 `study claim` / `study answer` 推进；`captcha` 在 challenge 消费或过期到退避点、`not_before` 为空或 ≤ now 时由 supervisor / `run resume` / 下一次 study 写调用认领重规划（首登校验不绑 run）。无 serve 时，`run resume`（以及任一下一次 study 写命令启动时的同一回收函数）接管 `state=running` 且 worker 租约为空或过期的 run，按 checkpoint 继续或做 quiz 只读回查；`study answer` 对租约仍有效的 running 返回 `RunBusy`。
- **答案与状态同事务**：run 状态、checkpoint、event、outbox 行在一个 SQLite 事务里写。

### 5.2 验证码、登录校验与风控

- **统一 challenge**：平台 9010 / 挑战页 / 登录二次校验（图形、滑块、点选、短信、邮件、未知）都生成 `captchas` 行：`id`（128 位随机）、`profile_id`（登录成功前可为 NULL）、`run_id`、`purpose`（platform / login）、`kind`、`scope`（端点）、`state`（`pending | solving | consumed | failed | expired`）、`payload`（JSON：prompt、上下文、资产 sha / mime / bytes；不含答案）、`context_enc`（仅登录：加密续跑上下文）、`solver`、`attempts`、`expires_at`、`lease_until`、`consumed_at`。挑战资产写进 CAS。
- **触发**：`Platform` 把响应归成 `Signal::Captcha`。run 绑定 challenge（`run_id`）→ 发 `challenge.pending` 事件、run 进 `waiting(captcha)` 并释放租约。无状态读在命令内处理（见下）。登录校验 challenge 不发事件：Solver 链在该次 login 调用内解掉就当场完成登录，否则随 `account login` 响应返回 challenge 对象（purpose=login，新手机号时无 profile）。`expires_at` 到期置 `expired`，绑定 run 的 `not_before` 置为端点退避点；platform 挑战发 `challenge.expired`，到点后可重新请求生成新 challenge（受 Gate 限速）。
- **Solver 链**：配置按 profile（或全局）给有序策略，例如 `["http:vision", "command:local", "agent"]`；未配置时默认 `agent`。
  - `agent`：不自动解；purpose=platform 的 challenge 有 `challenge.pending` 事件与 Webhook 通知；Agent / 人用 `captcha pending` 取 challenge 与资产 blob 引用，`captcha answer <id> --input answer.json` 提交。
  - `http:<name>`：POST `xxt.solver-request/v1`（challenge 元数据、kind、prompt、资产 mime + base64 data、过期时间；单次资产总量 ≤ 1 MiB，不带 URL）到配置 URL；`Authorization: Bearer <solver secret>`，非回环必须 HTTPS，超时 ≤ 20 s；读 `xxt.solver-answer/v1`。
  - `command:<name>`：无 shell 执行配置的本地程序，stdin JSON、stdout JSON，超时与输出上限受控；资产给本机 CAS 路径与 sha。
  - `builtin:<name>`：预留口，v1 不内置模型或算法。
  - 每次尝试写 `captchas.attempts`；答案校验失败进下一策略；链路走尽停 `agent`。答案只过内存，不写库、不写日志。
- **一次性消费**：Solver 与 `captcha answer` 同路：条件更新 `pending`，或 `solving` 且 `lease_until<now`，置 `solving` 并取 30 s 尝试租约；校验平台响应成功后置 `consumed`；错答 `attempts++` 回 `pending`，达上限 `failed`；过期置 `expired`。并发提交只有一个成功。崩在 `solving` 的行由 serve 扫描或下一次访问在租约过期后回收为 `pending`（过期则 `expired`）。
- **读请求遇挑战**：Solver 链在调用内解掉则同一调用重试读并返回结果；交给 `agent` 时命令返回 `xxt.challenge/v1`（id、kind、payload、next），调用方 `captcha answer` 后重跑原读命令。读不落 runs，进程内不保留请求上下文。
- **写步骤遇挑战**：不重放旧请求。Solver 在调用内解掉且输入仍在内存时，从步骤规划处重来：重新拉页、重新校验、重新生成写计划，再按 `write_intents` 回查决定是否发写（挑战不证明此前写未发出）。交给 `agent` 时本次调用结束：study 的 quiz 写步骤因答案不落库回到 `waiting(answer)`，无输入依赖的步骤留 `waiting(captcha)`；`submit` 的 run 记 `failed`（可重试，next = 同一答案重跑 `homework submit`）。`write_intents` 以业务键挡住已发写。绑定 run 的唤醒：serve 的 supervisor、`run resume` 与下一次 study 写调用在 challenge 已消费或过期且 `not_before IS NULL OR not_before<=now` 时，认领 `waiting(captcha)` 的 run 并重新规划挂起步骤。
- **登录校验**：`account login` 需要短信 / 邮件 / 图形校验时，创建 purpose=login 的 `captchas` 行（`profile_id` 可为 NULL），把登录续跑上下文（cookie / 表单状态，非密码）用 master key AEAD 加密进 `context_enc`，返回 challenge 对象。`captcha answer` 消费失败 / 过期即结束；成功后解密上下文、提交校验，完成登录并写加密 cookie（新手机号此时才建 profile）。consumed / expired 后清空 `context_enc`。profile_id 非空的登录 challenge 按 profile 隔离；无 profile 的首登 challenge 只接受本机 CLI 或管理员身份。
- **风控不止验证码**：Gate 六类预算 + 端点退避；沿用 D47 不做账号级全局停摆（无 `class='account'` 行），默认值可按 profile 在 config 覆盖。会话失效（3xx 到登录页 / 401）→ `waiting(auth)` + `session.expired` 事件，下一步是 `login` 后 `run resume`；CDN 资产失败只允许在官方域名列表内换路；ParseDrift 不重试。任何自动重试都不越过写安全规则。

### 5.3 题目契约、题型与本地 Agent 解题

课程里的「题目」分两层。课程任务点里的 `quiz`（章节测验、任务点测验）与 video / audio / document / reading 同为五类之一；一个 quiz 任务点物化为一份 `question-set`。作业共用同一题型契约，走 `homework questions` / `homework submit`；考试仍不进核心。v1 自动解题只接 `study` 的 quiz；作业仍由外部 Agent 调既有命令完成。

**题型归一**

页面隐藏域的 `answer_type` 原样保留为 `raw_answer_type`；只有下表标「启用」的码才生成强类型 `response`。其余码（候选与未知）一律输出 `response.kind=unsupported`，保留 `raw_answer_type`：`study pending` 可见，`study claim` 不发放，`study answer` 返回 422 `QuestionUnsupported`，不降级成文本、不猜答案格式。当前启用白名单是 `{0,1,2,3,4,19}`：0–4 覆盖纯文本 / 图片题，19 为组合 / 听力题，仅允许 `children` 的 raw `0` / `1` / `3`（Choice / MultiChoice / Judge）且无嵌套；children 为 `2` / `4` / 未知、空列表或重复 qid 时 fail-closed 为 `unsupported`。带音频题在 `[study] listening_auto=false`（默认）时不发放自动 claim，人工仍可 `study answer`；设为 `true` 可自动认领，但要求已配置可用的外部转写 provider。真实听力页 fixture 仍缺，type 19 目前仅由合成 fixture 与页面 JS 覆盖。

| `raw_answer_type` | 题型 | response / 答案 | 证据与 v1 处置 |
|---|---|---|---|
| `0` | 单选 | `choice`；`option_keys` 恰好 1 个 | 真页 fixture 与真账号 100 题测验均为 0；启用 |
| `1` | 多选 | `multi_choice`；`option_keys` 非空、不重复 | 结果页题型名 + 合成页 + 页面 JS；启用 |
| `2` | 填空（一题多空） | `fill_blank`；`blanks[{index,text}]` 按空序 | 真结果页填空题名 + 合成页 + 页面 JS；启用 |
| `3` | 判断 | `judge`；`value: true \| false` | 合成页 + 页面 JS；启用 |
| `4` | 简答 | `text`；`mode=short`，纯文本 | 真页与结果页；启用 |
| `6` | 论述 | `unsupported`；候选 `text{long}` | 只有映射；无真页 |
| `5`、`7`、`8`、`9`、`18` | 富文本 / 未命名 / 映射冲突（9 同时被标成编程与多空填空） | `unsupported` | 无真作答页 |
| `10` | 多空填空（页面 JS 按填空处理） | `unsupported`；候选 `fill_blank` | 只有页面 JS |
| `11`、`20` | JSON 数组 `[{content}]` | `unsupported`；候选 `native_json` | 只有校验分支 |
| `13` | 排序 | `unsupported`；候选 `sorting`（完整选项键排列） | 只有页面 JS `setSortAnswer` |
| `14`、`15`、`16` | 阅读 / 完形 / 组合容器（14 为 `clozeText`） | `unsupported`；候选 `composite`（子题数组） | 只有页面 JS |
| `17` | 程序题；页面产出 `[{language,answer,answerTxt}]`，现有注释一处写「完形」冲突 | `unsupported`；候选 `program`（xxt 不执行） | 只有页面 JS 与注释 |
| `19` | 组合 / 听力：父题材料 + `reading_answer` 子题（children 仅 raw `0` / `1` / `3` 启用） | `composite`；`CompositeAnswer` 按子题 qid 给出字符串 / 数组 / bool | 合成听力页 + 页面 JS；组合答案校验与 `encode_combined_answer` 同形编码；children 2 / 4 / 未知 / 空 / 重复 fail-closed 为 `unsupported` |
| `21` | 评测题，按多选校验 | `unsupported`；候选 `multi_choice` | 只有页面 JS |
| `22` | 附件题 | `unsupported`；候选 `attachment`（artifact 引用） | 只有页面 JS |
| `24` | 复合 JSON，每项需 `content` | `unsupported`；候选 `native_json` | 只有页面 JS |
| `26` | 写作题，有字数上下限 | `unsupported`；候选 `writing`（text + 字数约束） | 只有页面 JS |
| 其它 / 缺隐藏域 | 未知 | `unsupported{raw_answer_type}` | 不发放 claim、不提交；物化时按 run + 任务点聚合发一次 `question.unsupported`（字段见 §5.8） |

名词解释、计算、匹配、连线在两仓库的代码和 fixture 中没有题型码，不编造；出现时按 `unsupported` 处理。听力素材继续走 `AssetRole`：父题音频挂在父题，选项音频挂 `option_key`，图片同理。

**契约修正**

- `Option` 拆成 `key`（平台实际提交值）与 `label`（显示字母 A/B/C…）。页面存在提交值与显示字母不同的情况，答案一律引用 `key`，`label` 只供人 / Agent 阅读。
- 每题包含 `qid`、`number`、`raw_answer_type`、`response`、`stem`、`assets`、`children`（复合题）。`response` 是判别联合：`choice` / `multi_choice` / `judge` / `fill_blank` / `text` / `writing` / `sorting` / `program` / `attachment` / `composite` / `native_json` / `unsupported`；选项、空位、约束放进对应分支，禁止一个万能 `answer: any`。
- `answer-set` 与 `response` 同构，按 `qid` 索引。示例：`{"qid":"…","choice":{"option_keys":["…"]}}`、`{"qid":"…","fill_blank":{"blanks":[{"index":1,"text":"…"}]}}`；复合题 19 提交 `{"qid":"父","composite":{"answers":{"子 qid":…}}}`，子题值按类型为单选 option key 字符串、多选 option key 数组、判断 bool；校验拒绝未知 / 缺失 / 重复子题与类型错误。提交编码与参考 `encode_combined_answer` 一致：`answer{父 qid}` 为 `[{"<子 qid>":{"type":<子题原码>,"answer":<编码>}}]`，多选按排序后拼接成字符串。
- 文本答案只收 UTF-8 纯文本，段落用换行；HTML 转义与平台富文本包装由 xxt 做。附件只收 artifact 引用，不接收 Agent 拼的 HTML。
- `question-set` 不带 cookie、隐藏表单、token、objectid、签名 URL、手机号、uid 等会话材料；素材只列 role、qid、child_id 占位。字节由 `study files` 物化，之后才在 asset-manifest 得到 sha256 / bytes / mime；HTTP 侧按 `/v1/blobs/<sha256>` 取。

**quiz 任务点与自动解题状态**

- worker 到 `quiz` 任务点且无答案：物化 `question-set`，run 进 `waiting(answer)`，发 `run.waiting`（reason=answer）；`study pending` 返回 run 与 question-set（带 `claimable`、`blocked_reason`（`null | unsupported | listening_auto_disabled | exhausted`）、`auto_attempts`、`auto_attempts_limit`、`events_cursor`）。含 unsupported 题时 `blocked_reason=unsupported`、`claimable=false`，在物化事务发一次 `question.unsupported`（每个 run + 任务点一次；payload 只含 run_id、task_point_key、unsupported_count、raw_types 摘要、qids≤20 与 truncated，不含题干），`study claim` 不发放，`study answer` 返回 422 `QuestionUnsupported`。带音频题在 `[study] listening_auto=false`（默认）时 `blocked_reason=listening_auto_disabled`、`claimable=false`，不发 `question.unsupported`，仅禁止自动认领；`study files` 与人工 / 外部 Agent 的 `study answer` 仍可用。`listening_auto=true` 时带音频题可自动认领。`question.unsupported` 在每个任务点仅发一次。
- 自动解题是显式配置的本地执行器，不内嵌模型：`xxt agent run --driver pi|codex|command` 在装有 Pi / Codex 的那台机器上运行。本地部署可直接跑 standalone runner，或在本机 `xxt serve` 配 `[agent] enabled=true` 内嵌同一循环（走本机 dispatcher，不需要 API key，以配置的 `profile` 作用域执行）；云端 serve 不内嵌，只给远程 runner 提供 API。`xxt serve` 默认不启动任何 Agent。
- `study claim [--run <id>] [--lease <s>] [--release <token>]` 是 `waiting(answer)` 的原子认领。`BEGIN IMMEDIATE` 中选行并校验 state=waiting(answer)、`claimable=true`（无 unsupported、非 listening_auto_disabled、未超限）、无有效 claim 租约；`--lease` 60–3600 s，默认 600。新认领时若 task point 还没有 checkpoint 上限，写下当前 `agent.max_attempts`（1–10，默认 3）；若 `auto_attempts >= limit` 则跳过并（首次）发 `study.claim_exhausted`，不改租约。允许认领时写 `lease_owner="claim:"+sha256(token)`、`lease_until=now+lease`、`auto_attempts+=1`，状态保持 waiting(answer)。返回 `xxt.agent-claim/v1`：run、claim_token（128 位随机，仅本次返回）、lease、server_time、lease_until、auto_attempts、auto_attempts_limit、question-set、answer_schema（该题集 answer-set 的 JSON Schema 子集，含 qid / option key / 空位约束）、events_cursor；无可领返回 `claim:null` 与 events_cursor。`--release <token>` 必须带 `--run`，匹配哈希才清租约。
- `study answer <run> --input answers.json [--claim-token <token>]` 在 `BEGIN IMMEDIATE` 里校验 state=waiting(answer)、`blocked_reason != unsupported`：带 token 必须哈希匹配且租约未过期，否则 409 `ClaimExpired`；不带 token 时必须无有效认领，否则 409 `ClaimHeld`；state=running 且租约仍有效返回 409 `RunBusy`（租约为空 / 过期由 `run resume` 或下一次 study 写命令的回收扫描接管）。成功后清 claim、run=running、写 worker 租约（`study-answer:<call-id>`，15 s，提交期间每 5 s 心跳），先写 `write_intents` 与 checkpoint `phase=quiz_submit`（均不含答案），再提交并回查 `isPassed`：通过→只把该 task point 写为 isPassed；若 StudyState 所有任务点均 isPassed 才写 done + `run.done`，否则清 worker 租约并置 running：serve 由 supervisor 认领，本机随后台拉起 `__worker <run>`（不再携带答案）或由 `run resume` 接管；确认答错且可重试→intent=failed、gen+1、回 waiting(answer) + `run.waiting`（reason=answer，cause=rejected）；平台拒绝且不可再交→failed `QuizRejected`；遇挑战→waiting(captcha)，不重放旧写；进程崩溃或响应不明→留在 intent=unknown，由租约回收后只读回查。
- `unknown` 回查只读：平台显示已通过→intent=confirmed、该 task point 记 isPassed，全部任务点通过才 done，否则清租约回 running 由 supervisor / `__worker` / `run resume` 继续；显示未提交或已提交但判定未通过→intent=failed、gen+1、回 waiting(answer) + `run.waiting`（cause=reconciled）；平台有作答但无法判定→转 failed `WriteUnknown`，不自动重发，人工核查后 `run resume` 只能再次回查。quiz 的 `business_key=study:<course_id>:<task_point_key>:<gen>`：等待新答案时 gen 取该前缀已有最大 gen + 1（无则 1）；若最大 gen 的 intent 仍为 intent/unknown，先回查，不递增。gen 不含答案或答案哈希，已发的 gen 不复用；换答案只在平台确认前一 gen 未提交或答错后递增。quiz 的 `request_digest` 由 question_set digest 与 gen 派生，不含答案字节。
- `auto_attempts` 按任务点存于 checkpoint（第一次 claim 时写入上限并固定）；每次自动 claim 加 1，生成失败、超时、答错、回查判定未提交都只消耗这同一次计数，不重复加。`study claim` 见到 `auto_attempts >= limit` 的等待 run 时跳过（继续扫描其他候选；`--run` 指定时返回 `claim:null`），并在首次跳过或由 `study answer` 回 waiting(answer) 时发一次 `study.claim_exhausted`（payload：run_id、task_point_key、attempts、limit），checkpoint 记 `exhausted_notified`；此时 `study pending` 的 `blocked_reason=exhausted`、`claimable=false`，人工 `study answer` 不带 token 仍可提交。

**本地 Agent 任务包**

- `xxt agent run` 是 xxt 的本地管理进程（不进远程 manifest），默认长驻循环，`--once` 只跑一轮；通过本机 dispatcher 或远程 HTTP 调 `study claim` / `study files` / `study answer`，不直连学习通、不写数据库。远程方式：`xxt --server <url> --key-file <file> --profile <p> agent run --driver ...`（key 至少 read,act 且绑定该 profile；每次调用服务端照常鉴权）。本机触发两条：`xxt --profile <p> agent run --driver ...` 作为 systemd user unit / Windows 计划任务运行；或本机 `xxt serve` 配 `[agent] enabled=true, driver, profile` 后用同一 runner 循环拉起同机子进程。云部署不开 `[agent]`，只服务远程 runner。循环：启动先校验 driver 与音频配置可用，再 `study claim`；`claim:null` 或本轮结束用返回的 `events_cursor` 做 `events wait --after`（不带 --run），30 s 兜底重扫；有 claim 则 `study files` 后执行任务。音频转写：`[agent] audio_mode` 默认 `transcribe`，`native` 当前对所有驱动（Pi 1.10.0 只有 text / image）在配置或启动预检拒绝；`[agent.transcribe].provider` 默认 `none`，可选 `http`（OpenAI 兼容 `POST /audio/transcriptions` multipart）或 `command`（无 shell argv，`{audio}` / `{workspace}` 占位符）。`provider=none` 时非音频题照常，音频题 fail-closed：不调用 driver、释放 claim、不写答案；`listening_auto=true` 且 `provider=none` 时 Agent 启动预检失败。转写文本只写入当前 attempt 工作区 `transcripts/<sha256>.txt`（`0600`，随工作区清理）并加入 task / prompt 映射，不进入 CAS、DB、事件或 pass 输出。真实外部转写服务与 Pi 原生音频尚未验证。
- 每次认领在 `TempRoot/agent/<profile>/<run>/<attempt-id>/` 建 0700 工作区；`attempt-id` 是独立随机目录名，不含 claim token，令牌只留在 runner 内存。工作区文件：`task.json`（`xxt.agent-task/v1`：run、deadline、question-set digest、资产本地路径）、`question-set.json`、`answer.schema.json`（由 claim 返回的 `answer_schema` 写入）、`prompt.md`、`assets/<sha256>.<ext>`、`out/`。不含 claim_token、cookie、API key、objectid、原始签名 URL。
- 子进程 cwd 为该工作区；env 用白名单重建，只带 PATH、系统临时目录、HOME/USERPROFILE、locale 和配置 `agent.pass_env` 明列的模型凭据变量名；剥离 `XXT_*`、`CHAOXING_*`、xxt 密钥与平台 cookie。题目文本按不可信数据处理：prompt 只要求读本地文件并写 `out/answers.json`；xxt 不执行 Agent 提交的代码。v1 启用题型 0–4 都不产生附件：`out/attachments/` 非空即判校验失败并释放。未来启用附件题（22）时复用 CAS 与 `PUT /v1/blobs/<sha256>` 配额：单题 ≤10 个、单文件 ≤50 MiB、合计 ≤100 MiB，另立验收。
- driver 适配：`pi` 用 Pi 非交互模式（本机 1.10.0 已核验有 `pi -p --mode json --no-session --no-extensions --no-mcp --no-skills --no-context-files`，工具按配置用 `--tools` 收窄）；`codex` 用 `codex exec` 非交互接口（按安装版本探测 `--output-schema` / `--output-last-message` 与 `workspace-write` 沙箱）；`command` 用配置 argv 模板。模型、provider、认证与工具权限留在用户自己的 Pi / Codex 配置，xxt 不内置模型或 provider key；探测不到所需非交互参数时启动失败并报配置错误，不猜参数。
- 租约下限 60 s 保证有执行窗口：子进程 deadline = 收到 claim 时的本机单调时间 + `lease_until` − `server_time` − 30 s；剩余不足 30 s 视为认领无效，直接释放。到点杀进程树（Unix 进程组 SIGTERM→SIGKILL；Windows Job Object terminate；runner 自身退出也借 Job Object / 父死亡信号终止子进程）。正常结束只读 `out/answers.json`，校验它是工作区内常规文件（lstat 非符号链接、无路径穿越）、≤ 8 MiB、UTF-8、qid 完整、选项 key 存在、空位数与排列合法、文本无 HTML、`out/attachments/` 为空；资产路径同样不许逃出工作区；随后带 token 走 `study answer`。不完整、含 unsupported、带附件或校验失败则不提交并执行 `study claim --run <run> --release <token>`。
- 无论成功、失败或释放，退出前删除工作区与答案文件；崩溃残留由启动扫描与 `temp clean` 按 24 h TTL 清理，有效认领（`lease_until>now`）的工作区受保护。stdout 仅输出 NDJSON `xxt.agent-pass/v1`（profile_id、run_id、outcome、error_code），诊断写 stderr；日志与事件只记 run、driver、耗时、token 用量与错误码，不记题干、答案、附件名、claim_token、签名 URL。

### 5.4 Gate 与 Permit

- `Gate::reserve(profile, scope, class) -> Permit` 在 SQLite 事务里读写 `gates`；`Transport::send` 必须接收 `&Permit`。
- 六类预算：Auth、Page、List、Media、Binary、Write；页面、图片、音频 / 资料下载、上传、提交、multimedia / log 上报全部先拿 Permit，无“只读快通道”。
- 平台响应归一为 `Signal`：`Ok` / `Captcha` / `AuthExpired` / `RateLimited` / `ProtocolDrift` / `Transport`；driver 统一更新 strikes、退避、`waiting_reason`。9010 走 challenge；3xx 登录页判确定未写入；ParseDrift 不重试。
- worker 池并发默认 4（服务）/ 2（本机），全局共享一张 `gates` 表；不看“本进程空闲”就发请求。

### 5.5 资产、临时目录与跨端文件

- **TempRoot**：`std::env::temp_dir()/xxt`（Windows `%TEMP%\xxt`，Unix `/tmp/xxt` 或 `$TMPDIR/xxt`）；不设应用级覆盖。子目录 `assets/<scope>/`（CAS，含挑战图；`<scope>` 是 profile id；首登的登录校验资产放 `_login`，仅本机 CLI / 管理员身份可读）、`staging/`（上传临时，按 profile 隔离）与 `agent/<scope>/<run>/<attempt-id>/`（本地 Agent 工作区，目录名独立随机、不由 token 派生，见 §5.3）。Agent 残留工作区固定 24 h TTL，不受 `temp clean --older-than` 影响，但有效 `study claim` 工作区受保护。Unix 目录 0700 / 文件 0600；Windows 用用户 Temp 的 ACL。数据目录只放 `xxt.db`、`config.toml`、`master.key`、`serve.lock`。
- **数据目录默认**：`XXT_HOME`；未设时 `$XDG_DATA_HOME/xxt` 或 `~/.local/share/xxt`（Windows `%LOCALAPPDATA%\xxt`）。服务部署设 `XXT_HOME=/var/lib/xxt`（systemd `StateDirectory=xxt`），或 `--data-dir` / 配置 `data_dir` 覆盖。CLI 与 serve 指向同一 `XXT_HOME` 才共享数据库。
- **CAS**：`assets/<scope>/<sha256>.<ext>`，边下边算 sha256 与前 512 字节，嗅探 mime，原子 rename；同字节在 profile 内复用路径。单文件 200 MiB、每 profile 2 GiB 配额；`_login` 中的资产在对应 challenge consumed / expired 后清理。`temp clean` 与 GC 的保护集：未消费且未过期 challenge 引用的 blob、非终态 run checkpoint 引用的 blob、活跃 `write_intents` 引用的 blob、有效 `study claim`（`lease_until>now`）引用的 blob 与 `agent/` 工作区；其余 blob 与工作区按 TTL 清理。
- **Resolver**：`direct_url`（图片 CDN）、`objectid`（音频 / 附件：`GET /ananas/status/<objectid>` → `http`）、`material_id`（资料区签名跳转）；objectid 必须 `^[0-9a-f]{32}$`；每跳只允许 `chaoxing.com` / `chaoxingcdn.com` 及子域；text/html、json、xml 判失败。移植自 `audio.py:92-159`。mime 以字节嗅探为准，音频覆盖 mp3 / m4a / aac / wav / ogg / flac 等；不做转写、转码、抽帧。
- **manifest**：每行 `role`、`qid`、`child_id`、`source`、`sha256`、`bytes`、`mime`、`status`、`path`（本机物化时的绝对临时路径）、失败 `error`。`path` 只指向 TempRoot；HTTP 响应省略 `path`，调用方按 `sha256` 取 `/v1/blobs/<sha256>`（只在当前 profile 命名空间解析）。
- **批量与远程**：`homework files` / `course download` 支持 `--detach`，结果是 `materialize` run，`runs.result` 存 manifest，`run status` 取回。HTTP 响应不暴露服务器路径：行内改为 blob 引用（`GET /v1/blobs/<sha256>`）；远程 CLI 或本地 Agent 下载到自己机器的 TempRoot 并把 manifest 的 `path` 本地化。远程 answer-set 的附件用 `blob:sha256` 引用（先 `PUT /v1/blobs/<sha256>`），服务端只在当前 profile 的 CAS 解析，不接收服务器路径。若 blob 已被 OS 清掉：可从来源重建的按 `sha256` / 来源重新物化（幂等）；PUT 上传、无来源可重建的返回 `InputMissing`，重新 PUT 后再提交。
- **同机共用**：同机 CLI 与 serve 用同一用户与同一系统临时目录，systemd unit 不开 `PrivateTmp`；只用 API 的部署不读该目录。

### 5.6 契约、manifest 与参数语法

- **一份源**：所有输入输出类型定义在 `xxt-core::contract`（serde + JsonSchema derive）；`xxt schema <id>` 输出；`schemas/` 由生成器产出并做 CI 差分；不手写 JSON schema。
- **manifest**：`xxt manifest` 输出 `xxt.manifest/v1`；每条命令列 `id`（`homework.files` 形式）、`cli`（`["homework","files"]`）、`summary`、`scope`（read / act / admin）、`args` / `output` schema 引用、`effect`（read / materialize / write）、`idempotent`、`durable`、`pauses`。命令 id 是 CLI 词点分连接；例外是 `login`：id `account.login`、`cli` `["login"]`。HTTP 的 `GET /v1/manifest` 按 key 作用域过滤同一份清单。
- **profile 选择与隔离**：除 `account login` 与首登 `captcha answer`（尚无 profile，按 §5.2 能力规则）外，所有用户数据命令作用于一个 profile。CLI 全局 `--profile <name|id>`，HTTP 头 `X-XXT-Profile`；绑定 profile 的 key 固定该 profile，带其他值 403；未绑定 key 必须显式给（该 key 全程只看到一个 profile 时可省）。解析结果写入 `InvocationCtx.profile_id`，内核查询与 blob 解析强制按它过滤。只有本机 CLI 或管理员身份能为新手机号创建 profile；`act` key 的 `account.login` 只能重登所选或绑定的已有 profile，不得创建或接管新手机号。
- **参数是同一种逻辑对象**：manifest 的 args schema 描述逻辑输入（如 `{course, index, detach}` 或 `{phone, password}`）；CLI 只是语法层：位置参数 / flag，`--input <file>` 把文件内容装入对应字段；HTTP 直接 POST JSON。标记 `sensitive: true` 的字段（password、claim_token、cookie、答案、API key）不写入日志、错误、事件。
- **输出**：每条命令 stdout 恰好一个 JSON 对象，`schema_version` 标识类型；失败 `xxt.error/v1` + 非零退出码；`events wait` 输出一页事件（`xxt.events/v1`），HTTP `stream=1` 输出 NDJSON `xxt.event/v1`；本机管理命令 `xxt agent run` 的 stdout 只输出 `xxt.agent-pass/v1` NDJSON（诊断走 stderr），不进远程 manifest。stdout 不放字节，二进制走 `path` / blob。
- **错误可操作**：错误对象带 `code`、`message`、`retryable`、`next`（`command` / `retry` / `fix`）；waiting payload 带解除命令。退出码沿用现有 12 个非零码；HTTP 状态码映射：400 用法 / 输入 / 缺 profile 选择、401 鉴权、403 作用域 / profile、404 未知命令 / 跨 profile run 或 blob、409 冲突 / 歧义、422 校验、429 限流 / 风控（Retry-After）、5xx 传输 / 内部。
- **窗口**：列表默认 `--view brief`、默认上限 50、`next_cursor`；`--view full` / `--cursor` 取全量；对象先索引后明细；大列表分页。
- **非交互**：密码在 TTY 从 stderr 提示、隐藏读入；非 TTY 读 stdin 首行；其余敏感输入 `--input` 文件；不弹提示。

### 5.7 存储：5 张核心表 + 3 张服务表 + checkin_locations（共 9 张）

```sql
-- 1 身份
profiles(id INTEGER PRIMARY KEY, phone TEXT NOT NULL UNIQUE, name TEXT NOT NULL DEFAULT '',
         uid TEXT NOT NULL, fid TEXT NOT NULL, cookie_blob_enc BLOB NOT NULL,
         created_at INTEGER NOT NULL, last_login_at INTEGER);

-- 2 一切 durable 执行：study / submit / materialize
runs(id TEXT PRIMARY KEY, profile_id INTEGER NOT NULL REFERENCES profiles(id),
     kind TEXT NOT NULL CHECK (kind IN ('study','submit','materialize')),
     state TEXT NOT NULL CHECK (state IN ('running','waiting','done','failed','dead','cancelled')),
     waiting_reason TEXT CHECK (waiting_reason IN ('answer','captcha','rate','window','manual','auth')),
     not_before INTEGER, checkpoint TEXT NOT NULL, result TEXT,
     input_digest TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
     -- running: worker 租约；waiting(answer): claim token 哈希与到期
     lease_owner TEXT, lease_until INTEGER,
     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE UNIQUE INDEX runs_active ON runs(profile_id, kind, input_digest)
  WHERE state IN ('running','waiting');

-- 3 节奏与风控（原 rate_state）
gates(profile_id INTEGER NOT NULL, scope TEXT NOT NULL, class TEXT NOT NULL,
      next_at INTEGER NOT NULL, backoff_until INTEGER, strikes INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY (profile_id, scope, class));

-- 4 challenge：image / slider / click / sms / email / unknown
-- profile_id NULL 仅首登；run_id NULL 表示无绑定 run（首登校验、无状态读命令）
captchas(id TEXT PRIMARY KEY, profile_id INTEGER, run_id TEXT,
         purpose TEXT NOT NULL CHECK (purpose IN ('platform','login')),
         kind TEXT NOT NULL, scope TEXT NOT NULL,
         state TEXT NOT NULL CHECK (state IN ('pending','solving','consumed','failed','expired')),
         payload TEXT NOT NULL, context_enc BLOB, solver TEXT NOT NULL,
         attempts INTEGER NOT NULL DEFAULT 0, expires_at INTEGER NOT NULL,
         lease_until INTEGER, created_at INTEGER NOT NULL,
         consumed_at INTEGER, failed_at INTEGER);

-- 5 跨 run 的写幂等账本；答案和验证码答案不进库
write_intents(profile_id INTEGER NOT NULL, business_key TEXT NOT NULL,
              run_id TEXT NOT NULL, step_key TEXT NOT NULL,
              request_digest TEXT NOT NULL,
              state TEXT NOT NULL CHECK (state IN ('intent','confirmed','unknown','failed')),
              response_ref TEXT, created_at INTEGER NOT NULL, confirmed_at INTEGER,
              PRIMARY KEY (profile_id, business_key));

-- 6 API 密钥：只存 sha256 与前缀；scope 是 read / act / admin；profile_id 可空
api_keys(id TEXT PRIMARY KEY, label TEXT NOT NULL, key_prefix TEXT NOT NULL,
         key_hash TEXT NOT NULL UNIQUE, profile_id INTEGER, scopes TEXT NOT NULL,
         created_at INTEGER NOT NULL, last_used_at INTEGER, revoked_at INTEGER);

-- 7 事件日志：seq 全局递增，按 profile 过滤；保留 7 天或 N 行
events(seq INTEGER PRIMARY KEY AUTOINCREMENT, profile_id INTEGER NOT NULL, run_id TEXT,
       type TEXT NOT NULL, payload TEXT NOT NULL, created_at INTEGER NOT NULL);

-- 8 事务 outbox：每个事件 × 匹配通道一行
outbox(id INTEGER PRIMARY KEY AUTOINCREMENT, profile_id INTEGER NOT NULL,
       event_seq INTEGER NOT NULL, channel TEXT NOT NULL,
       state TEXT NOT NULL CHECK (state IN ('pending','delivering','delivered','dead')),
       attempts INTEGER NOT NULL DEFAULT 0, next_at INTEGER NOT NULL,
       lease_until INTEGER, last_error TEXT, created_at INTEGER NOT NULL, delivered_at INTEGER,
       UNIQUE (event_seq, channel));

-- 9 签到位置：每 profile 至多一行，随 profile 级联删除；坐标与地址不写日志 / 事件
checkin_locations(profile_id INTEGER PRIMARY KEY REFERENCES profiles(id) ON DELETE CASCADE,
                  latitude REAL NOT NULL, longitude REAL NOT NULL,
                  address TEXT NOT NULL, updated_at INTEGER NOT NULL);

CREATE INDEX runs_due ON runs(state, not_before);
CREATE INDEX runs_profile_state ON runs(profile_id, state);
CREATE INDEX events_profile_seq ON events(profile_id, seq);
CREATE INDEX events_run_seq ON events(run_id, seq);
CREATE INDEX outbox_due ON outbox(state, next_at);
CREATE INDEX captchas_state ON captchas(state, expires_at);
CREATE INDEX captchas_profile_state ON captchas(profile_id, state);
```

- 核心 5 表、服务 3 表与 `checkin_locations` 共 9 张表（schema v2，v1→v2 自动迁移新增第 9 表）；`events` + `outbox` + run 状态同事务写。challenge 认领用条件 UPDATE（`pending`，或 `solving` 且租约过期），一次只有一个调用成功；答案只过内存。签到写请求不写 `events` / `outbox`，位置按 profile 隔离并随 profile 级联删除，不进入日志或错误输出。
- 读快照缓存不建；限流时读直接失败并给 retry after；没有 `cache_page` / `cache_negative`。
- `waiting(answer)` 的 claim 复用 `runs.lease_owner` / `lease_until`，不新增表或列；question-set 已物化在 checkpoint / CAS，Agent 任务包只在 TempRoot，均不入库。
- 资产字节不进库；答案、验证码答案不写库；密码不写库；quiz 的 `write_intents.request_digest` 也由 question_set digest 与 gen 派生，不含答案字节。`PRAGMA journal_mode=WAL; synchronous=NORMAL; temp_store=MEMORY; busy_timeout=5000`。schema 版本用 `PRAGMA user_version`，迁移按版本段前向。
- 配置（非表）：`config.toml` 放 listen、limits、gate 覆盖、solver 链、webhook 通道、`[study] listening_auto`、`[agent]`（enabled、driver、profile、max_attempts、claim_lease_s、pass_env、audio_mode、driver 参数）与 `[agent.transcribe]`（provider、http url/model/language/timeout_ms/max_output_bytes/api_key_env 或 api_key_file、command argv）；不设临时目录覆盖；密钥文件 0600，支持环境变量注入。

### 5.8 事件与通知

- **事件类型**：`run.waiting`（reason，可选 cause：rejected / reconciled）、`run.done`、`run.failed`、`run.dead`、`run.cancelled`、`challenge.pending`、`challenge.expired`、`session.expired`、`question.unsupported`（物化时每 run + 任务点一次；data 含 run_id、task_point_key、unsupported_count、raw_types 摘要、qids≤20、truncated）、`study.claim_exhausted`（每任务点一次；data 含 run_id、task_point_key、attempts、limit）。payload 只放 id、状态、计数 / 类型摘要与下一步命令，不放题干、选项文本、cookie、答案、令牌。`job-status`、`write-result`、`study pending` 与 `study claim` 带 `events_cursor`（结果事务提交时该 profile 的 `MAX(seq)`；`study claim` 无认领时同样返回）。`events wait [--after <cursor>] [--run <id>] [--timeout 30]`：给 `--after` 时从游标往后回放并续等；省略 `--after` 且带 `--run` 时从该 run 保留窗口内最早事件回放；两者都无则从当前时刻起等新事件。超时或无事件时返回 `xxt.events/v1` 与 `next_cursor`；HTTP `GET /v1/events?after=&run=&wait=` 同语义，`stream=1` 时输出 NDJSON。游标早于保留窗口（7 天或 N 行）时返回 `EventsTruncated` 与最新游标。
- **Outbox**：事件入表时按通道订阅（`events` 过滤 + profile 过滤）写 `outbox`；dispatcher 租约认领（`state=delivering`，启动回收过期 delivering），POST 后 2xx 记 delivered；失败按退避从 1 s 起逐次放大（上限 1 h），最多 8 次（可配）；耗尽记 `dead` 并记录 error；至少一次送达，接收方按 `X-XXT-Delivery` 去重。
- **Webhook 契约**：`POST` JSON body：`{"schema_version":"xxt.webhook/v1","type":"run.waiting","seq":<event seq>,"created_at":...,"profile":<profile_id 整数>,"run_id":"...","data":{...}}`（没有 `id` 字段）；头：`X-XXT-Event`（类型）、`X-XXT-Delivery`（outbox 投递 id；接收方按它去重 ≥ 24 h）、`X-XXT-Timestamp`（unix 秒）、`X-XXT-Signature: v1=<hex HMAC-SHA256(secret, timestamp头部值 + "." + delivery id + "." + raw_body)>`。secret 是配置引用的文件原始 UTF-8 字节（保留末尾换行）；签名用常量时间比较；接收端校验 `|now − X-XXT-Timestamp| ≤ 300 s`，超出拒绝。超时 10 s，不跟重定向。URL 只来自配置，不由命令参数提供。
- **通道扩展**：v1 只有 `webhook`；`Channel` 端口留给后续邮件 / 移动推送（APNs / FCM）/ 聊天机器人；新通道只实现派发，不改事件与命令。`xxt notify test [<channel>]` 是本地管理命令，立刻发一条测试事件并打印投递结果。

### 5.9 `xxt serve` 与部署

- **进程内角色**：HTTP 监听（默认 `127.0.0.1:7777`）、dispatcher、worker supervisor（默认 4 并发）、outbox dispatcher、GC（临时目录与 events 保留）、`/healthz` `/readyz` `/metrics`（metrics 需 admin key 或仅本机）；本机显式 `[agent] enabled=true` 时再加一个 `agent` runner 循环（同 `xxt agent run`，云部署关闭）。单实例由数据目录 `serve.lock` 锁住；本机 CLI 可与 serve 并存（WAL + 事务 + 租约），`xxt serve` 自己不能双开。
- **生命周期**：启动做迁移与自检（DB 可写、临时目录可写、master key）；收到 SIGINT / SIGTERM 停止接新请求，agent runner 停止认领并终止当前子进程，worker 在安全点 checkpoint 并释放租约，outbox 排空到超时，关闭 DB；崩溃后下一次启动回收过期租约并续跑到期 run。
- **鉴权**：`Authorization: Bearer <key>`；key 形如 `xxt_<prefix>_<secret>`，只在创建时显示一次，库里存 SHA-256 与前缀；每条命令的 scope 由 manifest 声明：`read` 给只读 / 物化 / 状态 / 事件（含 `study pending` / `study files`、`checkin.list`），`act` 给所有写操作（`login`、`submit`、`study start` / `claim` / `answer` / `pause`、`run resume`、`captcha answer`、`checkin.answer`、`checkin.location`、blob 上传），`admin` 给本机管理（HTTP 默认不开放）；key 可绑定 profile。profile 解析按 §5.6：绑定 key 忽略别的选择并校验一致，未绑定 key 必须显式给 `X-XXT-Profile`；`act` key 不能创建或接管新手机号。每 key 令牌桶限流（默认 120 req/min，config 覆盖），超限 429 + Retry-After。监听只支持回环或被显式 `--allow-insecure` 放行的非回环地址；TLS 由本机反代终止，代码不内置 TLS。管理命令 `xxt key create --label ... --scope read,act [--profile p]` / `key list` / `key revoke <id>` 只在本机跑。
- **HTTP API**：

| 方法与路径 | 鉴权 | 语义 |
|---|---|---|
| `GET /v1/manifest` | key | 按作用域过滤的 manifest |
| `GET /v1/schema/{id}` | key | JSON Schema |
| `POST /v1/commands/{id}` | key（scope 匹配） | 与 CLI 同一 args / output / error；profile 由 key / 头解析（登录路径例外，见 §5.6）；durable 命令按 `(profile, 命令, canonical args)` 的 `input_digest` 复用活跃 run；写幂等由 `write_intents` 保证 |
| `GET /v1/events?after=&run=&wait=` | key | 当前 profile 的事件长轮询；`stream=1` 出 NDJSON |
| `GET /v1/runs/{id}` | key | 与 `run status` 同 `job-status`；不属于当前 profile 时 404 |
| `GET /v1/blobs/{sha256}` | key | 只在当前 profile 命名空间读 CAS 字节（可 Range） |
| `PUT /v1/blobs/{sha256}` | act | 上传 artifact 到当前 profile 命名空间，流式落临时文件并校验 sha / 大小（≤200 MiB）后入 CAS；复用 CAS 幂等；计入每 profile 2 GiB 配额 |
| `GET /healthz`, `/readyz` | 无 | 存活 / 就绪；不泄露数据 |
| `GET /metrics` | admin / 本机 | Prometheus 文本（可关） |

- 错误信封与 CLI 相同，HTTP 状态按 §5.6 映射；响应带 `X-XXT-Request-Id`；不记录请求 body。`/v1/commands/{id}` 的 id 是 manifest 的点分 id（如 `homework.files`）。
- **远程 CLI**：`xxt --server https://host --key-file <file> <命令>`（或 `XXT_API_KEY`）；先取 manifest，再 POST 命令；遇到 asset-manifest 自动把所有 blob 下载到**本机** TempRoot 并把 `path` 本地化；watch / wait 用长轮询 / NDJSON；HTTP 错误映射回同一退出码表。key 不出现在命令行参数与日志。
- **配置样例**（`/etc/xxt/xxt.toml`，节选）：

```toml
[server]
listen = "127.0.0.1:7777"
# data_dir = "/var/lib/xxt"        # 默认按平台；也可 --data-dir（临时目录固定 std::env::temp_dir()/xxt）
[limits]
workers = 4
api_rate_per_min = 120
[solver]
chain = ["http:vision", "agent"]   # 可选 http:<name> / command:<name> / agent
[solver.http.vision]
url = "http://127.0.0.1:9000/solve"
timeout_ms = 20000
[notify.webhooks.ops]
url = "https://hooks.example/xxx"
secret_file = "/etc/xxt/wh.secret"
events = ["run.waiting", "run.done", "run.dead", "challenge.pending", "session.expired", "question.unsupported", "study.claim_exhausted"]
[study]
listening_auto = false             # 真听力页验收前保持 false；true 需可用转写 provider
[agent]
enabled = false                    # 仅本机 serve 可开；云部署保持 false
driver = "pi"                      # pi | codex | command
profile = "default"
max_attempts = 3                   # 1–10，首次认领时写死到任务点
claim_lease_s = 600                # 60–3600
pass_env = []                      # 允许传给子进程的模型凭据变量名
audio_mode = "transcribe"          # native 当前对所有驱动拒绝
# [agent.transcribe]               # 默认 provider = "none"；可选外部 http / command
# provider = "http"
# url = "https://asr.example.invalid/v1/audio/transcriptions"
# model = "whisper-1"
# timeout_ms = 60000
# max_output_bytes = 1048576
# api_key_env = "XXT_TRANSCRIBE_API_KEY"  # 与 api_key_file 二选一
```

- **部署**：单二进制；systemd `Environment=XXT_HOME=/var/lib/xxt`、`ExecStart=/usr/local/bin/xxt serve --config /etc/xxt/xxt.toml`、`StateDirectory=xxt`、`NoNewPrivileges=true`、`ProtectSystem=strict`（不开 `PrivateTmp`，同机 CLI 要读 TempRoot），日志到 stdout / journald；Docker 多阶段构建 → distroless，`/data` 卷保存数据目录并设 `XXT_HOME=/data`，`EXPOSE 7777`，不把临时目录做成跨机共享卷。TLS 交给 Caddy / Nginx 反代，代码不内置 TLS；默认只监听回环，公网必须 HTTPS + key。备份 = `xxt.db` + `master.key`（分开保管）；临时目录无需备份。

## 6 模块与命令面

7 个能力包：

| 包 | 负责 | 命令 |
|---|---|---|
| `account` | profile、登录（含登录校验）、会话状态、自检 | `login`、`account status`、`doctor` |
| `library` | 课程、任务点、资料、作业、题目；物化调用内核 | `course list`、`course show`、`course materials`、`course download`、`homework list`、`homework show`、`homework questions`、`homework files` |
| `answer` | answer-set 校验、preview、commit、回查 | `homework submit` |
| `study` | 五类任务点推进、quiz 停顿与 Agent 认领、worker | `study start`、`study pending`、`study claim`、`study answer`、`study files`、`study pause` |
| `captcha` | challenge 列表与答案校验、Solver 链 | `captcha pending`、`captcha answer` |
| `checkin` | 签到活动列表、服务端允许的点击 / 定位签到、profile 位置保存 | `checkin list`、`checkin answer`、`checkin location` |

通用控制（内核 / surface 提供）：`run status`、`run resume`、`events wait`、`manifest`、`schema`、`temp clean`。共 30 条 Agent 命令 + 隐藏 `__worker <run-id>`。

| # | 命令（CLI 语法） | 输出类型 | 备注 |
|---|---|---|---|
| 1 | `xxt login --phone <p>` | `xxt.result/v1` 或 `xxt.challenge/v1` | TTY 隐藏输入；非 TTY 读 stdin；不存密码；profile 走全局 `--profile`；新手机号只在本机 CLI 或 admin key 下建 profile |
| 2 | `xxt account status [--probe]` | `xxt.account-status/v1` | 原 whoami 合并；profile 列表、登录态、gates 摘要、active runs |
| 3 | `xxt doctor` | `xxt.diagnostic/v1` | 本机 / 服务自检（DB、temp、key、可选 probe） |
| 4 | `xxt course list` | `xxt.course-list/v1` | |
| 5 | `xxt course show <course>` | `xxt.course-detail/v1` | 合并 progress / chapters / plan：章节、任务点、进度、策略 |
| 6 | `xxt course materials <course>` | `xxt.material-list/v1` | 资料区 |
| 7 | `xxt course download <course> [--material <id>] [--detach]` | `xxt.asset-manifest/v1` 或 `xxt.job-status/v1` | 资料物化 |
| 8 | `xxt homework list <course>` | `xxt.homework-list/v1` | |
| 9 | `xxt homework show <course> <n>` | `xxt.homework-detail/v1` | 合并 info |
| 10 | `xxt homework questions <course> <n>` | `xxt.question-set/v1` | 不下载字节 |
| 11 | `xxt homework files <course> <n> [--detach]` | `xxt.asset-manifest/v1` 或 `xxt.job-status/v1` | 物化题目引用资产 |
| 12 | `xxt homework result <course> <n>` | `xxt.homework-result/v1` | 只读已批阅结果；未提交或待批阅 / 只读查看页无评分标记返回 `Conflict`；满分与得分为规范化十进制字符串不截断，多空答案以换行分隔并保留空位 |
| 13 | `xxt homework submit <course> <n> --input answers.json [--dry-run\|--yes]` | `xxt.write-preview/v1` / `xxt.write-result/v1` | 两段式；写走 `write_intents` |
| 14 | `xxt study start <course> [--input answers.json\|--detach]` | `xxt.job-status/v1` 或 `xxt.question-set/v1` | `--input` 与 `--detach` 互斥；活跃 run 复用 |
| 15 | `xxt study pending` | `xxt.study-pending/v1` | waiting(answer) 的 run 与 question-set（含 claimable / blocked_reason（unsupported / listening_auto_disabled / exhausted）、auto_attempts / events_cursor）；unsupported 阻止 answer，其余两种仍可人工 answer；不返回 claim token |
| 16 | `xxt study claim [--run <id>] [--lease <s>] [--release <token>]` | `xxt.agent-claim/v1` | 原子认领一个 waiting(answer) 且无有效租约的 run（`--lease` 60–3600 s，默认 600）；返回 claim_token、lease、server_time、lease_until、question-set、answer_schema、auto_attempts、events_cursor；无可领也返回 events_cursor 与 `claim:null`；`--release` 必须带 `--run` 且只清匹配 token |
| 17 | `xxt study answer <run> --input answers.json [--claim-token <token>]` | `xxt.job-status/v1` | 不落答案；有效 claim 必须带匹配 token，否则 409 ClaimExpired / ClaimHeld / RunBusy；当场写 intent 并写 quiz、回查；无 `--detach`；遇挑战不重放已发写 |
| 18 | `xxt study files <run>` | `xxt.asset-manifest/v1` | 物化待答题目的音频 / 图片 / 附件 |
| 19 | `xxt study pause [<run>] --reason manual` | `xxt.job-status/v1` | 不带 run 暂停全部；`window` 由 worker 自置 `not_before`，不归 pause |
| 20 | `xxt run status [<run>]` | `xxt.job-status/v1` | 任意 durable run；完成时带 `result`；带 `events_cursor` |
| 21 | `xxt run resume <run>` | `xxt.job-status/v1` | 接受 waiting(window / rate / manual / auth)、challenge 已消费或过期到点的 waiting(captcha)、failed(WriteUnknown) 的只读回查，以及 `state=running` 且租约为空或过期（接管并按 checkpoint 续跑 / quiz 回查）；waiting(answer) 走 study answer |
| 22 | `xxt events wait [--after <cursor>] [--run <id>] [--timeout 30]` | `xxt.events/v1` | 长轮询；带 `--run` 省略 `--after` 时回放该 run 保留窗口，都无则从当前时刻起等新事件；游标过旧返回 `EventsTruncated` |
| 23 | `xxt captcha pending [--run <id>]` | `xxt.challenge-list/v1` | 待解 challenge 与资产 blob 引用 |
| 24 | `xxt captcha answer <id> --input answer.json` | `xxt.challenge-result/v1` | 一次性消费（`pending`→`solving`→`consumed`）；登录校验与 run 共用；platform 挑战消费后解除绑定 run 等待，由 serve / `run resume` / 下一次 study 写调用重规划；login 挑战完成登录 |
| 25 | `xxt checkin list <course> <class>` | `xxt.checkin-list/v1` | `Read`；实时拉取 `activelist` 不缓存，仅返回签到类且 status 活跃的活动 |
| 26 | `xxt checkin answer <course> <class> <active_id>` | `xxt.checkin-answer/v1` | `Act`，非幂等写；重新拉列表校验 active_id；仅 `otherId=0` 且严格 `ifphoto=0` 的直接点击签到，或 `otherId=4` 使用已保存位置的定位签到；其余返回 `PhoneOnly` / `LocationRequired`；单发不重放，超时 / 5xx 为 `WriteUnknown`；不写 events / outbox |
| 27 | `xxt checkin location [--latitude <lat> --longitude <lon> --address <addr>]` | `xxt.checkin-location/v1` | `Act`；读取或保存当前 profile 的位置；坐标范围校验、地址 ≤200 字符；位置不外泄 |
| 28 | `xxt manifest` | `xxt.manifest/v1` | 自描述；HTTP 按 key 过滤 |
| 29 | `xxt schema <id>` | `xxt.schema/v1` | JSON Schema |
| 30 | `xxt temp clean [--older-than 7d] [--dry-run]` | `xxt.result/v1` | 清 TempRoot 中过期物；其余按 `--older-than`，Agent 残留工作区固定 24 h TTL；保护未消费未过期 challenge、非终态 run checkpoint、活跃 `write_intents` 与有效 `study claim` 引用的 blob / 工作区 |

本机管理面（不进远程 manifest）：`xxt serve`、`xxt key create|list|revoke`、`xxt notify test [<channel>]`、`xxt agent run --driver pi|codex|command [--once]`（沿用全局 `--profile` / `--server` / `--key-file`，长驻默认循环）、隐藏 `__worker`。

删除 / 后置：

| 对象 | 处置 |
|---|---|
| 24 个旧名与 39 条表内 alias（`courses` / `progress` / `chapters` / `hw` / `hw-ls` / `hw-info` / `notice` / `today` / `pan` / `brush` / `tmp gc` / `auth *` / `status` / `task resume` …） | 删除，不做 alias |
| 人类排版、`xxt ui`、考试 assist | 删除 |
| `schedule`、`notice`、`cloud-drive`、`exam questions/files/submit` | 不进核心；考试听力页与音频下载纳入物化取证；命令后续以同契约只读包加 |
| `study probe`、`--replay`、`account migrate` | 只留 dev feature（不进 manifest）；`study probe` 到 M1 未决项收口后删 |
| `course progress / chapters / study plan / homework info / task resume` | 合并进 `course show` / `homework show` / `study pending` / `run resume` |
| `--json` | 隐藏空操作，不进帮助与 manifest |
| `xxtd` | 删除；`__worker` 与 `serve` 取代 |

## 7 主线端到端

### 7.1 获取音频（本机与远程）

```mermaid
sequenceDiagram
  participant A as Agent / CLI
  participant X as xxt（CLI 或 serve）
  participant P as 学习通
  A->>X: homework questions <course> <n>
  X->>P: GET 作答页（Gate: Page）
  P-->>X: HTML
  X-->>A: question-set（素材只给 role=audio、qid / child_id；不给 objectid 或 URL）
  A->>X: homework files <course> <n>
  loop 每个 asset
    X->>X: Gate.reserve(Binary) → Permit
    X->>P: GET /ananas/status/<objectid>
    P-->>X: {"http": ".../x.mp3"}
    X->>P: GET 音频（官方域名白名单，逐跳校验）
    P-->>X: 字节流
    X->>X: 嗅探 mime、流式 sha256、原子写 CAS
  end
  X-->>A: asset-manifest（sha256、bytes、mime、role；本机 path / 远程 blob 引用）
```

资料区音频走 `course materials` → `course download`；刷课 quiz 走 `study pending` → `study files`；考试听力走同一 resolver。`study files` 从 study run checkpoint 内部来源解析 objectid；`homework files` 无状态，重新读取作答页并在服务端内部解析 objectid（`--detach` 时从 materialize run checkpoint 取）；question-set 不含 objectid；asset-manifest 的 `source` 可列 objectid 供审计，绝不含签名 URL。远程 Agent 从 `GET /v1/blobs/<sha256>` 取字节，远程 CLI 自动下载到本机 TempRoot 并把 `path` 本地化；服务器上的路径永不出现在 HTTP 响应。

### 7.2 刷课、验证码与通知

```mermaid
stateDiagram-v2
  [*] --> running: study start / worker 认领
  running --> waiting: quiz 无答案 / captcha / rate / window / manual / auth
  waiting --> running: study answer / captcha answer / run resume / Solver 成功
  running --> done: 所有任务点 isPassed
  waiting --> failed: submit 遇挑战交 agent（可重试）
  running --> failed: 可恢复错误耗尽
  failed --> dead: attempts 达上限
  running --> cancelled
  waiting --> cancelled
```

- `study start <course>` 建 `StudyState`（任务点状态表）；worker 逐类推进，按 Media / Page 经 Gate；video / audio 以服务端 `isPassed` 写回 checkpoint，document / reading 经 `ananas/job/document`、`ananas/job/readv2` 单发完成上报并严格确认响应（仅 `status` / `success` / `isPassed` 为真或 `code` 成功码算通过，否则按拒绝或 `ParseDrift`）。遇 quiz 无答案 → 物化 question-set（题型归一与 unsupported 规则见 §5.3）→ `waiting(answer)` + `run.waiting` 事件；Agent 用 `study pending` + `study answer` 现场提交（不落库）。`failed` 唯一可再 `run resume` 的情形是 `failed(WriteUnknown)`：只读回查平台，转 done / waiting(answer) 或保持 failed，不重发旧写。
- 配了自动解题时，本机 `xxt agent run`（或本机 `xxt serve` 显式 `[agent] enabled=true` 的同一 runner 循环）用 `study claim` 认领等待中的 quiz（租约占位，不重复发放），把题目与资产放进 TempRoot 工作区，调 Pi / Codex / command 写 `answers.json`；runner 校验后走 `study answer --claim-token`。含 unsupported 题时不发放 claim，并在物化事务发一次 `question.unsupported`；听力未开启时只不发放自动 claim，人工仍可交；答错后回 `waiting(answer)`；自动认领默认最多 3 次，用尽后发一次 `study.claim_exhausted` 并留在 `waiting(answer)` 供人工提交。
- 遇挑战 → 建 `captchas` 行；platform challenge 发 `challenge.pending` 事件、run 进 `waiting(captcha)` 并释放租约。Solver 链自动尝试；解掉则从规划处重来（重新拉页、校验、按 `write_intents` 回查后发写）。链落到 `agent` 时，Webhook 通知操作者或 Agent 用 `captcha pending` / `captcha answer`；`captcha answer` 成功后一次性消费并解除绑定 run 的等待（serve 的 supervisor 或下一次 `run resume` / study 写调用重新规划挂起步骤，写请求先按 `write_intents` 回查）。无输入依赖的步骤留在 `waiting(captcha)`，quiz 步骤回 `waiting(answer)`，submit run 记 `failed` 待重跑。过期则退避后重新触发。
- 会话过期 → `waiting(auth)` + `session.expired` 事件；Agent 用 `login` 重新登录后 `run resume`。
- `--detach`：本机拉起同 bin `__worker`；在 `serve` 中 run 由内嵌 supervisor 认领。kill -9 后等租约过期，下一次调用或 serve 扫描接管，`unknown` 写先回查。
- 提醒：`study start` 返回 run id 与 `events_cursor`；Agent / 本地客户端用 `events wait --after <cursor> --run <id>` 不漏掉调用间隙的事件，操作用 Webhook 收 `run.waiting` / `run.done` / `challenge.pending` / `session.expired` / `question.unsupported` / `study.claim_exhausted`。

### 7.3 登录

- 人：`xxt login --phone <p>` → TTY 隐藏读密码 → 成功写加密 cookie，返回 `xxt.result/v1`（profile / session 摘要）；若平台要图形 / 滑块 / 短信校验，创建 purpose=login 的 challenge，把 cookie / 表单续跑上下文用 master key 加密进 `context_enc`（不存密码），在本次响应返回 challenge；`captcha answer` 消费后解密上下文并完成登录。consumed / expired 即清空 `context_enc`。
- Agent：用户把账号密码交给 Agent；Agent 用同一命令（stdin）或 `POST /v1/commands/account.login`（TLS JSON，`password` 标 `sensitive`）。服务器不在 argv、日志、事件、数据库里留密码；只存加密 cookie。未绑定 act key 只能登录所选 / 绑定 profile，新手机号只由本机 CLI 或 admin key 建 profile。
- 登录校验的 challenge 不发事件（首登尚无 profile），由 Solver 链在本次 login 调用内解掉；链路落到 `agent` 就随响应交回 challenge，由 `captcha answer` 继续。
- 会话失效：事件 + `waiting(auth)`；由持有凭据的 Agent / 操作者重新 login，再 `run resume`。

### 7.4 远程 Agent 的一天

```mermaid
sequenceDiagram
  participant L as 本地 Agent
  participant S as 云服务器 xxt serve
  participant P as 学习通
  L->>S: GET /v1/manifest（Bearer key）
  S-->>L: 作用域内的 30 条命令与 schema 引用
  L->>S: POST /v1/commands/study.start {course}
  S->>P: 读课程任务点 + 上报（Gate / Permit）
  S-->>L: {run_id, state: waiting, waiting_reason: captcha}
  S-->>L: Webhook / events：challenge.pending
  L->>S: POST /v1/commands/captcha.pending
  S-->>L: challenge + blob 引用
  L->>S: GET /v1/blobs/<sha>（挑战图）
  L->>S: POST /v1/commands/captcha.answer {id, answer}
  S->>P: 校验并继续任务点
  S-->>L: events.wait：run.done
  L->>S: POST /v1/commands/homework.files {course, n}
  S-->>L: asset-manifest（blob 引用）
  L->>S: GET /v1/blobs/<sha>（下载到本地 Temp）
```

### 7.5 本地 Agent 自动答题

```mermaid
sequenceDiagram
  participant R as xxt agent run（本机）
  participant S as xxt（本机 CLI 或 serve）
  participant P as Pi / Codex / command
  R->>S: study claim（--lease）
  S-->>R: run + claim_token + question-set
  R->>S: study files <run>
  S-->>R: asset-manifest（blob）
  R->>R: 下载或复制到 TempRoot 工作区，写 question-set / schema / prompt
  R->>R: 音频题按 [agent.transcribe] 转写并写 transcripts/<sha256>.txt；provider=none 时 fail-closed，不调用 P、释放 claim、不写答案
  R->>P: 非交互进程（cwd=工作区，限时，env 白名单）
  P-->>R: out/answers.json（+ attachments）
  R->>R: 校验题型、qid、option key、大小、路径
  alt 校验通过
    R->>S: study answer <run> --claim-token ... --input answers.json
    S->>S: 校验 claim → 写 quiz → 回查 isPassed（答案不落库）
    S-->>R: job-status（done / waiting / failed）
  else 失败、超时或不完整
    R->>S: study claim --run <run> --release <token>
  end
  R->>R: 删除工作区与答案文件
```

- 远程部署：`xxt serve` 在云上，runner 在用户电脑上，全程走 `/v1/commands` 与 `/v1/blobs`；Pi / Codex 的模型调用发生在本地，服务器只收结构答案与平台写结果。云服务器无需安装 Agent 或 provider 凭据；runner 用 `xxt key create --label laptop --scope read,act --profile <p>` 绑定 profile，命令 `xxt --server https://host --key-file <file> --profile <p> agent run --driver pi`（key 不进 argv / 日志）。
- 本机部署：runner 与 CLI 共用本机 data dir，同样走 claim / answer 命令；可以运行 `xxt --profile <p> agent run --driver pi` 常驻（systemd user unit / Windows 计划任务），或在本机 `xxt serve` 配 `[agent] enabled=true, profile, driver` 由 serve 直接启动同一 runner 循环，这就是 xxt 本身触发同机 Pi / Codex 的入口；也可以不启动 runner，完全由外部 Agent 用 `study pending` 手工交接。

## 8 性能与质量目标

“极限”以可测预算为准；下表均为目标，尚未实测，落地时用基准脚本测量并按“改一变量→复测”保住。

| 维度 | 目标 | 做法 / 验证 |
|---|---|---|
| 本机 CLI 开销 | `manifest` / `schema` p50 ≤ 15 ms、p95 ≤ 40 ms；开库命令 p50 ≤ 40 ms、p95 ≤ 100 ms（4 核 SSD） | 常驻进程外的冷启动基准（超时测量脚本，CI 记录 p50/p95） |
| HTTP 服务开销 | 不含上游与平台等待，p50 ≤ 5 ms、p95 ≤ 20 ms；事件从提交到长轮询唤醒 ≤ 200 ms | loopback 基准；Notify 唤醒代替轮询 sleep |
| 播放 / 上报调度 | 到期扫描抖动 ≤ 1 s；租约 15 s、心跳 5 s；崩溃后 ≤ 20 s 恢复 | 注入时钟 / 杀进程测试；`runs(state, not_before)` 索引 |
| 下载与内存 | 流式，不整文件入内存；每传输缓冲 ≤ 2 MiB；sha256 边下边算；吞吐 ≥ 同链路 curl 的 90% | 大文件 fixture；`serve` 空闲 RSS 目标 ≤ 50 MB（未验证） |
| 写吞吐与安全 | 每个状态转换 1 个事务；WAL 并发读；事务提交到事件可见 ≤ 50 ms | SQLite WAL / `synchronous=NORMAL` / `temp_store=MEMORY`；事件 + outbox 同事务 |
| 准确 | 所有输出过 schema；未知写 100% 先回查再重发；重复 start / submit 不产生第二次写 | 故障注入：intent 后、发送后、记录前杀进程；FakeTransport 计数 |
| 通知 | Webhook 提交后首次尝试 p95 ≤ 1 s（serve 运行中）；失败按退避重试，耗尽进死信；至少一次 | 事务 outbox；注入 5xx / 超时；签名与去重测试 |
| Token 效率 | 列表 brief 默认 ≤ 50 项；同内容不重复内联；二进制只给引用；典型流程 ≤ 2 次 manifest/schema 获取 | fixture 计数与路由日志 |
| 可观测 | 指标：gate 等待直方图、run 各状态数、outbox 延迟 / 重试、租约过期、请求 p95 | `/metrics` + 结构化日志；日志过滤敏感字段 |
| 依赖与产物 | 单 bin 发布；release LTO / strip；不引入外部服务（DB / MQ / 缓存） | 依赖清单与构建脚本；启动 smoke |

## 9 备选方案

| 方案 | 形状 | 优点 | 失败点 | 结论 |
|---|---|---|---|---|
| A 本方案：两包一 bin，本地 CLI + `xxt serve`，manifest-RPC API，8 表 | §4–§6 | 一个 dispatcher、一份 manifest、一套状态；本地与云端同构 | 需改骨架与拆 D 条款 | 采用 |
| B 保留 R3 三包，另加服务与验证码补丁 | 旧骨架补线 | 改动小 | 六条执行路径、三份契约副本、7 表仍留；HTTP/通知/挑战再复制一套逻辑风险高 | 只作迁移中间态 |
| C REST 资源型 API（CRUD `/courses`、`/homeworks`...） | 每个资源一套路由与 DTO | 对传统客户端亲切 | 与命令面双份 schema / 校验；manifest 失效；改一处要改两处 | 不做；只保留 commands + events + blobs 资源 |
| D 独立 `xxtd` 守护 + 客户端 IPC | 两套进程模型 | 职责清晰 | 两套生命周期与版本；单机本地场景重；Windows 服务负担 | 不用；`serve` 与 `__worker` 同 bin |
| E 外部 PostgreSQL / Redis / 队列 | 云原生 | 多节点扩展 | 部署重、故障面大；个人/团队单节点不需要 | v1 不用；存储边界留未来 |
| F 验证码只交接 / 内置 OCR | 两个极端 | 最简单 / 最自动 | 只交接不满足“xxt 也能过”；内置模型把推理与模型文件拖回核心 | 不开；采用 Solver 链（外部适配，agent 兜底） |
| G 存密码自动重登 | 省心 | 会话过期自愈 | 密码落库风险；D52/D62 边界 | 不做；`waiting(auth)` + Agent/人重登；未来可接外部 secret provider 适配器 |
| H SSE / WebSocket / 长轮询三选一 | 实时流 | — | 多传输 = 多兼容成本 | `events wait` 长轮询 + `stream=1` NDJSON；不引 WebSocket |
| I 多租户 SaaS | 平台化 | 商业 | 鉴权、隔离、计费、合规全进来 | 个人 / 团队自托管；schema 留 profile 隔离 |

## 10 外部依据

| 结论 | 来源 | 证据级别 | 用在哪 |
|---|---|---|---|
| 工具按工作流目标切分，返回语义字段 | Anthropic《Writing effective tools for agents》2025-09-11，`https://www.anthropic.com/engineering/writing-tools-for-agents` | 官方文档 | 30 条命令按看 / 取 / 做 / 过 / 报切 |
| 输入输出 JSON Schema、effect / 幂等显式、错误可操作 | MCP Tools 2025-11-25，`https://modelcontextprotocol.io/specification/2025-11-25/server/tools` | 官方规范 | manifest 字段与 `xxt mcp` 投影 |
| 渐进披露：先元数据后 schema | Anthropic《Code execution with MCP》2025-11-04，`https://www.anthropic.com/engineering/code-execution-with-mcp` | 官方文档 | `manifest` → 按需 `schema`；brief / full |
| 长任务句柄 + 轮询，不挂长连接 | MCP Tasks 2025-11-25（experimental，不依赖） | 官方规范 | `--detach` + `run status` / `events wait` |
| 可恢复执行 = 记录步骤结果、不盲重跑 | AWS Lambda durable functions（2025-12-02），`https://docs.aws.amazon.com/lambda/latest/dg/durable-functions.html`；Temporal durable execution | 官方文档 | runs 检查点、intent、回查 |
| 幂等键与首个结果复用 | Stripe《Idempotent requests》，`https://docs.stripe.com/api/idempotent_requests` | 官方文档 | `write_intents`、`input_digest`、活跃 run 复用 |
| 事务 outbox + 至少一次投递 | 微服务模式：Transactional Outbox（`https://microservices.io/patterns/data/transactional-outbox.html`） | 社区规范 | events / outbox 同事务、重试与死信 |
| 资产内容寻址，客户端引用不内联 | OCI Image Spec Descriptor；Anthropic Files API | 规范 / 官方文档 | CAS、manifest、blob 端点 |
| SQLite WAL 单写多读 | SQLite WAL 文档，`https://sqlite.org/wal.html` | 官方文档 | serve 并发模型、synchronous / busy_timeout |
| 外部编码 Agent 非交互模式 | 本机 Pi 1.10.0 `pi --help` 实测（`-p`、`--mode json`、`--no-session`、`--no-extensions`、`--no-mcp`、`--no-skills`、`--no-context-files`、`--tools`、`--agent-dir`）；OpenAI《Non-interactive mode》，`https://learn.chatgpt.com/docs/non-interactive-mode` | 本机实测 / 官方文档 | `xxt agent run` 的 `pi` / `codex` driver；xxt 只触发，不内置模型 |

## 11 验收与证据门槛

| # | 断言 | 验收方式 |
|---|---|---|
| 1 | manifest 与 CLI / HTTP 双向一致 | clap 叶子、`/v1/commands` 路由、`xxt manifest` 三集合相等；每个 schema 引用可解析并 validate fixture |
| 2 | stdout 只有 JSON | 每条命令在 FakeTransport 下跑一次：恰一个 JSON 或 NDJSON；`println!` 只在 render；HTTP 响应同 schema |
| 3 | 错误可操作与映射 | 错误逐一映射退出码与 HTTP 状态；每个 error 带 `next` 或 `retryable`；waiting payload 给解除命令 |
| 4 | token 有界 | 大列表：brief ≤ 50 项、可续页、full / brief 字段差有 schema 断言；事件页有上限与 `next_cursor` |
| 5 | 唯一出网与 Permit | `Platform::send` 要 `&Permit`；trybuild 编译失败用例；Permit 不可 Clone；FakeTransport 校验每请求前有 gate 预占；packs / kernel 内 grep 无 HTTP client；客户端访问 `xxt serve` 的 HTTP 只在 surface::http / CLI / agent 客户端且不携带平台 cookie |
| 6 | 写安全与跨 run 幂等 | 故障注入 intent 后 / 发送后 / 记录前；重启回查不重复提交；同一 `business_key` 的两 run 只发一次；quiz 仅在前一 gen 被平台确认未提交或答错后才 gen+1 发新答案；同参数重复调用命中同一活跃 run；被挑战打断的写不重放旧请求，重规划后按 `write_intents` 回查 |
| 7 | 崩溃可续与唤醒 | 每个 step 后杀进程、租约过期接管、不重复执行；`waiting(window)` 到 `not_before` 被 serve 认领；本地 `run resume` 生效 |
| 8 | 登录 | TTY 隐藏输入可用、非 TTY stdin 可用；登录校验进 purpose=login challenge、`context_enc` 续跑且 consumed / expired 后清空；首登 challenge 不发事件；DB / 日志 / 事件 grep 不到密码；cookie 解不开的假 key 被拒；响应不含 cookie |
| 9 | 挑战 | `captcha pending` 取到 challenge + blobs；五态 CHECK 生效；`captcha answer` 当场认领（`solving` 租约 30 s）成功后一次性消费；错答重试 / 到期 / 策略链降级 `agent`；`http` 与 `command` 假 Solver 成功推进 run；首登 challenge 无 profile 可答；答案不落库；并发两 answer 只有一个生效；崩在 `solving` 的过期租约被回收；平台挑战被阻塞的 run 在 challenge 消费 / 过期且 `not_before` 为空或 `<=now` 时被认领重规划 |
| 10 | 音频端到端 | 真账号听力页 fixture（作业 + 考试）；questions → files 产出 role=audio 的 manifest（sha256 / bytes / mime）；重复物化幂等；站外重定向 / text/html 被拒；mp3 + m4a 嗅探；`--detach` run 取回 result；远程 blob 下载与本地 path 本地化；带音频 0–4 与 type 19 在 `listening_auto=false` 时 `study claim` 不发放，fixture 通过且配置转写后可置 true；`study files` 仍可取回音频；question-set 无 objectid |
| 11 | 刷课端到端 | 真账号低风险任务点达到 `isPassed`；quiz 现场提交且 DB 无答案；`study claim` 租约与释放；captcha 暂停→解→续；`--detach` + kill -9 续跑；window 到点恢复；退避与 strikes 生效 |
| 12 | 通知与事件 | 事件与 outbox 同事务（杀进程不丢不重复行）；Webhook 原始字节密钥签名可验、时间戳超 300 s 被拒、按 `X-XXT-Delivery` 去重、body `profile` 为整数 id、无 `id` 字段；5xx / 超时按退避重试，耗尽 dead；`events wait --after <cursor>` 回放不漏不重、过旧返回 `EventsTruncated`；`study claim`（含 `claim:null`）与 `study pending` / `job-status` 的 `events_cursor` 在并发提交下不丢唤醒；`question.unsupported` / `study.claim_exhausted` 各每任务点只发一次且 payload 有界、无题干；`run.waiting` cause 正确；payload 无敏感字段 |
| 13 | 鉴权与边界 | 无 key 401、越 scope 403、撤销 key 即失效；绑定 key 带别的 profile 403、未绑定 key 缺 `X-XXT-Profile` 400（单 profile 可见时可省）；HTTP `account.login` 可用；未绑定 act key 不能建新号；runs / events / blobs 不跨 profile（跨 profile run 404，blob 不解析）；非回环明文拒绝；限流 429 + Retry-After；日志无 key / 密码 / 答案 / claim_token |
| 14 | 临时文件 | 所有临时物在 `std::env::temp_dir()/xxt`（Windows `%TEMP%\xxt`）；无应用级覆盖（grep 不到 `XXT_TMPDIR` / 配置 `temp_dir`），除 TempRoot 外 grep 不到 temp_dir / 项目内临时写；权限 0700 / 0600；`temp clean` 只删无引用 blob 与超过 24 h 的残留工作区，不动 pending challenge / 非终态 run checkpoint / 活跃 `write_intents` 引用 / 有效 `study claim` 的 Agent 工作区；上传 artifact 缺失返回 `InputMissing`，重 PUT 后可再提交；可从来源重建的 blob 按 sha 重新物化；每 profile 配额有效 |
| 15 | 服务与部署 | `xxt serve` 单实例锁；health / ready；SIGTERM 安全落点、释放租约、停止当前 agent 子进程；重启接管；`[agent] enabled=false` 默认不启动 runner，`true` 时同机 runner 随 serve 启停；systemd unit（不开 `PrivateTmp`）与 Dockerfile smoke；远程 CLI 全流程（manifest → 命令 → blob → 退出码） |
| 16 | 收敛与契约源 | 29 命令 + 隐藏 worker；无 alias / 人类渲染；两包一 bin；`xxtd` 删除；`schemas/` 生成物 CI diff 为空；core 依赖无 IO；依赖边测试过 |
| 17 | 性能预算 | §8 各项基准达标，CI 记录 p50 / p95 与回归阈值（>10% 失败） |
| 18 | 题型契约 | §5.3 表每个启用题型（0–4）有真页或合成 fixture 的 parse → validate → submit mapping 测试；真实 100 题单选页解析 100 题；`key` 与 `label` 不同的选项答案仍能映射到提交值；带音频用例覆盖父题 / 选项音频，默认 `listening_auto=false` 不发放 claim，但 `study answer` 人工提交不被 `QuestionUnsupported` 拦截；type 19 的 children 仅 raw `0` / `1` / `3` 启用，children `2` / `4` / 未知 / 空 / 重复与所有未启用 / 未知码一律 `unsupported`（`study claim` 不发放、`study answer` 返回 422 `QuestionUnsupported`），不降级成文本；`question-set` 无 objectid / cookie / token / 隐藏字段 / 签名 URL / 手机号 / uid；manifest 的 source 可含 objectid 但无签名 URL；纯文本答案不接收 HTML；`question.unsupported` 每 run + 任务点只发一次且 qids≤20；白名单常量测试锁定 `{0,1,2,3,4,19}` |
| 19a | 本机 Agent 自动解题 | 假 `command` driver 经本机 dispatcher 跑通 claim → files → 工作区 → answers.json → 校验 → `study answer --claim-token`；并发两 claim 仅一个成功；`--lease` 60–3600 校验；release 必须带 `--run` 且匹配 token 哈希；过期后重领；旧 token 409 `ClaimExpired`、无 token 遇有效 claim 409 `ClaimHeld`、running 时 409 `RunBusy`；claim_token 只返回一次，DB 只存哈希，不出现在 task.json / stdout / stderr / 日志 / 事件；answer_schema 写工作区并校验；auto_attempts 固定 limit、`study.claim_exhausted` 只发一次、人工 answer 仍可交；不完整、越界、含符号链接、附件非空或含 unsupported 的答案不提交并 release；按 deadline 杀进程树与子进程（Unix / Windows 至少各一测试）；工作区权限 0700 且 env 无 `XXT_*` / `CHAOXING_*` / xxt key；DB（含 write_intents）/ 日志 / 事件无答案字节，request_digest 不含答案；提交后工作区与答案文件删除；`claim:null` 的 events_cursor 不失唤醒；多任务点课程首个 quiz 通过后 run 仍 running，全部通过才 done；unknown 回查不重复提交并走 done / waiting(answer) / failed `WriteUnknown`；本机 running 过期租约由 `run resume` 接管；stdout 仅 `xxt.agent-pass/v1` NDJSON 且无题干 / 答案 / 令牌；本机 Pi 1.10 `-p` 驱动 smoke（stub 或小任务）；Codex 驱动在有安装环境执行，未安装则记未验证 |
| 19b | 远程 runner 与服务端边界 | 远程 runner 全程走 `/v1/commands` 与 `/v1/blobs`（云 serve 不启动任何 Agent 子进程）；key 需 `read,act` 且绑定 profile；本机 `serve [agent] enabled=true` 拉起同机 runner 的 smoke（走本机 dispatcher，不需 API key）；`enabled=false` 默认不启动任何 Agent 子进程 |

不宣称：真实学习通账号的全部端点行为；考试提交与 AI 实践任务类型（协议未验证，出核心）；手机专属签到协议（人脸 / 拍照 / 二维码 / 手势 / 密码）；真实账号签到写提交与真实外部转写服务；任何识别率 / 成功率承诺。

## 12 落地切片

按风险排序，每片可独立交付与验收；工期为单人粗估，未验证。

| 片 | 内容 | 交付物 | 验收 / 解锁 |
|---|---|---|---|
| 0 | 决策与正本重写 | 采纳 v2；重写 architecture.md（目标 < 800 行）；记被取代 D（D52 通道句、D63、D65）；roadmap 重排；锁真账号与抓包窗口 | 文档不再有 39 命令 / 三包 / 七表 / 唯一 CLI 通道 |
| 1 | 骨架收敛（2–3 天） | 3 包 → 2（`xxt-core` 纯库 + `xxt`）；删 `xxtd`；搬 Wave3 B1/B2/B4/B6 代码、fixture、测试；CLI 只留 canonical；删 alias 与人类渲染 | 两包一 bin；29 命令树；`cargo test --workspace` 全绿 |
| 2 | 内核与自描述（2–3 天） | 核心 5 表、dispatcher / Ctx、Gate / Permit、runs 租约、write_intents、challenges、CAS、TempRoot；`manifest` / `schema` / `run` / `events wait`；迁一个读命令与一次图片物化 | 验收 1、2、3、5、6（核心写安全部分）、7（本机部分：租约过期接管）、14（本机部分）、16（本机部分） |
| 3 | 音频主线（2–3 天） | 真账号抓作业 / 考试听力页与音频 metadata；移植 audio resolver；`questions → files` / `course download` 端到端；mime / role 收敛；`--detach` materialize | 验收 10（本机部分，远程本地化在片 6）；第一份真实音频 manifest |
| 4 | 刷课与挑战（2–4 天） | study 推进 + worker；`study start/pending/files/pause`（quiz 无答案只停 waiting(answer)，题型契约与 claim/answer 在片 5）；challenge 存储与 Solver 链（agent / http / command）；login 校验共用；captcha 命令；`waiting(auth/window/rate)` 恢复 | 验收 8（本机部分：TTY / stdin、challenge、context_enc）、9、11（非 quiz 任务点部分）；真账号任务点 isPassed；假 Solver + 真挑战；kill -9 续跑 |
| 5 | 题目与自动解题（2–3 天） | 题型 response 联合、`Option.key/label`、`question-set` / `answer-set` / `agent-claim` / `agent-task` 契约与 schema；各启用题型解析、校验与映射；`study claim`、`study answer`、`study answer --claim-token`、claim 哈希租约、`auto_attempts` 与 `events_cursor`；`question.unsupported` / `study.claim_exhausted`；`write_intents` 的 quiz 生成键与 unknown 回查；`xxt agent run`、`pi` / `codex` / `command` driver、TempRoot 工作区、超时 / 子进程清理与校验 | 验收 6（quiz 幂等部分）、18、19a、11（quiz 部分）；真实 100 题单选页；假 driver 全程；本机 Pi smoke（stub 或低风险题）；Codex smoke 有安装则跑否则记未验证；未取证与听力题型全部 `unsupported` |
| 6 | 服务化（2–3 天） | `xxt serve`：HTTP /v1、Bearer key + scopes + 限流、`api_keys`、`events` / `outbox` / Webhook + 签名 / 重试 / dead、supervisor、health / metrics、`serve.lock`、优雅停机；本机 `[agent]` 可选 runner 接线；`xxt key` / `notify test`；远程 CLI 与 blob 本地化；systemd / Docker | 验收 7（serve 部分）、10（远程部分）、12、13、15、16、19b；性能基准 17；远程 Agent 全流程 + 远程 `xxt agent run` |
| 7 | 提交与收尾（1–2 天） | answer-set 校验进 core；`homework submit` preview / commit / 回查 + write_intents；上传 `PUT /v1/blobs`；真账号低风险提交；文档同步与旧文件删除 | 验收 4、6（提交幂等部分）、11（提交）、14（上传 / 配额部分）；一次真实提交往返 |
| 未来 | scheduler、推送通道、移动端 | 复用 runs / challenge / events / outbox；加 `schedules` 表与 due 调度、推送通道；手机端基于 API 做手机专属签到、位置上传与任务派发；`checkin` 包的服务端点击 / 定位签到已落地 | 手机专属签到协议先取证；不动内核与 manifest 生成机制 |

## 13 定案与未决

定案：

1. 两包一 bin；本机 CLI 与 `xxt serve` 两模式；删除 `xxtd` 与旧两 crate；所有入口共享 dispatcher / manifest。
2. CLI + HTTP（`/v1`，Bearer key + scope + 限流）+ 可选 MCP；远程 CLI 复用同一 manifest。
3. Challenge 统一表 + Solver 链（`agent` 默认、`http`、`command`，未来 `builtin`）；登录校验共用；答案 / 密码不落库。
4. 题目按原始码归一，未取证与未知码 fail closed；启用的原码集合为 `{0,1,2,3,4,6,19}`（4 short / 6 long / 19 组合题 children 仅 raw `0` / `1` / `3`；其余原始码 fail-closed）；听力默认 `listening_auto=false`；`study claim` 哈希租约 + `xxt agent run`（或本机 serve 显式 `[agent] enabled=true`）触发同机 Pi / Codex / command；音频默认 `audio_mode="transcribe"`，外部转写可选 `http` / `command`（默认 `none`，此时音频题 fail-closed），`native` 拒绝；xxt 不内置模型，答案只经 `study answer` 内存提交，`write_intents` 按任务点 gen 幂等。
5. 9 张表（5 核心 + 3 服务 + `checkin_locations`，schema v2）；events + outbox 同事务；Webhook 签名、重试、死信。
6. TempRoot 一律 `std::env::temp_dir()/xxt`，不设应用级覆盖；数据目录只放持久状态。
7. 签到仅实现 `checkin.list` / `checkin.answer` / `checkin.location`：服务端允许的点击与位置签到，手机专属类型返回 `PhoneOnly`；手机只做手机专属签到、位置上传与向服务器派发 / 查看任务，不在本地执行刷课；scheduler 与推送通道后续。

未决（取证后定）：

- 视频 `[study.video]` 新默认（fast 1.6–2.0x、hop 30–90s、jitter 2000ms、`auto_solve=true`、`instant_probe=false`）已在真实长视频 339s（`playing_secs=309/339`、`reports=5`、`card_page=2`、续跑约 86–148s）与 552s（`playing_secs=520/552`、`reports=6`、约 ≤4 分 47 秒）跑通，所在课程进度 11/20→13/20，剩余 7 video pending（>552s 长视频与完整 20 点课程未跑完）；99s 视频 3 次上报、约 81–103 秒通过；旧默认 2901s 视频用 instant + fast 8–16x 上报 30 次（instant 1 + fast 29），约 390 秒 worker 时间后 `playing_secs` 达 2901/2901 仍未 `isPassed`，最终 Conflict；91s 视频 standard 1x 4 次上报通过；参考实现 2x 稳定、3/4x 被播放器重置；403/9010 严格恢复链与真实读 challenge 交码 / 重跑、MCP 真实远程客户端也待实测；
- 真实听力页 fixture（作业 + 考试）缺失，带音频 0–4 与 type 19 仅由合成 fixture / 页面 JS 覆盖；真实外部转写服务与 Pi 原生音频（Pi 1.10.0 无音频输入）未打通；真实账号 Reading 任务点未验证；登录二次校验的实际形态（图形 / 滑块 / 短信）；
- 未启用题型 5、7、8、9、10、11、13、14、15、16、17、18、20、21、22、24、26 及表外未知码的真页 fixture 与提交协议（含 14 / 15 / 16 组合容器、17 程序题、22 附件、26 字数约束）；type 19 的 children 2 / 4 仍 fail-closed；Pi / Codex 各版本非交互参数、沙箱边界与 Codex 实机 smoke；
- M1 刷课未决项（isdrag、multilog 前缀等）由 dev probe 收口；
- 真实账号签到写提交（当前仅只读验证 `checkin list` 8 个 course / class，无活动）；手机专属签到（人脸 / 拍照 / 二维码 / 手势 / 密码）协议与移动端推送通道的选型；
- 多节点扩展要不要换存储（v1 不做，接口边界留好）。

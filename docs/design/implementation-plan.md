# xxt Agent-first 实施计划

> **历史文档，已被 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)（v2 设计契约）、[architecture.md](architecture.md)（v2 实现架构）与 [implementation-status.md](implementation-status.md)（当前实现状态）取代。** 以下为 R3（2026-12-09）实施计划原文，其中的 `schemas/`、`src/contract`、`src/app` 等路径属于当时的 R3 设计，保留作追溯，不再代表现行实现。

- 日期：2026-12-09。状态：可执行，票已开。
- 上游：`docs/design/architecture.md`（架构正本）、`docs/design/roadmap-prd.md`（里程碑与验收）、`docs/design/decisions.md`（D0..D67 权威）。
- 票在 `docs/design/tickets/agent-first-v1/`，一票一文件，编号即依赖序。本文件只回答四件事：先做哪个、谁写哪些文件、怎么验、验不过退到哪。
- 基线：设计定稿在 commit `5567316`；代码停在 M0/M1/M2（`082d2f1`）。

## 0 结论

16 张票，6 个 wave。第一 wave 三票并行：A1 契约骨架、A2 临时资产底座、A4 读侧协议字段。Gate-1（Wave 1 到 4 全绿）即第一阶段完成：`homework questions`、`homework files`、`homework submit` 三条命令可用，六类预算与端点退避可测，十一份 schema 与十二个退出码定稿。Gate-2（Wave 5、6）把命令面收到 canonical 名，并做端到端与写集审计。

不是因为「先把底层写完」才这样排。理由只有一条：三张票之外的所有工作都要 `src/contract` 的类型、`schemas/` 的文件、或 `src/app/temp.rs` 的路径函数，缺一样就得在自己票里临时造一份，M5 再返工。

## 1 实施目标

目标写成四件可验收的事，写成「代码存在」一律不算。

| 主线 | 可观察结果 | 判定命令 | 票 |
|---|---|---|---|
| Agent contract | `schemas/` 恰好 11 个 v1 文件；每个 `--json` 命令的 stdout 是其中一份对象，失败时是 `xxt.error/v1`；退出码落在 §11 的十二个值 | `cargo test -p xxt --test contract_roundtrip`、`--test schema_reject`、`--test exit_codes`、`--test command_surface`、`--test json_purity` | A1、B3、C1、C2 |
| 协议一致 | homework 读侧与写侧的字段、字段顺序、取值来自参考实现页面或 fixture；没有证据的一律标未验证 | `cargo test -p xxt-proto --test parse_fixtures`、`--test write_form`、`cargo test -p xxt --test homework_questions` | A4、A5、B1、B2、B4 |
| 风控 | 六类预算有假时钟断言；9010 只在本端点写退避；挑战能交接出去；写请求不重放；三条读路径的每个请求都在 `Permit` 生效期内发出 | `cargo test -p xxt --test gate_clock`、`--test homework_questions`、`--test upload_stream`、`--test captcha_handoff`、`--test submit_commit` | A3、B1、B4、B5、B6 |
| 自动化 | 作业取题、取文件、校验、提交、回查五步可跑；study 遇 quiz 暂停并能用外部答案恢复；`temp clean` 可清 | `cargo test -p xxt --test study_external_answer`、`--test cli_e2e`、`cargo run -q -- temp clean --dry-run --json` | B1 到 B7、C1、C3 |

### 1.1 Agent contract

四件事必须同时成立，缺一条就不算 contract 成立。

1. `schemas/` 下 11 个文件，名字与 `schema_version` 一一对应（清单见 `docs/design/architecture.md:303-315`）。`additionalProperties: false` 是每一份的默认，不是逐份商量。
2. stdout 只有一种形状。`--json` 成功输出对应 schema 对象，失败输出唯一一个 `xxt.error/v1`；warning、弃用提示、进度全部走 stderr（`docs/design/architecture.md:323-335`）。
3. 退出码 0/1/2/3/4/5/6/7/8/9/10/130，映射只写一处（`src/cli/exit.rs`）。现在的码表是 0/1/2/3/4/5/130 且 `Auth=2`、`Captcha=3`（`src/cli/exit.rs:28-38`），与设计全不同。
4. 契约类型在 `src/contract`，运行期不读 schema 文件；`schemas/*.json` 供外部 Agent 与编辑器用，两者用 golden fixture 比对（`docs/design/architecture.md:317-321`）。

现在的差距是零起步：仓库里没有 `src/contract/`，没有 `schemas/`，`whoami` 直接内联 `json!`（`src/cli/account.rs:21-26`），错误信封只有 `type` 与 `message`（`src/cli/exit.rs:79-99`）。

### 1.2 协议一致

参考实现 `C:/Repos/xuexitong-submit` 的页面与 fixture 是唯一事实来源。三档证据用词固定：页面实证、真站实测、代码注释。没有证据的写未验证，不写进契约。

- homework 读侧：作答页的 `answertype` 隐藏域、选项 `key`（`span.num_option` 的 `data`）与显示字母 `label`、题干与选项里的图片、组合题 `children`、正文规范化。现在 `Question` 只有七个字段，没有 `response`、没有 `children`，`OptionItem` 只有 `letter` 与 `text`（`crates/xxt-proto/src/model/question.rs:5-25`）。
- homework 写侧：`submitForm` 的 15 + 2N 个字段按页面顺序发；`answerwqbid` 带尾随逗号；`pyFlag` 暂存填 1、提交留空；`version` 递增；`uploadEnc` 与作答页绑定；`/work/validate` 的 `status` 三态（1 账号异常、2 要求验证码、3 正常）加 0 的警告态；提交响应 `status`/`msg`/`stuStatus`/`backUrl`。这些都有页面实证（`biz-final-quiz.html:692-718`、`:1939-1965`、`:2276-2355`），现在一条都没实现。
- 学习侧（`multimedia/log`、`knowledge/cards`、`ananas/job/*`）在参考仓库里零端点、零 fixture，只有二手转述。这批不在本批 16 票内，A4 也不许顺手实现。

### 1.3 风控

四套机制分开处理（`docs/design/architecture.md:1186-1195`），本批只做前两套与写不重放。

- 六类预算：Auth 2s、Page 900ms±40%、List 600ms±40%、Media 2100ms±40%、Binary 400ms、Write 3s。六个数字是本地初值，不是协议事实，票里要写明。
- 跨进程状态落 `rate_state`，请求前 `BEGIN IMMEDIATE` 读改写 `next_at`。
- 9010 命中只写命中端点那一行 `scope`，不存在账号级停摆行。`probe_after` 60s 起、每次连续命中翻倍、上限 1800s、24 小时无命中归零。
- 写请求永不自动重放。`POST` 单发，302 到登录页判「确定未写入」，5xx 与超时判不确定并落 `pending_writes`。

现在实际生效的节流只有三处：读请求 4/15/45s 退避（`crates/xxt-proto/src/transport.rs:297-341`）、`hop_wait`（`crates/xxt-engine/src/pool.rs:69-73`）、课程页 4 秒（`crates/xxt-proto/src/session/cache.rs:17`）。没有 gate，没有 `rate_state`，`progress` 全量扫描撞过 9010（`docs/design/acceptance/20261207-M2.md:9`）。

### 1.4 自动化

本批交付六组命令的可用面，其余留给下一批。

| 能力 | 本批 | 下一批 |
|---|---|---|
| `homework questions` | B1 | |
| `homework files` | B2 | |
| `homework submit --dry-run` / `--yes` | B5 | |
| `captcha image` / `captcha answer` | B6 | |
| `study` 八条命令：`start` 遇 quiz 暂停、`pending`、`answer`、`pause`、`resume`、`status`、`plan`、`watch`、`probe` | B7 | |
| `study` 四类 runner（video/audio/document/read）、真正的事件推送 `watch` | | M4 余下 |
| `xxtd` daemon、`control` 表消费、单实例锁 | | M6 |
| `exam questions/files/submit/assist` | | M7 |

`temp clean` 在 A2 出底座、C1 接线。daemon 与考试不在本批，理由是协议证据不足：考试 `enc` 只能在浏览器里取（`C:/Repos/xuexitong-submit/README.md:386-388`），提交流程没有 POST 证据。删掉「本批不做 daemon」这条边界的损失是每张写票都要自己解决跨进程恢复，而 `pending_writes` 已经能覆盖单次命令的恢复面。

### 1.5 不在本批范围

- TUI、ZError、内置模型、`xxt ai`（D52、D66）。
- 学习侧端点实现（证据不足）。
- OCR、滑块自动过（D63）。
- 新 crate、新 bin（架构 §2.1 的禁止项）。

## 2 当前基线

| 层 | 现状 | 位置 |
|---|---|---|
| 设计 | 定稿，11 份 schema、七张表、十二个退出码、命令面迁移表全部成文 | `docs/design/architecture.md:299-1462` |
| workspace | 三 package 编译通过，依赖方向 根 → engine → proto | `Cargo.toml:1-3` |
| CLI | 25 条命令，全是旧名（`courses`/`hw`/`brush`/`status`），无 alias 层 | `src/cli/mod.rs:53-187` |
| 契约 | 无 `src/contract/`，无 `schemas/`，输出内联 `json!` | `src/cli/account.rs:21-26` |
| proto 读 | 14 个 parser，11 页 + 3 JSON 接了快照；`dowork` 有 parser 无生产调用 | `crates/xxt-proto/src/parse/`、`parse_fixtures.rs` |
| proto 写 | 除登录与 `multimedia/log` 外无 POST | `crates/xxt-proto/src/session/mod.rs:190` |
| 风控 | 读请求退避 + 课程页 4s；无 gate、无 `rate_state` | `crates/xxt-proto/src/transport.rs:279-341` |
| 存储 | 五表、`SCHEMA_VERSION=1`，`jobs`/`pending_writes`/`control` 零读写 | `src/store/schema.rs:9-94` |
| engine | 八态状态机、worker 池、pacing、orphan 都有测试，三个端口零实现 | `crates/xxt-engine/src/`、`port.rs:13-72` |
| 临时文件 | 无 Temp 根；探针写 `out/m1-isdrag.jsonl`，`download` 默认 `-o out` | `src/app/probe.rs:29`、`src/cli/mod.rs:174` |
| 测试 | 116 passed（`docs/design/acceptance/20261207-M2.md:40`，历史记录，本次未复跑），集中在状态机、池、parser 快照、传输策略；契约、上传、gate、study 外部答案零覆盖 | `crates/*/tests/`、`tests/` |

存储这一行要单独说：`jobs.paused_reason` 的 CHECK 含 `'risk'`，`pending_writes.kind` 是两值，`created_at`/`updated_at` 是 TEXT 加 `datetime('now')`，而设计要 INTEGER unix 秒（`src/store/schema.rs:23-49` 对 `docs/design/architecture.md:1272-1301`）。谁先把 INTEGER 写进去，谁就制造混存。这张文件本批只有一个人改。

## 3 实施原则

1. **tracer bullet 先于广度。** 每票至少有一条命令或一条测试是从输入走到可观察输出的完整路径。A1 的子弹是 `whoami --json`：一条最便宜的命令先把 schema 对象、stderr 分离、退出码三件事走通，之后 C1 批量迁移。删掉这条会损失什么：C1 会在第一次接线时同时发现契约、信封、码表三处错误，改一次要重跑全部命令。
2. **宽阔改造走 expand-contract，退出码是例外。** 新旧契约并存一个 wave，旧路径保留、新路径先做通一条命令，最后 C1 一次性收口。命令名属于这一类，不许一票改完所有命令。退出码不属于：38 条命令共用 `src/cli/exit.rs` 一张表（`docs/design/architecture.md:1180` 要求映射只写一处），A1 一次切到新码表，别名层只保 stdout 形状，W1 之后旧脚本读到的码就是新码。退出码要是也走 expand-contract，这条原则在 W1 就自证不成立。
3. **并行为 lane ownership 服务。** 一票一主 lane，跨 lane 只读。同一 wave 内两票要改同一文件时，本计划要么拆票，要么把该文件的注册改动收敛到一行并固定合并序。没有「大家都能顺手加一个字段」的余地。
4. **schema 与 fixture 先行。** 契约类型与 golden fixture 在 A1 就位，后面每票只加自己的用例；协议字段先出 fixture 再出代码。写不出 fixture 的字段，说明证据不足，标未验证而不是先写代码。
5. **协议事实优先于想象。** 参考实现里查不到端点、参数、取值，就写未验证。本计划里出现的每一个学习通字段都能追到页面或代码行，追不到的都在票的「Protocol facts / unknowns」里列明。

## 4 Ticket DAG

```mermaid
flowchart TD
  A1["A1 契约骨架：schemas 11 份、contract 类型、错误信封、退出码、输出助手、golden harness"]
  A2["A2 临时根与 asset 存储：内容寻址、物化、权限、gc 底座"]
  A3["A3 风控基础件：端点分类、六类预算、rate_state、端点退避、假时钟"]
  A4["A4 读侧协议字段：options key 与 label、assets、children、正文规范化"]
  A5["A5 写侧协议字段：submitForm 抽取、uploadEnc、validate、提交与回查响应"]
  A6["A6 engine 生命周期前置：JobRecord 扩列、AnswerQuery 扩键、quiz 暂停边"]
  B1["B1 homework questions：question-set 输出"]
  B2["B2 homework files：asset-manifest 与部分失败码 7"]
  B3["B3 answer-set 校验：静态校验、target 比对、artifact 检查"]
  B4["B4 附件上传：流式、objectid 提取、嵌入 HTML"]
  B5["B5 homework submit：两段式、intent 先行、以回查为准"]
  B6["B6 验证码交接：challenge 与 120 秒窗口"]
  B7["B7 学习侧生命周期：job 状态、pending、checkpoint 续跑"]
  C1["C1 canonical 命令面：迁移、别名退役、附录 B"]
  C2["C2 契约硬化：15 条拒收、11 份往返、纯度、退出码矩阵"]
  C3["C3 端到端：八步链条、写集审计、Gate-2 判决"]

  A1 --> A5
  A4 --> A5
  A3 --> A5
  A1 --> B1
  A4 --> B1
  A1 --> B2
  A2 --> B2
  A3 --> B2
  A4 --> B2
  A1 --> B3
  A4 --> B3
  A2 --> B4
  A5 --> B4
  A1 --> B6
  A2 --> B6
  A3 --> B6
  A5 --> B6
  B1 --> B5
  B3 --> B5
  B4 --> B5
  A3 --> B5
  B6 --> B5
  A1 --> B7
  A2 --> B7
  A3 --> B7
  A6 --> B7
  B3 --> B7
  A4 --> B7
  B1 --> C1
  B2 --> C1
  B3 --> C1
  B4 --> C1
  B5 --> C1
  B6 --> C1
  B7 --> C1
  A1 --> C2
  B1 --> C2
  B2 --> C2
  B3 --> C2
  B4 --> C2
  B5 --> C2
  B6 --> C2
  B7 --> C2
  B2 --> C3
  B4 --> C3
  B6 --> C3
  C1 --> C3
  C2 --> C3
```

A3 与 A6 无前置，落 Wave 2 是容量安排，不是依赖。B4 不依赖 A3：上传只有 Binary 与 Write 两类节奏，走 A3 的 gate 是在 B5 接线时才需要的。

### 4.1 与简报的偏离

九条，逐条给理由。每条都改变至少一张票的边界。

| # | 简报写法 | 本计划 | 理由 |
|---|---|---|---|
| 1 | A1 = contract spine | A1 一次落 11 份 schema 与全部契约类型 | `job-status` 与 `captcha-challenge` 若留到 M5，M4 的八条 study 命令要么造临时对象要么违反「表外形状即缺陷」（`docs/design/decisions.md:450-458`）。提前到 A1 没有额外成本：schema 是文件，不是代码路径。 |
| 2 | A3 = rate_state/control 迁移 | A3 独占 `src/store/schema.rs`，一次迁到 `SCHEMA_VERSION = 5` | 该文件是单点。`pending_writes.intent` 与 `kind` 三值归 B5 用，若留给 B5 就出现第二个写者。 |
| 3 | A4 与 A5 共享 proto model | A4 不碰 `endpoints.rs`，A5 独占 | 两票同 wave 时唯一的重叠面是端点注册表。A4 需要的 `dowork` 表项已存在（`crates/xxt-proto/src/endpoints.rs:31-36`），删掉「A4 也加表项」这一步不损失任何能力，换来两票真并行。 |
| 4 | A3 做「endpoint key」 | 端点分类落新文件 `crates/xxt-proto/src/class.rs`，`Endpoint` 结构体不加 `class` 字段 | 加字段要改 `endpoints.rs`，与第 3 条冲突。分类表用 `match id` 实现，C2 收口时再决定是否并进结构体。 |
| 5 | Wave 5 = C1 到 C3 | Wave 5 = C1 ∥ C2，Wave 6 = C3 | C3 的验收是「全流程」，前提是 C1 的接线与 C2 的 15 条拒收都已合并。三票同 wave 时 C3 只能空转。 |
| 6 | B7「PausedReason::Answer」 | 保持三值 `captcha`/`manual`/`window`，quiz 暂停用 `manual` | 设计与 D65 的 CHECK 只有三值（`docs/design/architecture.md:1289`），加第四值要重开迁移。等待外部答案的状态由 `kind = 'quiz'` 与 `AnswerSource` 返回空共同判定。见 §11 第 1 条。 |
| 7 | C2 含 exam 相关 | C2 只做 homework 侧 | `exam files` 的协议未验证，且 M7 依赖 M5（`docs/design/roadmap-prd.md:19`），放进 C2 会让 C2 无法冻结。 |
| 8 | `temp clean` 删「不被 jobs 引用」 | 只按 mtime 与目录白名单 | `jobs` 表没有 asset 路径或哈希列，`assets/<sha256>.<ext>` 与 job 之间没有连接表（`docs/design/architecture.md:243-256`），这条条件写不成判据。 |
| 9 | B3 = answer-set validation | B3 拆成 `validate_static`（不触网）与 `validate_target`（触网后） | 「校验先于触网」与「target 逐字段比对」在原文里互相矛盾：比对必须先取 question-set。拆成两段后 B5 才能在第一个请求前就退出码 2。 |

## 5 Wave 计划

每条 wave 写四件事：输入前提、并行 lane、允许写的文件、合并顺序。出口判据是下一 wave 的开工条件。

### Wave 1：A1、A2、A4

- **输入前提**：设计 `5567316` 已提交，工作区干净，`cargo test --workspace` 基线已知（历史记录 116 passed，`docs/design/acceptance/20261207-M2.md:40`，本次不重跑则视为未复核）。
- **并行 lane**：L1（A1）、L2（A2）、L3（A4）。三者交集的唯一文件是 `Cargo.toml` 的依赖表，写入规则是只追加、一行一个依赖、冲突保留双方。
- **允许写**：各票「Lane」节列出的路径。
- **禁止写**：`src/cli/mod.rs`（除 A1 加一行 `pub mod output;` 外冻结）、`src/main.rs`、`src/store/schema.rs`、`src/app/write.rs`。A1 在 CLI 侧只写 `src/cli/exit.rs`、`src/cli/output.rs`、`src/cli/account.rs` 的 `whoami` 分支与那一行模块声明。
- **合并顺序**：A1 → A4 → A2。A1 先合，因为它的 `src/contract` 类型会被后面所有人引用；A4 与 A2 无交集，按票号。
- **出口判据**：
  - `cargo test --workspace` 全绿，`cargo clippy --workspace -- -D warnings` 零警告。
  - `ls schemas/*.json | wc -l` 输出 11。
  - `cargo run -q -- whoami --json | jq -e '.schema_version == "xxt.operation-result/v1"'` 退出码 0。
  - `cargo test -p xxt --test asset_temp` 四条通过。
  - `cargo test -p xxt-proto --test parse_fixtures` 通过，新增快照经 `cargo insta review` 人工看过。

### Wave 2：A3、A5、A6、B3

- **输入前提**：Wave 1 全部合并。
- **并行 lane**：L5+L6（A3）、L4（A5）、L9（A6）、L1 的 answer_set 与 L7 的 `answers.rs`（B3）。
- **冲突检查**：A3 不碰 `endpoints.rs`、不碰 `crates/xxt-engine/`；A5 不碰 `transport.rs`、不碰 `src/store/`；A6 只碰 `crates/xxt-engine/src/`；B3 只碰 `src/contract/answer_set.rs`、`src/app/answers.rs`、`tests/schema_reject.rs`。四票文件集合两两不交。
- **允许写**：见各票 Lane。
- **禁止写**：`src/cli/mod.rs`（整 wave 冻结）、`src/store/jobs.rs`（B7 在 W4 新建）、`src/app/write.rs`（B5 的）。
- **合并顺序**：A6 → A3 → B3 → A5。A6 与 A3 都改错误类型面，先 A6；A5 最后，因为它的 `tests/write_form.rs` 会引用 A3 新加的 `Captcha { endpoint }` 变体。
- **出口判据**：
  - `cargo test -p xxt --test gate_clock` 通过（假时钟，100 次 Page 请求，相邻间隔 ≥540ms，总窗口 [83, 95] 秒）。
  - `cargo test -p xxt --test store_migrate` 通过（v1 库升到 v5，幂等，七表齐全）。
  - `cargo test -p xxt-engine --test state_machine` 与 `--test pool` 通过。
  - `cargo test -p xxt-proto --test write_form` 通过（字段顺序、尾随逗号、`pyFlag`、`version`、`uploadEnc`、validate 四态 3/2/1/0）。
  - `cargo test -p xxt --test schema_reject` 前 9 条通过。

### Wave 3：B1、B2、B4、B6

- **输入前提**：A1、A2、A3、A4 合并。
- **并行 lane**：L7（B1 的 `questions.rs`、B2 的 `assets.rs`、B4 的 `upload.rs`）、L4 的 `session/upload.rs`（B4）、L8（B6 的 `captcha.rs`、`run/verify.rs`）、L10（B1、B2、B6 各一文件）。
- **CLI 注册规则**：本 wave B1 与 B6 各只可在 `src/cli/mod.rs` 加自己的一个变体与一条分派臂；B1 先合，B6 rebase 后只追加自己的 `Captcha(...)` 一行。B2、B4 不改 `src/cli/mod.rs`，只加自己的 `src/cli/<资源>/<子命令>.rs` 文件，并在 `src/cli/homework/mod.rs` 里加**一行**变体。谁重构枚举，谁就违反了 lane 规则。
- **允许写**：见各票 Lane。
- **禁止写**：`src/app/write.rs`、`src/store/pending.rs`（B5）、`src/cli/study/`（B7）。
- **合并顺序**：B1 → B2 → B4 → B6。B1 建立 `homework` 子命令枚举，B2 只加一行；B4 无 CLI 面，先合后合都一样，排在 B2 之后是为了让 `upload.rs` 能引用 B2 的 manifest 类型；B6 最后，它要 rebase `src/cli/mod.rs`。
- **出口判据**：
  - `cargo test -p xxt --test homework_questions` 通过（fixture 作答页 → question-set，用 `schemas/question-set.v1.json` 校验）。
  - `cargo test -p xxt --test homework_files` 通过（部分失败仍出完整 manifest，退出码 7）。
  - `cargo test -p xxt --test upload_stream` 通过（流式、200MiB 上限、`objectid` 三种来源）。
  - `cargo test -p xxt --test captcha_handoff` 通过（挑战图落 `<temp>/xxt/captcha/`，退出码 8，`captcha answer` 回贴同一 `challenge_id`）。
  - 闸门接线一次：`homework_questions`、`upload_stream`、`captcha_handoff` 三条测试各自断言 FakeTransport 记录的每个请求都落在某个 `Permit` 生效期内，且 `rate_state` 里对应 `scope` 行被写过；`progress` 的全量扫描接线移到 C1 统一验收；本 wave 不把它作为放行判据。
  - 写集审计一次：`homework questions` 前后 `$XXT_HOME`、Downloads、Temp 三处 diff，只允许出现 `data/xxt.db` 与其 `-wal`。

### Wave 4：B5、B7

- **输入前提**：B5 等 B1、B3、B4、B6、A3；B7 等 A1、A3、A4、A6、B3。
- **并行 lane**：B5 写 L7 的 `write.rs`、L12 的 `pending.rs`、`src/run/write.rs`、`src/cli/homework/submit.rs`；B7 写 L8 的 `study.rs`、`src/cli/study/**`、`src/cli/mod.rs` 的一行（加 `Study(...)`），以及 L12 的 `src/store/jobs.rs`（新文件，job 状态的唯一仓储）。
- **冲突检查**：两票共享 `src/cli/mod.rs` 一行与 `src/store/`，但文件不同（`pending.rs` 对新建的 `jobs.rs`）。合并顺序固定 B5 → B7。
- **允许写**：见各票 Lane。
- **禁止写**：`src/cli/alias.rs`、`schemas/*.json`（C1、C2 的）。
- **出口判据**：
  - `cargo test -p xxt --test submit_commit` 通过（POST 前落 intent；超时后回查为已交则码 0 且 `verification.state = "submitted"`，回查未交则码 5；重跑不新增 POST）。
  - `cargo test -p xxt --test submit_dry_run` 通过（零 POST，stdout 是 `xxt.write-preview/v1`，与 `--yes` 的校验结论一致）。
  - `cargo test -p xxt --test study_external_answer` 通过（需外答题时以码 9 收尾且 `paused_reason = "manual"`；`study start --answers` 续跑后 `state = "running"`、`paused_reason = null`；无 worker 时 `study answer` 码 2，答案不落库）。
  - `cargo run -q -- homework submit <课程> 1 --input answers.json --dry-run --json | jq -e '.mode == "dry_run"'`。

### Wave 5：C1 ∥ C2

- **输入前提**：Wave 4 合并。
- **并行 lane**：C1 独占 L10 与 `src/main.rs`；C2 独占 `schemas/*.json` 与四个契约测试。`src/contract/**` 两票都只读，发现契约缺陷回 A1 开票。
- **冲突检查**：C2 不碰 `src/cli/`。C1 不改 schema 字段，只改命令名与输出落点。
- **合并顺序**：C1 → C2。C2 的 `json_purity` 从 C1 的命令快照派生，所以 C1 先合；C2 只补测试与 schema 文件，不动命令名。
- **出口判据**：
  - `cargo test -p xxt --test json_purity` 通过（每条命令的 `--json` 输出 `schema_version` 落在 11 份之内；alias 命中时 stderr 有一行弃用提示，stdout 是单个合法对象）。
  - `cargo test -p xxt --test command_surface` 通过（canonical 表逐项可解析，删除命令码 2，附录 B 行数与迁移表相等）。
  - `cargo test -p xxt --test schema_reject` 15 条通过。
  - `cargo test -p xxt --test contract_roundtrip` 11 份通过。
  - `grep -rn "hw-ls\|hw-info" src/` 只命中别名表一处。

### Wave 6：C3

- **输入前提**：C1、C2 合并。
- **并行 lane**：单票，L11 与 `tests/cli_e2e.rs`。
- **出口判据**：
  - `cargo test -p xxt --test cli_e2e` 全绿（mock 服务覆盖 questions → files → submit dry-run → submit --yes → 回查）。
  - 写集审计脚本两次 diff 为空（除 `data/xxt.db` 与 `-wal`）。
  - `cargo run -q -- homework questions <课程> 1 --json 2>/dev/null | jq -e .` 与 `2>&1 >/dev/null | wc -l` 两条一起过：前者非空，后者为零。

## 6 文件所有权矩阵

一行一 lane。写者按 wave 顺序列，前面的先合。跨 lane 只读。

| Lane | 文件范围 | 写者（wave） | 备注 |
|---|---|---|---|
| L1 契约与输出 | `schemas/*.json`、`src/contract/**`、`src/cli/exit.rs`、`src/cli/output.rs`、`src/cli/account.rs`、`tests/contract_roundtrip.rs`、`tests/schema_reject.rs`、`tests/exit_codes.rs`、`tests/fixtures/contract/**` | A1（W1）、B3 只写 `src/contract/answer_set.rs` 与 `tests/schema_reject.rs`（W2）、C2 写 `schemas/*.json` 与四个契约测试（W5） | A1 之后 `src/contract/mod.rs` 的 `schema_version` 常量不再改 |
| L2 临时资产 | `src/app/temp.rs`、`tests/asset_temp.rs` | A2（W1）、C1 只加 `temp clean` 分派（W5） | `temp.rs` 的函数签名在 A2 定稿 |
| L3 proto 读 | `crates/xxt-proto/src/parse/**`、`model/**`、`fixtures.rs`、`tests/parse_fixtures.rs`、`tests/snapshots/**`、`tests/fixtures/pages/**` | A4（W1）、C2 只加组合题与听力 fixture（W5） | 新 fixture 必须先登记 `crates/xxt-proto/src/fixtures.rs` |
| L4 proto 写 | `crates/xxt-proto/src/endpoints.rs`、`session/write.rs`、`session/upload.rs`、`model/work_form.rs`、`tests/write_form.rs` | A5（W2）、B4 追加 `session/upload.rs`（W3） | `session/mod.rs` 不在这条 lane，改它要走 A3 |
| L5 proto 传输 | `crates/xxt-proto/src/transport.rs`、`error.rs`、`class.rs`、`tests/transport_policy.rs` | A3（W2） | `send_once` 的写不重放语义只在这里改 |
| L6 闸门与存储 | `src/run/mod.rs`、`src/run/gate.rs`、`src/store/schema.rs`、`src/store/rate.rs`、`src/store/mod.rs`、`tests/gate_clock.rs`、`tests/store_migrate.rs` | A3（W2） | `schema.rs` 本批唯一写者；之后再改要单独开票 |
| L7 作业用例 | `src/app/questions.rs`、`src/app/assets.rs`、`src/app/answers.rs`、`src/app/write.rs`、`src/app/upload.rs` | B1（W3）、B2（W3）、B3（W2，只 `answers.rs`）、B4（W3，只 `upload.rs`）、B5（W4，只 `write.rs`） | `write.rs` 是唯一允许发 POST 的应用层模块；`upload.rs` 只拼装上传计划与嵌入 HTML，不发请求 |
| L8 study 与验证码 | `src/app/study.rs`、`src/app/captcha.rs`、`src/run/verify.rs`、`src/run/write.rs` | B6（W3，`captcha.rs`+`verify.rs`）、B7（W4，`study.rs`）、B5（W4，`run/write.rs`） | `verify.rs` 与 `captcha.rs` 是同一票，不拆 |
| L9 engine | `crates/xxt-engine/src/**`、`crates/xxt-engine/tests/**` | A6（W2） | B7 只实现 trait，不改 engine |
| L10 CLI | `src/cli/mod.rs`、`src/main.rs`、`src/cli/homework/**`、`src/cli/captcha/**`、`src/cli/study/**`、`src/cli/temp.rs`、`src/cli/alias.rs` | A1 只写 `exit.rs`/`output.rs`/`account.rs` 与 `mod.rs` 的一行 `pub mod output;`、B1 建 `homework`（W3）、B6 建 `captcha`（W3）、B5 加 `homework/submit`（W4）、B7 建 `study`（W4）、C1 全量（W5） | 一 wave 一主写者；其余票每文件最多加一行注册 |
| L11 测试与 fixture | `tests/cli_e2e.rs`、`tests/fixtures/recorded/**`、`tests/support/**` | C3（W6） | mock 服务只在这里 |
| L12 作业与 job 存储 | `src/store/pending.rs`、`src/store/jobs.rs` | B5（W4，`pending.rs`）、B7（W4，`jobs.rs` 新建） | 两文件互不相交；`jobs.rs` 在 A3 定下的 DDL 上做读写，DDL 本身仍只在 `schema.rs` |

三条硬规则：

1. `src/store/schema.rs`、`src/contract/mod.rs`、`src/cli/exit.rs` 是三个单点文件。本批每个只允许一个写者，写完即冻结。
2. `src/app/mod.rs` 不是单点文件：A2、B1、B2、B4、B6、B7 各在其末尾追加一行 `pub mod`，冲突保留双方。A1 的模块注册在 `src/lib.rs`（`pub mod contract;`），`cli::output` 的声明是 `src/cli/mod.rs` 的一行 `pub mod output;`。
3. `Cargo.toml` 只追加。新增依赖写在 `[dependencies]` 或 `[dev-dependencies]` 的字母序位置，冲突保留双方。

## 7 验收方法

不接受「代码存在」。每票至少一条命令级或测试级判定，判定必须能在一个空数据库、一个 fixture、一个假时钟上复现。

| 类型 | 手段 | 命令形态 | 反例要求 |
|---|---|---|---|
| 契约 | golden fixture 往返 + jsonschema 双校验 | `cargo test -p xxt --test contract_roundtrip` | 改一个字段名应当失败 |
| 拒收 | 反例逐条断言退出码 2 与 `error.type` | `cargo test -p xxt --test schema_reject` | 15 条，少一条不算过 |
| 协议 | fixture 或 mock 服务断言请求与响应 | `cargo test -p xxt-proto --test write_form` | 字段顺序错、少一个 hidden、`answerwqbid` 无尾逗号，三种都要红 |
| 风控 | 假时钟 + 固定 jitter seed，端点隔离断言 | `cargo test -p xxt --test gate_clock` | 命中一个端点后另一个端点的 `backoff_until` 必须仍为 NULL |
| 写侧 | mock 服务的 500、超时、302、非 JSON 四种响应 | `cargo test -p xxt --test submit_commit` | 任一种触发第二次 POST 即失败 |
| 临时文件 | 同字节两次物化、权限、删后重校验 | `cargo test -p xxt --test asset_temp` | 路径不同或权限宽松即失败 |
| CLI | stdout 是唯一 JSON，stderr 人读，退出码 | `xxt <命令> --json 2>/dev/null` 接 `jq -e .`，再查 `echo $?` | stdout 出现第二行非 JSON 即失败 |

真账号验收不进 CI，写在 `docs/design/acceptance/` 下，由主会话在 Wave 4 之后安排一次。理由是一次失败会污染整批记录（`docs/design/roadmap-prd.md:896-901`）。

## 8 风险与缓解

| 风险 | 现状证据 | 影响票 | 缓解 |
|---|---|---|---|
| 真实账号的写侧协议未验证 | 提交链只有页面 JS 与一份真站页面（`biz-final-quiz.html:692-718`） | A5、B4、B5 | 先 dry-run，再由主会话安排一次低风险作业真提交；失败按 `write_uncertain` 落 pending，不重放 |
| `workEnc`/`openc`/`enc` 与 `uploadEnc` 的生命周期 | `uploadEnc` 与作答页绑定，换作业必须重抓（`C:/Repos/xuexitong-submit/xuexitong_submit/models.py` 的 `UploadContext`） | A5、B4 | 每次提交前重拉作答页；缓存只存 `(courseid, clazzid)` 级签名，收到「没有此页面访问权限」立即失效 |
| 组合题与听力页面样本不足 | 参考仓库有合成 fixture（`tests/test_listening.py:24-47`），真站样本为零 | A4、C2 | 合成 fixture 先落，断言形状；真站样本到位前 `children` 的 DOM 形态标未验证 |
| CDN 下载缺 Referer 返回 403 | 只有代码注释一处，无抓包、无测试（`xuexitong_mcp/client.py:751-754`） | B2 | 物化请求按来源页设 Referer；403 归类为纠因而不是退避；失败项写 `status=failed` 与 `error` |
| 上传大小上限 200MiB 是自定值 | 参考实现 `upload.py:23` 的常量，无服务端证据 | B4 | 上限做成常量并在 `asset-manifest` 与拒收规则里同源；超限退出码 2 |
| study quiz 提交协议只有二手转述 | `mooc-ans/api/work` 与 `addStudentWorkNewWeb` 仅在 `REDESIGN.md` 出现 | B7 | B7 只做到「暂停并交出 question-set」「`study answer` 恢复」，**不提交 quiz 答案**；提交留给证据到位后的新票 |
| 退出码全 CLI 迁移面宽 | 38 条命令、7 个旧码（`src/cli/exit.rs:28-38`），`tests/exit_codes.rs:11-53` 锁旧值 | A1、C1 | A1 先改映射与测试，`whoami` 一条命令走通；C1 批量迁移，每命令一条 `command_surface` 断言 |
| fixture 里有 8 个手工构造页 | `crates/xxt-proto/src/fixtures.rs:1-6` 自认 | A4、B1、B2 | 凡是只靠手工页得出的 DOM 结论，在票里标「合成页证据」；A4 只把这类字段做成可选 |
| 存储是 TEXT 时间戳与 INTEGER 设计冲突 | `src/store/schema.rs:23-49` 对 `docs/design/architecture.md:1272-1301` | A3、B5、B7 | A3 一次迁到 v5，迁移测试断言列类型；M3 之前无生产数据，允许重建表 |

## 9 完成定义

两条门，各自可判定。

#### Gate-1（第一阶段完成，Wave 1 到 4）

- 11 份 schema 在 `schemas/`，11 份契约类型在 `src/contract/`，`contract_roundtrip` 与 `exit_codes` 绿。
- `homework questions`、`homework files`、`homework submit --dry-run`、`homework submit --yes` 四条命令对 fixture 或 mock 服务可用，退出码 0/2/5/7 各有断言。
- `captcha image` 能交出挑战对象与退出码 8；`captcha answer` 能回贴并被拒或通过。
- `study start` 遇 quiz 输出 question-set 与退出码 9；`study start --answers` 续跑时已完成任务点不重发。
- `gate_clock` 假时钟断言全绿，`pending_writes` 有真实写入与回查。
- `cargo test --workspace` 与 `cargo clippy --workspace -- -D warnings` 绿。

这不是 M8 做完。M4 的四类 runner、M5 的余下交付、M6、M7、M8 都在 DAG 里，Gate-1 之后各自解锁。

#### Gate-2（第二批，Wave 5 与 6）

- `command_surface` 与 `json_purity` 覆盖全部 canonical 命令，alias 只剩弃用提示且 stdout 合同不变；`hw-ls`/`hw-info` 只出现在别名表一处。
- `schema_reject` 15 条、`contract_roundtrip` 11 份全绿，`exit_matrix` 十二个码与十三个 `error.type` 全覆盖。
- `cli_e2e` 全流程绿，Gate-2 四项判决全绿，写集审计两次 diff 为空。

## 10 后续里程碑（只列依赖，不开票）

| 里程碑 | 依赖 | 为什么不在本批 |
|---|---|---|
| M4 余下 | Gate-1 的 A6、B3、B7 | 四类 runner 要 `multimedia/log` 的 enc 与 `isdrag` 取值，参考仓库零证据 |
| M5 余下 | Gate-1 全部 | C2 已覆盖 homework 侧契约；验证码三份已由 A1 落 schema，只剩接线 |
| M6 daemon | Gate-2 | 要 `control` 表消费与单实例锁；锁的 crate 未选型（`docs/design/architecture.md:1355-1367`） |
| M7 考试 | M6 | 考试 `enc` 只能在浏览器取，提交流程无 POST 证据 |
| M8 AI 实践取证 | M7 | 只做取证，xxt 侧不产出 AI 命令（D66） |

## 11 未决问题

留给主会话裁决。每条给默认值，默认值就是票里已经写下的那一版。

1. **quiz 暂停的原因值**。简报写 `PausedReason::Answer`，设计与 D65 的 CHECK 只有 `captcha`/`manual`/`window`。默认按设计：quiz 暂停落 `manual`，由 `kind = 'quiz'` 与 `AnswerSource` 返回空共同判定「等外部答案」。若裁定加第四值，A3 的迁移与 A6 的枚举都要改，两张票各加半天。
2. **`study answer` 的跨进程存放点**。设计说「写进进程内答案表」，但 `study start` 前台进程退出后没有存活 worker，且 D65 不许答案落库。默认取 (a)：答案只经 `study start --answers` 预载，或在 worker 存活时由 `study answer` 写入；无 worker 时 `study answer` 退出码 2，提示用 `--answers`。若裁定 (b) 加答案表，A3 的迁移多一张表。
3. **11 份 schema 全量提前**。默认 A1 一次落 11 份，解决 M4↔M5 的循环。若坚持只落 7 份，B7 的输出类型要先造临时对象，C2 返工。
4. **组合题内填空的 `{content,name}` 由谁生成**。参考实现不生成，页面 JS 生成（`biz-final-quiz.html:1883-1927`）。默认 xxt 生成，答案包只要求 `blanks`。
5. **`exam files` 归属**。默认移出 C2，归 M7。若要在本批做，需要一份考试页 fixture，目前没有。
6. **CLI 一行注册的合并规则**是否接受。默认接受（Wave 3 起每票最多改一行枚举）。若不接受，需在 Wave 3 加一张独立的接线票，16 张变 17 张。

## 附录 A ticket 索引

| 编号 | 标题 | Blocked by | Wave | Status |
|---|---|---|---|---|
| A1 | 契约骨架：11 份 schema、contract 类型、错误信封、退出码、输出助手 | None | 1 | ready-for-agent |
| A2 | 临时根与 asset 存储：内容寻址、物化、权限、gc 底座 | None | 1 | ready-for-agent |
| A3 | 风控基础件：端点分类、六类预算、rate_state、端点退避、假时钟 | None | 2 | ready-for-agent |
| A4 | 读侧协议字段：options key 与 label、assets、children、正文规范化 | None | 1 | ready-for-agent |
| A5 | 写侧协议字段：submitForm 抽取、uploadEnc、validate、提交与回查响应 | A4、A3 | 2 | blocked |
| A6 | engine 生命周期前置：JobRecord 扩列、AnswerQuery 扩键、quiz 暂停边 | None | 2 | ready-for-agent |
| B1 | homework questions：question-set 输出 | A1、A4 | 3 | blocked |
| B2 | homework files：asset-manifest 与码 7 | A1、A2、A3、A4 | 3 | blocked |
| B3 | answer-set 校验：静态校验、target 比对、artifact 检查 | A1、A4 | 2 | blocked |
| B4 | 附件上传：流式、objectid 提取、嵌入 HTML | A2、A5 | 3 | blocked |
| B5 | homework submit：两段式、intent 先行、以回查为准 | B1、B3、B4、B6、A3 | 4 | blocked |
| B6 | 验证码交接：challenge 与 120 秒窗口 | A1、A2、A3、A5 | 3 | blocked |
| B7 | 学习侧生命周期：job 状态、pending、checkpoint 续跑 | A1、A2、A3、A4、A6、B3 | 4 | blocked |
| C1 | canonical 命令面：迁移、别名退役、附录 B | B1、B2、B3、B4、B5、B6、B7 | 5 | blocked |
| C2 | 契约硬化：15 条拒收、11 份往返、纯度、退出码矩阵 | A1、B1、B2、B3、B4、B5、B6、B7 | 5 | blocked |
| C3 | 端到端：八步链条、写集审计、Gate-2 判决 | C1、C2、B1、B2、B4、B5、B6、B7 | 6 | blocked |

`Status` 的判定规则：所有 blocker 已合并且票内没有「未验证」前置项时改为 `ready-for-agent`。Wave 是排期，Status 是可派发性，两者不是一回事。

## 附录 B 命令迁移说明

迁移表 `docs/design/architecture.md:1387-1404` 的逐行落点，18 行，与表一一对应。C1 执行后按实际结果回填「处置」一列；行数少一行或多一行都算未完成。删除命令不在这张表里：`architecture.md:1456` 列了六条（`xxt ai`、`xxt ai ask`、`xxt aipractice`、`xxt ui`、`hw upload`、`hw audio`），前四条随 D52/D66 废止，后两条在表内标「已删除」。

| 旧名 | canonical | 处置 |
|---|---|---|
| `courses` | `xxt course list` | 别名，stderr 一行提示 |
| `progress` / `chapters` / `materials` / `download` | `xxt course progress` / `chapters` / `materials` / `download` | 别名；`download` 的 `--out` 缺省改为临时根 |
| `notice` | `xxt notice list` | 别名 |
| `today` / `next` / `week` | `xxt schedule today` / `next` / `week` | 别名 |
| `ics` | `xxt schedule export --format ics` | 别名 |
| `pan` | `xxt cloud-drive list` | 别名 |
| `hw` | `xxt homework` | 别名 |
| `hw list` / `hw show` / `hw info` | `xxt homework list` / `show` / `info` | 别名 |
| `hw assets` | `xxt homework files` | 别名 |
| `hw answer` | `xxt homework submit` | 别名 |
| `hw upload` / `hw audio` | 无 | 已删除，码 2 |
| `brush` | `xxt study` | 别名 |
| `brush answer` | `xxt study answer` | 别名 |
| `auth challenge` / `auth verify` | `xxt captcha image` / `xxt captcha answer` | 别名 |
| `tmp gc` | `xxt temp clean` | 别名 |
| `status` | `xxt account status` | 别名 |
| `auth migrate` | `xxt account migrate` | 别名 |
| `hw-ls` / `hw-info` | 无 | 已删除（M5）；M3 起仍打弃用提示 |

两条说明：

- `exam` 组四行（`list`、`questions`、`files`、`submit`、`assist`）不在本批注册，归 M7。命令面审查脚本按 M3 范围比对，跳过这五行并在输出里列名，不当作失败。
- 别名在 M3 到 M5 之间保留，只保证能跑且 stdout 合同与 canonical 相同。`--help` 文案、参数顺序、参数别名不做兼容承诺。

# B7 学习侧生命周期：job 状态、pending、checkpoint 续跑

- 编号：B7
- Wave：4
- 里程碑：M3

## What to build

学习任务第一次能停在一个明确的「等外部答案」状态，并且在答案到位后从断点继续，不需要人看日志。

可观察行为：

1. `xxt study start <课程> [--answers answers.json] [--concurrency <n>] --json` 建 job 并跑一轮。正常结束输出 `xxt.job-status/v1`；遇到需要外部答案的题时输出 `xxt.question-set/v1` 并以退出码 9 收尾，job 落 `paused`，`paused_reason = "manual"`，已完成的任务点在库里留痕。
2. `xxt study pending --json` 列出所有在等外部答案的题，`questions[]` 每项含 `job_id`、`qid`、`stem`、`kind`、`answer_type`、`options`，与 question-set 同形。
3. 答案到位后再次 `xxt study start <课程> --answers answers.json --json`：已完成的任务点跳过，暂停的题用预载答案继续，输出的 job-status `state` 回到 `running`，`paused_reason` 为 null。这是 M3 的续跑路径。
4. `xxt study answer <job-id> --input answers.json --json` 在本批只做两件事：校验 answer-set（走 B3），以及在没有存活 worker 时退出码 2 并在 stderr 给出 `study start --answers <file>`。答案不落库，也不伪装成已入队。
5. 因验证码暂停（`paused_reason = "captcha"`）时 `study answer` 退出码 8，stderr 给 `captcha image`。
6. `xxt study pause [<job-id>] --reason <captcha|manual|window> --json` 与 `xxt study resume [<job-id>] --json` 改 job 状态并输出 job-status。`resume` 不接受 `--input`。
7. `xxt study plan [--course <课程>] --json` 输出待跑章节列表，不触网、不改状态。
8. `xxt study status [<job-id>] --json` 与 `pending`、`plan` 用同一份 schema，键集合一致。
9. `xxt study watch [--course <课程>] --json` 一行一个 job-status 事件，换行分隔，每行独立可解析，终态后退出。
10. `xxt study probe [--course <课程>] --json` 保留 M1 探针语义，报告落 `<temp>/xxt/probe/`。

第 3 与第 4 条合起来是本批的边界：M3 只有「预载答案 + 断点续跑」，没有跨进程喂答案。worker 池、跨进程通道、并发调度、孤儿回收留给 M6。`study answer` 的完整语义（把答案交给存活 worker）到 M6 才有，届时它的退出码 2 分支换成 IPC 调用，CLI 面不变。

答案不落库这条来自 D65 与实施计划 §11 第 2 条的默认值 (a)。写票时没有把「答案表」加进迁移，因为加一张表要重开 `src/store/schema.rs`，而该文件在 A3 之后冻结。

## Blocked by

A1（job-status schema）、A2（`<temp>/xxt/probe/` 报告目录）、A3（闸门与 `WaitingExternalAnswer`）、A4（quiz 题目解析）、A6（引擎生命周期：`AnswerQuery`、`HopOutcome::NeedsAnswer`、JobRecord 扩列）、B3（答案校验）

## Lane / write ownership

允许写：

- `src/app/study.rs`（新，study 的编排层）
- `src/cli/study/mod.rs` 与 `plan.rs`、`start.rs`、`pause.rs`、`resume.rs`、`status.rs`、`pending.rs`、`watch.rs`、`answer.rs`、`probe.rs`（新）
- `src/cli/mod.rs`：本 wave 只加 `Study(StudyCmd)` 一个变体与一条分派臂
- `src/app/mod.rs`：只加 `pub mod study;` 一行
- `src/store/jobs.rs`（新，job 状态的唯一仓储）：`upsert_job`、`set_state`、`list_by_state`、`record_step_done`、`completed_steps`
- `src/store/mod.rs`：只加一行 `pub mod jobs;`
- `tests/study_external_answer.rs`（新）

禁止写：`src/run/**`（A6 的引擎内部）、`src/store/schema.rs`（A3 之后冻结，`jobs` 的 DDL 只在那里，本票不建表、不改列）、`src/app/write.rs`（B5 的）、`crates/**`、`src/contract/**`。

## Parallelism

Wave 4 与 B5 并行，写集不重叠：B5 写 `src/store/pending.rs`，B7 新建 `src/store/jobs.rs`。B5 不改 `src/cli/mod.rs`；B7 只在该文件加 `Study(StudyCmd)` 一个变体与一条分派臂。

## Acceptance criteria

- [ ] `cargo test -p xxt --test study_external_answer` 通过，八条场景：
  - [ ] `start` 无预载答案时遇 quiz：退出码 9，stdout 是 question-set，job `paused` 且 `paused_reason = "manual"`
  - [ ] 该 job-status 与 question-set 都过各自 schema
  - [ ] `pending` 列出该题，选项 `key` 与 `label` 正确
  - [ ] `start --answers answers.json` 续跑：已完成任务点的请求计数不增加，`state = "running"`、`paused_reason = null`
  - [ ] `answer` 无 worker：退出码 2，stderr 含 `study start --answers`
  - [ ] `answer` 输入非法：退出码 2，`error.type = "InputInvalid"`，零请求
  - [ ] 验证码暂停时 `answer` 退出码 8，stderr 含 `captcha image`
  - [ ] `resume --input x.json` 退出码 2（未知参数）
- [ ] `cargo run -q -- study pending --json | jq -e '.schema_version == "xxt.job-status/v1"'` 退出码 0（无任务时是空数组对象）
- [ ] `study status`、`study pending`、`study plan` 三者 `jq -S 'keys'` 逐字相等
- [ ] `cargo run -q -- study watch --json | head -1 | jq -e .` 成功，进程在终态后自行退出（超时 30 秒）
- [ ] 答案不落库：续跑前后 `sqlite3 <db> ".tables"` 不变，且 `select count(*) from jobs` 无答案列（列集合与 A6 定稿一致）
- [ ] 写集审计：`study answer --json` 前后 CWD diff 为空；`study probe` 只新增 `<temp>/xxt/probe/` 下文件
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `src/app/study.rs`：
   - `pub async fn start(&self, course: &str, answers: Option<PathBuf>, concurrency: u8) -> Result<StudyStart>`
   - `pub async fn pending(&self) -> Result<Vec<PendingQuestion>>`
   - `pub async fn answer(&self, job: JobId, set: &AnswerSet) -> Result<JobStatus>`（校验后走「无 worker → 码 2」分支）
   - `pub async fn pause(&self, job: Option<JobId>, reason: PausedReason) -> Result<JobStatus>`
   - `pub async fn resume(&self, job: Option<JobId>) -> Result<JobStatus>`
   - `pub async fn plan(&self, course: Option<&str>) -> Result<JobStatus>`
   - `pub async fn status(&self, job: Option<JobId>) -> Result<JobStatus>`
   - `pub fn watch(&self, course: Option<&str>) -> impl Stream<Item = Result<JobStatus>>`
   - `enum StudyStart { Finished(JobStatus), NeedsAnswer(QuestionSet, JobStatus) }`
   - 断点续跑的实现点：`start` 读既有 job 的已完成任务点集合，跳过它们；预载答案按 `qid` 建表供 `HopOutcome::NeedsAnswer` 消费
2. `src/store/jobs.rs`：`upsert_job(&JobRecord)`、`set_state(job_id, state, paused_reason)`、`list_by_state(state)`、`record_step_done(job_id, knowledge_id)`、`completed_steps(job_id)`；列名与类型完全按 A3 定稿的 DDL，不新增列。
3. `src/cli/study/**`：九个子命令的解析与退出码映射（0/2/8/9/10）。
4. `tests/study_external_answer.rs`：八条场景，sqlite 用临时 `XXT_HOME`。

## Protocol facts / unknowns

- 学习侧只有二手描述，仓库内零 fixture（`docs/input/REDESIGN.md:96-130`）。协议面全部按「页面实测后补」写：解析集中在 `src/app/study.rs`，与 CLI 面解耦。
- 命令语义与退出码见 `architecture.md:1439-1446`；设计对 `study answer` 的描述是「写进进程内答案表，job 置回 queued」（`:1095-1098`），那要求一个存活 worker，而 M3 的 `start` 是前台单轮，没有独立进程。
- `paused_reason` 保持三值，quiz 暂停用 `manual`（实施计划 §4.1 第 6 条）。
- 状态机边 `paused --> queued: study answer`（`architecture.md:1076`）在本批由 `start --answers` 触发，边本身不变。

未验证：quiz 作答页 DOM、提交端点、外部答案的判定信号。B7 的验收全部在 FakeTransport 上成立；真站行为在 M6 以实测替换 fixture。`study watch` 在 M6 之前是 1 秒轮询快照，不是事件推送。

## Status

blocked

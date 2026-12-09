# B1 homework questions：question-set 输出

- 编号：B1
- Wave：3
- 里程碑：M3

## What to build

Agent 第一次能用一条命令拿到一份作业的全部题目，不下载任何字节，不需要回读 HTML。

可观察行为：

1. `xxt homework questions <课程> <序号> --json` 输出一个 `xxt.question-set/v1` 对象，包含 `target`、`content_format`、`questions[]`、`assets[]`。stdout 只有这一个对象。
2. `target` 的九个字段与设计一致：`kind = "homework"`、`course_id`、`course_name`、`clazz_id`、`work_id`、`exam_id = null`、`job_id = null`、`index`、`title`。
3. 请求顺序是 `work/list` → task 链接 → 跟 302 → `dowork`。`dowork` 的 URL 只由上一步产出，不接受外部拼装。302 落到 `/work/preview` 时报告「只读作业」，退出码 0 且 `questions` 为空。
4. 只读：全程只有 GET，没有 POST；不写任何文件；CWD 零写入。
5. 退出码：0 成功；2 参数错误；4 端点改版（`ParseDrift`）；6 课程名命中多条；7 部分题不可作答（见第 9 条）；10 命中端点退避未到期。
6. 空卷也输出对象，`questions` 为空数组。
7. 每次请求前向 `AccountGate::acquire` 申请一个许可，不许直接进 transport：`work/list` 走 `RateClass::List`，task 链接、302、`dowork` 各走 `RateClass::Page`，`scope` 用 A3 的 `scope_for(endpoint_id)`。调用点在 `src/app/questions.rs`，四个请求四次 acquire，没有旁路。
8. 表外 `answer_type`（22 附件、24 复合、以 23 为代表的平台新增码）不是错误：该题 `response.type = "unsupported"` 且 `raw_type` 保留原码（`architecture.md:473-475`），命令退出码 0，stderr 一行列出 qid 与原码。能不能交是 submit 侧的事，B3 在 answer-set 校验时报类型不兼容；取题侧不为它降级退出码。
9. 单题结构缺失才退 7：题目容器在、`qid` 与 `answertype` 都在，但题干或选项/子题正文解不出，题目对象合法而不可作答。默认退出码 7，stdout 仍是一份完整 question-set，该题 `response.type = "unsupported"` 与原码 `raw_type`，stderr 列出 qid；带 `--allow-partial` 时退出码 0，提示仍只走 stderr。缺 `qid` 或 `answertype` 的题输不出合法对象，归第 3 条的码 4。question-set 顶层没有 `warnings` 字段（`architecture.md:411-417`），不为这件事新加字段。

第 8 与第 9 条定清 0 与 7 的边界：4 是整页判不了（缺 `div.questionLi` 且非 preview、题块缺 `qid` 或 `answertype`），7 是单题结构缺失，`unsupported` 本身不是 7 的理由。`--allow-partial` 在取题侧只放宽第 9 条这一类；它不改变 4，也不改变表外码的输出，因为那些已经是合法结果。

## Blocked by

A1（`QuestionSet` 类型与 schema）、A4（作答页解析）

## Lane / write ownership

允许写：

- `src/app/questions.rs`（新）
- `src/cli/homework/mod.rs`（新，建 `HomeworkCmd` 枚举）、`src/cli/homework/questions.rs`（新）
- `src/cli/mod.rs`：本 wave B1 与 B6 两票可改；本票只加 `Homework(HomeworkCmd)` 一个变体与一条分派臂
- `src/app/mod.rs`：只加 `pub mod questions;` 一行
- `tests/homework_questions.rs`（新）、`tests/fixtures/json/question-set.homework.1.json`（golden）

禁止写：`src/cli/exit.rs`、`src/cli/output.rs`、`src/contract/**`、`crates/**`、`src/app/write.rs`、`src/app/assets.rs`、`src/store/**`。`src/cli/homework/` 下的 `files.rs`、`submit.rs` 不属于本票。

## Parallelism

与 B2、B4、B6 同 wave。B1 与 B6 是本 wave 可改 `src/cli/mod.rs` 的两票，各自只加一个变体与一条分派臂；B2 不改 `src/cli/mod.rs`。合并顺序 B1 → B2 → B4 → B6。

## Acceptance criteria

- [ ] `cargo test -p xxt --test homework_questions` 通过：FakeTransport 按顺序喂 `work/list`、302、`dowork` 三个响应，输出与 golden 逐字段相等
- [ ] 输出的 JSON 用 `schemas/question-set.v1.json` 校验通过（`jsonschema` crate，运行时校验一次）
- [ ] `cargo run -q -- homework questions <课程> 1 --json | jq -e '.schema_version == "xxt.question-set/v1" and (.target.kind == "homework")'` 退出码 0
- [ ] `cargo run -q -- homework questions <课程> 1 --json 2>/dev/null | wc -l` 输出 `1`
- [ ] 只读断言：FakeTransport 记录的请求里没有 POST；运行前后 `$XXT_HOME`、Downloads、Temp 三处 diff 为空
- [ ] 只读作业（302 到 `/work/preview`）一条：退出码 0，`questions` 为空数组，stderr 有一行人读说明
- [ ] 端点改版一条：把 `dowork` 响应改成缺 `div.questionLi` 且不是 preview，退出码 4，`error.type == "ParseDrift"` 且带端点 id
- [ ] 部分解析一条：某题 `answer_type` 为未知值（如 23），退出码 0，该题 `response.type == "unsupported"`、`raw_type == "23"`，stderr 一行含 qid
- [ ] 结构缺失一条：把某题题干节点删掉（`qid` 与 `answertype` 保留），默认退出码 7，该题 `response.type == "unsupported"`、`raw_type` 是原码，stdout 仍过 schema；加 `--allow-partial` 后退出码 0，stderr 仍列 qid
- [ ] 闸门：FakeTransport 记录的全部请求每个都落在某个 `Permit` 生效期内，且 `rate_state` 里 `work/list` 与 `dowork` 两个 `scope` 行被写过（`next_at` 非 NULL）
- [ ] 课程名命中多条一条：退出码 6，`error.message` 列出候选
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `src/app/questions.rs`：
   - `pub async fn homework_question_set(&self, course: &str, index: u32) -> Result<QuestionSet>`
   - 内部四步：`resolve_course` → `list_works` → `open_task` → `parse_dowork`；每步的错误按 `Auth`/`ParseDrift`/`Risk` 分类
   - `target` 的 `clazz_id` 来自课程中间页的 `clazzid`，`work_id` 来自列表项的 `workId`
2. `src/cli/homework/mod.rs`：`HomeworkCmd::{Questions(QuestionsArgs)}`，`pub fn dispatch(...)`。
3. `src/cli/homework/questions.rs`：参数 `<课程> <序号>`、`--allow-partial` 与全局 `--json`；人读模式把题目按序号打印为文本。
4. `tests/homework_questions.rs`：三条场景（正常、只读作业、端点改版）。
5. golden：`tests/fixtures/json/question-set.homework.1.json`，含 `[asset:a1]` 占位与两项 options；顶层字段严格是 `schema_version`、`target`、`content_format`、`questions`、`assets` 五个。

## Protocol facts / unknowns

页面实证与代码注释：

- 作答页 URL 只能由 task 链接的 302 产出，跳过 task 直接拼 `answerId` 会被判操作异常（`C:/Repos/xuexitong-submit/xuexitong_submit/session.py:360-378`）。
- 列表参数 `courseId`、`classId`、`cpi`、`ut=s`、`openc`、`enc`、`t`、`stuenc`、`isdisplaytable=2`（`session.py:326-334`）。
- 302 到 `/work/preview` 表示只读（`session.py:360-378`）。

未验证：

- 空卷页面的 DOM 形态，仓库里没有样本。无 `div.questionLi` 且不是 preview 时本票按码 4 报 `ParseDrift`（分不清空卷与改版，先把证据缺口暴露出来），不当作空卷，这一点标未验证。
- `clazz_id` 与 `cpi` 在跨学期课程上是否稳定。

## Status

ready-for-agent（A1/A3/A4 已完成）

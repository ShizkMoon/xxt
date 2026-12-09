# B3 answer-set 校验：静态校验、target 比对、artifact 检查

- 编号：B3
- Wave：2
- 里程碑：M3

## What to build

一份 `answers.json` 在被用于任何一次网络请求之前，能被判成「可以交」或「哪里不对，第几个字段」。

可观察行为：

1. 静态校验不触网。给一份带未知字段、相对路径、重复 qid、单选两个 key、artifact 不存在的答案包，命令立刻退出码 2，`error.type = "InputInvalid"`，`error.message` 带字段路径（例如 `answers[2].choices: 未知字段 "letters"`）。FakeTransport 的请求计数必须是 0。
2. target 比对在拿到 question-set 之后进行。`target` 任一字段不相等即拒收，包括两个作业题号都从 1 到 20 但 qid 不同的情况。
3. artifact 校验顺序固定：存在 → 是普通文件（不跟随符号链接）→ 非空 → 不超过 200MiB → `sha256` 若给则比对 → 扩展名与 mime 不与 `kind` 冲突。任一步失败退出码 2，错误带 qid 与路径。
4. 缺题默认拒收，列出缺的 `qid` 与 `number`；给 `--allow-partial` 时放行，由调用方在 preview 的 `warnings` 里列出。多出来的 qid 永远拒收。
5. 校验器是库，不是命令。B5 在 dry-run 与 `--yes` 两条路径上都调用同一份。

第 1 条是本票的存在理由：写请求不重放，所以答案包的错误必须在第一个请求之前发现，而不是在提交失败之后。

## Blocked by

A1（契约类型与 schema）、A4（question-set 与 `answer_type` 语义）

## Lane / write ownership

允许写：

- `src/contract/answer_set.rs`（A1 已建类型，本票加校验函数）
- `src/app/answers.rs`（新）
- `tests/schema_reject.rs`、`tests/answer_validate.rs`（新）
- `tests/fixtures/contract/answer-set.*.json`（反例样本，A1 只放了一份合法 golden）

禁止写：`src/contract/mod.rs`（`schema_version` 常量已冻结）、`src/contract/question_set.rs`、`src/app/write.rs`、`src/cli/**`、`crates/**`、`schemas/**`。

## Parallelism

与 A3、A5、A6 同 wave。四票文件集合不交。B3 只读 A4 的 `Question` 与 A1 的 `AnswerSet` 类型。

## Acceptance criteria

- [ ] `cargo test -p xxt --test schema_reject` 通过，九条反例各一条用例：
  - [ ] 未知字段（`answers[0].letters` 而不是 `choices`）
  - [ ] 缺必填字段（`answers[0].qid` 缺失）
  - [ ] 未知 `schema_version`（`xxt.answer-set/v2`）
  - [ ] 相对路径 artifact（`./a.png`）
  - [ ] 重复 qid
  - [ ] qid 不在 question-set 里
  - [ ] 单选给两个 key
  - [ ] artifact 不存在
  - [ ] `kind=image` 但路径是 `.pdf`
- [ ] 每条反例都断言三件事：退出码 2、`error.type == "InputInvalid"`、`error.message` 含字段路径
- [ ] `cargo test -p xxt --test answer_validate` 通过，静态校验阶段 FakeTransport 请求计数为 0
- [ ] 缺题一条：不带 `--allow-partial` 拒收并列出 `qid` 与 `number`；带则放行且 `warnings` 条数等于缺题数
- [ ] artifact 六步校验各一条用例，含符号链接（Unix 门控）与 200MiB 边界（用稀疏文件或直接构造元数据，不真写 200MiB）
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `src/contract/answer_set.rs` 追加：
   - `pub fn validate_static(set: &AnswerSet) -> Result<Validated, Vec<FieldError>>`（字段、路径、重复、artifact 六步）
   - `pub fn validate_against(set: &AnswerSet, qs: &QuestionSet, allow_partial: bool) -> Result<Validated, Vec<FieldError>>`（target、qid 成员、类型兼容、填空序号）
   - `FieldError { path: String, message: String, hint: Option<String> }`
2. `src/app/answers.rs`：`load(path) -> Result<AnswerSet>`（读入后立刻 `canonicalize`，schema 里的路径仍要求绝对）、`preview_rows(...)`（给 B5 的 `write-preview.questions[]` 用）、`missing_questions(...)`。
3. `tests/schema_reject.rs` 九条；`tests/answer_validate.rs` 纯库测试。
4. `tests/fixtures/contract/` 下九份反例样本，文件名带用例名。

## Protocol facts / unknowns

本票不触网。两条约束来自设计而不是服务端：

- 答案类型与 `answer_type` 的兼容表：`0→choice`、`1→multi_choice`、`2→fill_blank`、`3→judge`、`4/5/6/7/8/18/9→text`、`19→composite`（`docs/design/architecture.md:460-475`）。
- artifact 的 `kind=image` 只接受 `png/jpg/jpeg/gif/webp/bmp`；`kind=file` 拒绝 `exe/dll/msi/bat/cmd/ps1/sh`（`docs/design/architecture.md:796-808`）。

未验证：判断题的提交值是 `true`/`false` 字面量，只有页面 JS 依据，真站无判断题样本（`README.md:237`）。本票只校验答案包里的布尔，不生成提交串。

## Status

completed（Wave2：4e88194；加固：7386d06）

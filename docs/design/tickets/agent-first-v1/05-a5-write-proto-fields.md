# A5 写侧协议字段：submitForm 抽取、uploadEnc、validate、提交与回查响应

- 编号：A5
- Wave：2
- 里程碑：M3

## What to build

提交作业需要的表单、签名、校验与响应语义，第一次能从一个真实页面里完整取出来，并且能判出「交上了」「没交上」「不知道」三种结论。

可观察行为：

1. 打开作答页后能得到一个表单描述：提交地址、按页面顺序排列的 `(name, value)` 列表、每题一对 `answertype{qid}` 与 `answer{qid}` 的占位位置、以及 `uploadEnc`、`uploadTimeStamp`、`userId`、`uploadtype`、`answerId`、`workId`、`courseId`、`classId`、`cpi` 这些上下文字段。
2. 表单之外的 hidden 字段不进 body。`#addTimes`、`#limitWorkSubmitTimes` 在 `<form>` 之前，`uploadEnc`、`userId`、`enc`、`submitStep`、`matchEnc`、`cfid` 有 id 无 name，两者都跳过。
3. `answerwqbid` 是 `qid1,qid2,…,` 带尾随逗号。`pyFlag` 提交时为空串。`version` 在提交地址已有 `&version=N` 时递增到 `N+1`，没有时追加 `&version=1`。
4. `/work/validate` 的四种响应能区分：`status=3` 正常、`status=2` 需要人机验证后继续、`status=1` 账号异常立即失败、`status=0` 警告但可继续。探测不到响应时返回「跳过」而不是失败。
5. 提交响应能分出四种：`status` 假则拒收并带 `msg`；`status` 真且 `stuStatus == 5` 则带回跳地址；其余成功；非 JSON、5xx、超时一律「不确定」。
6. 写请求只发一次。测试里 FakeTransport 的请求计数必须是 1，任何重试都算失败。
7. `workTimesEnc` 不是常量。它在页面上是一个 `name` 为 `workTimesEnc` 的 hidden 字段，初值空串（`biz-final-quiz.html:718`），要等到 `GET /work/verify/code` 成功、响应带回 `data.enc` 后由页面写进去再提交（`:248-250`）。所以 `SubmitForm` 必须允许在发请求前改写这个字段，不能把它当成 15 个常量字段之一。

第 3 条里 `version` 的递增是页面行为，参考实现恒发 `version=1` 与页面不一致（`C:/Repos/xuexitong-submit/xuexitong_submit/submit.py:30-33` 对 `biz-final-quiz.html:2276-2289`）。本票按页面实现，并在票里标未验证。

## Blocked by

A4（共享作答页模型；A4 先合，本票才动端点注册表）、A3（`Captcha { endpoint }` 与 `Risk { endpoint, until }` 两个错误变体本票的响应分类要用）

## Lane / write ownership

允许写：

- `crates/xxt-proto/src/parse/work_form.rs`（新）
- `crates/xxt-proto/src/model/work_form.rs`（新）
- `crates/xxt-proto/src/session/write.rs`（新）
- `crates/xxt-proto/src/endpoints.rs`（A4 不碰，本票独占）
- `crates/xxt-proto/src/parse/mod.rs`、`model/mod.rs`、`session/mod.rs`（只加 `mod` 与重导出）
- `crates/xxt-proto/tests/write_form.rs`（新）

禁止写：`parse/dowork.rs`、`model/question.rs`（A4 的）、`transport.rs`、`error.rs`（A3 的）、`session/upload.rs`（B4 的）、`src/**`。

## Parallelism

与 A3、A6、B3 同 wave。A5 与 A3 的接触面是 `ProtoError` 的变体形状，A3 先合，A5 只读。A5 与 A4 是前后关系，不同 wave。

## Acceptance criteria

- [ ] `cargo test -p xxt-proto --test write_form` 通过，八条断言：
  - [ ] 固定字段 15 个按页面顺序出现（`courseId`、`classId`、`knowledgeid`、`cpi`、`workRelationId`、`workAnswerId`、`jobid`、`standardEnc`、`enc_work`、`totalQuestionNum`、`pyFlag`、`answerwqbid`、`mooc2`、`randomOptions`、`workTimesEnc`）
  - [ ] 每题一对字段，`answertype{qid}` 在 `answer{qid}` 之前，qid 顺序与页面一致
  - [ ] `answerwqbid` 以逗号结尾
  - [ ] `pyFlag` 是空串
  - [ ] 提交地址无 `version` 时追加 `&version=1`，已有 `&version=1` 时变成 `&version=2`
  - [ ] `uploadEnc`、`uploadTimeStamp`、`userId`、`uploadtype` 从 hidden 取到，`#addTimes` 不在字段列表里
  - [ ] validate 的 `3/2/1/0` 四态映射正确，无响应时返回 `Skipped`
  - [ ] 提交响应四态映射正确；非 JSON 响应返回 `Uncertain`，且 FakeTransport 只收到 1 次请求
- [ ] `cargo test -p xxt-proto --test parse_fixtures` 仍通过（本票不改 A4 的快照）
- [ ] `grep -n "version=1" crates/xxt-proto/src/session/write.rs` 只出现在「无 version 时追加」的分支
- [ ] `cargo clippy -p xxt-proto --all-targets -- -D warnings` 通过

## Deliverables

1. `model/work_form.rs`：
   - `SubmitForm { action_url: String, fields: Vec<FormField>, work_times_enc: String, slots: Vec<AnswerSlot> }`；`work_times_enc` 的初值是空串，`fn set_work_times_enc(&mut self, enc: &str)` 在发请求前把它写进对应的 `workTimesEnc` 字段（页面 `:718`、`:248-250`）
   - `FormField { name: String, value: String }`（保序）
   - `AnswerSlot { qid: String, answer_type_field: String, answer_field: String, editor_fields: Vec<String> }`
   - `UploadContext { upload_enc: String, timestamp_ms: i64, user_id: String, upload_type: String }`
   - `ValidationStatus::{Ok, NeedCaptcha, AccountAbnormal, Warning, Skipped}`
   - `SubmitOutcome::{Accepted, BackToTask { back_url: String }, Rejected { msg: String }, Uncertain { reason: String }}`
2. `parse/work_form.rs`：从 `biz-final-quiz.html` 与 `biz-dowork.html` 抽取，两套布局都认；字段顺序按 DOM 顺序。
3. `session/write.rs`：
   - `fn validate(&self, page: &DoworkPage) -> Result<ValidationStatus>`
   - `fn submit(&self, form: &SubmitForm) -> Result<SubmitOutcome>`（`send_once`，不重放）
   - `fn prompt(&self, page: &DoworkPage) -> Result<PromptPage>`
   - `fn verify_code(&self, page: &DoworkPage, input: &str) -> Result<VerifyCodeOutcome>`（`GET /work/verify/code`，返回 `{ verified: bool, enc: Option<String>, msg: Option<String> }`；`biz-final-quiz.html:227-238` 给出参数，`:248` 给出 `enc`）
   - `fn captcha_image(&self, endpoint: EndpointId) -> Result<Vec<u8>>`（`GET verifyCode/stuWork`，`:212-213`）；B6 在 W3 只调这两个函数，不改 `crates/**`
4. `endpoints.rs`：注册 `mooc-ans/work/validate`、提交地址模板、`mooc-ans/mooc2/work/prompt`、`mooc-ans/work/verify/code`（GET，参数 `courseId`、`classId`、`cpi`、`workId`、`answerId`、`inputCode`，`biz-final-quiz.html:227-238`）与验证码图片 `verifyCode/stuWork`（`_HOST_CP2_` 主机的 GET，同上 `:212-213`），各带 `id`、`method`、`url`、`fixture`、必需参数。B6 在 W3 只读这张表，不自己注册端点。
5. `tests/write_form.rs`：八条断言，fixture 直接读 `C:/Repos/xuexitong-submit/biz-final-quiz.html` 的等价副本（新 fixture 放 `tests/fixtures/pages/`，登记到 `fixtures.rs` 由 A5 追加一行，A4 先合并所以不冲突）。

## Protocol facts / unknowns

页面实证（全部可复核）：

- 表单 15 个固定字段加每题 2 个（`biz-final-quiz.html:692-718`）。
- `answerwqbid` 带尾随逗号（`biz-final-quiz.html:1996`）。
- `pyFlag` 提交留空、暂存填 1（`biz-final-quiz.html:2358-2404`）。
- `version` 递增（`biz-final-quiz.html:2276-2289`）。
- validate 的 1/2/3 三态与「2 不是终态」（`biz-final-quiz.html:1950`、`:1957`、`:1961`），0 的警告语义来自 `submit.py:434-461`。
- 提交响应 `status`/`msg`/`stuStatus`/`backUrl`（`biz-final-quiz.html:2291-2329`）。
- `uploadEnc` 与作答页绑定，配套 `#uploadTimeStamp`、`#userId`、`#uploadtype`（`biz-final-quiz.html:707-711`）。

未验证：

- `version` 大于 1 时服务端是否接受。参考实现恒发 1 并真站提交过（`README.md:170`），页面逻辑是递增，两者矛盾。
- `stuStatus == 5` 的回跳分支在真站没有样本。本票只做解析，不做回跳动作。
- `status=0` 的「警告后照常提交」是 xxt 侧的设计选择，依据在参考实现的语义 `0=校验未通过`（`C:/Repos/xuexitong-submit/xuexitong_submit/submit.py:434-461`）与 `docs/design/roadmap-prd.md:329`；页面 JS 只处理 1、2、3（`biz-final-quiz.html:1950`、`:1957`、`:1961`），不发 0 分支。

## Status

completed（Wave2：c161f19；加固：866e2fc）

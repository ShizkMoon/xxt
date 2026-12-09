# B5 homework submit：两段式、intent 先行、以回查为准

- 编号：B5
- Wave：4
- 里程碑：M3

## What to build

Agent 第一次能真正交作业，并且在网络说「不知道」的时候分得清「交上了」和「没交上」。

可观察行为：

1. `xxt homework submit <课程> <序号> --input answers.json --dry-run --json` 输出 `xxt.write-preview/v1`，零写请求。对象字段与 `architecture.md:997-1008` 一致：`target`、`mode = "dry_run"`、`questions[]`（`qid`、`number`、`kind`、`type`、`planned`、`warnings`）、`uploads[]`（`action = "would_upload"`）、`validation{valid, issues[]}`、`warnings[]`、`will_write{endpoint_path, field_count, mode}`。
2. `--dry-run` 与 `--yes` 的校验完全一致：同一份 answer-set 在两种模式下判定相同。dry-run 通过而 `--yes` 因校验失败被拒，是不可能发生的。
3. `--yes` 顺序固定：拉作答页与 `uploadEnc` → 校验（含 `target` 逐字段相等）→ 上传 artifact → 落 intent → 回填 `workTimesEnc`（若 `control` 里有本作业的 `enc`，第 9 条）→ POST 提交 → 回查 → 输出 `xxt.write-result/v1`。
4. intent 在 POST 之前写入 `pending_writes`，`kind = "homework_submit"`，含 `intent` 列（答案集哈希与 target）。POST 之后无论成败，这一行都由回查结果收尾，不靠本地推测。
5. POST 与结局之间任何失败（超时、连接重置、5xx）都不重放。行为是：回查一次；回查显示已提交则按成功收尾，退出码 0 且 `recovered = true`；回查不到则退出码 5，intent 保留，stderr 说明如何确认。
6. 同一份 answer-set 再跑一次 `--yes` 时，若存在同 intent 的 pending 行，只做回查、不再 POST。回查确认后清掉 pending 行。
7. 第二次提交同一个作业被服务端拒绝时（已交过），退出码 2、`error.type = "InputInvalid"`，`error.message` 透服务端原话，`error.hint` 指向 `homework info`，不重试。这里不用 6：6 是 `AmbiguousTarget`（课程名或序号命中多条），命令表给 `homework submit --yes` 的码是 0/5/7/8/10（`architecture.md:1432`）。
8. 遇到验证码退出码 8，`challenge_id` 写进 stderr 的提示里；验证后重跑 `--yes` 继续，B5 自身不自动重放。
9. 验证码答对后服务端给的 `enc` 不能丢。页面在 `GET /work/verify/code` 成功后把 `data.enc` 写进 `#workTimesEnc` 再提交（`biz-final-quiz.html:248-250`）；xxt 的命令是两次进程，所以 `captcha answer` 成功时把 `enc` 写进 `control` 的 `work_times_enc:<workId>` 行（写者是 B6，见 B6 第 8 条），下一次 `--yes` 在 POST 前读该行、用 `SubmitForm::set_work_times_enc` 回填，拿到回查结果后清行。没有这一行时字段维持空串。

第 5 与第 6 条合起来是「写不重放」的可执行定义：POST 只在没有同 intent 的 pending 行时发生一次，猜结局靠回查。

## Blocked by

B1（question-set 与 target 解析）、B3（静态与语义校验）、B4（artifact 上传）、B6（`captcha answer` 写的 `work_times_enc` 行）、A3（闸门与 `WriteUncertain` 路径）

## Lane / write ownership

允许写：

- `src/app/write.rs`（新）
- `src/cli/homework/submit.rs`（新）；`src/cli/homework/mod.rs` 只加一行枚举变体与一条分派臂
- `src/store/pending.rs`（新，仓储 API；`pending_writes` 的 DDL 已由 A3 冻结，本票不建表不改列）
- `src/app/mod.rs`、`src/store/mod.rs` 各加一行 `pub mod`
- `tests/submit_dry_run.rs`、`tests/submit_commit.rs`（新）

禁止写：`crates/**`、`src/contract/**`、`src/app/upload.rs`、`src/app/answers.rs`、`src/cli/exit.rs`、`src/cli/mod.rs`。

## Parallelism

Wave 4 只有本票一处写路径。与 Wave 3 的票无重叠，与 B7 无重叠。

## Acceptance criteria

- [ ] `cargo test -p xxt --test submit_dry_run` 通过：
  - [ ] dry-run 全程零 POST，FakeTransport 的写请求计数为 0
  - [ ] preview 过 `schemas/write-preview.v1.json`
  - [ ] 同一 answer-set 下 dry-run 与 `--yes` 的校验结论一致（参数化两条断言）
  - [ ] `target` 不匹配时两者都退出码 2，preview 不产出
- [ ] `cargo test -p xxt --test submit_commit` 通过：
  - [ ] 正常提交：一次 POST，回查为已交，退出码 0，`verification.state == "submitted"`，`write-result` 过 schema
  - [ ] POST 前 `pending_writes` 有一行，且 `kind = "homework_submit"`
  - [ ] 超时后回查为已交：退出码 0，`verification.state == "submitted"`，pending 行清空
  - [ ] 超时后回查未交：退出码 5，pending 行保留，`error.type == "WriteUncertain"`
  - [ ] 已交过一条：服务端拒绝、退出码 2、`error.type == "InputInvalid"`
  - [ ] 回查读到已批改：`verification.state == "graded"`，退出码 0
  - [ ] `workTimesEnc` 回填：`control` 有 `work_times_enc:<workId>` 行时，POST body 里该字段等于行值，回查结束后行被清；无该行时为空串
  - [ ] 重跑同输入：请求计数里没有新的 POST，只有回查请求
  - [ ] 上传后的 HTML 与 B4 的拼接逐字节相等
- [ ] `cargo run -q -- homework submit <课程> 1 --input /abs/answers.json --dry-run --json | jq -e '.schema_version == "xxt.write-preview/v1"'` 退出码 0
- [ ] 写集审计：`--dry-run` 前后 CWD 与 `$XXT_HOME` 的 diff 只允许 `pending_writes` 为空，其余为空
- [ ] 退出码矩阵覆盖 0/2/5/7/8/10；`--yes` 缺省时不给写（无 `--dry-run` 也无 `--yes` 退出码 2）；已交过用 2，不用 6
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `src/app/write.rs`：
   - `pub async fn preview(&self, plan: &AnswerSubmitPlan) -> Result<WritePreview>`
   - `pub async fn commit(&self, plan: &AnswerSubmitPlan) -> Result<WriteResult>`（POST 前调 `captcha::take_work_times_enc(work_id)`，命中则 `SubmitForm::set_work_times_enc`，回查后行已清）
   - `async fn verify(&self, target: &Target, intents: &[Intent]) -> Result<VerifyOutcome>`（回查作答页与列表，比对每题已交状态）
   - `enum VerifyOutcome { Submitted, Graded, Pending, Unknown(String) }`，分别对到 `verification.state` 的 `submitted`、`graded`、`pending`、`unknown`；`graded` 是回查读到已批改（`architecture.md:1018` 的四值缺一不可，`roadmap-prd.md:330` 同）
2. `src/store/pending.rs`：`insert_intent`、`find_by_intent`、`clear`，主键 `(profile_id, kind, work_id)`。
3. `src/cli/homework/submit.rs`：`--input`、`--dry-run`、`--yes`、`--allow-partial`（转发给 B3，不在本票实现语义）。
4. `tests/submit_dry_run.rs`、`tests/submit_commit.rs`。

## Protocol facts / unknowns

页面实证：

- 提交 body 15 个固定字段加每题 2 个，`answerwqbid` 末尾带逗号，`pyFlag` 传空串（`biz-final-quiz.html:692-718`）。
- 组合题按子题展开，`version` 逐次递增（`biz-final-quiz.html:1873-1938`）。
- 提交前页面自身会拉一次 validate 接口（`biz-final-quiz.html:1939-1965`）。

未验证：

- 提交成功的判据字段。参考实现读 `status`（`xuexitong_submit/submit.py:150-245`），页面读 `msg` 文本。两者都以回查为最终判据，本票沿用回查，不依赖该字段。
- 重复提交时服务端的具体响应形态，因此第 7 条只规定「不重试」与「原文透出」，不写死码值。

## Status

blocked

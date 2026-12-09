# B6 验证码交接：challenge 与 120 秒窗口

- 编号：B6
- Wave：3
- 里程碑：M3

## What to build

Agent 碰到验证码时不再卡死：xxt 交出一个 challenge，人或 Agent 填字，xxt 用这份答案继续。

可观察行为：

1. 首次 `xxt captcha image --json` 输出 `xxt.captcha-challenge/v1`，退出码 8。字段与 `architecture.md:1113-1121` 一致：`challenge_id`（uuid）、`endpoint`（形如 `visit/stucoursemiddle`）、`reason`（`antispider`、`9010`、`work_validate`）、`image{path,mime,bytes,sha256}`、`expires_at`（unix 秒）。
2. `image.path` 是临时根下的绝对路径，形如 `<temp>/xxt/captcha/<challenge_id>.png`，权限 0600。
3. 未过期的 challenge 重复调用 `captcha image` 返回同一个 `challenge_id` 与同一份图片，不重新生成、不重新触网。活跃挑战记在 `control` 表一行（键 `active_captcha`），不是进程内状态。
4. `xxt captcha answer --input answer.json` 读 `xxt.captcha-answer/v1`（`challenge_id` + `text`，去空白后 1 到 8 字符），提交后输出 `xxt.captcha-result/v1`：`challenge_id`、`endpoint`、`verified`、`notes`（字符串数组，一到三条）、`hint`（string 或 null）。
5. `verified = true` 退出码 0；被拒时退出码 8 且 `error.type = "Captcha"`，`notes` 带服务端说明，`hint` 给下一步（重新取图）。
6. 超过 `expires_at` 的 challenge 提交返回退出码 2，`error.type = "InputInvalid"`，不触网。
7. 写请求验证通过后不自动重放。`captcha answer` 只完成验证与回填，业务写由调用方重新发起。
8. 答对后服务端返回的 `data.enc` 不能丢：页面把它写进 `#workTimesEnc` 再提交（`biz-final-quiz.html:248-250`）。`captcha answer` 成功且响应带 `enc` 时，通过 A3 提供的 `control` API 写入 `work_times_enc:<workId>` 行（`workId` 取自发起挑战的端点上下文；`control` 的 schema 与通用读写 API 归 A3，B6 只调用，不直接写存储文件），并在 `captcha-result.notes` 加一行说明已回填。`pub fn take_work_times_enc(work_id: &str) -> Option<String>` 供 B5 在 POST 前取用并清行。对应关系靠页面字段，不靠 cookie 猜测。
9. 每次请求前向 `AccountGate::acquire` 申请许可：取图走 `RateClass::Binary`，`/work/verify/code` 走 `RateClass::Page`，`scope` 用 `scope_for(endpoint_id)`。调用点在 `src/app/captcha.rs`，两次外部请求两次 acquire，没有旁路。

第 7 条是硬约束。自动重放会让「写不重放」原则在验证码路径上破一个口子，而这条路径恰好是拒绝最集中的地方。

## Blocked by

A1（三份 captcha schema 与 challenge 类型）、A2（临时根下的 `captcha/` 目录与 0600 文件写入）、A3（闸门与 `Challenge` 错误变体）、A5（`endpoints.rs` 的 `work/verify/code` 与 `verifyCode/stuWork` 表项，以及 `session/write.rs` 的 `verify_code`、`captcha_image`）

## Lane / write ownership

允许写：

- `src/app/captcha.rs`（新）
- `src/cli/captcha/mod.rs`、`src/cli/captcha/image.rs`、`src/cli/captcha/answer.rs`（新）
- `src/cli/mod.rs`：本 wave B1 与 B6 两票可改；本票只加 `Captcha(CaptchaCmd)` 一个变体与一条分派臂，合并顺序 B1 → B2 → B4 → B6
- `src/app/mod.rs`：只加 `pub mod captcha;` 一行
- `tests/captcha_handoff.rs`（新）

禁止写：`src/app/temp.rs`（A2 的，只读它的 API）、`src/run/gate.rs`、`src/store/rate.rs`、`crates/**`（取图与 verify 的请求由 A5 的 `session/write.rs` 提供）、`src/contract/**`、`src/app/write.rs`。

## Parallelism

与 B1、B2、B4 同 wave。与 B5 无写集重叠；B5 消费 `challenge_id`、`verified` 与 `take_work_times_enc` 三个事实。

## Acceptance criteria

- [ ] `cargo test -p xxt --test captcha_handoff` 通过，八条场景：
  - [ ] 首发：退出码 8，JSON 过 `schemas/captcha-challenge.v1.json`，`image.path` 存在且 0600
  - [ ] 幂等：第二次 `captcha image` 的 `challenge_id` 与 `image.sha256` 与第一次相同，且 mock 服务端请求计数未增加
  - [ ] 过期：把 `expires_at` 调到过去，`captcha answer` 退出码 2 且零请求
  - [ ] 答对：`verified = true`，退出码 0，`notes` 有内容
  - [ ] 答错：`verified = false`，退出码 8，`hint` 含「重新取图」
  - [ ] 不重放：答对后 mock 记录里只有验证请求，没有业务写请求
- [ ] `cargo run -q -- captcha image --json > c.json; test $? -eq 8` 成立
- [ ] `jq -e '.schema_version == "xxt.captcha-challenge/v1" and (.expires_at > now)' c.json` 通过（`expires_at` 为 unix 秒）
- [ ] 答案校验：`text` 为空、去空白后为空、9 字符三种都退出码 2；含换行的输入先去空白再判长度
- [ ] `challenge_id` 在 image 与 answer 之间保持一致；伪造的 `challenge_id` 退出码 2 且零请求
- [ ] 闸门：FakeTransport 记的取图请求与 verify 请求都落在对应 `Permit` 生效期内，`rate_state` 里 `verifyCode/stuWork` 与 `work/verify/code` 两个 `scope` 行被写过
- [ ] 回填：verify 响应带 `enc` 时 `control` 出现 `work_times_enc:<workId>` 行，`take_work_times_enc` 取一次后行消失；响应无 `enc` 时不出行，`notes` 不提回填
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `src/app/captcha.rs`：
   - `pub async fn issue(&self, endpoint: EndpointId, work_id: Option<&str>) -> Result<Challenge>`（先读 `control` 的 `active_captcha`，未过期则原样返回；否则取图、生成 uuid、落库，同时记下 `work_id` 供回填）
   - `pub async fn answer(&self, challenge: &Challenge, text: &str) -> Result<CaptchaResult>`（成功且响应带 `enc` 时写 `control`）
   - `pub fn take_work_times_enc(&self, work_id: &str) -> Result<Option<String>>`（读后即清）
   - `fn new_challenge_id() -> String`（uuid v4）
   - 清理：过期 challenge 的图片文件与 `control` 行在下次 `issue` 时按 mtime 与 `expires_at` 删除
2. `src/cli/captcha/mod.rs`：`CaptchaCmd::{Image, Answer}` 与 `dispatch`。
3. `src/cli/captcha/image.rs`、`answer.rs`：参数解析、exit 8 映射、人读模式把图片路径与尺寸打印出来。
4. `tests/captcha_handoff.rs`：八条场景，临时 `XXT_TMP` 隔离。

## Protocol facts / unknowns

页面实证（逐条可复核）：

- 触发条件不是「第 N 次拒绝」：页面在提交前读 `#addTimes` 与 `#limitWorkSubmitTimes`，只有 `addTimes > limitWorkSubmitTimes` 才弹验证码，否则 500ms 后直接提交（`biz-final-quiz.html:202-210`）。两个 hidden 的初值是 0 与 100（`:668-669`）。
- 取图地址是 `_HOST_CP2_ + "/verifyCode/stuWork?" + 时间戳`，每次刷新换一张（`:212-213`）；首次弹窗与「换一张」都走它（`:193-195`）。
- 交答案走 `GET /work/verify/code`，参数 `courseId`、`classId`、`cpi`、`workId`、`answerId`、`inputCode`，同为 `_HOST_CP2_` 主机（`:216-238`）。
- 响应 `status` 为假时弹 `data.msg`、刷新验证码、清空输入框（`:241-247`）；为真时取 `data.enc`，写进 `#workTimesEnc` 后直接 `submitWork()`（`:248-250`）。`workTimesEnc` 是表单里 `name` 为 `workTimesEnc` 的 hidden，初值空串（`:718`）。
- `expires_at` 页面没给时按 120 秒（`architecture.md:1121`），页面给了就存页面值。

未验证：

- `enc` 的生存期与作用域：页面只在同一份文档里用它，xxt 落 `control` 后由下一次进程读回来提交，跨进程是否仍被服务端接受未实测。
- `addTimes` 是谁写的：页面在弹窗时只读它，仓库里没找到写回 `#addTimes` 的代码，递增方是服务端渲染还是提交响应回写不清楚。
- 120 秒是否够用。

参考实现没有走验证码路径（`REDESIGN.md:96-130`），仓库内零 fixture。取图与幂等可先落，提交路径按上表逐步接线；若实测与第 4 条不符，改 `src/app/captcha.rs` 一个函数，不动 CLI 面。

## Status

ready-for-agent（A1/A2/A3/A5 已完成）

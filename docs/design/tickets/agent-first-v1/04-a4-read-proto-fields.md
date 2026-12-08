# A4 读侧协议字段：options key 与 label、assets、children、正文规范化

- 编号：A4
- Wave：1
- 里程碑：M3

## What to build

作答页解析出来的题目，第一次能直接喂给 question-set，不需要调用方再回读 HTML。

可观察行为：

1. 每个选项同时给 `key` 与 `label` 两个值。`key` 取 `div.answerBg > span.num_option` 的 `data` 属性，`label` 取页面显示字母。两者可以不同，且这种不同是常态而不是异常。
2. `answer_type = 19` 的题解析出 `children[]`，每个子题带 `id`（页面 `itemId`，是 uuid 不是数字）、`number`、`kind`、`answer_type`、`stem`、`options`、`response`。非组合题的 `children` 是空数组。
3. 每题的 `response.type` 由 `answer_type` 映射成七种之一：`choice`、`multi_choice`、`fill_blank`、`judge`、`text`、`composite`、`unsupported`。表外的类型保留原码到 `response.raw_type`，不许悄悄压成 `text`。
4. 题干与选项里的图片、音频、附件位置替换成 `[asset:aN]` 占位，同时产出 `assets[]`，每项带 `id`、`qid`、`child_id`、`role`、`option_key`、`source`。`source` 是 tagged 形状：`{"kind":"objectid","objectid":"<32hex>"}` 或 `{"kind":"direct_url","url":"https://..."}`。
5. 正文规范化到纯文本：标签剥掉、连续空白压成一个、填空位置写成 `【n】`（n 从 1 起）。

第 1 条是本票的核心。只给一个字段，调用方在 `randomOptions` 打开时一定会拿错字母，参考实现的题库匹配就是因为这个改走选项文本（`C:/Repos/xuexitong-submit/xuexitong_submit/submit.py:88-93`）。

## Blocked by

None

## Lane / write ownership

允许写：

- `crates/xxt-proto/src/model/question.rs`、`model/asset.rs`（新）、`model/mod.rs`
- `crates/xxt-proto/src/parse/dowork.rs`、`parse/mod.rs`
- `crates/xxt-proto/src/fixtures.rs`（登记新 fixture）
- `crates/xxt-proto/tests/parse_fixtures.rs`、`tests/snapshots/**`
- `tests/fixtures/pages/**`（只允许新增来自参考仓库已采集页面的文件；手工构造的页面必须在 `fixtures.rs` 注明「合成页」）

禁止写：`crates/xxt-proto/src/endpoints.rs`、`transport.rs`、`error.rs`、`session/**`、`src/**`。端点注册表归 A5，传输归 A3。

## Parallelism

与 A1、A2 同 wave。与 A5 是前置关系：A5 读本票的 `DoworkPage` 与 `Question` 形状。

## Acceptance criteria

- [ ] `cargo test -p xxt-proto --test parse_fixtures` 通过，快照经 `cargo insta review` 人工确认
- [ ] `biz-final-quiz.html` 里 qid `406606706` 的四个选项，`key` 依次是 `C,D,A,B`，`label` 依次是 `A,B,C,D`（`biz-final-quiz.html:735-747`）
- [ ] 组合题断言：该页面里 `answer_type = 19` 的题 `children.len() >= 2`，每个子题的 `id` 是非空字符串且不等于父题 `qid`
- [ ] 非组合题断言：`answer_type != 19` 的题 `children` 为空数组
- [ ] 映射表单测：`0→choice`、`1→multi_choice`、`2→fill_blank`、`3→judge`、`4/5/6/7/8/18/9→text`、`19→composite`、`17→unsupported{raw_type:"17"}`
- [ ] asset 断言：`assets[]` 的条数等于题干与选项里 `[asset:aN]` 占位总数，`role` 只取 `stem_image`、`option_image`、`audio`、`attachment` 四值
- [ ] 正文规范化单测：`<p>甲&nbsp;&nbsp;乙</p>` 归一为 `甲 乙`；三个空位依次产出 `【1】【2】【3】`
- [ ] `cargo clippy -p xxt-proto --all-targets -- -D warnings` 通过

## Deliverables

1. `model/question.rs`：`Question { qid, number, kind, answer_type, stem, options, response, children }`；`OptionItem { key, label, text }`；`Response` 枚举七值；`FillBlank { blanks: Option<u32> }`；`Unsupported { raw_type: String }`。
2. `model/asset.rs`：`AssetRef { id, qid, child_id, role, option_key, source }`；`AssetSource::{ObjectId, DirectUrl}`。
3. `parse/dowork.rs`：从 `div.questionLi` 逐题取；选项两套布局都认（`div.answer > span.num_option + div.answer_p`、`ul.mark_letter > li`）；组合题走 `div.readingItem` 与 `itemId`；`[asset:aN]` 占位按出现顺序编号。
4. `fixtures.rs`：登记新增页面；手工构造的页面写「合成页」注释，与现有 8 个手工页同一处理（`crates/xxt-proto/src/fixtures.rs:1-6`）。
5. 快照：每题只存 `{qid, number, answer_type, kind, options[key,label,text], response, children 摘要, stem 前 80 字}`，不存整页 HTML。

## Protocol facts / unknowns

页面实证：

- `span.num_option` 的 `data` 是提交用的 key，显示字母在另一个节点（`C:/Repos/xuexitong-submit/xuexitong_submit/pages.py:92-166`）。
- 组合题外层编码 `[{childUUID:{type,answer}}]`（`biz-final-quiz.html:1873-1938`）。
- 子题选项两套布局与音频 `iframe.ans-insertaudio-module`（`tests/test_listening.py:24-47`，**合成 fixture**）。

未验证：

- 真实听力作业页面样本为零。`children` 的 DOM 形态、父题题干是否只有一句引导语，都来自合成页。票里凡是只凭合成页成立的结论，快照名加 `synthetic` 后缀。
- 题干内联图片只有 4 处样本（`hp1.html:180,332,566,650`），选项图片零样本。`option_image` 的 `option_key` 取值方式按 `data` 属性推断，未验证。
- `answer_type = 22`（附件题）与 `24`（复合题）在页面 JS 里有取值分支（`biz-final-quiz.html:2223-2253`），但没有解析样本。本票把两者归 `unsupported` 并保留 `raw_type`。

## Status

completed（Wave1：f664917；加固：64586e8）

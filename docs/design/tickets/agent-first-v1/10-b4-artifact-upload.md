# B4 附件上传：流式、objectid 提取、嵌入 HTML

- 编号：B4
- Wave：3
- 里程碑：M3

## What to build

答案里的图片与文件第一次能变成平台认的 `objectid`，并能拼成平台渲染的 HTML。

可观察行为：

1. 上传一个 8MB 的图片，进程常驻内存不随文件大小线性增长。body 从文件句柄流式读，不 `read_to_end`。
2. 超过 200MiB 的文件在发请求之前被拒，退出码 2，错误带路径。
3. 上传成功要求响应 `state` 等于 `SUCCESS`（大小写不敏感）且有 `objectid`。`objectid` 优先取字段，缺失时从 `url` 里按 `/star4/` 或 `objectId=` 切。
4. 图片嵌入 `<img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/{objectid}/origin.png"/>`；文件嵌入 `<a href="/mooc-ans/ueditorupload/read?objectId={objectid}">{filename}</a>`。
5. 一题同时有正文与附件时，正文在前、附件在后。多题的上传按 qid 升序。
6. 上传请求不重放。响应非 `SUCCESS`、超时、5xx 都直接失败并带原因，由 B5 决定是否落 pending。
7. `uploadEnc` 与作答页绑定。换作业必须重抓，传进来的 `UploadContext` 与当前作业不匹配时拒绝上传。
8. 每次上传请求前先向 `AccountGate::acquire` 申请许可，走 `RateClass::Binary`，`scope` 用上传端点的 `scope_for`。调用点在 `src/app/upload.rs`，proto 不碰闸门（`xxt-proto` 不能反向依赖根 crate）。

第 7 条决定 B5 的调用方式：`homework submit` 每次运行都重新拉作答页，不复用上一次的 `uploadEnc`。

## Blocked by

A2（临时根与 staging 目录）、A5（`UploadContext` 与作答页模型）

## Lane / write ownership

允许写：

- `crates/xxt-proto/src/session/upload.rs`（新）
- `src/app/upload.rs`（新）
- `src/app/mod.rs`：只加 `pub mod upload;` 一行
- `tests/upload_stream.rs`（新）

禁止写：`crates/xxt-proto/src/session/write.rs`、`endpoints.rs`（A5 的）、`transport.rs`（A3 的）、`src/app/write.rs`（B5 的）、`src/cli/**`。

## Parallelism

与 B1、B2、B6 同 wave。本票无 CLI 面，合并顺序不影响其它票。

## Acceptance criteria

- [ ] `cargo test -p xxt --test upload_stream` 通过，五条断言：
  - [ ] 8MB 输入的峰值分配低于 1MB（用 `dhat` 或自定义分配计数器；若两者都不可行，断言请求体是 `Body::wrap_stream` 且测试里读到的 chunk 数大于 1）
  - [ ] 200MiB 边界：`200MiB` 通过校验，`200MiB + 1` 在发请求前被拒
  - [ ] `objectid` 三种来源各一条：`{"objectid":"..."}`、`{"url":"https://p.ananas.chaoxing.com/star4/<32hex>/origin.png"}`、`{"url":"...?objectId=<32hex>"}`
  - [ ] `state` 为 `SUCCESS`、`success`、`Success` 三种大小写都接受；`state = "ERROR"` 返回失败
  - [ ] multipart 的字段名是 `upfile`，附属字段 `name`、`type`、`lastModifiedDate` 齐全，后者格式匹配 `%a %b %d %Y %H:%M:%S GMT+0800 (China Standard Time)`
- [ ] 嵌入 HTML 单测：图片与文件两种形态逐字节相等；文件名含中文与空格时按原样进 `<a>` 文本
- [ ] 排序单测：一题正文加两个附件、两题各一个附件，产出顺序为 `qid` 升序、同题正文在前
- [ ] 闸门：`upload_artifact` 每发一次上传请求，FakeTransport 记录的时间戳都在对应 `Permit` 的生效期内，`rate_state` 里该上传端点的 `scope` 行 `next_at` 非 NULL；两次上传的间隔不小于 `Binary` 的 400ms
- [ ] 上传只发一次：mock 返回 500 时请求计数为 1
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `crates/xxt-proto/src/session/upload.rs`：
   - `pub struct UploadContext { upload_enc, timestamp_ms, user_id, upload_type }`（若 A5 已定义则复用其类型）
   - `pub async fn upload(&self, ctx: &UploadContext, kind: UploadKind, path: &Path, filename: &str) -> Result<Uploaded>`
   - `pub struct Uploaded { objectid, object_id_enc, url, original, size, file_type }`
   - `fn extract_objectid(json: &serde_json::Value) -> Option<String>`
2. `src/app/upload.rs`：
   - `pub async fn upload_artifact(&self, gate: &AccountGate, ctx: &UploadContext, kind: UploadKind, path: &Path) -> Result<Uploaded>`：先 `acquire(RateClass::Binary, scope_for(上传端点))`，拿到 `Permit` 后再调 `session::upload::upload`
   - `pub fn plan_uploads(&self, answers: &AnswerSet) -> Vec<UploadPlan>`（qid 升序、正文在前）
   - `pub fn embed_image(objectid: &str) -> String`、`pub fn embed_file(objectid: &str, filename: &str) -> String`
   - `pub fn compose_answer_html(text: &str, uploads: &[Uploaded]) -> String`
3. `tests/upload_stream.rs`：五条断言，mock 用 `std::net::TcpListener` 手写 HTTP/1.1，不引入新依赖。

## Protocol facts / unknowns

页面实证：

- 图片与文件是两个端点：`imageUrl = <uploadDomain>/ueditorupload/upload?t=&enc2=&uid=&uploadtype=work`，`fileUrl = <uploadDomain>/ueditorupload/attachment?uploadtype=work`（`biz-final-quiz.html:602-603`）。
- multipart 字段名 `upfile`，浏览器侧要求 `json.state === 'SUCCESS'` 且 `json.url` 存在（`cx.mjs:250-274`）。
- 响应字段 `objectid`、`objectIdEnc`、`url`、`original`、`size`、`fileType`（`C:/Repos/xuexitong-submit/xuexitong_submit/upload.py:45-55`）。

参考实现的做法与页面不同：它把图片也发到 `attachment`，并自行补 `source=1&enc2&t&uid`（`upload.py:64-102`）。`source=1` 不在页面配置里，属代码注释级证据。本票按页面实现：图片走 `upload`，文件走 `attachment`。

未验证：

- `attachment` 是否也接受图片。参考实现如此用，真站只说 `hw upload` 已验证，未区分端点（`README.md:169`）。
- `attachment` 是否接受 `source=1`。
- 200MiB 上限是参考实现的常量（`upload.py:23`），不是服务端返回值。

## Status

ready-for-agent（A2/A5 已完成）

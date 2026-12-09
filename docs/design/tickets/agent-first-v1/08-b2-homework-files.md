# B2 homework files：asset-manifest 与部分失败码 7

- 编号：B2
- Wave：3
- 里程碑：M3

## What to build

Agent 第一次能把一份作业里的图片、音频、附件拿到本地，并且知道哪几个没拿到、为什么。

可观察行为：

1. `xxt homework files <课程> <序号> --json` 输出一个 `xxt.asset-manifest/v1` 对象，`assets[]` 顺序与 question-set 的 `assets[]` 一致，`stats` 至少四个整数：`requested`、`materialized`、`failed`、`bytes`。
2. 成功物化的项带 `status = "materialized"`、绝对 `path`、`mime`、`bytes`、`sha256`、`filename`。路径必在临时根下，形如 `<temp>/xxt/assets/<sha256>.<ext>`。
3. 一项失败不影响其它项。失败项 `status = "failed"`、`path = null`、`bytes = null`、`error` 给原因。整体退出码 7，stdout 仍是完整 manifest。
4. 全部成功退出码 0。整体失败（作答页都取不到）走 `xxt.error/v1`，退出码 1 或 4。
5. 读取前重校验：文件被外部删掉后再次运行，该项变 `failed`，`error` 说明校验失败。
6. CWD 零写入。字节只落临时根。

第 3 条是这一票的重点。部分失败必须仍然交出完整清单，否则调用方拿不到「哪几项还可重试」。

## Blocked by

A1（manifest 类型）、A2（临时根与内容寻址）、A3（闸门，物化走 Binary 类）、A4（question-set 的 assets）

## Lane / write ownership

允许写：

- `src/app/assets.rs`（新）
- `src/cli/homework/files.rs`（新）；`src/cli/homework/mod.rs` 只加一行枚举变体与一条分派臂
- `src/app/mod.rs`：只加 `pub mod assets;` 一行
- `tests/homework_files.rs`（新）、`tests/fixtures/json/asset-manifest.homework.1.json`（golden）

禁止写：`src/app/temp.rs`、`src/cli/mod.rs`（B1 已改，本票只读）、`src/contract/**`、`crates/**`、`src/store/**`。

## Parallelism

与 B1、B4、B6 同 wave。B1 先合并，本票在 `src/cli/homework/mod.rs` 里加一行，rebase 后只加自己那行。

## Acceptance criteria

- [ ] `cargo test -p xxt --test homework_files` 通过，三个场景：
  - [ ] 全部成功：退出码 0，`stats.failed == 0`，每项带 `sha256` 且与本地重算一致
  - [ ] 一项 403：退出码 7，`assets[]` 条数不变，失败项 `error` 含状态码，其余项仍 `materialized`
  - [ ] 文件被删后重跑：该项 `status = "failed"`，`error` 含「校验失败」
- [ ] `cargo run -q -- homework files <课程> 1 --json | jq -e '.stats.requested == (.assets | length)'` 退出码 0 或 7
- [ ] `cargo run -q -- homework files <课程> 1 --json | jq -e '[.assets[].path] | all(. == null or startswith(env.TMP))'` 通过
- [ ] 同一作业连续跑两次，所有 `path` 与 `sha256` 不变（内容寻址生效）
- [ ] 写集审计：运行前后 CWD 文件列表 diff 为空
- [ ] CDN 403 归类为纠因：第二次请求带正确 Referer，若仍 403 则记失败，不做第三次
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `src/app/assets.rs`：
   - `pub async fn materialize(&self, qs: &QuestionSet) -> Result<AssetManifest>`
   - `fn source_to_request(asset: &AssetRef) -> Request`（`objectid` 走 `/ananas/status/{objectid}` 或直链；`direct_url` 直接取）
   - `fn classify_error(status: u16, kind: &str) -> AssetError`（403 纠因、429 退避一次、5xx 记失败）
2. `src/cli/homework/files.rs`：参数 `<课程> <序号>`；退出码映射 0/1/4/7。
3. `tests/homework_files.rs`：三个场景，用 FakeTransport 与临时 `XXT_TMP`。
4. golden：一份五项 manifest，含一项 `failed`。

## Protocol facts / unknowns

代码注释级证据（无抓包、无测试）：

- CDN 请求必须带 `Referer: https://pan-yz.chaoxing.com/`，缺则 403（`xuexitong_mcp/client.py:751-754`）。
- CDN 偶发 202，等 1.5 秒重试一次，第二次仍非 200 则报错（`client.py:780-796`）。
- 音频读侧走 `/ananas/status/{objectid}` 取 JSON 的 `http` 字段再下载（`C:/Repos/xuexitong-submit/xuexitong_submit/audio.py:100-112`）。
- 重定向逐跳校验域名只能是 `chaoxing.com` 或 `chaoxingcdn.com`（`audio.py:31-53`）。

未验证：缺 Referer 返回 403 这件事只有一处代码注释，没有响应样本；202 重试的间隔也没有真站记录。

## Status

ready-for-agent（A1/A2/A3/A4 已完成）

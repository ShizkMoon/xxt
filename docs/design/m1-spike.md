# M1 刷课协议 spike 结论（2026-12-07，真账号）

范围：roadmap-prd.md §3 交付物 1 到 6 与 M0 人工验收的 login / whoami / courses parity；结论落到 [decisions.md](decisions.md) D23–D27。历史日期与真账号事实保留原样。

一句话：上报端点已打通到 200，参数集、enc、响应契约锁进代码与测试；`isdrag` 取值与 legacy 前缀未验证成，账号在第 7 次上报后遇到 9010，按纪律当天停跑。

## 0 结论表

| # | 结论 | 状态 | 证据 |
|---|---|---|---|
| 1 | 上报路径 `multimedia/log/a/{cpi}/{dtoken}`（面板前缀 `/mooc-ans`），真账号返回 200 | 已验证 | §2 |
| 2 | `videoFaceCaptureEnc` 与 `clipTime` 必需已实证；其余 14 个参数是否必需、顺序是否与播放器 reportUrl 逐字一致，没有逐项实证 | 部分验证 | 六次 403 与一次 200（补参式定位，未做单变量对照） |
| 3 | `enc = md5("[clazzId][userid][jobid][objectId][playingTime*1000][d_yHJ!$pdA~5][duration*1000][0_duration]")` | 已验证 | §3，4 个向量 |
| 4 | 200 正文可能只有 `isPassed` / `videoTimeLimit` / `hasJobLimit`，不带 `playTime` 与 `duration` | 已验证 | §4 |
| 5 | cards 响应是否携带可信 `isPassed` | **未验证** | `locate()` 拉过 cards 但未记录该字段，也未落 fixture |
| 6 | `isdrag=3` 不翻 `isPassed`；`isdrag` 最终取值未定 | **未验证** | 预算用尽后停跑 |

## 1 端点与真账号坐标

账号（报告时打码）：手机号 138****0000，uid 100***001，fid 1000，cpi 100000002。

| 端点 | 用途 | 注意 |
|---|---|---|
| `mooc2-ans/mycourse/studentcourse` | 章节目录，`knowledgeid` 在 `onclick="toOld(...)"` | 需要 `cpi` |
| `mooc-ans/knowledge/cards` | 任务卡，内嵌 `mArg = {...}` | `attachments[].property.module == "insertvideo"` 是视频点 |
| `ananas/status/{objectId}` | 拿 `duration` 与 `dtoken` | **必须带 Referer**；不带 403（`mooc1.chaoxing.com` 与 `mooc1-api.chaoxing.com` 都一样），带 cards 页 URL 回 200 |

Referer 与旧仓 `xuexitong_submit/audio.py:104,116` 一致；本仓落在 `crates/xxt-proto/src/transport.rs` 的 `Request.referer`（历史路径，现行协议层见 [architecture.md](architecture.md)）。

真跳任务点（courseid 300000011 / clazzid 300000012）：`objectId=a0b1c2d3e4f5061728394a5b6c7d8e9f`、`jobid=1700000000000001`、`knowledgeid=1000000001`、`duration=2901`、`otherInfo="nodeId_1000000001-cpi_100000002-rt_0.9-ds_0-ff_1-be_0_0-vt_1-v_6-enc_d3e4f5061728394a5b6c7d8e9f001122&courseId=300000011"`。

## 2 上报请求

### 2.1 路径前缀

实采 200：`GET https://mooc1.chaoxing.com/mooc-ans/multimedia/log/a/100000002/c2d3e4f5061728394a5b6c7d8e9f0011`，`dtoken` 来自 `ananas/status`。

legacy 形态 `/multimedia/log/{cpi}/{dtoken}`（无 `/a`）本轮只见过 403，但那次 403 是缺参导致；更早修正前 `MediaLogPrefix::url()` 对两种前缀都拼 `/a`，所以 legacy 那次 403 实际打在带 `/a` 的地址上，无 `/a` 形态至今一跳未打，不能当已证伪。两形态都注册进 `MediaLogPrefix`，默认 `MoocAns`（现行 `src/proto/endpoints.rs`）。

### 2.2 参数集

参数顺序即播放器 reportUrl 顺序：

| 参数 | 取值 / 来源 |
|---|---|
| `clazzId` / `courseId` / `jobid` / `objectId` / `userid` | 课程 / 任务卡 / 登录态（`courseId` 不能留在 `otherInfo` 里） |
| `playingTime` / `duration` / `clipTime` | 逐跳秒数 / `ananas/status` / 固定 `0_{duration}` |
| `otherInfo` | 附件 `otherInfo` 截到第一个 `&` 之前 |
| `isdrag` | 变体（实测 3） |
| `view` / `rt` / `dtype` | `pc` / `0.9` / `Video` |
| `enc` | 32 位 hex，见 §3 |
| `videoFaceCaptureEnc` | 空串，**必带** |
| `_t` | 毫秒时间戳，每跳新值 |

403 形态：HTTP 403 + HTML 错误页，正文「【9011】很抱歉，您没有权限访问这个页面！code=6」并回显 userid 与请求时间；触发条件是缺 `videoFaceCaptureEnc`（空值也算有）或缺 `clipTime`。这类响应不会被 `parse_report` 判成改版（`ProbeHalt` 先看状态码）。

一次成功上报：`200 {"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}`，原样进 `tests/fixtures/multimedia_log/mooc-ans__isdrag=3__jump=1__200.json`。

## 3 enc

```text
enc = md5( "[clazzId][userid][jobid][objectId][playingTime*1000][d_yHJ!$pdA~5][duration*1000][0_duration]" )
```

六段十进制整数与两段字符串直接相接，盐 `d_yHJ!$pdA~5` 夹在 `playingTime` 与 `duration` 之间，末段是 `clipTime`。实现：`src/proto/media.rs`（现行）的 `enc_source` / `enc`。锁死方式：`enc_vector` 测试含 `enc_source`、`enc`、`aes_vector`、`form_params` 四个断言；两个 enc 向量由 Python `hashlib` 独立复算，不拿本仓库代码自证：

| 输入（clazzId, userid, jobid, objectId, playing, duration） | md5 |
|---|---|
| 300000002, 100***001, 1700000000000001, a0b1c2d3e4f5061728394a5b6c7d8e9f, 58, 2901 | `c8a5f508285c0b7f82853f1d8fee86fe` |
| 300000012, 100***001, 1700000000000002, b1c2d3e4f5061728394a5b6c7d8e9f00, 0, 750 | `21c4f72bf52124bf16a360917ed3d452` |

表里 userid 打码，md5 对真实 uid 计算；复算原文只在 `enc_vector` 测试字面量里，测试字面量不能替换，别再抄到别处。拼接顺序另有字面量断言：`enc_source("c","u","j","o",58,750) == "[c][u][j][o][58000][d_yHJ!$pdA~5][750000][0_750]"`。

## 4 响应契约与回放

`parse_report` 只硬要求 `isPassed`（bool 与 0/1 都收，别名 `ispassed` / `IsPassed`）；`playTime`（别名 `playtime` / `PlayTime`）与 `duration` 都是 `Option`，真实 200 正文里一个都没有；缺 `playTime` 时探针拿本轮已发秒数当服务端进度，否则第二跳会把进度写回 0；`isPassed` 缺失才判 drift，错误带正文前 200 字节。

fixture 目录 `tests/fixtures/multimedia_log/` 共 8 份：6 份矩阵（`<prefix>__isdrag=<n>__jump=<k>__<status>.json`，全是 `isPassed:false`）+ 2 份手写 `synthetic__isPassed=true/1__*__200.json` 锁真形态（0/1 写法）。矩阵只有一份是真采，其余五份是复本；provenance 与哪些不是采集见同目录 `SOURCES.md`。`isPassed` 为真的正文当天未采到，手写件只证明解析器认这三个键。`media_report` 测试锁住矩阵文件数不少于 6 且真假两态都在。

## 5 真账号真跳与 9010 停跑

7 次上报全部打在 `isdrag=3` + `mooc-ans` 组合；`isdrag=0/4` 与 `legacy` 一次未发。前 6 次 GET 全 403（缺参，第 4 次起才定位到 `videoFaceCaptureEnc`），第 7 次完整参数 GET 返回 200、正文 `isPassed:false`。之后重跑卡在读侧：`multimedia/log` 一次未发出，进程 65 秒后以 `触发 9010 人机验证` 退出，退出码 3，报告文件未生成。65 秒 = 读侧策略 4 + 15 + 45 秒退避之和，说明 9010 打在课程或任务卡请求上，不在写请求上；按纪律停跑。预算 10 跳用 7 跳，剩 3 跳。

`isdrag=3` 唯一 200 正文是 `isPassed:false`，`playTime` 从 0 起跳（`--start 2700` 那次未跑成），结论 6 保持未验证。

## 6 resume-check

`brush probe --resume-check` 输出 `serverPlayTime=0`、`localCheckpoint=null`、`startFrom=0`；规则取报告最后一行 JSON 的 `playTime` 作服务端进度（M1 无 jobs 行，localCheckpoint 恒 null），`startFrom == serverPlayTime`。断言见旧 `app::probe::tests::resume_check_reads_the_last_reported_play_time`（58→58）。

## 7 M0 收口：login / whoami / courses parity

登录态落库后，新旧 CLI 的 `whoami --json` 逐字节一致；`courses --json` 两条均 36 条，键集 `active` `clazzid` `courseid` `name` `teacher` 一致，36 个 `(courseid, clazzid, name, teacher, active)` 三元组集合相等、差集为空。过程事实：当天早些时候旧 CLI 的 `courses --json` 返回 `[]`，重新登录后变成 36 条；旧 CLI 用自己的 cookie 缓存，过期时静默返回空列表（推断，未单独验证）。

## 8 当天停跑项与后续

1. `isdrag` 最终取值：`isdrag=3` 未让 `isPassed` 翻真；剩 3 跳不够跑 0 / 4，下一次窗口先各打 1 跳到片尾（`--start 2850` + `--duration 2901`），见 `isPassed:true` 即停。
2. legacy 前缀：0 / 4 出结果后用 `--prefix legacy` 补 1 跳，只判路径。
3. `playTime` 是否严格递增：需同一变体连打 3 跳看服务端回显（本轮 200 都不带 `playTime`）。
4. cards 是否携带可信 `isPassed`：下一窗口先抓一份 cards 正文进 `fixtures/pages/`，再决定是否走 D7 的 Unconfirmed 分支。
5. 复跑前先用浏览器打开课程页确认账号已解除人机验证。

## 9 验收命令（历史记录）

`cargo build`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` 当时均通过（当前计数不在此固定，见 [implementation-status.md](implementation-status.md)）；`enc_vector` 4 向量与 `media_report` 3 断言通过；`grep -c '"multimedia/log/a"' crates/xxt-proto/src/endpoints.rs` 为 1；`is_default()` 只对 `MoocAns` 返回 true，`Legacy` 路径无 `/a`。

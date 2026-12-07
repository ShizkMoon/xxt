# M1 刷课协议 spike 结论（2026-12-07，真账号）

范围：roadmap-prd.md §3 的交付物 1 到 6，外加 §12.3 的真账号纪律与 M0 人工验收清单里
login / whoami / courses 三项 parity（§2 末组）。结论逐条落到 decisions.md D23 到 D27。

一句话：上报端点已经打通到 200，参数集、enc、响应契约都锁进了代码与测试；`isdrag` 取值与
legacy 前缀没验证成，账号在第七次上报之后进了 9010，按纪律当天停跑。

## 0 结论表

| # | 结论 | 状态 | 证据 |
|---|---|---|---|
| 1 | 上报路径是 `multimedia/log/a/{cpi}/{dtoken}`（面板前缀 `/mooc-ans`），真账号返回 200 | 已验证 | §2.1 |
| 2 | `videoFaceCaptureEnc` 与 `clipTime` 必需已实证；其余 14 个参数是否必需、顺序是否与播放器 reportUrl 逐字一致，没有逐项实证 | 部分验证 | §2.2 六次 403 与一次 200（补参式定位，没做单变量对照） |
| 3 | `enc = md5("[clazzId][userid][jobid][objectId][playingTime*1000][d_yHJ!$pdA~5][duration*1000][0_duration]")` | 已验证 | §3，4 个向量 |
| 4 | 200 正文可能只有 `isPassed` / `videoTimeLimit` / `hasJobLimit`，不带 `playTime` 与 `duration` | 已验证 | §4 |
| 5 | cards 响应是否携带可信的 `isPassed`（roadmap §3 的结论 5），决定要不要走 D7 的 Unconfirmed 分支 | **未验证** | `locate()` 拉过 cards 但没记这个字段，也没落 fixture，见 §8 未答项 4 |
| 6 | `isdrag=3` 不翻 `isPassed`；`isdrag` 最终取值未定 | **未验证** | §5，预算用尽后停跑 |

本表编号按写作顺序，与 roadmap §3 不一一对应：本表 1 / 3 对应 roadmap 的结论 2 / 3，本表 4 是
响应契约（roadmap 结论 4 的「playTime 能否当起点」见 §6），本表 5 / 6 分别是 roadmap 的
结论 5（cards）与结论 1（isdrag）。

## 1 端点与真账号坐标

账号：手机号 138****0000，uid 100***001，fid 1000，cpi 100000002。

用到的三个读端点（读请求不在 §12.3 的写约束内，但也计入 9010 风险）：

| 端点 | 用途 | 注意 |
|---|---|---|
| `mooc2-ans/mycourse/studentcourse` | 章节目录，`knowledgeid` 在 `onclick="toOld(...)"` 里 | 需要 `cpi` |
| `mooc-ans/knowledge/cards` | 任务卡，内嵌 `mArg = {...}` | `attachments[].property.module == "insertvideo"` 是视频点 |
| `ananas/status/{objectId}` | 拿 `duration` 与 `dtoken` | **必须带 Referer**：不带回 403（`mooc1.chaoxing.com` 与 `mooc1-api.chaoxing.com` 都是），带 cards 页 URL 回 200 |

Referer 这条不是新发现：旧仓 `xuexitong_submit/audio.py:104,116` 请求 `ananas/status/` 时同样
把 `page.url` 塞进 Referer。本仓库落在 `crates/xxt-proto/src/transport.rs` 的 `Request.referer`。

真跳任务点（走在前列的广东实践 courseid 300000011 / clazzid 300000012）：

```text
objectId  a0b1c2d3e4f5061728394a5b6c7d8e9f
jobid     1700000000000001
knowledgeid 1000000001
duration  2901
otherInfo "nodeId_1000000001-cpi_100000002-rt_0.9-ds_0-ff_1-be_0_0-vt_1-v_6-enc_d3e4f5061728394a5b6c7d8e9f001122&courseId=300000011"
```

## 2 上报请求

### 2.1 路径前缀（结论 1）

```http
GET https://mooc1.chaoxing.com/mooc-ans/multimedia/log/a/100000002/c2d3e4f5061728394a5b6c7d8e9f0011
```

`dtoken` 来自 `ananas/status`。该形态实采到 200。legacy 形态
（`/multimedia/log/{cpi}/{dtoken}`，无 `/a`）本轮只见过 403，而那次 403 是缺参导致的，不能
证明路径本身错。两形态都注册进 `MediaLogPrefix`，路径各拼一份，默认 `MoocAns`
（crates/xxt-proto/src/endpoints.rs:186-202）。

这里有个坑得写清楚：修正前 `MediaLogPrefix::url()` 对两种前缀拼同一条路径（都带 `/a`），
所以那份 legacy 的 403 实际打在带 `/a` 的地址上。无 `/a` 的形态至今一跳未打，重跑时别把它
当成「已证伪」。

### 2.2 参数集（结论 2）

代码里的顺序就是播放器 reportUrl 的顺序（crates/xxt-proto/src/media.rs:102-123）：

| 参数 | 取值 | 来源 |
|---|---|---|
| `clazzId` | 300000012 | 课程 |
| `playingTime` | 逐跳递增的秒数 | 探针 |
| `duration` | 2901 | `ananas/status` |
| `clipTime` | `0_2901` | 固定 `0_{duration}` |
| `objectId` | 523f5113… | cards 附件 |
| `otherInfo` | `nodeId_1000000001-cpi_100000002-rt_0.9-ds_0-ff_1-be_0_0-vt_1-v_6-enc_0aae…` | 附件 `otherInfo` 截到第一个 `&` 之前 |
| `courseId` | 300000011 | 课程（**不能**留在 otherInfo 里） |
| `jobid` | 1700000000000001 | 附件，与任务卡比对 |
| `userid` | 100***001 | 登录态 |
| `isdrag` | 3 | 变体 |
| `view` | `pc` | 常量 |
| `enc` | 32 位 hex | §3 |
| `rt` | `0.9` | 常量 |
| `videoFaceCaptureEnc` | 空串 | **必带** |
| `dtype` | `Video` | 常量 |
| `_t` | 毫秒时间戳 | 每跳新值 |

403 的形态：HTTP 403 + HTML 错误页，正文写「【9011】很抱歉，您没有权限访问这个页面！code=6」，
页里回显 userid 与请求时间。触发条件是缺 `videoFaceCaptureEnc`（空值也算有）或缺 `clipTime`，
本轮为了定位这点花掉 6 次上报请求（GET）。这类响应不会被 `parse_report` 判成改版，因为 `ProbeHalt`
先看状态码。

### 2.3 一次成功的上报

```http
GET /mooc-ans/multimedia/log/a/100000002/c2d3e4f5061728394a5b6c7d8e9f0011
→ 200 {"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}
```

这份正文原样进了 `tests/fixtures/multimedia_log/mooc-ans__isdrag=3__jump=1__200.json`。

## 3 enc（结论 3）

```text
enc = md5( "[clazzId][userid][jobid][objectId][playingTime*1000][d_yHJ!$pdA~5][duration*1000][0_duration]" )
```

六段十进制整数与两段字符串直接相接，盐 `d_yHJ!$pdA~5` 夹在 playingTime 与 duration 之间，
末段是 `clipTime`。实现在 crates/xxt-proto/src/media.rs 的 `enc_source` / `enc`。

锁死方式：`cargo test -p xxt-proto --test enc_vector` → 4 passed。

```text
test aes_vector_matches_independent_implementation ... ok
test enc_source_locks_the_concatenation_order ... ok
test enc_vector_matches_independent_implementation ... ok
test form_params_keep_the_order_the_server_expects ... ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

其中两个 enc 向量用 python `hashlib` 独立算过，不是拿本仓库代码自证：

| 输入 (clazzId, userid, jobid, objectId, playing, duration) | md5 |
|---|---|
| 300000002, 100***001, 1700000000000001, a0b1c2d3e4f5061728394a5b6c7d8e9f, 58, 2901 | `c8a5f508285c0b7f82853f1d8fee86fe` |
| 300000012, 100***001, 1700000000000002, b1c2d3e4f5061728394a5b6c7d8e9f00, 0, 750 | `21c4f72bf52124bf16a360917ed3d452` |

表里的 userid 打了码，md5 是对真实 uid 算的：复算需要的原文有两份，在
crates/xxt-proto/tests/enc_vector.rs:9-10 的注释与 :54、:66 的断言里（测试字面量不能替换，
删了向量就对不上服务端），别再把它们抄到别处。

拼接顺序另有字面量断言，防止有人「整理」参数顺序：

```text
enc_source("c","u","j","o",58,750) == "[c][u][j][o][58000][d_yHJ!$pdA~5][750000][0_750]"
```

## 4 响应契约与回放（结论 4）

`parse_report` 只硬要求 `isPassed`（bool 与 0/1 都收，别名 `ispassed` / `IsPassed`）。
`playTime`（别名 `playtime` / `PlayTime`）与 `duration` 都是 `Option`：真实 200 正文里一个都没有。
缺 `playTime` 时探针拿「本轮已发秒数」当服务端进度，否则第二跳会把进度写回 0。
`isPassed` 缺失才判 drift，错误里带正文前 200 字节。

回放命令（无网络，6 行 JSONL）：

```bash
./target/debug/xxt brush probe --replay tests/fixtures/multimedia_log/ \
  --variants isdrag=0,3,4 --prefix mooc-ans,legacy --once \
  --course 300000011:300000012 --object a0b1c2d3e4f5061728394a5b6c7d8e9f \
  --job 1700000000000001 --duration 2901
```

实际输出：

```json
{"variant":"isdrag=0,prefix=mooc-ans","status":200,"isPassed":false,"playTime":0,"dur":2901,"enc":"755a652438561a1eeb09ace5bd18cfef"}
{"variant":"isdrag=0,prefix=legacy","status":200,"isPassed":false,"playTime":0,"dur":2901,"enc":"755a652438561a1eeb09ace5bd18cfef"}
{"variant":"isdrag=3,prefix=mooc-ans","status":200,"isPassed":false,"playTime":0,"dur":2901,"enc":"755a652438561a1eeb09ace5bd18cfef"}
{"variant":"isdrag=3,prefix=legacy","status":200,"isPassed":false,"playTime":0,"dur":2901,"enc":"755a652438561a1eeb09ace5bd18cfef"}
{"variant":"isdrag=4,prefix=mooc-ans","status":200,"isPassed":false,"playTime":0,"dur":2901,"enc":"755a652438561a1eeb09ace5bd18cfef"}
{"variant":"isdrag=4,prefix=legacy","status":200,"isPassed":false,"playTime":0,"dur":2901,"enc":"755a652438561a1eeb09ace5bd18cfef"}
```

六行 enc 相同，因为 enc 不含 isdrag 与前缀。回放只能证明解析与拼装，判不了服务端行为。

fixture 目录 `tests/fixtures/multimedia_log/` 共 8 份：

| 组 | 数量 | 内容 | 用途 |
|---|---|---|---|
| 矩阵 | 6 | `<prefix>__isdrag=<n>__jump=<k>__<status>.json`，全是 `isPassed:false` | 回放出齐 3×2 |
| 手写 | 2 | `synthetic__isPassed=true/1__*__200.json` | 锁住 `isPassed` 真形态（含 0/1 写法） |

矩阵里只有一份是真采（`mooc-ans__isdrag=3__jump=1__200.json`），其余五份是复本；
provenance 与「哪些不是采集」都写在同目录 `SOURCES.md`。`isPassed` 为真的正文当天没采到，
手写那两份只证明解析器认这三个键，不能当作服务端行为证据。
`crates/xxt-proto/tests/media_report.rs` 把两件事一起锁住：矩阵文件数不少于 6、目录里
`isPassed` 的真假两态都在。

## 5 真账号真跳（结论 6）

命令模板（密码从 stdin 读，手机号在报告里打码，argv 里不出现密码）：

```bash
./target/debug/xxt brush probe --course 300000011:300000012 --knowledge 1000000001 \
  --object a0b1c2d3e4f5061728394a5b6c7d8e9f --job 1700000000000001 \
  --variants isdrag=3 --prefix mooc-ans --jumps 3 --start 2700
```

结果：7 次上报全部打在 `isdrag=3` + `mooc-ans` 这一个组合上（`--jumps 3`，分几次跑完），`isdrag=0/4`
与 `legacy` 一次都没发过。前 6 次 GET 全部 403（缺参，第 4 次起才定位到 `videoFaceCaptureEnc`），
第 7 次换上完整参数后 GET 返回 200，正文 `isPassed:false`。之后同一条命令重跑，卡在读侧：`multimedia/log` 一次都没发出，进程 65 秒后
以 `触发 9010 人机验证` 退出，退出码 3，报告文件 `out/m1-isdrag.jsonl` 未生成（旧的已删）。

65 秒是读侧策略里的 4 + 15 + 45 秒退避之和，说明 9010 打在课程或任务卡请求上，不是在写请求上。
账号此刻处于人机验证状态，按 §12.3 停跑。

`isdrag=3` 的判定：唯一那条 200 的正文是 `isPassed:false`，playTime 从 0 起跳（`--start 2700`
那次没跑成）。结论 6 因此保持未验证，写进 D27，留给下一个窗口。

## 6 resume-check

```bash
./target/debug/xxt brush probe --resume-check
```

```text
服务端 playTime  0 秒
本地 checkpoint  无（M1 不落 jobs 行）
起点 startFrom   0 秒
报告             out/m1-isdrag.jsonl
```

`--json` 形态：`{"serverPlayTime":0,"localCheckpoint":null,"startFrom":0}`。

`startFrom` 的规则：取报告最后一行 JSON 的 `playTime` 作为服务端进度；M1 没有 jobs 行，
`localCheckpoint` 恒为 `null`，`startFrom` 因此等于 `serverPlayTime`（src/app/probe.rs:461-473、
477-491）。判据与 roadmap-prd.md:192 的 `{"serverPlayTime":58,"localCheckpoint":null,"startFrom":58}`
一致：两者相等即「服务端会传起点」，不等则说明本地 checkpoint 是唯一来源。
`app::probe::tests::resume_check_reads_the_last_reported_play_time` 用两行报告锁住这点（58 → 58）。

## 7 M0 收口：真账号 login / whoami / courses parity

前提：`xxt login --phone <手机号> --password-stdin`，密码从 creds 文件 `read -r` 进管道，
不进 argv。登录态落库后：

```bash
./target/debug/xxt whoami --json
./target/debug/xxt courses --json
xxt whoami --json          # 旧 CLI，在 PATH 上
xxt courses --json
```

| 项 | 新 xxt | 旧 xxt | 一致 |
|---|---|---|---|
| `whoami --json` | `{"name":"<姓名>","school":"<学校>","uid":"100***001"}` | 同上 | 逐字节一致 |
| `courses --json` 条数 | 36 | 36 | ✓ |
| `courses` 键集 | `active` `clazzid` `courseid` `name` `teacher` | 同 | ✓ |
| `courses` 三元组集合 | 36 个 `(courseid, clazzid, name, teacher, active)` | 同 | 集合相等，差集为空 |

比对脚本：

```bash
./target/debug/xxt courses --json > out/new-courses.json
xxt courses --json > out/old-courses.json
python - <<'PY'
import json
new=json.load(open('out/new-courses.json',encoding='utf-8'))
old=json.load(open('out/old-courses.json',encoding='utf-8'))
kn={(c['courseid'],c['clazzid'],c['name'],c.get('teacher'),c.get('active')) for c in new}
ko={(c['courseid'],c['clazzid'],c['name'],c.get('teacher'),c.get('active')) for c in old}
print(len(new), len(old), 'identical' if kn==ko else 'differs')
PY
# 36 36 identical
```

一个过程事实：当天早些时候旧 CLI 的 `courses --json` 返回 `[]`，重新登录后变成 36 条。
旧 CLI 用自己的 cookie 缓存，缓存过期时静默返回空列表（推断，没有单独验证）。这也解释了
为什么 M0 阶段「courses 为空」不是端点问题。

## 8 当天停跑项与下一个窗口

已用：7 次上报（GET，全部打在 `isdrag=3` + `mooc-ans` 这一个组合上）+ 1 次撞 9010 的读请求。
预算 10 跳，剩 3 跳。

未答项（按优先级）：

1. `isdrag` 最终取值：`isdrag=3` 没有让 `isPassed` 翻真。剩 3 跳不够跑完 0 / 4 两个变体，建议
   下一个窗口先各打 1 跳到片尾（`--start 2850` 配 `--duration 2901`），见到 `isPassed:true`
   就停在该取值上。
2. legacy 前缀：等 0 / 4 出结果后，用同一个 `--prefix legacy` 补 1 跳，只判路径，不判 isdrag。
3. playTime 是否严格递增：需要同一变体连打 3 跳看服务端回显。注意这一轮的 200 都不带
   `playTime`，真要判递增只能看 `isPassed` 翻转或换一个会回显进度的任务点。
4. cards 是否携带可信的 `isPassed`（roadmap §3 的结论 5）：`locate()` 当场拉过
   `mooc-ans/knowledge/cards`（src/app/probe.rs:574-638），但只取了 `mArg.attachments` 里的
   `objectId`/`jobid`/`duration`，没记任何 `isPassed` 类字段，正文也没落 fixture
   （`KNOWLEDGE_CARDS.fixture` 仍是 `None`，crates/xxt-proto/src/endpoints.rs:214-219）。
   下一个窗口先抓一份 cards 正文进 `fixtures/pages/`，再定要不要走 D7 的 Unconfirmed 分支。

复跑前先确认账号已解除人机验证（浏览器打开课程页，没有验证页）。

## 9 验收命令一览

```bash
export PATH="/c/msys64/mingw64/bin:$PATH"
cargo build                                                                  # exit 0
cargo test --workspace                                                       # 108 passed
cargo clippy --workspace --all-targets -- -D warnings                        # exit 0
cargo fmt --all -- --check                                                   # exit 0
cargo test -p xxt-proto --test enc_vector                                    # 4 passed
cargo test -p xxt-proto --test media_report                                  # 3 passed
grep -c '"multimedia/log/a"' crates/xxt-proto/src/endpoints.rs               # 1
```

`grep multimedia/log crates/xxt-proto/src/endpoints.rs` 命中六行：两个路径常量、`url()` 的两行
文档注释、`url()` 单元测试里的两条断言。`is_default()` 只对 `MoocAns` 返回 true
（endpoints.rs:186-188）；`Legacy` 的路径没有 `/a`，断言在 endpoints.rs:235-242。

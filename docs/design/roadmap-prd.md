# xxt Roadmap PRD

> **历史文档，已被 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)（v2 设计契约）、[architecture.md](architecture.md)（v2 实现架构）与 [implementation-status.md](implementation-status.md)（当前实现状态）取代。** 以下为 R3（2026-12-08）原文，保留作历史记录，不再代表现行路线。

- 日期：2026-12-08（修订 R3：Agent-first 契约重写）。状态：定稿。里程碑结论产出后修订对应章节，并在文末变更记录追加一行。
- 上游：docs/design/decisions.md（D0..D66，权威）；docs/design/architecture.md（架构正本）；docs/input/REDESIGN-v1.md（下称草案，只读输入）；scout 全量勘察（路径见草案 §12）。
- 冲突裁定顺序：decisions.md 高于本文，本文高于草案。
- 施工图：docs/design/implementation-plan.md（ticket 拆分、wave 排期、文件所有权矩阵）。
- 本文只回答三件事：先做哪个、做完怎么验、验不过退到哪。架构取舍归 architecture.md，理由归 decisions.md。

> **实现后变更（2026-12-22）：** 当前实现为 30 条 Agent 命令（含 `homework.result`）、9 张表（schema v2 新增 `checkin_locations`）、33 个错误码；Document / Reading 完成上报、quiz 类型 19 组合题与 raw `0/1/2/3/4/6/19` 启用、Agent 音频转写、通用 antispider / 9010 图形挑战、`homework.result` 只读结果页、`xxt mcp` stdio 服务端与 `checkin.list/answer/location` 已落地，产品边界改为手机只做手机专属签到、位置上传与向服务器派发 / 查看任务，刷课 worker 只运行在电脑或服务器。当前 `[study.video]` 默认 `mode="fast"`、`speed_min=1.6`、`speed_max=2.0`、`hop_min_secs=30`、`hop_max_secs=90`、`jitter_ms=2000`、`auto_solve=true`、`instant_probe=false`；真实只读章节验证 20 门课程 535 条章节。以下 R3 路线与验收命令保留作追溯；现行结构见 [architecture.md](architecture.md)，进度见 [implementation-status.md](implementation-status.md)。

## 0. 里程碑总览

| 里程碑 | 交付物一句话 | 依赖里程碑 |
|---|---|---|
| M0 | workspace 3 package 编译通过，登录与 5 条命令可用，FakeTransport 与 fixture 框架就位 | 无 |
| M1 | 刷课协议五个未知项各有实测结论，引擎默认值与 `study probe` 探针定稿 | M0 |
| M2 | 读侧 15 条命令全量可用，`--json` 与旧 `xxt` 键集 diff 为空 | M0（与 M3 并行） |
| M3 | 作业 Agent 契约与写侧：question-set、asset-manifest、answer-set 三份 schema 可用，dry-run 键集与旧 `xxsubmit` diff 为空，一次低风险真提交往返 | M0（与 M2 并行） |
| M4 | 引擎 v1：五类任务点、8 态状态机、checkpoint；quiz 无外部答案时暂停并出 question-set，`study answer` 可恢复 | M1、M2（quiz 另需 M3 的 answer-set） |
| M5 | 契约硬化：十一份 schema 全量进 `schemas/` 并拒收测试齐，asset 物化与 gc 可用，验证码交接跑通，退出码按 D55 收口 | M3、M4 |
| M6 | xxtd 时间窗内消化队列，control 表可暂停，`study status --json` 可见进度 | M5 |
| M7 | 考试 questions/assets/answer 复用同一契约，assist 走 optional feature 并一次 dry 演练；提交映射标未验证 | M6（顺序依赖） |
| M8 | 平台侧 AI 实践协议结论或「不可行」，全程标注协议未发现；xxt 侧不产出任何 AI 命令 | M7（顺序依赖） |

依赖分两种：技术依赖（没有对方就没有接口）与顺序依赖（按 D20 排期）。M7 与 M8 是顺序依赖：考试读侧只需 M0 的 cookie 注入，平台侧 AI 实践只需一个能发带 cookie 请求的客户端。M5 依赖 M3 与 M4：schema 由 M3 起草，验证码交接与刷课暂停要引擎状态机在位（D62、D63）。

## 1. 排序原则

**最难未知先行。** 两个生态矛盾直接决定引擎代码形状：isdrag 取 3/4（Samueli924/chaoxing）还是 0（hyskr/chaoxing-go），multimedia/log 带不带 `mooc-ans/` 前缀（草案 §6.2「配置化项」）。按草案 §9 原排期把 spike 放在引擎同里程碑，代价是前两个里程碑写下的注册表、默认值、pacing 常量都要在引擎中途返工。spike 只依赖 M0 的登录底座，前置不阻塞读写侧。依据 D20。

**判断与实现分开。** M1 的五个未知项在一个真账号上花 2 到 4 小时可结案，不需要代码结构，只需要一个能改参数的探针。与引擎合成一个里程碑，「结论没出来」和「代码没写完」两种阻塞会混在一起。

**平台侧 AI 实践排最后，且只做取证。** 「AI 实践」是平台的一种任务类型：全仓库 grep `AI实践|ai_practice|aipractice` 零命中（scout「功能矩阵」），公开 15 个项目无端点（草案 §2），排 M8 并长期标注「协议未发现」，允许产出「不可行」结论（D15、D66）。xxt 自己不排答题链里程碑：没有模型调用，就没有模型联调、超时预算与密钥管理这三块工作量，M5 的位置因此整块让给契约硬化（D52）。给协议未发现的功能排工期是用估算掩盖无知。

**M2 与 M3 并行。** 两者只共享 M0 的 proto 与 session：一个加读端点，一个加写端点，注册表是同一张表，冲突面在表项而不在代码结构。单人可交替推进，双人可同时开。

**M5 换成契约硬化，位置不换。** 原排期把 M5 给 TUI，理由是 daemon 需要「无人值守时还能看见在干什么」。TUI 取消后（D52），可见性由 `study status --json` 与事件流承担，M5 的位置转给契约硬化：十一份 schema 的 JSON Schema 与拒收测试、asset 物化与 temp clean、验证码交接、退出码收口。这些是 M6 与 M7 的共同前置，先动 daemon 会在这上面返工。M6 仍排在 M5 之后，因为它消费 `--json` 的稳定形状（D20 顺序）。

**这张排序放弃了什么。** 草案 §9 的「M0 一次拿到六目标编译」：本文把交叉编译从 M0 入口挪到收尾项（M0 定 crt-static 参数，M4 收尾补矩阵），因为参数本身未验证（草案 §11），六目标 CI 会在每次提交上放大与业务无关的失败。代价是 M0 到 M4 期间只有 Windows 本机产物，跨平台回归窗口推后。编号对草案 §9 的位移只有一处实质变化：草案 M3 的「spike + v1」拆成 M1 与 M4，其余里程碑顺移一位。

```mermaid
flowchart TD
  M0["M0 骨架 + 登录 + 课程"]
  M1["M1 刷课协议 spike（真账号）"]
  subgraph P["并行轨：只依赖 M0"]
    M2["M2 读侧全量"]
    M3["M3 作业 Agent 契约 + 写侧"]
  end
  M4["M4 引擎 v1（quiz 走外部答案）"]
  M5["M5 契约硬化"]
  M6["M6 daemon xxtd"]
  M7["M7 考试复用契约 + assist"]
  M8["M8 AI 实践取证（协议未发现）"]
  M0 --> M1
  M0 --> M2
  M0 --> M3
  M1 --> M4
  M2 --> M4
  M3 -->|answer-set 校验| M4
  M3 --> M5
  M4 --> M5
  M5 --> M6
  M5 --> M7
  M6 --> M7
  M7 --> M8
```

## 2. M0 骨架 + 登录 + 课程

一条能编译、能登录、能读课程、能按退出码报错的骨架，后面八个里程碑都往它上面加。

### 交付物

1. workspace 3 package（D2）：`crates/xxt-proto`、`crates/xxt-engine`（空壳，含 CheckpointStore / EventSink / AnswerSource 三个 trait，D5）、根 package `xxt`（lib + bin `xxt` + bin `xxtd` 占位）。
2. `Transport` trait 与 `FakeTransport`（D6），四条策略各有单测：读请求退避 4/15/45s、写请求不重放、3xx 跳登录页判为确定未写入、9010 识别。
3. 命令 5 条：`login`、`whoami`、`courses`、`doctor`（含 `--online` 单请求探测）、`status`（D12 账号组）。
4. 退出码骨架：0、1、2、3、4、5、6、7、8、130 十个值，一个 `ExitCode` 枚举收口（D8、D40、D50 的旧码值，D55 重定后由 M5 收口为 12 值）。
5. 登录：AES-128-CBC，key 与 iv 均为 `u2oh6Vu^HWe4_AES`，POST `passport2.chaoxing.com/fanyalogin`，参数 `fid=-1`、`refer`、`t=true`（xuexitong_mcp/client.py:41、470-500）。
6. cookie 加密落库：AES-256-GCM 写 `profiles.cookie_blob_enc`，32B 密钥存 keyring，不可用时降级 0600 密钥文件并让 doctor 打警告（D4）。
7. fixture 框架：insta + `fixtures/pages/`，首批迁入 20 个采集页。旧仓 `find C:/Repos/xuexitong-submit -name '*.html'` 计 20 个（仓库根 15 + `.tmp_pages/` 5），其中 6 个接上 parser 测试：`biz-dowork`、`biz-final-quiz`、`biz-u6-result`、`hw_detail`、`exam-look`、`oo-exp9`。
8. `--replay <dir>` 调试开关：debug 构建把 FakeTransport 接到 CLI，release 用 `#[cfg(debug_assertions)]` 整块排除。
9. 单文件构建：定 `crt-static` 取舍，本机产出一个不依赖 VCRUNTIME 的 xxt.exe（草案 §11 该项未验证）。

草案 §8 写「搬 tests/*.html」，实际 tests/ 下没有 html（`grep -rn "\.html" tests/*.py` 零命中），采集页在仓库根与 `.tmp_pages/`，迁入时原名照搬（与 fixture 清单测试对账，D18）。

### 验收命令与期望输出

```bash
cargo build --workspace 2>&1 | tail -1
cargo test --workspace 2>&1 | grep -E "^running|^test result"
```
```text
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 41.2s
running 8 tests
test result: ok. 8 passed; 0 failed; 0 ignored
```
8 = 6 个试点 parser fixture 测试（biz-dowork、biz-final-quiz、biz-u6-result、hw_detail、exam-look、oo-exp9，最难的六页先实施，用来验证框架）+ 1 个 fixture 清单测试（遍历 fixtures/pages/ 断言 20 页全部登记）+ 1 个退出码映射；其余 14 页随 M2/M3/M4/M7 的 parser 一并接上；数字只许增长，M0 收尾时不得低于 8。

```bash
XOLD=xxt; XNEW=target/debug/xxt; [ -x "$XNEW.exe" ] && XNEW="$XNEW.exe"
diff <($XOLD status --json | jq -S 'keys') <($XNEW account status --json | jq -S '.data|keys') && echo KEYSET-OK
$XNEW --replay fixtures/empty whoami --json; echo "exit=$?"
$XNEW doctor --json | jq -r '.data.checks[] | "\(.name)\t\(.ok)"'
```
```text
KEYSET-OK
{"ok":false,"error":{"type":"Auth","message":"未登录"}}
exit=3
keyring	true
config_dir	true
db_writable	true
cookie_encryption	true
```
旧机实测 status 键集为 `["config","cookies","cookies_age_h","root"]`；课表缓存存在时旧实现追加 `schedule_cache`、`week`、`term_start`、`lessons`（xuexitong_mcp/cli.py:236-262），新实现同规则。doctor 的四个检查项是本设计新增（旧 doctor 检查 Python 依赖，见 `xxsubmit doctor --json` 输出），不做 parity。

```bash
# 需真账号：login 不发业务写请求，密码从 stdin 读，不进 argv
$XNEW login --phone 13800000000 --password-stdin
$XNEW whoami --json | jq -r '.data | keys_unsorted | join(",")'
$XNEW course list --json | jq -r '.data.items[0] | keys_unsorted | join(",")'
```
```text
name,school,uid
name,teacher,courseid,clazzid,active
```
键集与旧 `xxt whoami --json` 一致（xuexitong_mcp/cli.py:221-228）与 `courses --json`（xuexitong_mcp/cli.py:288-293）。

### 依赖与解锁

- 依赖：无，全计划唯一没有前置的里程碑。
- 解锁 M1（登录态与可改参数的 Transport）、M2/M3（端点注册表与 Transport 缝）、M5（命令面）。
- 阻塞判据：`cargo build --workspace` 不绿或 `cargo test --workspace` 有红，M0 不算过，不许带红灯开 M1。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| keyring 在无 dbus 的 Linux 不可用 | doctor 输出 `keyring false` | 降级 0600 密钥文件并打警告，不阻塞（D4） |
| crt-static 参数调不通 | msvc 目标链接失败 | 单文件目标推迟到 M4 收尾，v0.1 先发普通 msvc 产物 |
| 采集页解析失败面超预期 | fixture 测试红且改不动 | 每页一个 parser，红的页 `#[ignore]` 并登记 §11 |
| 新二进制与旧 CLI 撞名 | `command -v xxt` 指向新产物 | M0 到 M3 期间新产物只从 `target/debug/` 调用，不入 PATH |
| 登录触发风控 | login 返回验证码页 | 停下，人工在浏览器登录后 `--cookie-file` 导入 |

## 3. M1 刷课协议 spike

五个未知项各给出一个可复现的结论，把引擎默认值从「生态两说」变成「实测一条」。

### 交付物

1. `xxt study probe` 子命令：`--variants isdrag=0,3,4`、`--prefix mooc-ans,legacy`、`--once`、`--report <path>`，一次调用输出一行 JSON（JSONL），一行一次上报。
2. 五个结论，逐条写入 decisions.md，编号从 D23 起顺延（D22 已被 plan 幂等裁定占用，decisions.md 头部约定）：

| 编号 | 待答问题 | 通过判据 |
|---|---|---|
| 结论 1 | isdrag 取 3/4 还是 0 才算有效播放 | 同一 objectId 下某取值连续两跳后 `isPassed` 由 false 转 true，且 `playTime` 单调增 |
| 结论 2 | multimedia/log 的路径前缀 | 两种 URL 模板各打一跳，200 且能被服务端累加时长的那个胜出 |
| 结论 3 | enc 计算式是否仍有效 | 本地复算值不被服务端判为 enc 校验错误 |
| 结论 4 | PlayTime 能否作为起点 | 服务端返回值与它能接受的 `playingTime` 起点一致 |
| 结论 5 | cards 是否携带可信 isPassed | 已完成任务点在 cards 响应里有稳定字段；无则走 D7 的 Unconfirmed 分支 |

3. 引擎默认值定稿：`crates/xxt-engine/src/pacing.rs` 常量表（间隔、并发、倍速，D9）与 `crates/xxt-proto/src/endpoints.rs` 的 multimedia/log 表项（胜出前缀为 default，败者删除，结论写进注释）。
4. 回放 fixture：`fixtures/multimedia_log/` 不少于 6 个真实响应，覆盖 `isPassed` true / false 两态。
5. 结论文档 `docs/design/m1-spike.md`：每条结论的命令、原始响应摘要、判定依据。
6. 探针只读纪律：spike 期间只碰视频上报一个端点，不发文档、阅读、测验请求。

### 验收命令与期望输出

```bash
cargo run -q --bin xxt -- study probe --replay fixtures/multimedia_log/ \
  --variants isdrag=0,3,4 --prefix mooc-ans,legacy --once | jq -c .
```
```text
{"variant":"isdrag=0,prefix=mooc-ans","status":200,"isPassed":false,"playTime":0,"dur":750,"enc":"9f2c1b7e4a6d0c5f8b3a2e1d4c6b8a0f"}
{"variant":"isdrag=0,prefix=legacy","status":200,"isPassed":false,"playTime":0,"dur":750,"enc":"9f2c1b7e4a6d0c5f8b3a2e1d4c6b8a0f"}
{"variant":"isdrag=3,prefix=mooc-ans","status":200,"isPassed":true,"playTime":58,"dur":750,"enc":"9f2c1b7e4a6d0c5f8b3a2e1d4c6b8a0f"}
{"variant":"isdrag=3,prefix=legacy","status":200,"isPassed":true,"playTime":58,"dur":750,"enc":"9f2c1b7e4a6d0c5f8b3a2e1d4c6b8a0f"}
{"variant":"isdrag=4,prefix=mooc-ans","status":200,"isPassed":false,"playTime":58,"dur":750,"enc":"9f2c1b7e4a6d0c5f8b3a2e1d4c6b8a0f"}
{"variant":"isdrag=4,prefix=legacy","status":200,"isPassed":false,"playTime":58,"dur":750,"enc":"9f2c1b7e4a6d0c5f8b3a2e1d4c6b8a0f"}
```
字段约束：`status` 为 HTTP 码，`playTime` 与 `dur` 单位秒，`enc` 为 32 位小写 hex，`variant` 回显输入组合；行数等于 `--variants` × `--prefix` 的组合数（3×2=6，全部组合都出，回放不挑胜者）。回放不碰网络，可在无账号机器上跑。

```bash
# 需真账号+低风险课程：先打 1 跳确认无 9010，再打 3 跳
cargo run -q --bin xxt -- study probe --course <courseid>:<clazzid> --object <objectid> \
  --job <jobid> --variants isdrag=3 --prefix mooc-ans --report out/m1-isdrag.jsonl
jq -s -r 'map(.isPassed) | length, (map(select(.==true)) | length)' out/m1-isdrag.jsonl
head -1 out/m1-isdrag.jsonl
cargo run -q --bin xxt -- study probe --course <courseid>:<clazzid> \
  --object <objectid> --job <jobid> --resume-check --json
```
```text
3
2
{"variant":"isdrag=3,prefix=mooc-ans","status":200,"isPassed":false,"playTime":0,"dur":750,"enc":"<32hex>"}
{"serverPlayTime":58,"localCheckpoint":null,"startFrom":58}
```
前两行是跳数与真值数，第三行是首跳记录。通过判据：3 跳里至少 2 跳 `isPassed` 为 true，`playTime` 严格递增。`status` 非 200 或响应体含 9010 时探针退出码 8，当天不再跑真账号。末行的 `startFrom` 等于 `serverPlayTime` 时结论 4 成立；不等则记为「服务端不传起点，本地 checkpoint 是唯一来源」。

```bash
cargo test -p xxt-proto --test enc_vector 2>&1 | tail -1
grep -c "multimedia/log" crates/xxt-proto/src/endpoints.rs
grep -n "^## D2[3-7]" docs/design/decisions.md | wc -l
```
```text
test result: ok. 4 passed; 0 failed; 0 ignored
1
5
```
4 个向量锁定 clazzId/userid/jobid/objectId 与 playingTime、duration 的拼接顺序（草案 §2 enc 公式）；注册表在 spike 后只剩胜出的一项（两者都有效时保留两项，其一标 `default = false` 并注明适用账号）；decisions.md 追加 5 条结论。

### 依赖与解锁

- 依赖 M0：登录态、Transport 可注入、端点注册表能加表项。
- 解锁 M4：URL 模板、isdrag 默认值、pacing 常量、起点恢复语义全部来自本节结论。
- 结论互斥（两套取值都有效）时：M4 取服务端已通过的保守值，并把「两值均可」写进注册表注释与本表第 2 行。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| 真账号触发 9010 | 探针退出码 8（`type=Captcha`） | 当天停跑；验证码当场走 `xxt captcha image` 与 `captcha answer` 交接，写请求不重放，不等冷却（D63） |
| 五跳内 isPassed 不翻真 | 报告真值数为 0 | 结论写「当前取值不可完成」，M4 先做文档与阅读任务点，视频拆 M4.1 |
| 服务端按累计时长判定 | 单跳看似有效但要 10 跳以上 | 记录最低跳数与间隔，M4 pacing 取实测下限，D9 追加修订 |
| spike 结论与 hyskr 语义冲突 | 起点在服务端与本地之间来回跳 | 以服务端为准，checkpoint 只做加速（草案 §0 铁律 2），结论写偏差 |

## 4. M2 读侧全量

读侧 15 条命令全量可用，`--json` 键集与旧 `xxt` 逐条一致。

### 交付物

1. 15 条 canonical 命令：`course list`、`course progress`、`course chapters`、`homework list`、`homework show`、`homework info`、`notice list`、`schedule today`、`schedule next`、`schedule week`、`schedule export`、`course materials`、`course download`、`cloud-drive list`、`exam list`（D12 读组、D67 命名）。M2 过渡实现曾用 `courses/progress/chapters/notice/today/next/week/ics/materials/download/pan` flat 名，下面的 parity 命令保留旧名只为对比键集。
2. 全部命令支持 `--json`；`schedule export` 与 `course download` 比较输出文件（`schedule export` 无 JSON 形态，`course download` 比较落盘文件名与字节数）。
3. 新增 fixture 4 个：课表 `getMyLessons`、通知 `getNoticeList`、资料 `stu-datalist` 页面、云盘 `opt/listres`。
4. 课程级最小间隔与 workEnc/openc/enc 缓存进 proto 的 session 模块（`xuexitong_submit/session.py:57` 语义）；间隔数值按 architecture §12.2 的六类预算，不用 D9 的固定 4 秒（D34、D47 已取代）。
5. 弃用别名转发 2 条：`hw-ls`、`hw-info`，转发到新面并打弃用提示（D12）。
6. 下载走 302 到 CDN 并带 `Referer: pan-yz.chaoxing.com`（xuexitong_mcp/client.py:749-800）；落盘按 `--out` 目录，重名加序号。

### 验收命令与期望输出

```bash
# 需真账号（只读）：以下命令走登录态，不写服务端
# 左边是 M2 交付时的 flat 命令名，右边是 D67 的 canonical 名；同一行两侧比键集。
XOLD=xxt; XNEW=target/debug/xxt; [ -x "$XNEW.exe" ] && XNEW="$XNEW.exe"
keyset() { jq -S 'if type=="object" and ((.data.items|type)=="array") then (.data.items|map(keys)|add|unique) elif type=="array" then (map(keys)|add|unique) else keys end'; }
same() { diff <("$XOLD" $1 --json | keyset) <("$XNEW" $2 --json | keyset) >/dev/null && echo "$1 OK" || echo "$1 DIFF"; }
for p in "courses:course list" "progress:course progress" "notice:notice list" "today:schedule today" \
         "next:schedule next" "week:schedule week" "materials:course materials" "pan:cloud-drive list"; do
  same "${p%%:*}" "${p##*:}"
done
same "chapters <course>" "course chapters <course>"
same "hw-info <course> 1" "homework info <course> 1"
# 旧面是 flag 形态，新面是 list 子命令：只要求旧键集是新键集的子集
[ -z "$(comm -23 <($XOLD hw --all-courses --json | keyset) <($XNEW homework list --json | keyset))" ] && echo "homework list SUPERSET-OK"
[ -z "$(comm -23 <($XOLD exam --all --json | keyset) <($XNEW exam list --json | keyset))" ] && echo "exam list SUPERSET-OK"
```
```text
courses OK
progress OK
notice OK
today OK
next OK
week OK
materials OK
pan OK
chapters OK
hw-info OK
homework list SUPERSET-OK
exam list SUPERSET-OK
```
任一行 DIFF 即 M2 不算过。2026-12-07 首轮真账号实测：courses/notice/today/next/week/pan/ics 7 行 OK；progress 撞 9010 判 DIFF；chapters、hw-info、homework list、exam list、materials/download 5 行未跑，9010 端点退避结束后复跑补齐，实测记录见 docs/design/acceptance/20261207-M2.md。旧仓两个实现都把这两组命令做成 flag（`xxt hw --all-courses`、`xxt exam --all`），D12 的新面收成 `homework list` 与 `exam list`，所以两侧比较用子集判定：旧键一个不能少，新键允许增加。`chapters`、`hw-info` 需要课程参数，逐条跑。

```bash
$XNEW course list --json | jq -r '.data.items[0] | [.name, .courseid, .clazzid, (.active|tostring)] | @tsv'
$XNEW homework list --json | jq -r '.data.items[0] | keys | join(",")'
$XNEW exam list --json | jq -r '.data.items[0] | keys | join(",")'
$XNEW notice list --json | jq -r '.data.items[0] | has("title"), has("sender"), has("unread")'
```
```text
高等数学(二)	23456789	1122334	true
classId,course,courseId,deadline,index,status,title,url,workId
answer,durationMin,end,mode,name,score,start,status
true
true
true
```
`active` 为布尔。旧实现的 ★ 取整学期课表（cli.py:287 `_term_schedule` 冷拉 20+ 请求 + store.json 缓存）；新实现收窄为本周课表，单请求零缓存（D29），本账号 0 节课时全 false。`homework list` 是唯一两旧实现形状冲突的命令：旧读侧是五键 `course/title/status/deadline/url`（xuexitong_mcp/cli.py:549-553），旧写侧是七键 `course/courseId/classId/workId/index/title/status`（xuexitong_submit/cli.py:281-286），新面取并集九键。`exam list` 键集与旧 `xxt exam --json` 一致（xuexitong_mcp/cli.py:718-722）。wire 的 `isread` 是 `"0"`/`"1"` 字符串，`"0"` 为未读（xuexitong_mcp/client.py:1026-1034）；新面归一为布尔键 `unread`（D28）。

```bash
$XNEW schedule export --format ics -o /tmp/xxt.ics && head -1 /tmp/xxt.ics && grep -c "^BEGIN:VEVENT" /tmp/xxt.ics
cargo test -p xxt-proto --test throttle 2>&1 | tail -1
$XNEW hw-ls <course> 2>&1 | head -2
```
```text
BEGIN:VCALENDAR
0
test result: ok. 3 passed; 0 failed; 0 ignored
warning: `hw-ls` 已弃用，等价 `homework list`；下个版本移除
共 6 份作业（3 未交）
```
VEVENT 数等于账号课表实际节数：参考实现实测本账号课表接口返回 0 节（xuexitong-submit/README.md:154），故此处为 0；换有课账号验收时以实际节数为准。时区按 `TZID=Asia/Shanghai` 写（登记 §11）。3 个限流测试分别对应同课程 4s 间隔、workEnc 命中不重拉课程页、跨课程不共享缓存。

### 依赖与解锁

- 依赖 M0。与 M3 无依赖关系，architecture §12.2 的六类预算（不是账号级固定 4 秒）是两者唯一共享约束。
- 解锁 M4 的 chapters 与 knowledge cards 解析；解锁 M6 的作业队列（消化顺序按 D11 修订为 jobs.created_at 先进先出，无排序参数）。
- 不依赖 M1：读侧命令不碰视频上报端点。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| 旧两实现同名命令形状不同 | `homework list` 或 `account status` 键集对不上 | 以旧 `xxt` 为基准；`homework list` 取两实现的并集，`account status` 允许 `--probe` 追加 `login_ok`、`name`（xuexitong_mcp/cli.py:257-262） |
| 本账号课表为空 | `today`、`week` 返回空数组 | 用录制 fixture 验收，不要求真账号非空（README 记录本账号 0 节课） |
| 通知翻页 5 页上限截断 | `--limit` 大于命中数 | 沿用 5 页上限，超出时 stderr 提示「已翻满 5 页」 |
| 下载 302 被目标站拒绝 | TLS 或 Referer 报错 | CDN 403 先修 Referer；3xx 到登录页走重认证；仍失败转 `--cookie-file` |

## 5. M3 作业 Agent 契约与写侧

作业这一侧对 Agent 可用：`homework questions` 出题，`homework files` 出文件，`homework submit --input` 校验后两段式提交。一次真账号低风险往返，dry-run 的对象形状按 `xxt.write-preview/v1`。

### 交付物

1. 命令面：新增 `homework questions`、`homework files`、`homework submit` 三条 canonical 命令，并把 M2 的 flat 面迁到 `homework list|show|info`；`hw`、`hw-ls`、`hw-info` 作为 transition alias 保留到 M5 并打弃用提示（D67）。`hw upload` 与 `hw audio` 不做：上传是 `submit` 的内部步骤，音频物化归 `files`。写入形态固定为 `homework submit <课程> <序号> --input answers.json [--dry-run|--yes] [--allow-partial] --json`（D59、D61）。
2. `src/contract/`：`xxt.question-set/v1`、`xxt.asset-manifest/v1`、`xxt.answer-set/v1`、`xxt.write-preview/v1`、`xxt.write-result/v1`、`xxt.operation-result/v1`、`xxt.error/v1` 七份的类型与校验器；`schemas/` 下同名 JSON Schema，一律 `additionalProperties:false`（D53）。
3. 全题型编码：单选、多选、判断、填空、简答、附件，字段与拒收规则见架构 §7.2（submit.py 684 行的编码语义）。
4. 附件上传：`/upload-ans/ueditorupload/attachment`，流式 body 不整文件读进内存，上限 200MiB；图片嵌 `<img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/{objectid}/origin.png">`，非图片嵌 `<a href="/mooc-ans/ueditorupload/read?objectId={objectid}">{filename}</a>`（D60）。
5. `pending_writes` 表替代 `~/.xxsubmit/pending/` 目录（D3 表 3，submit.py:655-676 的不重放语义）；journal 记每个 artifact 的 objectid 与嵌入摘要。
6. `/work/validate` 前置校验：`status=3` 记校验通过，`status=0` 警告后照常提交，探测不到则跳过（submit.py:434-461）。
7. dry-run 出 `xxt.write-preview/v1`，键集就是架构 §8.5 的八个：`schema_version`、`target`、`mode`、`questions`、`uploads`、`validation`、`warnings`、`will_write`。旧 `xxsubmit` 的九键不承诺兼容：`url` 与 `fields` 是脱敏后的原始表单，xxt 不输出这两种形状；`plannedAnswers` 对应 `questions[].planned`，`plannedAttachments` 对应 `uploads`，`validationIssues` 与 `valid` 合并进 `validation`。
8. 提交后回读：`verification.state` 取 `pending`/`submitted`/`graded`/`unknown`（nav.py:242，status.py:13-20），只在读侧确认，不重放写请求。
9. 一次真账号低风险提交往返加 24h 复查记录。
10. session 层账号级读节流（D30）：读请求之间加最小间隔抖动，全量扫描不再背靠背。这是 2026-12-07 progress 撞 9010 的直接对策，先于写侧动工。
11. 临时文件按 D56：asset 落 `%TEMP%\xxt\assets\<sha256>.<ext>`，CWD 零写入；`xxt temp clean --older-than 7d --json` 可清。

### 验收命令与期望输出

```bash
# 需真账号（只读）：questions 与 assets 不发写请求
XNEW=target/debug/xxt; [ -x "$XNEW.exe" ] && XNEW="$XNEW.exe"
$XNEW homework questions <course> 1 --json \
  | jq -e '.schema_version=="xxt.question-set/v1" and (.questions|length)>0 and (.questions[0].options[0].key|length)>0' && echo QSET-OK
$XNEW homework files <course> 1 --json | jq -r '.stats.requested, .stats.materialized, .stats.failed'
```
```text
QSET-OK
12
12
0
```
`options[].key` 非空是硬断言：`randomOptions` 打开时 key 与 label 不同，缺 key 的 question-set 无法提交。asset 计数随作业变化，`failed` 必须为 0 才算全绿，非 0 时命令退出码 7 而 stdout 仍是完整 manifest。

```bash
cargo test -p xxt --test contract_roundtrip 2>&1 | tail -1
cargo test -p xxt --test schema_reject 2>&1 | tail -1
```
```text
test result: ok. 7 passed; 0 failed; 0 ignored
test result: ok. 9 passed; 0 failed; 0 ignored
```
七份 schema 各一次往返（golden fixture 进、同形对象出），M5 补齐余下四份；9 条拒收各一条用例：未知字段、未知 `schema_version`、相对路径、重复 qid、多出来的 qid、缺题未带 `--allow-partial`、单选给两个 key、artifact 不存在、artifact 扩展名与 kind 冲突。每条都以退出码 2 结束且不落写。

```bash
cargo test -p xxt --test pending_write 2>&1 | tail -1
cargo test -p xxt --test upload_stream 2>&1 | tail -1
cargo test -p xxt --test asset_temp 2>&1 | tail -1
```
```text
test result: ok. 3 passed; 0 failed; 0 ignored
test result: ok. 3 passed; 0 failed; 0 ignored
test result: ok. 4 passed; 0 failed; 0 ignored
```
pending 3 个：写结果不确定落表、不自动重放、重启后可人工列出。upload 3 个：流式分块、200MiB 边界接受、200MiB+1 拒绝且不读第二遍。asset_temp 4 个：内容寻址命名、目录权限 0700、使用前 hash 不匹配记 `failed`、gc 只清超期目录。

```bash
# 需真账号（只读）：dry-run 不发写请求，但打开作答页要登录态
$XNEW homework submit <course> 1 --input answers.json --dry-run --json | jq -r 'keys | join(",")'
$XNEW homework submit <course> 1 --input answers.json --dry-run --json \
  | jq -e '.mode=="dry_run" and .validation.valid and (.questions[0]|has("planned")) and (.uploads|type=="array")' >/dev/null && echo DRYRUN-OK
```
```text
mode,questions,schema_version,target,uploads,validation,warnings,will_write
DRYRUN-OK
```
键集就是 `xxt.write-preview/v1` 的全部字段，多一个少一个都算契约改动。旧工具 `xxsubmit` 的九键（`mode`、`dryRun`、`url`、`fields`、`questions`、`validationIssues`、`valid`、`plannedAnswers`、`plannedAttachments`，见 xuexitong_submit/cli.py:610-614）不承诺兼容，语义映射见本节第 7 条；旧面里的 `url` 与 `fields` 是脱敏后的原始表单，xxt 不出这两种形状。

```bash
# 需真账号+低风险课程：先 --dry-run 人工核对 questions[].planned 与 uploads，确认无误再 --yes
$XNEW homework submit <course> 1 --input answers.json --dry-run --json | jq -c '.questions[0].planned'
$XNEW homework submit <course> 1 --input answers.json --yes --json | jq -r '.verification.state'
```
```text
{"answer406563152":"A"}
submitted
```
回读状态必须落 `submitted` 或 `graded`；`unknown` 表示回读不可信，写 pending_writes，退出码 5。target 对不上时不会走到提交，dry-run 阶段就拒收：

```bash
$XNEW homework submit <course> 1 --input fixtures/answers/other-work.json --dry-run --json; echo "exit=$?"
```
```text
{"schema_version":"xxt.error/v1","ok":false,"error":{"type":"InputInvalid","code":2,"message":"target.work_id 与作答页不一致（期望 3394078）"}}
exit=2
```
这是 D59 的核心防线：只比 qid 会让一份答案贴到另一门课的同一题号上，平台回 200，人以为交了。

### 依赖与解锁

- 依赖 M0。与 M2 并行，共享约束是 architecture §12.2 的六类预算与 workEnc 缓存。
- 依赖 D53 的 schema 定稿：`schemas/*.json` 与 `src/contract` 同批进 PR，一条测试断言两处字段表一致，改一处必须同时改另一处。
- 解锁 M4 的章节测验任务点（`mooc-ans/api/work` 拉题，答案经 `study answer` 注入，D62）。
- 解锁 M5 的契约硬化（拒收矩阵与验证码 schema 在 M5 补齐）与 M7 的整卷导出（复用同一套题型编码）。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| 真提交不可撤回 | 状态为 `submitted` 且老师未开重交 | 只用已过期可重做或允许重交的作业；先 `--dry-run` 走一遍 |
| `/work/validate` 返回 0 | stderr 出现校验未通过警告 | 沿用旧行为照常提交（submit.py:434-461），警告进验收记录 |
| 服务端拒收 200MiB 附件 | upload 返回 500 或非 JSON | 明确报错并给文件大小，不引入分片续传（不在 v1） |
| 回读状态与列表矛盾 | `state=unknown` 且 `errors` 非空 | 按 WriteUncertain 处理：退出码 5、写 pending、不重放（D55） |
| uploadEnc 跨作业复用 | 上传 403 或 `state` 非 `SUCCESS` | 每次提交前重拉作答页取新 enc，绝不复用（D60） |
| Agent 传相对路径或多余 qid | 校验失败 | 退出码 2，不落任何写；不放宽校验，也不猜意图（D53） |

## 6. M4 引擎 v1

任务点级执行、8 态状态机、每跳 checkpoint，进程被 kill -9 之后靠读表恢复。

### 交付物

1. 状态机 8 态：`Queued`、`Running`、`Done`、`Unconfirmed`、`Paused`、`Failed`、`Dead`、`Skipped`，每次转移一条 SQLite 事务（D7）。
2. 五类任务点：`video`、`audio`、`document`、`read`、`quiz`（`jobs.kind` CHECK 五值全部有消费者，D3 表 2；quiz 无外部答案时暂停并出 question-set，答案经 `study answer` 注入，D5、D62；四类先行开发，quiz 在 M3 就绪后并入，M4 过线以五类全绿为准）。图片题与音频题在该跳无法作答时标 `unsupported` 并进 manual，不阻塞其他 job。
3. checkpoint：每跳写 `jobs.checkpoint_secs`，恢复等于读表重建；起点以服务端 PlayTime 为准，checkpoint 只做加速（草案 §0 铁律 2）。
4. 命令 8 条（`study` 指把章节任务点跑完，见架构 §9）：`study plan`、`study start`、`study pending`、`study answer`、`study pause`、`study resume`、`study status`、`study watch`（D12 刷组）。`study answer` 是外部答案的唯一入口，`study resume` 不接受答案文件（D62）。
5. 并发账号内默认 2、上限 4（D10）；上报间隔 uniform(30,90)s 每跳重掷，倍速 1.0 上限 2.0（D9）。
6. 风控路径（D47、D63）：9010 命中只给 `endpoint:visit/stucoursemiddle` 写 `backoff_until`，其他端点与其他命令照常；挑战页立刻 checkpoint 并物化挑战图，出 `xxt.captcha-challenge/v1`，退出码 8，job 停 `paused(captcha)`。没有账号级停摆。
7. Unconfirmed 语义：上报到位但复查仍未通过即停，不重试轰炸，只接受人工 `study resume`（D7）。
8. orphan 检测：启动与 resume 前扫 `state=running` 且无活进程的行，置回 `queued`。

### 验收命令与期望输出

```bash
cargo run -q --bin xxt -- study plan --course <course> --json \
  | jq -r '.jobs[] | [.kind, .state] | @tsv' | sort | uniq -c
cargo test -p xxt-engine 2>&1 | tail -1
```
```text
      3 queued	document
     11 queued	video
      2 skipped	video
test result: ok. 36 passed; 0 failed; 0 ignored
```
`kind` 只能取 `video`/`audio`/`document`/`read`/`quiz`，`state` 只能取 8 态之一；计数随课程变化，取值必须合法。36 个测试覆盖 8 态 10 条合法转移与非法边全矩阵、池调度（delayed 满载不自旋、captcha/window 暂停分支）、orphan 认领复位（D7）。

```bash
cargo test -p xxt --test gate_clock 2>&1 | tail -1
```
```text
test result: ok. 4 passed; 0 failed; 0 ignored
```
四条断言各一条测试（固定 seed + 假时钟，不得有概率性失败）：100 次 Page 请求的相邻间隔 ≥ 540ms 且总窗口 ∈ [83, 95] 秒；注入一次 9010 后只有 `endpoint:visit/stucoursemiddle` 出现 `backoff_until`，`class:List` 的 `next_at` 不变；连续命中三次后探测间隔翻到 240 秒；24 小时无命中后 `strikes` 归零（architecture.md §12.2）。

```bash
cargo run -q --bin xxt -- study start --course <course> --concurrency 2 &
sleep 120
cargo run -q --bin xxt -- study status --json \
  | jq -r '(.jobs | map(select(.state=="running")) | length), (.jobs[] | select(.state=="running") | "\(.jobid) \(.checkpoint_secs)")'
PID=$(pgrep -f "xxt study start" | head -1); kill -9 "$PID"
cargo run -q --bin xxt -- study resume
cargo run -q --bin xxt -- study status --json | jq -r '.jobs[] | select(.state=="running") | [.jobid, .checkpoint_secs] | @tsv'
```
```text
2
3394078 58
3394079 34
3394078	58
```
第一段 concurrent running 数等于 `--concurrency`（不超过 4），`checkpoint_secs` 必须 ≥ 30（D9 上报间隔下限）。kill -9 后 resume，同一 jobid 的 `checkpoint_secs` 不小于 kill 前值且 `attempts` 不增加。Windows 把 `kill -9 "$PID"` 换成 `taskkill //F //PID $PID`。

```bash
cargo run -q --bin xxt -- study pause --reason manual
cargo run -q --bin xxt -- study status --json | jq -r '[.jobs[].state] | unique | join(",")'
cargo run -q --bin xxt -- study start --course <course> --replay fixtures/captcha_9010; echo "exit=$?"
cargo run -q --bin xxt -- study watch --course <course> --json | head -3
```
```text
paused
{"schema_version":"xxt.job-status/v1","event":null,"jobid":null,"play_time":null,"duration":null,"is_passed":null,"daemon":null,"jobs":[{"jobid":"3394078","kind":"video","state":"paused","paused_reason":"manual","checkpoint_secs":58,"attempts":0,"course_id":"23456789"}]}
exit=8
{"schema_version":"xxt.job-status/v1","event":"progress","jobid":"3394078","play_time":58,"duration":750,"is_passed":false,"daemon":null,"jobs":[]}
{"schema_version":"xxt.job-status/v1","event":"progress","jobid":"3394078","play_time":116,"duration":750,"is_passed":false,"daemon":null,"jobs":[]}
{"schema_version":"xxt.job-status/v1","event":"passed","jobid":"3394078","play_time":750,"duration":750,"is_passed":true,"daemon":null,"jobs":[]}
```
`--reason` 只收 `captcha`/`manual`/`window` 三值（`risk` 已撤销，风控不再产生全局暂停），落 `jobs.paused_reason`（D3 表 2）。事件枚举与字段表在架构 §4.5：`progress`、`passed`、`captcha`、`backoff`、`paused`、`error` 六个，`backoff` 只描述端点退避，不带暂停语义。`jobid` 是字符串（DDL 里是 TEXT），每一行都是完整的 `xxt.job-status/v1` 对象。

### 依赖与解锁

- 依赖 M1 的五个结论与 M2 的 chapters 解析；quiz 依赖 M3 的 answer-set 校验与 `study answer`（D5、D62），四类先行开发，M4 过线以五类全绿为准。
- 解锁 M5（`study answer` 的暂停恢复语义进 schema 测试）、M6（xxtd 拉起 study start）。
- 阻塞判据：kill -9 恢复不成立，M4 不算过，M6 不许开工。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| isPassed 迟迟不翻真 | 状态停在 `Unconfirmed` | 保留人工 `study resume`，不自动重试（D7） |
| checkpoint 与服务端 PlayTime 漂移 | 恢复后进度回退 | 以服务端为准重算起点，checkpoint 只做显示与加速 |
| kill -9 留下 running 行 | status 出现无进程对应的 running | orphan 检测置回 queued，否则 daemon 崩一次全卡死 |
| 并发 4 触发风控 | 同时段多次 Backoff | 默认并发降到 1，D9 追加修订后按新值跑 |

## 7. M5 契约硬化

十一份 schema 全部落到 `schemas/` 与 `src/contract` 两处并带拒收测试，asset 物化与 temp clean 可用，验证码交接跑通，命令面不再有例外形状。

### 交付物

1. 十一份 schema 全量：M3 交七份，M5 补 `xxt.captcha-challenge/v1`、`xxt.captcha-answer/v1`、`xxt.captcha-result/v1`、`xxt.job-status/v1`；`schemas/` 的 JSON Schema 与 `src/contract` 的字段表各一份，一致性由一条测试断言（D53）。
2. 拒收矩阵补齐：`tests/schema_reject.rs` 覆盖架构 §4.3 的 15 条规则，每条一个用例，一律退出码 2。
3. `homework files` 与 `exam files` 全链路：部分失败仍出完整 manifest，退出码 7；`stats` 四计数（`requested`、`materialized`、`failed`、`bytes`）进测试。
4. `xxt temp clean --older-than 7d --json`：按 mtime 删 `%TEMP%\xxt\` 下的过期子目录，输出删除数与字节数，不动 artifacts（D56）。
5. 验证码交接：`xxt captcha image --json` 出 challenge 并物化图片，`xxt captcha answer --input captcha-answer.json --json` 校验后返回 `verified`；读请求由调用方重试，写请求不重放，输出 `xxt.captcha-result/v1`（D63）。图片不随命令删除，留到 `temp clean`。
6. 命令面一致性：所有 `--json` 命令的 stdout 只有 schema 对象，诊断与进度全走 stderr；每个非零退出路径都有一个 `xxt.error/v1` 对象（D54）。
7. 退出码按 D55 收口：`src/cli/exit.rs` 十二值，`tests/exit_codes.rs` 同步重写。
8. 删除项收口：`src/ai`、`src/tui`、`src/answerer` 三个模块、对应命令与 `ui_state`、`answer_cache` 两张表从代码里移除，文档侧只剩废止记录。

### 验收命令与期望输出

```bash
cargo test -p xxt --test schema_reject 2>&1 | tail -1
cargo test -p xxt --test contract_roundtrip 2>&1 | tail -1
cargo test -p xxt --test exit_codes 2>&1 | tail -1
cargo test -p xxt --test asset_temp 2>&1 | tail -1
```
```text
test result: ok. 15 passed; 0 failed; 0 ignored
test result: ok. 11 passed; 0 failed; 0 ignored
test result: ok. 12 passed; 0 failed; 0 ignored
test result: ok. 4 passed; 0 failed; 0 ignored
```
15 条拒收对架构 §4.3 的 15 行一一对应，少一条不算过；十一份 schema 各一次往返；12 个退出码各一条；asset_temp 覆盖寻址、权限、hash 复验、gc。

```bash
# 需真账号（只读）：从作业页或刷课暂停点取一张挑战图
target/debug/xxt captcha image --course <course> --json | jq -r '.challenge_id, .image.path, .reason'
```
```text
a3f91c2e
%TEMP%\xxt\captcha\a3f91c2e.png
antispider
```
`reason` 取 `antispider`、`9010`、`work_validate` 三者之一。图片在命令返回后仍可读，直到 `xxt temp clean`、OS 清 Temp，或同一 `challenge_id` 被覆盖；删了它 Agent 就没有可读的挑战图（D56、D63）。`image.path` 是绝对路径且在 Temp 根下。

```bash
target/debug/xxt captcha answer --input captcha-answer.json --json; echo "exit=$?"
```
```text
{"schema_version":"xxt.captcha-result/v1","challenge_id":"a3f91c2e","endpoint":"visit/stucoursemiddle","verified":true,"notes":["读请求请重试"],"hint":null}
exit=0
```
`notes` 写下一步该做什么：读请求可重试；写请求一律不自动重放，要重新 `homework submit` / `exam submit` 生成新的写计划；已发出且结果未知的写仍按 WriteUncertain 落表（D63）。

```bash
$XNEW homework questions <course> 1 --json 2>/dev/null | jq -e '.schema_version=="xxt.question-set/v1"' >/dev/null && echo Q-OK
$XNEW homework files <course> 1 --json 2>/dev/null | jq -e '.schema_version=="xxt.asset-manifest/v1"' >/dev/null && echo A-OK
$XNEW temp clean --older-than 7d --json | jq -r '.action, .data.removed, .data.bytes'
```
```text
Q-OK
A-OK
temp.clean
3
1048576
```
每个命令的 stdout 单独用 `jq` 就能解析，证明诊断没有混进 stdout。错误路径同样成立：

```bash
$XNEW homework submit <course> 1 --input /nonexistent.json --json 2>/dev/null | jq -r '.schema_version, .error.type'
```
```text
xxt.error/v1
InputInvalid
```
错误对象出现在 stdout，退出码 2；调用方不许读 stderr 文本分支（D54）。

### 依赖与解锁

- 依赖 M3 与 M4：schema 由 M3 起草，验证码交接与 `study answer` 的暂停语义要引擎状态机在位（D62、D63）。
- 解锁 M6（`--json` 形状稳定是 daemon 消费的前提）、M7（考试侧复用同一批 schema）。
- 阻塞判据：15 条拒收任一条未实现，M5 不算过；`schemas/` 与 `src/contract` 两份字段表不一致，M5 不算过。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| v1 期间必须加字段 | 外部 Agent 已按 v1 实现 | 新增字段进 v1（`additionalProperties:false` 只拒未知字段，不拒已知项），改语义开 v2 并存一个里程碑（D53） |
| 拒收规则挡住合法输入 | 真实作业触发 `InputInvalid` | 先查 schema 是否漏字段，补字段不改规则；要改规则就写新决策 |
| gc 误删在用的 asset | 大作业重跑时文件已消失 | 只删 mtime 超期且不被 `jobs` 引用的子目录，报错不回滚 |
| 验证码交接在 CI 跑不了 | 没有挑战图 fixture | 用 fixture 回放 challenge，verify 打本地 stub 端点 |
| 命令面清理打断老脚本 | `xxt ai` 调用失败 | 删除前一个版本在 stderr 打弃用提示，命令语义不变 |

## 8. M6 daemon xxtd

时间窗内自动消化队列，跨进程可暂停，`study status --json` 能看到进度。

### 交付物

1. 启动参数：`--window 02:00-07:00 --accounts 1`，无配置文件；消化顺序 jobs.created_at 先进先出（D11 修订）。
2. control 表轮询 5s：`pause`、`resume`、`stop` 三条命令，`consumed_at` 标记已消费（D3 表 5）。
3. 单实例文件锁 `state/xxtd.lock`（锁文件写 pid/window/accounts，`study status --json` 从锁文件读 daemon 元数据，无 IPC，D11）；与 CLI 共库走 WAL，`busy_timeout` 5s。
4. 时间窗外挂起、窗口内自动续跑；错过的窗口不补跑历史。
5. tracing 滚动日志，含每次状态转移（`jobid`、`from`、`to`、`reason`）。
6. daemon 元数据只经锁文件暴露：`study status --json` 的 `daemon` 字段是读到 pid 与窗口的唯一入口，没有 IPC，也没有只读 attach 入口（D11、D66）。

### 验收命令与期望输出

```bash
target/debug/xxtd.exe --window 02:00-07:00 --accounts 1 &
sleep 3
target/debug/xxt study status --json | jq -r '.daemon.alive, .daemon.pid, .daemon.window'
target/debug/xxtd.exe >/dev/null 2>&1; echo "exit=$?"
```
```text
true
4242
02:00-07:00
another xxtd holds the lock (pid 4242)
exit=1
```
`daemon` 字段读单实例锁文件 `state/xxtd.lock`（内容 pid/window/accounts，xxtd 启动时写入，进程退出删除）；无 IPC，不探 daemon 内存态（D11）。

```bash
target/debug/xxt study pause --reason manual; sleep 6
target/debug/xxt study status --json | jq -r '[.jobs[].state] | unique | join(",")'
target/debug/xxt study resume; sleep 6
target/debug/xxt study status --json | jq -r '.jobs | map(select(.state=="running")) | length'
target/debug/xxtd.exe --window 23:00-01:00 --dry-window 23:30; echo "exit=$?"
```
```text
paused
1
in-window
exit=0
```
轮询 5s，6s 后必须生效；`--accounts 1` 下同时 running 的 job 数为 1；`--dry-window` 只判定并打印窗口归属，用于验证 23:30 落在 23:00-01:00 内。

```bash
target/debug/xxt.exe study status --json \
  | jq -r '.daemon.pid, .daemon.window, .daemon.queued, (.jobs | map(select(.state=="running")) | length)'
```
```text
4242
02:00-07:00
14
1
```
四个数必须与 xxtd 启动参数和队列实况一致；xxtd 不在时 `daemon.alive` 为假，命令仍以 0 退出，调度信息缺失不算错误。

### 依赖与解锁

- 依赖 M4 与 M5：技术上只需 M4，M5 提供稳定的 `--json` 形状作为验收手段。
- 解锁 M7（顺序）。
- 结束条件：daemon 连续跑过一个完整窗口不崩，窗口外 `stop` 能在 5s 内退出。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| 跨午夜窗口解析错 | 23:00-01:00 判成窗口外 | 窗口边界单测必须覆盖，不过不发 M6 |
| SQLite busy 冲突 | 日志出现 `database is locked` | busy_timeout 5s 加 3 次重试，仍失败退出码 1 |
| 机器休眠错过窗口 | 次日日志无窗口记录 | 下次启动按当前时钟重算，不补历史窗口 |
| 9010 期间队列空转 | 窗口内队列不前进 | 只退避命中端点，其他任务点照跑；不看账号级暂停（D47） |
| Windows 文件锁语义不同 | 第二个实例正常启动 | 改用命名互斥体语义，拒绝重复启动 |

## 9. M7 考试 assist 与契约复用

考试读侧复用作业的三份 schema，assist 的浏览器驱动仍走 optional feature。提交映射没有证据，标未验证。

### 交付物

1. 命令 3 条：`exam questions`、`exam files`、`exam submit`（`exam list` 已在 M2 交付，`exam assist` 见下）。契约形状与作业同形，`target.kind=exam`，`exam_id` 有值、`work_id` 为 null（D64）。
2. 端点字面量 `exam-ans/exam/test/examcode/examlist`（xuexitong_mcp/client.py:51，`URL_EXAMLIST`）与 preview 整卷导出入注册表。
3. 题型编码：客观题沿用 key/label 同一套；组合题子题字段名 `answer{qid}{uuid}` 进编码表，标未验证（exam.py:202-248）。
4. `exam assist`：chromiumoxide 作为 optional feature（D19），默认构建不带浏览器栈。
5. 客观题点选：`span.addChoice[class*="{qid}"][data="{letter}"]` 逐题点击（exam.py:214-235 语义）。
6. 滑块与交卷人工确认：进程内打印提示并等待人工，期间不注入任何提交动作（D14）。
7. `--dry` 演练：只导航 preview 页并导出题目，不点选项。
8. `--browser-url` 接管人工已开的调试端口，chromiumoxide 启动失败时的兜底。
9. `exam submit --yes` 的提交映射草案：字段名、题目定位顺序、close 报文形状写进架构 §8.1，标注未验证，不承诺可用。

### 验收命令与期望输出

```bash
cargo tree -e normal 2>/dev/null | grep -c chromiumoxide || echo NO-CHROMIUM
cargo build --features exam-assist 2>&1 | tail -1
```
```text
0
NO-CHROMIUM
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3m 12s
```
默认构建不含浏览器栈（`grep -c` 返回 0 时退出码非零，由 `|| echo` 给判据）。

```bash
# 需真账号+低风险课程：只读契约，不发写
target/debug/xxt exam questions <course> 1 --json \
  | jq -e '.schema_version=="xxt.question-set/v1" and .target.kind=="exam" and (.questions|length)>0' && echo EXAM-QSET-OK
target/debug/xxt exam questions <course> 99 --json; echo "exit=$?"
```
```text
EXAM-QSET-OK
{"schema_version":"xxt.error/v1","ok":false,"error":{"type":"AmbiguousTarget","code":6,"message":"序号 99 超出本学期考试列表"}}
exit=6
```
`target.kind` 必须是 `exam`；查不到考试走 6，不走 2，因为参数本身合法而目标解析不出唯一项。

```bash
cargo test -p xxt --test exam_contract 2>&1 | tail -1
```
```text
test result: ok. 3 passed; 0 failed; 0 ignored
```
三条：`target.kind=exam` 的往返、组合题 children 的编码表、提交映射草案的字段名与 close 顺序。第三条只测形状不测提交，提交没有证据。

```bash
# 需真账号+低风险：只做 dry，导航 preview 页，不点选项、不交卷
target/debug/xxt exam submit <course> 1 --input answers.json --dry-run --json | jq -r '.questions | length'
target/debug/xxt exam assist <course> 1 --json | jq -r '.data.mode, (.data.questions | length)'
```
```text
40
dry
40
```
两处题量必须相等，否则导出与 assist 的页面解析不一致，按 ParseDrift 处理。人工确认 3 项：浏览器由本进程拉起（不是用户已开的窗口）、点击后页面勾选态变化、交卷按钮未被自动点击。

### 依赖与解锁

- 依赖 M6（顺序）。技术上只需 M0 的 cookie 注入与 M3 至 M5 的契约层。
- 解锁 M8（顺序）。没有功能解锁关系。
- 阻塞判据：`exam questions` 的 `target.kind` 与题量对不上，或默认构建带进 chromiumoxide，M7 不算过。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| chromiumoxide 与本机 Chrome 不兼容 | connect 超时 | 用 `--browser-url` 接管人工开的 9222 端口 |
| 考试页 DOM 与旧采集版不同 | 选择器命中 0 个 | 只导航不点选，打印待人工题号，停手交人（D14） |
| 误触交卷 | 页面出现交卷确认 | 进程不持有交卷选择器，人工确认是唯一路径 |
| 组合题字段名与页面不一致 | 提交后子题为空 | 标未验证，先在页面人工核两题再放开；不猜映射（D64） |
| 有人把 assist 当自动交卷 | 需求写成「到点自动交」 | 拒绝：交卷留在人手上，见架构 §14.3 的非目标 |
| 学校明令禁止 | 监考规则写明 | assist 只在本机跑，不注入、不自动交卷，是否使用由账号主人判断 |

## 10. M8 AI 实践取证

M8 只回答一件事：平台侧的 AI 实践任务类型有没有可用的协议面。xxt 侧不产出任何 AI 命令（D52、D66）。分支由抓包结论决定，不预设：证据足够就交结论加最小只读表项；证据不足就交「不可行」与复查条件，命令不存在。

### 交付物

1. 抓包记录：ego-browser 打开普通 work 流程与 AI 实践页，对比请求差异（D15）。
2. `docs/design/ai-practice.md` 四节：端点表、抓包对比、结论、复查条件。
3. 结论条目：在 decisions.md 追加 D67，写明试过的路径、证据、复查触发条件；验收锚点只认这条。
4. 可行分支（抓包拿到端点与参数才做）：注册表 1 个表项 + fixture 2 个 + 只读命令 `xxt aipractice list`/`show`，不含答题与提交。
5. 标注三处：本文 §0 表格该行、§11 清单该行、`ai-practice.md` 标题行。
6. 明确不做：转写、抽帧、扫描 OCR、附件文本抽取全部移出交付面，`xxt ai` 命令不存在（D52）。

### 验收命令与期望输出

```bash
grep -c "^## " docs/design/ai-practice.md
ls docs/design/ai-practice/ 2>/dev/null | wc -l
[ "$(grep -c "协议未发现" docs/design/roadmap-prd.md)" -ge 4 ] && echo ROADMAP-MARKED
grep -q "协议未发现" docs/design/ai-practice.md && echo AIPRACTICE-MARKED
```
```text
4
3
ROADMAP-MARKED
AIPRACTICE-MARKED
```
四节标题必须齐；目录下至少 1 份 HAR、1 张页面截图、1 份请求对照表；roadmap 与结论文档都保留「协议未发现」标注，发现协议后先改本 PRD 与 decisions.md 再实现。

```bash
grep -A5 "^## D67" docs/design/decisions.md | grep -c "复查条件"
```
```text
1
```
两个分支都必须有这条。没有复查条件的结论不算结论，下次修订会重做一遍。

```bash
# 两个分支都必须有：命令面既没有 ai 前缀，也没有 ui 入口（D52）
target/debug/xxt --help 2>&1 | grep -cE "^  (ai|ui) " || echo NO-AI-CMD
```
```text
0
NO-AI-CMD
```
可行分支额外有 `aipractice list`/`show`，只读；不可行分支连它也没有。任何分支下都不存在 `xxt ai ask` 之类的答题入口。

```bash
# 可行分支才有：注册表表项与命令
cargo run -q --bin xxt -- aipractice list --json | jq -r '.[0] | keys | join(",")'
```
```text
id,title,courseId,status
```
键集未验证，只在可行分支成立，键名以抓包实际字段为准，实现时同步 §11 该行状态。

### 依赖与解锁

- 依赖 M7（顺序）。技术上只需一个能发带 cookie 请求的客户端，M0 已具备。
- 解锁：无。M8 是 v1 最后一个里程碑，结束后进 v1.0 发布 checklist。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| AI 实践与普通作业同端点 | 抓包显示同一 `addStudentWorkNewWeb` | 结论「已由 M3 覆盖」，M8 缩为文档半天 |
| 需要第三方 AI 服务代答 | 平台请求体含外部服务域名 | 不做，结论写不可行；xxt 不代答，也不转发账号凭据 |
| 页面拒绝对 ego-browser 渲染 | 抓包拿不到内容 | 结论写不可行，复查条件为「账号具备该课程 AI 实践入口」 |
| 有人把 M8 当 AI 答题入口 | 需求写成「顺便把答案也出了」 | 指回 D52：xxt 不内置模型调用，答题在外部 Agent |
| 要求给出实现日期 | 需求方催排期 | 拒绝：协议未发现之前不给日期（D15） |

## 11. 未验证清单汇总

| 项 | 状态 | 处置 | 所在里程碑 |
|---|---|---|---|
| isdrag 取值（3/4 与 0 两说） | 生态两仓库矛盾（草案 §11） | 探针实测，结论写 D23 | M1 |
| multimedia/log 路径前缀 | 新旧两形态并存（草案 §6.2） | 注册表两项加探针实测，败者删除 | M1 |
| enc 计算式是否仍有效 | 两仓库同式，本地未实测 | 4 个向量测试加真账号一跳 | M1 |
| PlayTime 起点恢复 | hyskr 语义，未实测（草案 §2） | `--resume-check` 比对服务端与本地 | M1 |
| cards 是否携带可信 isPassed | 未验证（D7；locate 现场拉过 cards 但未记录，m1-spike.md §8） | 抓 cards 响应并落 fixture；无则 Unconfirmed 留人工 resume | M1 起验，M4 收口 |
| AI 实践端点 | 零证据（scout 功能矩阵、草案 §2） | ego-browser 抓包发现 | M8 |
| 考试交卷端点 | 公开生态无（草案 §2） | 人工交卷，不做 HTTP 化 | M7 |
| 考试提交字段名与定位顺序 | 参考实现只在浏览器内点击，无 POST 证据（exam.py:202-248） | M7 只出草案，人工在页面核两题后再放开 | M7 |
| 封号率与检测命中率 | 无公开数据（草案 §7） | pacing 取保守默认，首月观察后修 | M4 |
| 9010 端点退避的 strikes 阈值 | 草案自定 3 次，无出处 | 取 3（第三次后探测间隔 240 秒），实测后修订 D47 | M4 |
| H1：9010 的计数维度是会话还是 IP | 两种可能都有旁证；六类预算是本地初值（架构 §12.2） | 同 IP 换账号打 20 次，看 strikes 是否跨账号累加；结论回填 D47 | M4 |
| H2：Page 900ms / Media 2100ms 是否为安全下界 | 自定值，无实测（Media 取自旧实现 4s 的一半，`session.py:50-58`） | 6 类各取 1/2/4/8 倍间隔打 20 次，比 strikes 命中率；结果改架构 §12.2 的表 | M4 |
| Rust Windows 单文件 crt-static 参数 | 官方文档页未取到（草案 §11） | M0 末定，M4 收尾补六目标 | M0 |
| 六目标交叉编译矩阵 | 未验证 | GitHub Actions 矩阵，M4 收尾 | M4 |
| Gitee 生态 | API 返回空（D21） | 缺口记录，不阻塞 | 无 |
| 旧 xxt 上游源码 | 本机只有 site-packages（scout 未验证项） | 只做行为 parity，不做源码对照 | M2、M3 |
| 旧 xxt 与 xxsubmit 是否共用 config.json | 未实测（scout 未验证项） | 新实现统一 profiles，不依赖该结论 | M0 |
| notice 完整键集 | live 五键已对（2026-12-07）；深度字段靠手工 fixture | 9010 端点退避结束后采真页面替换 | M2 |
| progress 与 chapters 键集 | progress live 撞 9010 未比成，chapters 未跑 | 端点退避结束后复跑 §4 验收 | M2 |
| 读侧 8 个手工 fixture | 非采集页，形状按旧实现构造（M2 实施自述） | 真页面采集后替换并重录快照 | M2 |
| homework list / exam list / chapters / materials / download live parity | 9010 前未跑（记录见 acceptance/20261207-M2.md） | 端点退避结束后按 §4 验收命令补齐 | M2 |
| isdrag 最终取值 | 7 次请求全打 isdrag=3+mooc-ans（D27） | 下一窗口按 m1-spike.md §8 顺序补跳 | M4 |
| 账号级读节流实现（D30） | 已裁定未实现 | M3 写侧动工前在 session 层实现 | M3 |
| 课表 JSON 跨周行为 | 不带参数只回当前周（client.py:611-628） | fixture 覆盖第 1 周与第 20 周 | M2 |
| ics 时区 | 未验证 | 固定 `TZID=Asia/Shanghai`，写进 fixture | M2 |
| 云盘 encstr 语义 | 首页正则抠取，非 URL 签名（scout 开头纠正） | 只读复用，不重算 | M2 |
| 直播任务点 saveTimePc | 有源码证据未验证（D16） | backlog，不进 v1 | 无 |
| AI 可行分支的字段名 | 未验证（依赖抓包） | 抓包后回填 §10 命令期望 | M8 |
| cxfont 反混淆协议出处 | M0 review 发现：本仓与 site-packages 均无 font-cxsecret 代码（`find -iname '*font*'` 零命中） | M2 落 cxfont.rs 前自备 ttf+乱码样本，出处回填本表 | M2 |
| 空课程列表页形态 | M0 review 发现：无 fixture，parse_courses 对 anchor==0 返回空 vec，与 ParseDrift 承诺有缝 | 补「暂无课程」页 fixture 后再收口 ParseDrift | M2 |

## 12. 验收方法学

### 12.1 运行环境

```bash
jq --version
XOLD=xxt
XNEW=target/debug/xxt; [ -x "$XNEW.exe" ] && XNEW="$XNEW.exe"
keyset() { jq -S 'if type=="object" and ((.data.items|type)=="array") then (.data.items|map(keys)|add|unique) elif type=="array" then (map(keys)|add|unique) else keys end'; }
parity() { diff <("$XOLD" $1 --json | keyset) <("$XNEW" $2 --json | keyset); }
```
```text
jq-1.7.1
```
`XOLD` 是 pip 包 `xuexitong-cli 2.0.0` 的 console script（entry_points 为 `xxt = xuexitong_mcp.cli:main`）；`XNEW` 是 cargo 产物。M0 到 M3 期间新产物不进 PATH，避免与旧 `xxt` 撞名。

### 12.2 parity 的定义

- 成立 = 键集 diff 为空。值不比对：课程数、截止时间、uid 都随账号变化。命令名两侧不同（D67）：`parity` 第一个参数是旧名，第二个是新名，比的是 JSON 键集。新面把列表包进 `xxt.operation-result/v1` 的 `data.items`（D53），`keyset` 取元素键集，两种外形都能比。
- 归一化三条：时间统一 `YYYY-MM-DD HH:MM`（旧 `_jdt`，cli.py:200-203）；null 保留键不删；数组取所有元素键的并集。
- 允许的例外三处：`account status`（旧名 `status`）以旧 `xxt` 形状为基准，`--probe` 追加 `login_ok` 与 `name`；`homework list` 与 `exam list` 用子集判定（旧键集必须是新键集的子集，因为旧面是 flag 形态）；`homework submit --dry-run` 不比键集，按 M3 第 7 条的语义映射核对（D61 修订）。
- 新增键允许，但要在 decisions.md 追加条目说明理由；删除键或改名一律算失败。

```bash
parity courses "course list" && echo PARITY-OK
for p in "progress:course progress" "notice:notice list" "pan:cloud-drive list"; do
  parity "${p%%:*}" "${p##*:}" >/dev/null && echo "${p%%:*} OK" || echo "${p%%:*} DIFF"
done
```
```text
PARITY-OK
courses OK
progress OK
notice OK
pan OK
```

### 12.3 真账号测试纪律

1. dry-run 先行：写命令先 `--dry-run --json`，人工核对 `target`、`questions[].planned`、`uploads` 三项。
2. 低风险单课：只用一门可重交或已过期可重做的课，单账号，不并行两个账号。
3. 一次一个变量：spike 每次只换 isdrag 或 prefix 一个维度，同时换则结论不可归因。
4. 观察 24h：真提交后 24 小时内跑一次 `homework info`，确认得分与状态未被改判。
5. 出错即停：命中 9010 当天停跑；验证码当场走 `captcha image` 与 `captcha answer` 交接，不靠等冷却，写请求不重放；同一端点再次命中就把探测间隔翻倍（D47、D63）。
6. 留档：每次真账号验收写 `docs/design/acceptance/YYYYMMDD-Mx.md`，含命令、响应摘要、结论、是否触发风控。
7. 不进 CI：真账号命令一律人工执行，CI 只跑回放与单测。

### 12.4 退出码

| 码 | 语义 | 触发 | 前端处置 |
|---|---|---|---|
| 0 | 成功 | 请求完成且状态确定；dry-run 也算 0 | 打印结果 |
| 1 | 传输或内部错误 | Transport 重试耗尽、未预期的内部状态 | 报错，读请求可再试 |
| 2 | 用法错误或输入校验失败 | 参数不合法、answer-set 或 artifact 校验失败、未知 `schema_version` | 打印 `xxt.error/v1` 到 stdout，人读说明到 stderr |
| 3 | 未登录或登录态失效 | Auth，重登一次仍失败 | 提示 `xxt login` |
| 4 | 协议漂移或解析失败 | ParseDrift | 打印端点 id 与差异字段 |
| 5 | 写结果不确定 | WriteUncertain，或回读状态为 `unknown` | 写 pending，不重放，提示 `xxt task resume` |
| 6 | 目标歧义 | 课程名或序号命中多条，考试 id 解析不出唯一项 | 打印候选 |
| 7 | 部分结果 | asset 部分失败，或部分题 `unsupported` | stderr 清单，stdout 仍是完整对象 |
| 8 | 平台侧挑战 | 验证码或滑块 | 走 `xxt captcha image` 与 `xxt captcha answer` |
| 9 | 等外部答案 | 刷课命中 quiz 且无预载答案 | 拿 question-set 生成答案，再 `study answer` |
| 10 | 风控退避未到期 | 9010 命中且 `backoff_until` 未到 | 等到点或换端点，不重试 |
| 130 | 中断 | SIGINT / Ctrl+C | checkpoint 落盘退出 |

来源 D55，权威表在 architecture.md §11 与 decisions.md D55。这套码值 supersede 代码当前实现（`src/cli/exit.rs:12-37` 的 0/1/2 Auth/3 Captcha/4 Risk/5 Unconfirmed/130）与 D40、D50：Auth 从 2 挪到 3，Captcha 从 3 挪到 8，新增 2、6、7、9、10。旧实现只有 0/1/2/3/130 五个值。9 单独成码是因为它要求调用方做事，5 与 10 要求人或时间；混在一起，Agent 会对着一个等答案的 job 反复重试。

### 12.5 合并门槛

- 每个里程碑合并前：`cargo test --workspace` 全绿、`cargo clippy --workspace -- -D warnings` 零警告、`cargo deny check` 通过。
- 每个里程碑一个 PR，描述第一节贴本里程碑验收命令的实际运行记录。
- 真账号记录不进仓库，只留在 `docs/design/acceptance/` 本地文件，路径与结论摘要进 PR。

### 12.6 里程碑完成判据

- 该节所有命令有实际运行记录，期望输出逐字段对上；对不上的要么修代码，要么在 §11 登记并给出回退理由。
- 「需真账号」项允许延后到下一个里程碑开始前补，不得跨两个里程碑。
- 判据未满足时，该里程碑的依赖方不得开工。

## 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-07 | 初稿：按 D20 排定 M0 到 M8，验收命令与未验证清单成文 |
| 2026-12-08 | 修订 R4：命令面改全词资源前缀形态（D67），`hw`→`homework`、`brush`→`study`、`hw assets`→`homework files`、`hw answer`→`homework submit`、`auth challenge`/`auth verify`→`captcha image`/`captcha answer`、`tmp gc`→`temp clean`；schema 清单定到十一份（补 `captcha-result`、`job-status`、`operation-result`）；write-preview 键集以架构 §8.5 为唯一权威，旧九键不承诺兼容；captcha 图片不随命令删除；M3 补命令迁移与 alias 退役节奏，M3 交七份 schema |
| 2026-12-08 | 修订 R3：xxt 改为协议适配层（D52），schema 成为一等交付物（D53），stdout/stderr 契约（D54），退出码重定（D55），临时文件与 asset 物化（D56），三份契约字段级（D57-D59），上传与两段式（D60、D61），刷课改外部答案注入（D62），验证码交接（D63），考试复用契约（D64），存储七表与模块（D65），AI 实践只取证（D66）；M3 改为作业 Agent 契约与写侧，M5 由 TUI 改为契约硬化，M8 缩为取证；TUI、ZError、内置 ASR/OCR、内置模型 API 的承诺全部废止 |
| 2026-12-08 | 修订 R2：AI/ZError 接入（D42-D45）、草稿与两段式（D46）、风控改五步与端点退避（D47、D49）、退出码 8 改义（D50）、写集与命令面补 AI（D51）；M3、M4、M7、M8 交付物与验收补 AI；M5 由三屏改单屏三列（D39）并加 `a` 键；§12.4 退出码表按 D40、D50 重写 |
| 2026-12-21 | 实现后变更（历史记录，最新状态见下一行）：29 条 Agent 命令 + 隐藏 `__worker`；9 张表（schema v2 增 `checkin_locations`）与 33 个错误码；Document / Reading 完成上报并严格确认响应；quiz 类型 19 组合题与 `CompositeAnswer`；Agent 音频 `audio_mode = "transcribe"`，可选外部 `http` / `command` 转写，`native` 拒绝；新增 `checkin.list` / `checkin.answer` / `checkin.location`，仅点击与定位签到，手机专属类型返回 `PhoneOnly`；当前测试 494 passed（另 1 ignored 性能基线）。历史 R3 原文保留，现行事实见 [architecture.md](architecture.md) 与 [implementation-status.md](implementation-status.md) |
| 2026-12-22 | 文档同步：当前 30 条 Agent 命令（新增 `homework.result` 只读批阅结果，`xxt.homework-result/v1`）、`xxt mcp` stdio 服务端（30 个 `xxt_<id>` 工具）、通用 antispider / 9010 图形挑战、旧 quiz checkpoint 题干迁移 CAS、worker 租约重新观察；测试 35 个目标合计 721 passed / 0 failed / 1 ignored（另 2 个 doc-test 套件，共 37 个 `test result` 行）。以上为现行状态补充，R3 原文保留 |
| 2026-12-22 | 本轮同步：`[study.video]` 默认回退 `fast` 1.6–2.0x、hop 30–90s、jitter 2000ms、`auto_solve=true`、`instant_probe=false`（显式 instant + instant_probe=true 才探测，失败回退 fast）；默认 `fast` 已在真实账号 99 秒、339 秒、552 秒视频验证通过（99s：3 次上报、约 81–103 秒、进度 1/27→2/27；339s：playing_secs=309/339、reports=5（恢复前 1 + 续跑新增 4）、card_page=2、续跑约 86–148s；552s：playing_secs=520/552、reports=6、约 ≤4 分 47 秒；后两者所在课程 11/20→13/20，剩余 7 video pending，>552s 长视频与完整 20 点课程未跑完）；答案启用 raw `0/1/2/3/4/6/19`（19 children 仅 0/1/3），其余 fail-closed；双解析器题型语义统一（隐藏 answertype 键空 / 仅空白优先返回空串并映射 RAW_ANSWER_TYPE_MISSING=-1 / unsupported，即使有 reading_answer 子题；仅键完全缺失且有 reading_answer 子题才推断 raw 19；键缺失且无子题 → ParseDrift；非空值取该值；`tests/answer_types.rs` 覆盖移除隐藏域推断 raw 19，以及空值带 reading_answer 子题时双解析器保持空串并映射 -1 / unsupported）；discovery 固定全量 7 页扫描、达 256 后继续检测新唯一卡，超过 256 返回 Conflict（details 含 knowledge_id/limit/page）、重复卡跳过、不提前结束翻页；章节仅跳过明确 Completed；quiz 确认通过 `commit_pass` 单事务原子提交 intent/checkpoint/run/run.done，失败转只读对账恢复（intent Unknown + QuizCaptcha、run 保持 Running 清租约，不置 failed；恢复写失败保持 Intent + QuizSubmit；回查确认/未通过/未知三分支，无第二次 POST），对账确认 Running 后直接继续（含 worker waiting(captcha) 同轮推进下一题）；`--detach` 实际拉起隐藏 `__worker`（仅 running 或 waiting(captcha\|rate\|window)，waiting(answer\|manual\|auth) 不拉起；真实账号已验证自动拉起、11 个 document 任务点 0/20→11/20、暂停后 worker ≤5 秒退出无遗留）；媒体 403/9010 严格恢复与租约心跳；真实只读章节验证 20 课程 535 条（Completed 188 误判 0）；测试 35 个目标 721 passed / 0 failed / 1 ignored（另 2 个 doc-test 套件，共 37 个 `test result` 行） |

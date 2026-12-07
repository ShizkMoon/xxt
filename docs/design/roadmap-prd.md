# xxt Roadmap PRD

- 日期：2026-12-07。状态：定稿。M1 spike 结论产出后修订 §3 与 §11，并在文末变更记录追加一行。
- 上游：docs/design/decisions.md（下称 D0..D22，权威）；docs/input/REDESIGN-v1.md（下称草案）；scout 全量勘察（路径见草案 §12）。
- 冲突裁定顺序：decisions.md 高于本文，本文高于草案。
- 本文只回答三件事：先做哪个、做完怎么验、验不过退到哪。架构取舍归 architecture.md，理由归 decisions.md。

## 0. 里程碑总览

| 里程碑 | 交付物一句话 | 依赖里程碑 |
|---|---|---|
| M0 | workspace 3 package 编译通过，登录与 5 条命令可用，FakeTransport 与 fixture 框架就位 | 无 |
| M1 | 刷课协议五个未知项各有实测结论，引擎默认值与 `brush probe` 探针定稿 | M0 |
| M2 | 读侧 15 条命令全量可用，`--json` 与旧 `xxt` 键集 diff 为空 | M0（与 M3 并行） |
| M3 | 写侧全量可用，dry-run 键集与旧 `xxsubmit` diff 为空，一次低风险真提交往返 | M0（与 M2 并行） |
| M4 | 引擎 v1：五类任务点（quiz 并入另需 M3）、8 态状态机、checkpoint，kill -9 后从 checkpoint 恢复 | M1、M2 |
| M5 | TUI 三屏可用，3 个 snapshot 测试绿，Windows Terminal 与 conhost 各跑一遍 | M4 |
| M6 | xxtd 时间窗内消化队列，control 表可暂停，TUI 只读 attach 可见进度 | M5 |
| M7 | 考试 assist 走 optional feature，一次真实考试或 preview 页 dry 演练 | M6（顺序依赖） |
| M8 | AI 实践协议笔记或「不可行」结论，全程标注协议未发现 | M7（顺序依赖） |

依赖分两种：技术依赖（没有对方就没有接口）与顺序依赖（按 D20 排期）。M7 与 M8 是顺序依赖：assist 只需 M0 的 cookie 注入，AI 实践只需一个能发带 cookie 请求的客户端。

## 1. 排序原则

**最难未知先行。** 两个生态矛盾直接决定引擎代码形状：isdrag 取 3/4（Samueli924/chaoxing）还是 0（hyskr/chaoxing-go），multimedia/log 带不带 `mooc-ans/` 前缀（草案 §6.2「配置化项」）。按草案 §9 原排期把 spike 放在引擎同里程碑，代价是前两个里程碑写下的注册表、默认值、pacing 常量都要在引擎中途返工。spike 只依赖 M0 的登录底座，前置不阻塞读写侧。依据 D20。

**判断与实现分开。** M1 的五个未知项在一个真账号上花 2 到 4 小时可结案，不需要代码结构，只需要一个能改参数的探针。与引擎合成一个里程碑，「结论没出来」和「代码没写完」两种阻塞会混在一起。

**AI 排最后且标注协议未发现。** 全仓库 grep `AI实践|ai_practice|aipractice` 零命中（scout「功能矩阵」），公开 15 个项目无端点（草案 §2）。给协议未发现的功能排工期等于用估算掩盖无知。M8 允许产出「不可行」结论，roadmap 里这一行长期保留标注，直到抓包有发现（D15）。

**M2 与 M3 并行。** 两者只共享 M0 的 proto 与 session：一个加读端点，一个加写端点，注册表是同一张表，冲突面在表项而不在代码结构。单人可交替推进，双人可同时开。

**M5 先于 M6。** daemon 的价值是「无人值守时还能看见在干什么」，可见性来自 TUI 只读 attach。先有 M5，M6 才有验收手段；反过来 M6 只能靠翻 tracing 日志（D20 顺序）。

**这张排序放弃了什么。** 草案 §9 的「M0 一次拿到六目标编译」：本文把交叉编译从 M0 入口挪到收尾项（M0 定 crt-static 参数，M4 收尾补矩阵），因为参数本身未验证（草案 §11），六目标 CI 会在每次提交上放大与业务无关的失败。代价是 M0 到 M4 期间只有 Windows 本机产物，跨平台回归窗口推后。编号对草案 §9 的位移只有一处实质变化：草案 M3 的「spike + v1」拆成 M1 与 M4，其余里程碑顺移一位。

```mermaid
flowchart TD
  M0["M0 骨架 + 登录 + 课程"]
  M1["M1 刷课协议 spike（真账号）"]
  subgraph P["并行轨：只依赖 M0"]
    M2["M2 读侧全量"]
    M3["M3 写侧全量"]
  end
  M4["M4 引擎 v1"]
  M5["M5 TUI"]
  M6["M6 daemon xxtd"]
  M7["M7 考试 assist"]
  M8["M8 AI 实践（协议未发现）"]
  M0 --> M1
  M0 --> M2
  M0 --> M3
  M1 --> M4
  M2 --> M4
  M3 -.->|章节测验提交| M4
  M4 --> M5
  M4 --> M6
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
4. 退出码骨架：0、1、2、3、4、5、130 七个值，一个 `ExitCode` 枚举收口（D8）。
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
8 = 6 个试点 parser fixture 测试（biz-dowork、biz-final-quiz、biz-u6-result、hw_detail、exam-look、oo-exp9，最难的六页先落地验证框架）+ 1 个 fixture 清单测试（遍历 fixtures/pages/ 断言 20 页全部登记）+ 1 个退出码映射；其余 14 页随 M2/M3/M4/M7 的 parser 落地接上；数字只许增长，M0 收尾时不得低于 8。

```bash
XOLD=xxt; XNEW=target/debug/xxt; [ -x "$XNEW.exe" ] && XNEW="$XNEW.exe"
diff <($XOLD status --json | jq -S 'keys') <($XNEW status --json | jq -S 'keys') && echo KEYSET-OK
$XNEW --replay fixtures/empty whoami --json; echo "exit=$?"
$XNEW doctor --json | jq -r '.checks[] | "\(.name)\t\(.ok)"'
```
```text
KEYSET-OK
{"ok":false,"error":{"type":"Auth","message":"未登录"}}
exit=2
keyring	true
config_dir	true
db_writable	true
cookie_encryption	true
```
旧机实测 status 键集为 `["config","cookies","cookies_age_h","root"]`；课表缓存存在时旧实现追加 `schedule_cache`、`week`、`term_start`、`lessons`（xuexitong_mcp/cli.py:236-262），新实现同规则。doctor 的四个检查项是本设计新增（旧 doctor 检查 Python 依赖，见 `xxsubmit doctor --json` 输出），不做 parity。

```bash
# 需真账号：login 不发业务写请求，密码从 stdin 读，不进 argv
$XNEW login --phone 13800000000 --password-stdin
$XNEW whoami --json | jq -r 'keys_unsorted | join(",")'
$XNEW courses --json | jq -r '.[0] | keys_unsorted | join(",")'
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

1. `xxt brush probe` 子命令：`--variants isdrag=0,3,4`、`--prefix mooc-ans,legacy`、`--once`、`--report <path>`，一次调用输出一行 JSON（JSONL），一行一次上报。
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
cargo run -q --bin xxt -- brush probe --replay fixtures/multimedia_log/ \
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
cargo run -q --bin xxt -- brush probe --course <courseid>:<clazzid> --object <objectid> \
  --job <jobid> --variants isdrag=3 --prefix mooc-ans --report out/m1-isdrag.jsonl
jq -s -r 'map(.isPassed) | length, (map(select(.==true)) | length)' out/m1-isdrag.jsonl
head -1 out/m1-isdrag.jsonl
cargo run -q --bin xxt -- brush probe --course <courseid>:<clazzid> \
  --object <objectid> --job <jobid> --resume-check --json
```
```text
3
2
{"variant":"isdrag=3,prefix=mooc-ans","status":200,"isPassed":false,"playTime":0,"dur":750,"enc":"<32hex>"}
{"serverPlayTime":58,"localCheckpoint":null,"startFrom":58}
```
前两行是跳数与真值数，第三行是首跳记录。通过判据：3 跳里至少 2 跳 `isPassed` 为 true，`playTime` 严格递增。`status` 非 200 或响应体含 9010 时探针退出码 3，当天不再跑真账号。末行的 `startFrom` 等于 `serverPlayTime` 时结论 4 成立；不等则记为「服务端不传起点，本地 checkpoint 是唯一来源」。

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
| 真账号触发 9010 | 探针退出码 3 | 当天停跑，人工解除；Captcha 路径提前到 M1 验证 |
| 五跳内 isPassed 不翻真 | 报告真值数为 0 | 结论写「当前取值不可完成」，M4 先做文档与阅读任务点，视频拆 M4.1 |
| 服务端按累计时长判定 | 单跳看似有效但要 10 跳以上 | 记录最低跳数与间隔，M4 pacing 取实测下限，D9 追加修订 |
| spike 结论与 hyskr 语义冲突 | 起点在服务端与本地之间来回跳 | 以服务端为准，checkpoint 只做加速（草案 §0 铁律 2），结论写偏差 |

## 4. M2 读侧全量

读侧 15 条命令全量可用，`--json` 键集与旧 `xxt` 逐条一致。

### 交付物

1. 15 条命令：`courses`、`progress`、`chapters`、`hw list`、`hw show`、`hw info`、`notice`、`today`、`next`、`week`、`ics`、`materials`、`download`、`pan`、`exam list`（D12 读组）。
2. 全部命令支持 `--json`；`ics` 与 `download` 比较输出文件（`ics` 无 JSON 形态，`download` 比较落盘文件名与字节数）。
3. 新增 fixture 4 个：课表 `getMyLessons`、通知 `getNoticeList`、资料 `stu-datalist` 页面、云盘 `opt/listres`。
4. 课程级限流 4s 与 workEnc/openc/enc 缓存进 proto 的 session 模块（xuexitong_submit/session.py:57 语义，D9 课程级最小间隔）。
5. 弃用别名转发 2 条：`hw-ls`、`hw-info`，转发到新面并打弃用提示（D12）。
6. 下载走 302 到 CDN 并带 `Referer: pan-yz.chaoxing.com`（xuexitong_mcp/client.py:749-800）；落盘按 `--out` 目录，重名加序号。

### 验收命令与期望输出

```bash
# 需真账号（只读）：以下命令走登录态，不写服务端
XOLD=xxt; XNEW=target/debug/xxt; [ -x "$XNEW.exe" ] && XNEW="$XNEW.exe"
keyset() { jq -S 'if type=="array" then (map(keys)|add|unique) else keys end'; }
same() { diff <("$XOLD" $1 --json | keyset) <("$XNEW" $2 --json | keyset) >/dev/null && echo "$1 OK" || echo "$1 DIFF"; }
for c in courses progress notice today next week materials pan; do same "$c" "$c"; done
same "chapters <course>" "chapters <course>"
same "hw-info <course> 1" "hw info <course> 1"
# 旧面是 flag 形态，新面是 list 子命令：只要求旧键集是新键集的子集
[ -z "$(comm -23 <($XOLD hw --all-courses --json | keyset) <($XNEW hw list --json | keyset))" ] && echo "hw list SUPERSET-OK"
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
hw list SUPERSET-OK
exam list SUPERSET-OK
```
任一行 DIFF 即 M2 不算过。2026-12-07 首轮真账号实测：courses/notice/today/next/week/pan/ics 7 行 OK；progress 撞 9010 判 DIFF；chapters、hw-info、hw list、exam list、materials/download 5 行未跑——9010 冷却后复跑补齐，实测记录见 docs/design/acceptance/20261207-M2.md。旧仓两个实现都把这两组命令做成 flag（`xxt hw --all-courses`、`xxt exam --all`），D12 的新面收成 `hw list` 与 `exam list`，所以两侧比较用子集判定：旧键一个不能少，新键允许增加。`chapters`、`hw-info` 需要课程参数，逐条跑。

```bash
$XNEW courses --json | jq -r '.[0] | [.name, .courseid, .clazzid, (.active|tostring)] | @tsv'
$XNEW hw list --json | jq -r '.[0] | keys | join(",")'
$XNEW exam list --json | jq -r '.[0] | keys | join(",")'
$XNEW notice --json | jq -r '.[0] | has("title"), has("sender"), has("unread")'
```
```text
高等数学(二)	23456789	1122334	true
classId,course,courseId,deadline,index,status,title,url,workId
answer,durationMin,end,mode,name,score,start,status
true
true
true
```
`active` 为布尔。旧实现的 ★ 取整学期课表（cli.py:287 `_term_schedule` 冷拉 20+ 请求 + store.json 缓存）；新实现收窄为本周课表，单请求零缓存（D29），本账号 0 节课时全 false。`hw list` 是唯一两旧实现形状冲突的命令：旧读侧是五键 `course/title/status/deadline/url`（xuexitong_mcp/cli.py:549-553），旧写侧是七键 `course/courseId/classId/workId/index/title/status`（xuexitong_submit/cli.py:281-286），新面取并集九键。`exam list` 键集与旧 `xxt exam --json` 一致（xuexitong_mcp/cli.py:718-722）。wire 的 `isread` 是 `"0"`/`"1"` 字符串，`"0"` 为未读（xuexitong_mcp/client.py:1026-1034）；新面归一为布尔键 `unread`（D28）。

```bash
$XNEW ics -o /tmp/xxt.ics && head -1 /tmp/xxt.ics && grep -c "^BEGIN:VEVENT" /tmp/xxt.ics
cargo test -p xxt-proto --test throttle 2>&1 | tail -1
$XNEW hw-ls <course> 2>&1 | head -2
```
```text
BEGIN:VCALENDAR
0
test result: ok. 3 passed; 0 failed; 0 ignored
warning: `hw-ls` 已弃用，等价 `hw list`；下个版本移除
共 6 份作业（3 未交）
```
VEVENT 数等于账号课表实际节数：参考实现实测本账号课表接口返回 0 节（xuexitong-submit/README.md:154），故此处为 0；换有课账号验收时以实际节数为准。时区按 `TZID=Asia/Shanghai` 写（登记 §11）。3 个限流测试分别对应同课程 4s 间隔、workEnc 命中不重拉课程页、跨课程不共享缓存。

### 依赖与解锁

- 依赖 M0。与 M3 无依赖关系，账号级 4s 限流是两者唯一共享约束。
- 解锁 M4 的 chapters 与 knowledge cards 解析；解锁 M6 的作业队列（消化顺序按 D11 修订为 jobs.created_at 先进先出，无排序参数）。
- 不依赖 M1：读侧命令不碰视频上报端点。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| 旧两实现同名命令形状不同 | `hw list` 或 `status` 键集对不上 | 以旧 `xxt` 为基准；`hw list` 取两实现的并集，`status` 允许 `--probe` 追加 `login_ok`、`name`（xuexitong_mcp/cli.py:257-262） |
| 本账号课表为空 | `today`、`week` 返回空数组 | 用录制 fixture 验收，不要求真账号非空（README 记录本账号 0 节课） |
| 通知翻页 5 页上限截断 | `--limit` 大于命中数 | 沿用 5 页上限，超出时 stderr 提示「已翻满 5 页」 |
| 下载 302 被目标站拒绝 | TLS 或 Referer 报错 | 复用 9010 人工通道与 M0 的 `--cookie-file` |

## 5. M3 写侧全量

写侧全量可用，dry-run 键集与旧 `xxsubmit` 一致，一次真账号低风险提交完成往返。

### 交付物

1. 6 条命令：`hw export`、`hw probe`、`hw answer`、`hw submit`、`hw upload`、`hw audio`（D12 写组；`hw show` 已在 M2 读组交付），加 `--temp-save` 暂存形态。
2. 全题型编码：单选、多选、判断、填空、简答、附件（submit.py 684 行的编码语义）。
3. `pending_writes` 表替代 `~/.xxsubmit/pending/` 目录（D3 表 3，submit.py:655-676 的不重放语义）。
4. 题库 answerer：OCS AnswererWrapper 协议 + `answer_cache` 7 天 TTL（answerer.py:38）。
5. 附件上传走流式 body，不整文件读进内存，上限 200MB 作为校验值（D17，反例 xuexitong_submit/upload.py:75）。
6. `/work/validate` 前置校验：`status=3` 记校验通过，`status=0` 警告后照常提交，探测不到则跳过记录（submit.py:434-461）。
7. dry-run 计划九个键：`mode`、`dryRun`、`url`、`fields`、`questions`、`validationIssues`、`valid`、`plannedAnswers`、`plannedAttachments`（submit.py:627-632），`url` 与敏感字段脱敏。
8. 提交后回读：`submissionState.state` 取 `pending`/`submitted`/`graded`/`unknown`（nav.py:242，status.py:13-20），只在读侧确认，不重放写请求。
9. 一次真账号低风险提交往返加 24h 复查记录。
10. session 层账号级读节流（D30）：读请求之间加最小间隔抖动，全量扫描（progress/ics/hw list --all）不再背靠背——2026-12-07 progress 撞 9010 的直接对策，先于写侧动工落地。

### 验收命令与期望输出

```bash
# 需真账号（只读）：dry-run 不发写请求，但打开作答页要登录态
XOLD=xxsubmit; XNEW=target/debug/xxt; [ -x "$XNEW.exe" ] && XNEW="$XNEW.exe"
diff <($XOLD hw submit <course> 1 --text x --dry-run --json | jq -S 'keys') \
     <($XNEW hw submit <course> 1 --text x --dry-run --json | jq -S 'keys') && echo KEYSET-OK
$XNEW hw submit <course> 1 --choice <qid>=A --dry-run --json \
  | jq -e '.dryRun == true and .valid == true and (.fields|length) > 0 and (.url|startswith("<redacted"))' && echo DRYRUN-OK
```
```text
KEYSET-OK
true
DRYRUN-OK
```
期望键集：`["dryRun","fields","mode","ok","plannedAnswers","plannedAttachments","questions","url","valid","validationIssues"]`。旧实现 `--json --dry-run` 在 plan 上加 `ok: true` 后整包脱敏输出（xuexitong_submit/cli.py:610-614）。

```bash
cargo test -p xxt --test pending_write 2>&1 | tail -1
cargo test -p xxt --test upload_stream 2>&1 | tail -1
```
```text
test result: ok. 3 passed; 0 failed; 0 ignored
test result: ok. 3 passed; 0 failed; 0 ignored
```
pending 3 个测试：写结果不确定落 pending、不自动重放、重启后可人工列出。upload 3 个测试：流式分块、200MB 边界接受、200MB+1 拒绝且不读第二遍。

```bash
# 需真账号+低风险课程：先 dry-run 人工核对 plannedAnswers，确认无误后再跑第二行
$XNEW hw submit <course> 1 --choice <qid>=A --dry-run --json | jq -r '.plannedAnswers'
$XNEW hw submit <course> 1 --choice <qid>=A --json | jq -r '.submissionState.state'
```
```text
{"<qid>":"A"}
submitted
```
回读状态必须落在 `submitted` 或 `graded`；`unknown` 表示回读不可信，按 UncertainWrite 处理，退出码 1 并写 pending_writes。

```bash
# 需真账号+低风险课程：先用暂存形态验证编码，不留提交痕迹
$XNEW hw submit <course> 1 --text "测试暂存" --temp-save --json | jq -r '.mode, .response.msg'
$XNEW upload <course> 1 --attach ./a.png 2>&1 | head -2
```
```text
temp-save
保存成功
warning: `upload` 已弃用，等价 `hw upload`；下个版本移除
```

### 依赖与解锁

- 依赖 M0。与 M2 并行，唯一共享约束是账号级 4s 限流与 workEnc 缓存。
- 解锁 M4 的章节测验任务点（`mooc-ans/api/work` 拉题 + `addStudentWorkNew` 提交）；M4 可先不带测验，M3 完成后补。
- 解锁 M7 的整卷导出（`exam export` 复用作业导出的题型编码）。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| 真提交不可撤回 | 状态为 `submitted` 且老师未开重交 | 只用已过期可重做或允许重交的作业；先 `--temp-save` 走一遍 |
| `/work/validate` 返回 0 | stderr 出现校验未通过警告 | 沿用旧行为照常提交（submit.py:434-461），警告进验收记录 |
| 服务端拒收 200MB 附件 | upload 返回 500 或非 JSON | 明确报错并给文件大小，不引入分片续传（不在 v1） |
| 回读状态与列表矛盾 | `state=unknown` 且 `errors` 非空 | 按 UncertainWrite 处理：退出码 1、写 pending、不重放（D8） |

## 6. M4 引擎 v1

任务点级执行、8 态状态机、每跳 checkpoint，进程被 kill -9 之后靠读表恢复。

### 交付物

1. 状态机 8 态：`Queued`、`Running`、`Done`、`Unconfirmed`、`Paused`、`Failed`、`Dead`、`Skipped`，每次转移一条 SQLite 事务（D7）。
2. 五类任务点：`video`、`audio`、`document`、`read`、`quiz`（`jobs.kind` CHECK 五值全部有消费者，D3 表 2；quiz 经 AnswerSource 复用 M3 题库管线，D5；四类先行开发，quiz 在 M3 就绪后并入，M4 过线以五类全绿为准）。
3. checkpoint：每跳写 `jobs.checkpoint_secs`，恢复等于读表重建；起点以服务端 PlayTime 为准，checkpoint 只做加速（草案 §0 铁律 2）。
4. 命令 6 条：`brush plan`、`brush start`、`brush pause`、`brush resume`、`brush status`、`brush watch`（D12 刷组）。
5. 并发账号内默认 2、上限 4（D10）；上报间隔 uniform(30,90)s 每跳重掷，倍速 1.0 上限 2.0（D9）。
6. 9010 路径：命中即账号级暂停全部 Running job，退出码 3，人工解除后 resume（草案 §6.3）。
7. Unconfirmed 语义：上报到位但复查仍未通过即停，不重试轰炸，只接受人工 `brush resume`（D7）。
8. orphan 检测：启动与 resume 前扫 `state=running` 且无活进程的行，置回 `queued`。

### 验收命令与期望输出

```bash
cargo run -q --bin xxt -- brush plan --course <course> --json \
  | jq -r '.jobs[] | [.kind, .state] | @tsv' | sort | uniq -c
cargo test -p xxt-engine 2>&1 | tail -1
```
```text
      3 queued	document
     11 queued	video
      2 skipped	video
test result: ok. 36 passed; 0 failed; 0 ignored
```
`kind` 只能取 `video`/`audio`/`document`/`read`/`quiz`，`state` 只能取 8 态之一；计数随课程变化，取值必须合法。36 个测试覆盖 8 态 10 条合法转移与非法边全矩阵、池调度（delayed 满载不自旋、Risk/Window 暂停分支）、orphan 认领复位（D7）。

```bash
cargo run -q --bin xxt -- brush start --course <course> --concurrency 2 &
sleep 120
cargo run -q --bin xxt -- brush status --json \
  | jq -r '(.jobs | map(select(.state=="running")) | length), (.jobs[] | select(.state=="running") | "\(.jobid) \(.checkpoint_secs)")'
PID=$(pgrep -f "xxt brush start" | head -1); kill -9 "$PID"
cargo run -q --bin xxt -- brush resume
cargo run -q --bin xxt -- brush status --json | jq -r '.jobs[] | select(.state=="running") | [.jobid, .checkpoint_secs] | @tsv'
```
```text
2
3394078 58
3394079 34
3394078	58
```
第一段 concurrent running 数等于 `--concurrency`（不超过 4），`checkpoint_secs` 必须 ≥ 30（D9 上报间隔下限）。kill -9 后 resume，同一 jobid 的 `checkpoint_secs` 不小于 kill 前值且 `attempts` 不增加。Windows 把 `kill -9 "$PID"` 换成 `taskkill //F //PID $PID`。

```bash
cargo run -q --bin xxt -- brush pause --reason manual
cargo run -q --bin xxt -- brush status --json | jq -r '[.jobs[].state] | unique | join(",")'
cargo run -q --bin xxt -- brush start --course <course> --replay fixtures/captcha_9010; echo "exit=$?"
cargo run -q --bin xxt -- brush watch --course <course> --json | head -3
```
```text
paused
{"state":"paused","reason":"captcha","jobs":[{"jobid":3394078,"state":"paused"}]}
exit=3
{"event":"Progress","jobid":3394078,"playTime":58,"dur":750,"isPassed":false}
{"event":"Progress","jobid":3394078,"playTime":116,"dur":750,"isPassed":false}
{"event":"Passed","jobid":3394078,"isPassed":true}
```
`--reason` 只收 `captcha`/`risk`/`manual`/`window` 四值，落 `jobs.paused_reason`（D3 表 2）；事件名只取 `Progress`、`Passed`、`Captcha`、`Risk`、`Paused`、`Error` 六个（草案 §6.3）。

### 依赖与解锁

- 依赖 M1 的五个结论与 M2 的 chapters 解析；quiz 经 AnswerSource 依赖 M3 的题库管线（D5），四类先行开发，M4 过线以五类全绿为准。
- 解锁 M5（TUI 读 status 与事件流）、M6（xxtd 拉起 brush start）。
- 阻塞判据：kill -9 恢复不成立，M4 不算过，M6 不许开工。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| isPassed 迟迟不翻真 | 状态停在 `Unconfirmed` | 保留人工 `brush resume`，不自动重试（D7） |
| checkpoint 与服务端 PlayTime 漂移 | 恢复后进度回退 | 以服务端为准重算起点，checkpoint 只做显示与加速 |
| kill -9 留下 running 行 | status 出现无进程对应的 running | orphan 检测置回 queued，否则 daemon 崩一次全卡死 |
| 并发 4 触发风控 | 同时段多次 Risk | 默认并发降到 1，D9 追加修订后按新值跑 |

## 7. M5 TUI

三屏可用，键盘走完全程，Windows Terminal 与 conhost 都不掉字。

### 交付物

1. 三屏：主面板（课程/作业/刷课 + 通知课表摘要）、刷课监视（watch 明细）、验证码（9010 图片半字符渲染加输入）（D13）。
2. `--tui` 入口，与 CLI 同体二进制；`--attach` 只读模式。
3. 3 个 buffer snapshot 测试，每屏一个。
4. 键盘路径：`Tab` 切屏、`q` 退出、`p` 暂停、`R` 恢复、验证码输入回车提交，全部操作有可见焦点高亮。
5. 事件源两实现：进程内 broadcast 与读库尾随（草案 §6.3）。
6. 两终端人工跑一遍：Windows Terminal 与旧 conhost（草案 §11 该项）。

### 验收命令与期望输出

```bash
cargo test -p xxt --test tui_snapshot 2>&1 | tail -2
```
```text
running 3 tests
test result: ok. 3 passed; 0 failed; 0 ignored
```
3 个快照文件：`dashboard.snap`、`monitor.snap`、`captcha.snap`。

```bash
wt.exe -w 0 new-tab -- target/debug/xxt.exe --tui
reg add "HKCU\\Console" /v ForceV2 /t REG_DWORD /d 0 /f
target/debug/xxt.exe --tui
reg add "HKCU\\Console" /v ForceV2 /t REG_DWORD /d 1 /f
```
```text
┌ xxt ──────────────────────────────────────────────┐
│ 账号 138**** │ 课程 36 │ 作业未交 4 │ 刷课进行 2   │
├───────────────────────────────┬───────────────────┤
│ 课程          进度     作业    │ 刷课              │
│ 高等数学(二)  62%      2 未交  │ ▶ 概率论 ch3      │
│ 大学英语      88%      0       │   58s ▕███░░░▏    │
└───────────────────────────────┴───────────────────┘
```
`ForceV2=0` 强制旧控制台宿主，跑完必须执行第二条 `reg add` 恢复。两终端各人工检查 3 项：边框字符闭合无缺口、中文不掉字（「高等数学(二)」完整）、进度条 `▕███░░░▏` 左右边界平齐。

```bash
target/debug/xxt.exe --tui --replay fixtures/captcha_9010
target/debug/xxt.exe --tui --attach
target/debug/xxt.exe --tui --replay fixtures/empty; echo "exit=$?"
```
```text
┌ 验证码 ────────────────────────────┐
│  █▀▄█ ▀█▀ ▄█▀ █▄█                  │
│  输入 4 位后回车                   │
└────────────────────────────────────┘
attach 只读（按 p 无效，写操作走 CLI）
exit=2
```
验证码屏输入 4 位回车后，监视屏出现 `事件 18:02:11 Captcha 已解除（人工输入）`；attach 模式按 `p`、`R` 不写 control 表，`brush pause` 后 5s 内界面状态变 `paused`。

### 依赖与解锁

- 依赖 M4：`brush status` 的 JSON 形状与事件流。TUI 不直接调 proto，只读根 package 的用例层（D2 依赖方向）。
- 解锁 M6：daemon 的只读 attach 与 control 表观察都靠这一层。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| conhost 半块字符宽度不一致 | 验证码屏错位方块 | 降级为保存 PNG 并打印路径（草案 §6.3），snapshot 增加降级形态 |
| resize 事件丢失 | 窗口拉大后右侧不重绘 | 250ms 定时重绘兜底，不依赖事件 |
| 旧 conhost 窄窗口崩 | 渲染 panic | 启动探测宽度，小于 80 列切单列布局 |

## 8. M6 daemon xxtd

时间窗内自动消化队列，跨进程可暂停，TUI 只读 attach 能看到进度。

### 交付物

1. 启动参数：`--window 02:00-07:00 --accounts 1`，无配置文件；消化顺序 jobs.created_at 先进先出（D11 修订）。
2. control 表轮询 5s：`pause`、`resume`、`stop` 三条命令，`consumed_at` 标记已消费（D3 表 5）。
3. 单实例文件锁（锁文件写 pid/window/accounts，`brush status` 与 TUI attach 从锁文件读 daemon 元数据，无 IPC，D11）；与 CLI/TUI 共库走 WAL，`busy_timeout` 5s。
4. 时间窗外挂起、窗口内自动续跑；错过的窗口不补跑历史。
5. tracing 滚动日志，含每次状态转移（`jobid`、`from`、`to`、`reason`）。
6. TUI 只读 attach 与 daemon 共存：attach 只读库，不写 control 表。

### 验收命令与期望输出

```bash
target/debug/xxtd.exe --window 02:00-07:00 --accounts 1 &
sleep 3
target/debug/xxt brush status --json | jq -r '.daemon.alive, .daemon.pid, .daemon.window'
target/debug/xxtd.exe >/dev/null 2>&1; echo "exit=$?"
```
```text
true
4242
02:00-07:00
another xxtd holds the lock (pid 4242)
exit=1
```
`daemon` 字段读单实例锁文件（内容 pid/window/accounts，xxtd 启动时写入）；无 IPC，不探 daemon 内存态（D11）。

```bash
target/debug/xxt brush pause --reason manual; sleep 6
target/debug/xxt brush status --json | jq -r '[.jobs[].state] | unique | join(",")'
target/debug/xxt brush resume; sleep 6
target/debug/xxt brush status --json | jq -r '.jobs | map(select(.state=="running")) | length'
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
target/debug/xxt.exe --tui --attach
```
```text
daemon pid 4242 │ 窗口 02:00-07:00 │ 队列 14 │ 进行 1
```
界面数值与 `brush status --json` 的 daemon 与队列字段一致；attach 期间按 `p` 不写 control 表。

### 依赖与解锁

- 依赖 M4 与 M5：技术上只需 M4，M5 提供验收手段。
- 解锁 M7（顺序）。
- 结束条件：daemon 连续跑过一个完整窗口不崩，窗口外 `stop` 能在 5s 内退出。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| 跨午夜窗口解析错 | 23:00-01:00 判成窗口外 | 窗口边界单测必须覆盖，不过不发 M6 |
| SQLite busy 冲突 | 日志出现 `database is locked` | busy_timeout 5s 加 3 次重试，仍失败退出码 1 |
| 机器休眠错过窗口 | 次日日志无窗口记录 | 下次启动按当前时钟重算，不补历史窗口 |
| Windows 文件锁语义不同 | 第二个实例正常启动 | 改用命名互斥体语义，拒绝重复启动 |

## 9. M7 考试 assist

浏览器驱动进考场，客观题自动点选，滑块与交卷留在人手上。

### 交付物

1. `exam show`、`exam export` 两条新命令（`exam list` 已在 M2 交付，此处只消费）；端点字面量 `exam-ans/exam/test/examcode/examlist`（xuexitong_mcp/client.py:51，`URL_EXAMLIST`）与 preview 整卷导出入注册表。
2. `exam assist`：chromiumoxide 作为 optional feature（D19），默认构建不带浏览器栈。
3. 客观题点选：`span.addChoice[class*="{qid}"][data="{letter}"]` 逐题点击（exam.py:214-235 语义）。
4. 滑块与交卷人工确认：进程内打印提示并等待人工，期间不注入任何提交动作（D14）。
5. `--dry` 演练：只导航 preview 页并导出题目，不点选项。
6. `--browser-url` 接管人工已开的调试端口，chromiumoxide 启动失败时的兜底。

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
# 需真账号+低风险课程：先 --dry 走 preview 页，不点选项
target/debug/xxt exam assist --exam-id <examid> --course-id <cid> --class-id <clazzid> --dry --json \
  | jq -r '.mode, (.questions | length), (.questions[0].qid)'
target/debug/xxt exam assist --exam-id bad --dry; echo "exit=$?"
# 正式 assist 前先 dry 走一遍并人工看页面
target/debug/xxt exam assist --exam-id <examid> --course-id <cid> --class-id <clazzid>
target/debug/xxt exam assist --exam-id <examid> --browser-url http://127.0.0.1:9222 --dry --json | jq -r '.transport'
```
```text
dry
40
<qid>
ParseDrift: exam_id 不在本学期考试列表
exit=1
[browser] 已注入 cookie，导航 intoexamorwork
[assist] 40 题，客观题 32，待人工 8
[assist] 滑块人工通过后按回车继续
cdp-attach
```
`mode` 为 `dry`，题量等于 preview 页题数，`qid` 非空。人工确认 3 项：浏览器由本进程拉起（不是用户已开的窗口）、点击后页面勾选态变化、交卷按钮未被自动点击。接管模式不启动新浏览器，`transport` 为 `cdp-attach`。

### 依赖与解锁

- 依赖 M6（顺序）。技术上只需 M0 的 cookie 注入与 M3 的题型编码（导出复用）。
- 解锁 M8（顺序）。没有功能解锁关系。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| chromiumoxide 与本机 Chrome 不兼容 | connect 超时 | 用 `--browser-url` 接管人工开的 9222 端口 |
| 考试页 DOM 与旧采集版不同 | 选择器命中 0 个 | 只导航不点选，打印待人工题号，停手交人（D14） |
| 误触交卷 | 页面出现交卷确认 | 进程不持有交卷选择器，人工确认是唯一路径 |
| 学校明令禁止 | 监考规则写明 | assist 只在本机跑，不注入、不自动交卷，是否使用由账号主人判断 |

## 10. M8 AI 实践

产出允许是「不可行」结论。协议未发现这个标注保留到抓包有发现为止。

### 交付物

1. 抓包记录：ego-browser 打开普通 work 流程与 AI 实践页，对比请求差异（D15）。
2. `docs/design/ai-practice.md` 四节：端点表、抓包对比、结论、复查条件。
3. 可行分支：注册表 1 个表项 + fixture 2 个 + 命令 1 条（`ai list` 或 `ai show`）。
4. 不可行分支：decisions.md 追加条目，写明试过的路径、失败证据、复查触发条件。
5. 标注三处：本文 §0 表格该行、§11 清单该行、`ai-practice.md` 标题行。

### 验收命令与期望输出

```bash
grep -c "^## " docs/design/ai-practice.md
ls docs/design/ai-practice/ 2>/dev/null | wc -l
[ "$(grep -c "协议未发现" docs/design/roadmap-prd.md)" -ge 5 ] && echo ROADMAP-MARKED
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
# 可行分支才有：注册表表项与命令
cargo run -q --bin xxt -- ai list --json | jq -r '.[0] | keys | join(",")'
# 不可行分支：结论条目必须带复查条件
grep -A3 "^## D2[7-9]" docs/design/decisions.md | grep -c "复查条件"
```
```text
id,title,courseId,status
1
```
键集未验证，只在可行分支成立，键名以抓包实际字段为准，实现时同步 §11 该行状态。

### 依赖与解锁

- 依赖 M7（顺序）。技术上只需一个能发带 cookie 请求的客户端，M0 已具备。
- 解锁：无。M8 是 v1 最后一个里程碑，结束后进 v1.0 发布 checklist。

### 风险与回退

| 风险 | 触发信号 | 回退 |
|---|---|---|
| AI 实践与普通作业同端点 | 抓包显示同一 `addStudentWorkNewWeb` | 结论「已由 M3 覆盖」，M8 缩为文档半天 |
| 需要第三方 AI 服务代答 | 请求体含外部服务域名 | 不做，结论写不可行（越过题库边界，且引入账号外泄面） |
| 页面拒绝对 ego-browser 渲染 | 抓包拿不到内容 | 结论写不可行，复查条件为「账号具备该课程 AI 实践入口」 |
| 要求给出实现日期 | 需求方催排期 | 拒绝：协议未发现之前不给日期（D15） |

## 11. 未验证清单汇总

| 项 | 状态 | 处置 | 所在里程碑 |
|---|---|---|---|
| isdrag 取值（3/4 与 0 两说） | 生态两仓库矛盾（草案 §11） | 探针实测，结论写 D23 | M1 |
| multimedia/log 路径前缀 | 新旧两形态并存（草案 §6.2） | 注册表两项加探针实测，败者删除 | M1 |
| enc 计算式是否仍有效 | 两仓库同式，本地未实测 | 4 个向量测试加真账号一跳 | M1 |
| PlayTime 起点恢复 | hyskr 语义，未实测（草案 §2） | `--resume-check` 比对服务端与本地 | M1 |
| cards 是否携带可信 isPassed | 未验证（D7） | 抓 cards 响应；无则 Unconfirmed 留人工 resume | M1 |
| AI 实践端点 | 零证据（scout 功能矩阵、草案 §2） | ego-browser 抓包发现 | M8 |
| 考试交卷端点 | 公开生态无（草案 §2） | 人工交卷，不做 HTTP 化 | M7 |
| 封号率与检测命中率 | 无公开数据（草案 §7） | pacing 取保守默认，首月观察后修 | M4 |
| 9010 连错阈值（置 Risk） | 草案自定 3 次，无出处 | 取 3，实测后修订 D9 | M4 |
| ratatui 在 Windows 的兼容细项 | 未逐条读 issue（草案 §11） | WT 与 conhost 各跑一遍 | M5 |
| Rust Windows 单文件 crt-static 参数 | 官方文档页未取到（草案 §11） | M0 末定，M4 收尾补六目标 | M0 |
| 六目标交叉编译矩阵 | 未验证 | GitHub Actions 矩阵，M4 收尾 | M4 |
| Gitee 生态 | API 返回空（D21） | 缺口记录，不阻塞 | 无 |
| 旧 xxt 上游源码 | 本机只有 site-packages（scout 未验证项） | 只做行为 parity，不做源码对照 | M2、M3 |
| 旧 xxt 与 xxsubmit 是否共用 config.json | 未实测（scout 未验证项） | 新实现统一 profiles，不依赖该结论 | M0 |
| notice 完整键集 | live 五键已对（2026-12-07）；深度字段靠手工 fixture | 9010 冷却后采真页面替换 | M2 |
| progress 与 chapters 键集 | progress live 撞 9010 未比成，chapters 未跑 | 冷却后复跑 §4 验收 | M2 |
| 读侧 8 个手工 fixture | 非采集页，形状按旧实现构造（M2 实施自述） | 真页面采集后替换并重录快照 | M2 |
| hw list / exam list / chapters / materials / download live parity | 9010 冷却前未跑（记录见 acceptance/20261207-M2.md） | 冷却后按 §4 验收命令补齐 | M2 |
| cards 是否携带可信 isPassed（M1 结论 5） | locate 现场拉过 cards 未记录（m1-spike.md §8） | 下一窗口落 fixture 并记录字段 | M4 |
| isdrag 最终取值 | 7 次请求全打 isdrag=3+mooc-ans（D27） | 下一窗口按 m1-spike.md §8 顺序补跳 | M4 |
| 账号级读节流实现（D30） | 已裁定未实现 | M3 写侧动工前在 session 层落地 | M3 |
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
keyset() { jq -S 'if type=="array" then (map(keys)|add|unique) else keys end'; }
parity() { diff <("$XOLD" "$@" --json | keyset) <("$XNEW" "$@" --json | keyset); }
```
```text
jq-1.7.1
```
`XOLD` 是 pip 包 `xuexitong-cli 2.0.0` 的 console script（entry_points 为 `xxt = xuexitong_mcp.cli:main`）；`XNEW` 是 cargo 产物。M0 到 M3 期间新产物不进 PATH，避免与旧 `xxt` 撞名。

### 12.2 parity 的定义

- 成立 = 键集 diff 为空。值不比对：课程数、截止时间、uid 都随账号变化。
- 归一化三条：时间统一 `YYYY-MM-DD HH:MM`（旧 `_jdt`，cli.py:200-203）；null 保留键不删；数组取所有元素键的并集。
- 允许的例外三处：`status` 以旧 `xxt` 形状为基准，`--probe` 追加 `login_ok` 与 `name`；`hw list` 与 `exam list` 用子集判定（旧键集必须是新键集的子集，因为旧面是 flag 形态）；`hw submit --dry-run` 比较脱敏后键集，`url` 与 `fields` 的值不参与。
- 新增键允许，但要在 decisions.md 追加条目说明理由；删除键或改名一律算失败。

```bash
parity courses && echo PARITY-OK
for c in courses progress notice pan; do parity "$c" >/dev/null && echo "$c OK" || echo "$c DIFF"; done
```
```text
PARITY-OK
courses OK
progress OK
notice OK
pan OK
```

### 12.3 真账号测试纪律

1. dry-run 先行：写命令先 `--dry-run --json`，人工核对 `questions`、`plannedAnswers`、`url` 三项。
2. 低风险单课：只用一门可重交或已过期可重做的课，单账号，不并行两个账号。
3. 一次一个变量：spike 每次只换 isdrag 或 prefix 一个维度，同时换则结论不可归因。
4. 观察 24h：真提交后 24 小时内跑一次 `hw info`，确认得分与状态未被改判。
5. 出错即停：命中 9010 或风控当天停跑，人工解除后才继续（D9 保守值的前提）。
6. 留档：每次真账号验收写 `docs/design/acceptance/YYYYMMDD-Mx.md`，含命令、响应摘要、结论、是否触发风控。
7. 不进 CI：真账号命令一律人工执行，CI 只跑回放与单测。

### 12.4 退出码沿用

| 码 | 语义 | 触发 | 前端处置 |
|---|---|---|---|
| 0 | 成功 | 请求完成且状态确定 | 打印结果 |
| 1 | 一般错误 | Transport 重试耗尽、ParseDrift、UncertainWrite | 报错，写 pending 或 fixture diff |
| 2 | 未登录 | Auth，重登一次仍失败 | 提示 `xxt login` |
| 3 | 验证码 | 9010 / antispider | 账号级暂停，人工解除（D8） |
| 4 | 风控 | 连续验证码失败或风控标记 | 账号暂停等人工 |
| 5 | 未确认 | Unconfirmed，复查仍未通过 | 单次复查即停，人工 resume |
| 130 | 中断 | SIGINT / Ctrl+C | checkpoint 落盘退出 |

来源 D8。旧码出处 `C:\Repos\xuexitong-submit\xuexitong_submit\cli.py:3` 与 `main` 尾部；旧实现只有 0/1/2/3/130 五值，4 与 5 为本次新增。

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
| 2026-12-08 | M1/M2/M4 实施波与三轨 review 修正落地：D28-D31 追加；notice 抽检按实测改五键；courses.active 收窄为本周（D29）；M4 期望测试数 13→36；live 验收 7/13 记录于 acceptance/20261207-M2.md |

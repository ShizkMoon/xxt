# xxt 设计决策记录（定稿）

- 日期：2026-12-07。状态：设计定稿。实现期允许追加条目（D23 起顺延编号，D22 已用于 plan 幂等与复活），修订已有条目须写明理由。
- 输入：草案 v1（docs/input/REDESIGN-v1.md，只读，下称「草案」）；scout 全量勘察（路径见草案 §12，下称「scout」）；参考实现整仓只读（C:\Repos\xuexitong-submit 与 site-packages 的 xuexitong_mcp）。
- 基准规则：草案的 6 crate + daemon + 12 表是上界。本文每条裁定分三类：沿用（给证据）、砍除（给理由与已接受损失）、新增（回答「删掉它会损失什么」）。docs/design/architecture.md 与 docs/design/roadmap-prd.md 与本文冲突时，以本文为准。

## D0 决策记录形态：独立 decisions.md

并入 architecture.md「取舍」节还是独立文件，二选一。选独立：spike 结论与协议修订会在实现期持续追加，独立成册避免架构正文反复膨胀。代价：架构读者多一次文件跳转。

## D1 语言：Rust（沿用草案 §4）

草案三理由成立：解析正确性是本项目最大风险面（同字段多形态 JSON、font-cxsecret 反混淆、HTML 脏数据），serde+scraper 把整类「字段缺失静默空串」（models.py:129-133）变成带 fixture diff 的解析错误；任务状态 enum 穷尽匹配 + fake clock 可全路径测试；TUI 是既定交付物，ratatui 与 bubbletea 同量级，不构成反向决定差。备选 Go（hyskr 分层模板），crate 划分与依赖方向对两语言都成立，切换只发生在实现层。

## D2 形态：workspace 3 package + 2 bin（砍草案 6 crate）

结构：

- xxt-proto：全部协议。类型（课程/章节/任务点/作业/题型/状态枚举）、端点注册表、HTML/JSON 解析、cxfont、登录 AES、enc 计算、cookie jar（持久化经注入的 CookiePersist）、Transport trait 与重试/退避/写不重放/9010 识别策略。禁止：落盘、开终端、自行开 socket；允许 tracing 事件。
- xxt-engine：刷课作业执行。状态机、pacing、worker 池、事件发布。依赖 proto 具体 API；经自带 trait（CheckpointStore / EventSink / AnswerSource）与存储/题库/前端解耦，trait 由根 package 实现。禁止：import rusqlite/reqwest/clap/ratatui。
- xxt（根 package）：app 用例编排 + SQLite store（实现 engine 的 trait）+ CLI + TUI + 题库 answerer 适配。双 bin：xxt（CLI 与 TUI 同体二进制）、xxtd（调度 daemon）。

砍除映射与已接受损失：

| 草案单元 | 归宿 | 砍除理由 | 已接受损失 |
|---|---|---|---|
| xxt-core | 类型归 proto；状态机与 pacing 归 engine | 「零 IO 纯度」由 proto/engine 两个 crate 边界各自承担，第三层冗余 | 无实质损失 |
| xxt-session | proto 的 session 模块 | 登录与 cookie 就是协议本身，拆开只是把一个 HTTP 层变两个 | 无（不存在非学习通协议的复用场景） |
| xxt-store | 根 package 的 store 模块 | 唯一消费者是根 package（engine 走 trait），独立 crate 无第二消费者 | 「唯一持久层」从 crate 边界降为模块纪律，靠 schema 测试与 review 守住 |
| xxt-app | 根 package 的 lib 本身 | CLI/TUI/daemon 三前端共用编排就是根 lib 的定义 | 无 |

保留 3 个 package 而非 1 个单 crate，每条回答删掉会损失什么：

- proto 独立：crate 边界在编译期强制「协议层零 IO」（痛点 10 的黑盒教训反向落地）；删掉则纯度只剩口头约定。
- engine 独立：反向 trait 边界在编译期挡住「引擎直连 SQLite/reqwest」；engine 全状态机测试不需要网络与数据库；删掉则 daemon 与 CLI 各自长出第二套引擎。
- 根 package 合而不拆：app/store/CLI/TUI 互调不设 pub 边界，少一层接口设计；恢复独立 app crate 的损失：多一层无消费者的 pub 接口设计。

## D3 存储：SQLite 保留，表 12 → 5（砍草案缓存表）

保留 SQLite 的理由：daemon 与 CLI/TUI 并发读写同一状态库，WAL 是现成解；删掉 SQLite 的损失：跨进程并发正确性与事务性 checkpoint，手写文件锁是重造一个坏的 SQLite。

表清单（唯一持久层）：

1. profiles：id PK、phone UNIQUE、name、uid、fid、cookie_blob_enc（AES-256-GCM 密文）、created_at、last_login_at。密码不落库（D4）。
2. jobs：任务点级单表（砍草案 jobs 父表 + taskpoint_jobs 子表两层）。列：id PK、profile_id FK、course_id、course_name、knowledge_id、jobid、kind CHECK(video|audio|document|read|quiz)、state CHECK(queued|running|paused|unconfirmed|done|failed|dead|skipped)、paused_reason NULL CHECK(captcha|risk|manual|window)、checkpoint_secs、attempts、last_error NULL、created_at、updated_at；UNIQUE(profile_id, knowledge_id, jobid)；索引 (profile_id, state)。课程级进度 = 对本表聚合查询。
3. pending_writes：id PK、profile_id、kind CHECK(hw_submit|hw_temp_save)、payload_json、created_at、resolved_at NULL。替代 ~/.xxsubmit/pending/（submit.py:655-676）。
4. answer_cache：question_hash PK、answer_json、source、created_at、expires_at（TTL 7 天，answerer.py:38）。
5. control：id PK、command CHECK(pause|resume|stop)、arg NULL、created_at、consumed_at NULL。daemon 跨进程命令通道（Windows 无可靠信号机制），轮询 5s。

砍除表与已接受损失：

| 砍除 | 理由 | 已接受损失 |
|---|---|---|
| sessions 表 | 与 profiles 1:1，cookie blob 内嵌列 | 多历史会话并存（无需求） |
| courses/chapters/taskpoints/homework/materials/notices 六张缓存表 | 服务端是真源，旧实现不缓存；TUI 打开时按课程级限速现拉 | 离线仪表盘、二次打开的秒级提速；换来零失效同步代码、零陈旧数据 bug |
| jobs 父表 | 任务点单表已含全部状态 | 无 |
| job_events 表 | 状态转移即 jobs 行变更；事件流水由 tracing 日志承担 | SQL 可查询的事件史（tracing 日志仍可检索） |

WAL 模式；状态转移逐条事务；xxtd 单实例文件锁；v1 无 socket IPC。

## D4 凭据安全：keyring + cookie 加密落盘（细化草案 6.1）

- 密码：OS keyring（Windows Credential Manager / macOS Keychain / Linux SecretService），绝不落盘。
- cookie jar：AES-256-GCM 加密后入 profiles.cookie_blob_enc；32B 密钥存 keyring；keyring 不可用（如无 dbus 的 Linux）降级 0600 密钥文件，doctor 输出警告。
- 理由：家目录常被云同步（OneDrive）与备份带走，明文 session_cookies.json（xuexitong_mcp/client.py:462-468 现状）是随取随用的会话劫持材料。
- 删掉加密的损失：任何能读家目录的进程与同步通道拿到活会话。新增依赖 aes-gcm（纯 Rust，与登录 AES 同核心）。
- migrate 非破坏导入三处旧凭据（site-packages 的 config.json 与 session_cookies.json、~/.xxsubmit/config.json、answer_cache.json），导入后原文件不动（沿用草案 6.1）。

## D5 引擎边界：三个 trait 由低层定义（改草案「engine 经 trait 依赖 proto」）

- CheckpointStore：状态转移 + checkpoint + 事务边界。
- EventSink：事件发布（进程内 broadcast 与 daemon tracing 两个实现）。
- AnswerSource：题库查询（章节测验与作业共用）。
- 草案让 engine 对 proto 也走 trait——砍除：镜像接口会与 proto 实际 API 漂移，且 proto 已有 Transport 缝可注入假实现，镜像层冗余。损失：无（FakeTransport 穿过 proto 真实代码路径，测试更真）。

## D6 proto Transport trait：reqwest 实现注入

读请求退避 4/15/45s 重试、写请求不重放、3xx 跳登录页判定为确定未写入、9010 识别，全在 proto 策略层（语义出处 session.py:170-230）。删掉此缝的损失：proto 无法离线测试，engine 无法注入 FakeTransport。

## D7 引擎状态机：8 态（砍草案 Planned，Unconfirmed 升为状态）

Queued→Running（worker 认领）；Queued→Skipped（认领时服务端已通过或策略排除）；Running→Done（服务端 isPassed=true，唯一完成判据）；Running→Unconfirmed（上报到位后复查仍未通过即停，不轰炸）；Running→Paused（captcha|risk|manual|window 四因）；Running→Failed（Transport 错误）；Failed→Queued（退避重排，attempts<5）；Failed→Dead（attempts≥5）；Paused→Queued（解除条件满足）；Unconfirmed→Queued（仅人工 brush resume）。每次转移一条 SQLite 事务，恢复 = 读表重建（沿用草案 6.3）。

- Planned 砍除理由：plan 构建期的内存瞬态，不落库。损失：无。
- 复查方式：重拉 knowledge/cards 读服务端任务点标记（读请求可重试，不违反「上报不重放」铁律）；cards 是否携带可靠 isPassed 字段未验证，M1 spike 核实；若无，Unconfirmed 留人工 brush resume 重跑。
- isPassed 双形态（bool 或 0/1）由 serde untagged 处理，fixture 锁死（草案 §4 理由 1）。

## D8 错误分类与退出码（沿用草案 6.2，旧码出处 cli.py:3）

Transport=1（读退避重试）、Auth=2（整账号重登一次）、Captcha=3（账号暂停，人工解除）、Risk=4（暂停等人工）、ParseDrift=1（报 fixture diff）、UncertainWrite=1（落 pending_writes，不重放）、Unconfirmed=5（单次复查即停）、SIGINT=130（checkpoint 落盘退出）。

## D9 pacing 默认值（沿用草案 6.3 表，全部带出处）

上报间隔 uniform(30,90)s 每跳重掷、章节并发 2 上限 4、倍速 1.0 上限 2.0、video-log 2 req/s、课程级最小间隔 4s、历史查询重试 1.5s×5。出处：Samueli924/chaoxing config_template.ini 与 video_log_limiter、本仓库 session.py STUMIDDLE_MIN_INTERVAL。诚实声明（沿用草案 §7）：生态无任何封号率/检测命中率公开数据，以上是保守起点非统计结论，首月观察期后修。

## D10 并发模型：账号内 worker 池

brush start 默认 2 并发章节、上限 4（Samueli924 jobs=4 出处）。daemon --accounts 默认 1（无人值守保守），上限 4。删掉上限的损失：风控面不可控。

## D11 daemon：flag 配置，无配置文件（砍草案 6.5 的配置文件）

xxtd --window 02:00-07:00 --accounts 1（修订 2026-12-07：砍 --order，任务点作业无 deadline 字段，该排序无数据支撑；消化顺序固定为 jobs.created_at 先进先出；删掉它的损失：无）。control 表轮询 5s；单实例文件锁；与 CLI 共库走 WAL。删掉配置文件的损失：无（全可由 flag 表达，无第二消费场景）。

## D12 命令面：旧命令超集 + 弃用别名转发（沿用草案 6.6，出处 scout「命令面」节）

组：账号（login/logout/profile/migrate/doctor/status/whoami）、读（courses/progress/chapters/hw list-show-info/notice/today-next-week-ics/materials/download/pan/exam list）、写（hw probe-answer-export-submit-upload-audio）、刷（brush plan-start-pause-resume-status-watch）、考试（exam show-export-assist）。弃用别名（hw-ls/hw-info/probe/upload/submit/answer/audio download）转发到新面并提示，一个版本周期后移除。

## D13 TUI：三屏（沿用草案 6.6 mockup）

主面板（课程/作业/刷课 + 通知课表摘要）、刷课监视（watch 明细）、验证码（9010 图片半字符渲染 + 输入）。--tui 入口，与 CLI 同体二进制；--tui --attach 为只读尾随入口，显式指定、不做锁文件自动探测（自动探测会在使用者想本地起引擎时误入只读模式）；buffer snapshot 测试。

## D14 考试 assist（沿用草案 6.7）

examcode/examlist 与 preview 导出入注册表；assist 走 chromiumoxide optional feature 驱动本机浏览器注 cookie，客观题自动点选，滑块与交卷人工确认。HTTP 自动交卷不做：公开生态无端点（草案 §2 researcher 结论）。

## D15 AI 实践：协议未发现，排最后（沿用草案 6.8）

全仓库与公开生态零端点证据。M8 流程：ego-browser 抓包对比 work 流程差异 → 协议笔记 → 实现或明确不可行结论。roadmap 永久标注「协议未发现」直至抓包有发现。

## D16 直播任务点：backlog（沿用草案 §3）

zhibo.chaoxing.com/saveTimePc 有生态源码证据但未验证，不进 v1。

## D17 上传流式（修痛点 8）

上传走流式 body，不整文件读进内存（现状 upload.py:75 整读入内存）；上限 200MB 沿用（upload.py:23）作为校验值。

## D18 fixture 体系（沿用草案 §8）

搬 xuexitong-submit 仓库根 15 个与 .tmp_pages/ 5 个采集页（共 20；tests/ 目录实测无 html）为 parser fixture，统一落 tests/fixtures/pages/ 原名照搬；新录：knowledge/cards、ananas/status、multimedia/log 响应、mooc-ans/api/work、addStudentWorkNewWeb 响应、processVerify 页。insta snapshot；ParseDrift 带 diff。端点改版 = 注册表一行表项 + 一个 fixture。

## D19 依赖清单（草案 §4 表调整）

- 新增 aes-gcm（D4）。
- 砍 age：被 keyring + aes-gcm 组合替代；age 的 passphrase 交互在无人值守 daemon 场景不可用。损失：无。
- chromiumoxide 降为 optional feature（exam assist 独占，默认构建不带浏览器栈）。
- 其余照草案：tokio、reqwest(rustls)、scraper、serde/serde_json、ratatui+crossterm、rusqlite(bundled)、aes+cbc+md-5、ttf-parser、clap+clap_complete、keyring、tracing、thiserror（proto/engine）、anyhow（仅根 package）、insta。

## D20 里程碑重排（改草案 §9：spike 前置）

M0 骨架+登录+课程+fixture 框架 → M1 刷课协议 spike → M2 读侧全量 → M3 写侧全量 → M4 引擎 v1 → M5 TUI → M6 daemon → M7 考试 assist → M8 AI 实践。

- spike 从草案 M3 前置到 M1 的理由：isdrag 取值（3/4 与 0 两说）与 multimedia/log 路径前缀两未知直接决定引擎默认值与注册表写法，是全计划最难未知；spike 只依赖 M0 登录底座，前置不阻塞读写侧（并行轨）。
- AI 排最后且标注协议未发现（D15）。
- 验收命令与期望输出归 roadmap-prd.md。

## D21 生态证据缺口（记录）

Gitee 检索 API 返回空（草案 §2）；封号率无公开数据（草案 §7）；xxt pip 包上游源码不在本机（scout「未验证项」）。已知缺口，后续以抓包与实测补。

## D22 plan 幂等与 Dead/Unconfirmed 复活（新增，裁定 worker 执行中提出的开放点）

- brush plan 对同一课程重跑 = INSERT OR IGNORE：已存在 (profile_id, knowledge_id, jobid) 的行一律不动，state 保持原样。理由：plan 重跑必须无副作用，否则一次误操作就把人工暂停的作业重新排队。
- 复活路径唯一且人工：brush plan --retry 把 Failed/Dead/Unconfirmed 行重排为 Queued（attempts 归零），Done/Skipped/Paused 不动。
- Dead 是常态终态，无自动复活；删掉 --retry 的损失：Dead 任务点永久停留，只能手改数据库。

## D23 multimedia/log 两前缀都注册，mooc-ans 为默认

- `MediaLogPrefix` 收 `MoocAns` / `Legacy` 两值，各自拼 `multimedia/log/a/{cpi}/{dtoken}` 与 `multimedia/log/{cpi}/{dtoken}`（crates/xxt-proto/src/endpoints.rs 媒体任务点区），`is_default()` 只对 `MoocAns` 为真。
- 依据：播放器上报地址由页面里的 `reportUrl` 直接给出，形如 `https://mooc1.chaoxing.com/multimedia/log/a/{cpi}/{dtoken}`，带 `/a`（真实坐标见 m1-spike.md §1）。真跳实测该形态返回 200（docs/design/m1-spike.md §2）。
- legacy 前缀本轮只收到 403（缺参所致，非路径问题），没有一份独立证据证明它能 200，因此保留但不当默认。
- 删掉 legacy 的损失：真机若出现无 `/a` 的 reportUrl，spike 的 `--prefix legacy` 不可用，回放 fixture 少一维。

## D24 上报参数集照播放器逐字抄，`videoFaceCaptureEnc` 必带

- 16 个 query 参数，顺序照播放器 reportUrl：`clazzId` `playingTime` `duration` `clipTime` `objectId` `otherInfo` `courseId` `jobid` `userid` `isdrag` `view` `enc` `rt` `videoFaceCaptureEnc` `dtype` `_t`（crates/xxt-proto/src/media.rs:102-123）。常量段 `view=pc`、`rt=0.9`、`dtype=Video`，`_t` 是毫秒时间戳。
- `clipTime` 恒为 `0_{duration}`；`otherInfo` 只取 attachment 的 `otherInfo` 里第一个 `&` 之前那段，`courseId` 单列而不是留在 otherInfo 里。
- `videoFaceCaptureEnc` 必须出现在 query 里，值为空串。缺它服务端回 403 的 HTML 错误页，正文写「【9011】很抱歉，您没有权限访问这个页面！code=6」，并回显 userid 与请求时间；本轮实测 6 次（docs/design/m1-spike.md §2.2）。
- 删掉这条一致的损失：上报永远 403，且报错文案（9011/code=6）跟参数名毫无关系，排查会走错方向。

## D25 enc 与拼接顺序锁进 4 个向量

- `enc = md5("[clazzId][userid][jobid][objectId][playingTime*1000][d_yHJ!$pdA~5][duration*1000][clipTime]")`，六段十进制整数 + 两个字符串直接相接，盐 `d_yHJ!$pdA~5` 在 playingTime 与 duration 之间（crates/xxt-proto/src/media.rs `enc_source`/`enc`）。
- `tests/enc_vector.rs` 锁四个向量：AES 密文（M0 遗留）、参数顺序、独立实现对拍、以及拼接顺序字面量（末段断言以 `[d_yHJ!$pdA~5][750000][0_750]` 结尾，前段逐字段比对）。
- 两个独立对拍值（uid 此处打码；完整字面量只在 crates/xxt-proto/tests/enc_vector.rs，勿再扩散）：`(300000002,100***001,1700000000000001,a0b1c2d3e4f5061728394a5b6c7d8e9f,58,2901) → c8a5f508285c0b7f82853f1d8fee86fe`；`(300000012,100***001,1700000000000002,b1c2d3e4f5061728394a5b6c7d8e9f00,0,750) → 21c4f72bf52124bf16a360917ed3d452`（python hashlib 独立算，非本仓库代码）。
- 删掉拼接顺序这条测试的损失：将来有人「整理」参数顺序，测试全绿而线上 403。

## D26 上报响应以 isPassed 为唯一必需键，playTime 可缺

- `parse_report` 只硬要求 `isPassed`（接受 bool 与 0/1，别名 `ispassed`/`IsPassed`）；`playTime`（别名 `playtime`/`PlayTime`）与 `duration` 都是 `Option`。
- 依据：真实 200 正文就是 `{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}`，没有 playTime 也没有 duration（tests/fixtures/multimedia_log/mooc-ans__isdrag=3__jump=1__200.json）。
- 缺 playTime 时不能拿 0 当服务端进度：探针用「本轮已发秒数」作为 next_play，否则第二跳会把进度退回 0。
- `isPassed` 缺失才判 drift（`ProtoError::drift("multimedia/log", …)` 带正文前 200 字节）。删掉这条的损失：真有 playTime 的响应被误判改版，或反之把改版当成功。
- fixture 分两组：6 份回放矩阵（1 份真采 + 5 份复本，`isPassed:false`）与 2 份手写真态（`synthetic__*`，锁 0/1 与布尔两种写法）。手写件不冒充采集，provenance 见 `tests/fixtures/multimedia_log/SOURCES.md`。

## D27 真账号探针预算按跳计，9010 即停跑

- `isdrag` 默认 3（Samueli924 插件 args，见前序调研），本轮真跳未翻真，**取值仍未验证**；0 与 4 留给下一个窗口。
- 预算 10 跳按「对 multimedia/log 的 GET 次数」计（media.rs 的上报就是 GET），参数错误导致的 403 同样计入。本轮 7 次请求全部打在 isdrag=3 + mooc-ans 一个组合上（6 次 403 排参 + 1 次 200），0 与 4 两个变体并未触及；第 8 次换读侧时撞 9010（`ProtoError::Captcha`，crates/xxt-proto/src/error.rs），按纪律停跑。
- 读侧 9010 与写侧 9010 同等处理：立刻退出码 3，不再重试，当天不再打任何真账号请求。报告里如实记剩余未答项（docs/design/m1-spike.md §6）。
- 删掉这条纪律的损失：一次探针跑完成功刷课，账号进人机验证队列。

## D28 notice 五键归一与读侧 JSON 形状（M2 实施裁定）

- notice 输出五键 {title,sender,time,unread,content}；wire 的 isread "0"/"1" 归一为 unread 布尔（xuexitong_mcp/client.py:1026-1034 的字符串语义）。PRD §4 的「has(\"isread\")」单键抽检废弃，改为 has(\"sender\")/has(\"unread\")。
- ics 除落盘外补 --json {path, events}（旧实现只写文件，cli.py 无 JSON 形态）；events 数与正文 VEVENT 数一致。
- 删掉 unread 归一的损失：脚本消费方要自己认 "0"/"1" 字符串，与 courses.active 的布尔形态不一致。

## D29 courses.active 判据收窄为「本周有课」

- 旧读侧的 ★ 是整学期课表内出现过的课名（cli.py:287 `_term_schedule` → `fetch_schedule_full`，冷启动 20+ 请求 + store.json 缓存）；新实现 courses.active = 本周课表（schedule 单请求，src/app/read.rs `active_names`）。星标变少是接受的代价。
- 旧语义的冷拉还要把课表 JSON 回写 store.json——违反 D3「服务端是真源不缓存」；新语义一次请求、零缓存，「这周要上课」对用户也更直白。
- 删掉这条偏差记录的损失：parity 复跑时 courses 的 active 列永远 DIFF，查不出原因。

## D30 账号级读节流（M3 写侧动工前落地）

- 证据：2026-12-07 progress 全量扫描 36 门课背靠背 ~74-84 个请求（每门课只发一次，D9 的课程级 4s 对「每课一次」的扫描间隔贡献为零），数分钟内撞 9010（docs/design/acceptance/20261207-M2.md）。
- 裁定：session 层加账号级最小间隔（读请求之间 1-2s 抖动，或 1 req/s 令牌桶 burst 3），课程级 4s 保留（同课多请求场景）；实现挂 M3 之前——写侧请求密度更高、更需要它。
- 删掉它的损失：M2 命令逐条单跑没事，全量扫描（progress/ics/hw list --all）必撞 9010，账号反复进人机验证队列。

## D31 读侧 9010/未登录中止整条命令，其余错误单课聚合

- `fatal_for_account`（src/app/read.rs）：`ProtoError::Captcha|Auth` 直接向上抛（退出码 3/2，D8），不再当「这门课没拉到」继续打剩余课；其他错误（解析漂移、单课 404）保留 failed 聚合，命令照常出结果。
- exam list 的 term_start 拉取同纪律：致命错误抛出，非致命（解析漂移）降级为不过滤。
- 删掉这条的损失：账号被风控后，一条 courses 扫描把剩余 30 门课挨个再打一遍，风控加深。

# xxt 设计决策记录（定稿）

> **历史文档，已被 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)（v2 设计契约）、[architecture.md](architecture.md)（v2 实现架构）与 [implementation-status.md](implementation-status.md)（当前实现状态）取代。** 以下为 R3（2026-12-08）原文，保留作决策追溯，不再代表现行设计。

- 日期：2026-12-08（修订 R3：Agent-first 重写）。状态：设计定稿，编号到 D67。实现期允许追加条目（顺延编号），修订已有条目须写明理由。
- R3 的读法：D0 到 D41 中未被标注的条目继续有效；D42 到 D46、D49 到 D51 已 superseded，D47、D48 部分修订，均由 D52 到 D67 承接。被废止的条目原文保留，只加状态行，便于追溯当年为什么那样选。
- 输入：草案 v1（docs/input/REDESIGN-v1.md，只读，下称「草案」）；scout 全量勘察（路径见草案 §12，下称「scout」）；参考实现整仓只读（C:\Repos\xuexitong-submit 与 site-packages 的 xuexitong_mcp）。
- 基准规则：草案的 6 crate + daemon + 12 表是上界。本文每条裁定分三类：沿用（给证据）、砍除（给理由与已接受损失）、新增（回答「删掉它会损失什么」）。docs/design/architecture.md 与 docs/design/roadmap-prd.md 与本文冲突时，以本文为准。

> **实现后变更（2026-12-22）：** 现行实现为 2 package（`xxt-core` / `xxt`）+ 1 bin，30 条 Agent 命令（含 `homework.result`）+ 隐藏 `__worker`，9 张表（schema v2 新增 `checkin_locations`），33 个错误码；已补齐 Document / Reading 完成上报、quiz 启用 raw `0/1/2/3/4/6/19` 且其余 fail-closed（类型 19 组合题 children 仅 0/1/3）、Agent 音频转写（默认 `audio_mode = "transcribe"`，`native` 对所有驱动拒绝）、通用 antispider / 9010 图形挑战、`xxt mcp` stdio 服务端与签到三条命令（`checkin.list` / `checkin.answer` / `checkin.location`，只提交点击与定位签到，手机专属类型返回 `PhoneOnly`）。`[study.video]` 当前默认 `mode="fast"`、`speed_min=1.6`、`speed_max=2.0`、`hop_min_secs=30`、`hop_max_secs=90`、`jitter_ms=2000`、`auto_solve=true`、`instant_probe=false`。真实只读章节验证 20 门课程 535 条章节（Completed 188 条误判 0，Unfinished 147 + 200 条，Unknown 0）。discovery 固定全量 7 页扫描，达 256 后继续检测新唯一卡，超过 256 返回 `Conflict`；quiz 确认通过 `commit_pass` 单事务原子提交 intent / checkpoint / run / 事件，事务失败转只读对账恢复（intent Unknown + QuizCaptcha、run 保持 Running 清租约，不置 failed；恢复写失败保持 Intent + QuizSubmit；回查确认/未通过/未知三分支，无第二次 POST）；双解析器题型语义统一（隐藏 `answertype` 键空 / 仅空白优先返回空串并映射 `RAW_ANSWER_TYPE_MISSING=-1` / `unsupported`，即使有 `reading_answer` 子题；仅键完全缺失且有 `reading_answer` 子题才推断 raw 19；键缺失且无子题 → `ParseDrift`；非空值取该值；`tests/answer_types.rs` 覆盖移除隐藏域推断 raw 19，以及空值带 `reading_answer` 子题时双解析器保持空串并映射 `-1` / `unsupported`）；`--detach` 在本机命令成功返回非终态 job-status 时仅对 `running` 或 `waiting(captcha|rate|window)` 拉起隐藏 `__worker`（`waiting(answer|manual|auth)` 不拉起；真实账号已验证自动拉起、11 个 document 任务点 0/20→11/20、暂停后 worker ≤5 秒退出无遗留）；默认 `fast` 已在真实账号 99 秒、339 秒、552 秒视频验证通过（99s：3 次上报、约 81–103 秒、进度 1/27→2/27；339s：playing_secs=309/339、reports=5（恢复前 1 + 续跑新增 4）、card_page=2、续跑约 86–148s；552s：playing_secs=520/552、reports=6、约 ≤4 分 47 秒；后两者所在课程 11/20→13/20，剩余 7 video pending，>552s 长视频与完整 20 点课程未跑完）。当前测试 35 个测试目标合计 721 passed / 0 failed / 1 ignored（另 2 个 doc-test 套件，共 37 个 `test result` 行）。以下 D0–D68 原文保留；当前事实以 [architecture.md](architecture.md) 与 [implementation-status.md](implementation-status.md) 为准。

## D0 决策记录形态：独立 decisions.md

并入 architecture.md「取舍」节还是独立文件，二选一。选独立：spike 结论与协议修订会在实现期持续追加，独立成册避免架构正文反复膨胀。代价：架构读者多一次文件跳转。

## D1 语言：Rust（沿用草案 §4）

草案三理由成立：解析正确性是本项目最大风险面（同字段多形态 JSON、font-cxsecret 反混淆、HTML 脏数据），serde+scraper 把整类「字段缺失静默空串」（models.py:129-133）变成带 fixture diff 的解析错误；任务状态 enum 穷尽匹配 + fake clock 可全路径测试；TUI 是既定交付物，ratatui 与 bubbletea 同量级，不构成反向决定差。备选 Go（hyskr 分层模板），crate 划分与依赖方向对两语言都成立，切换只发生在实现层。

状态：部分修订。TUI 不再是交付物（D52），「TUI 是既定交付物」这条理由作废；解析正确性与状态机可测两条仍成立，结论不变。

## D2 形态：workspace 3 package + 2 bin（砍草案 6 crate）

结构：

- xxt-proto：全部协议。类型（课程/章节/任务点/作业/题型/状态枚举）、端点注册表、HTML/JSON 解析、cxfont、登录 AES、enc 计算、cookie jar（持久化经注入的 CookiePersist）、Transport trait 与重试/退避/写不重放/9010 识别策略。禁止：落盘、开终端、自行开 socket；允许 tracing 事件。
- xxt-engine：刷课作业执行。状态机、pacing、worker 池、事件发布。依赖 proto 具体 API；经自带 trait（CheckpointStore / EventSink / AnswerSource）与存储/题库/前端解耦，trait 由根 package 实现。禁止：import rusqlite/reqwest/clap/ratatui。
- xxt（根 package）：`run` 用例编排 + SQLite store（实现 engine 的 trait）+ CLI + daemon 编排。双 bin：xxt（CLI）、xxtd（study 的 worker）。xxtd 只作为 `study` 的内部 worker：不出现在 README 命令面与 `--help` 主列表，用户只需要认 `xxt`（architecture.md §13.2）。

砍除映射与已接受损失：

| 草案单元 | 归宿 | 砍除理由 | 已接受损失 |
|---|---|---|---|
| xxt-core | 类型归 proto；状态机与 pacing 归 engine | 「零 IO 纯度」由 proto/engine 两个 crate 边界各自承担，第三层冗余 | 无实质损失 |
| xxt-session | proto 的 session 模块 | 登录与 cookie 就是协议本身，拆开只是把一个 HTTP 层变两个 | 无（不存在非学习通协议的复用场景） |
| xxt-store | 根 package 的 store 模块 | 唯一消费者是根 package（engine 走 trait），独立 crate 无第二消费者 | 「唯一持久层」从 crate 边界降为模块纪律，靠 schema 测试与 review 守住 |
| xxt-app | 根 package 的 lib 本身 | CLI 与 daemon 两个前端共用编排就是根 lib 的定义 | 无 |

保留 3 个 package 而非 1 个单 crate，每条回答删掉会损失什么：

- proto 独立：crate 边界在编译期强制「协议层零 IO」（痛点 10 的黑盒教训反向印证）；删掉则纯度只剩口头约定。
- engine 独立：反向 trait 边界在编译期挡住「引擎直连 SQLite/reqwest」；engine 全状态机测试不需要网络与数据库；删掉则 daemon 与 CLI 各自长出第二套引擎。
- 根 package 合而不拆：app/store/CLI 互调不设 pub 边界，少一层接口设计；恢复独立 app crate 的损失：多一层无消费者的 pub 接口设计。

状态：部分修订。根 package 不再含 `ai` 适配层与 `ui`/TUI（D52），其余划分不变。

## D3 存储：SQLite 保留，表 12 → 8（砍草案缓存表；最终表数 7，见 D65）

保留 SQLite 的理由：daemon 与 CLI/TUI 并发读写同一状态库，WAL 是现成解；删掉 SQLite 的损失：跨进程并发正确性与事务性 checkpoint，手写文件锁是重造一个坏的 SQLite。

表清单（唯一持久层）：

1. profiles：id PK、phone UNIQUE、name、uid、fid、cookie_blob_enc（AES-256-GCM 密文）、created_at、last_login_at。密码不落库（D4）。
2. jobs：任务点级单表（砍草案 jobs 父表 + taskpoint_jobs 子表两层）。列：id PK、profile_id FK、course_id、course_name、knowledge_id、jobid、kind CHECK(video|audio|document|read|quiz)、state CHECK(queued|running|paused|unconfirmed|done|failed|dead|skipped)、paused_reason NULL CHECK(captcha|manual|window)（`risk` 已撤销，D47）、checkpoint_secs、attempts、last_error NULL、created_at、updated_at；UNIQUE(profile_id, knowledge_id, jobid)；索引 (profile_id, state)。课程级进度 = 对本表聚合查询。
3. pending_writes：id PK、profile_id、kind CHECK(homework_submit|homework_temp_save|study_quiz)、intent、payload_json、created_at、resolved_at NULL。替代 ~/.xxsubmit/pending/（submit.py:655-676），intent 列语义见 D37。
4. answer_cache：question_hash PK、answer_json、source、created_at、expires_at（TTL 7 天，answerer.py:38）。**已删除（D48）**，答案不落库，只做进程内 memo（D46）。
5. control：id PK、command CHECK(pause|resume|stop)、arg NULL、created_at、consumed_at NULL。daemon 跨进程命令通道（Windows 无可靠信号机制），轮询 5s。

目标架构追加四张表（D41、D48），其中 `ui_state` 由 D52、D65 删除，不作为目标：`cache_page`、`cache_negative`、`rate_state`、`ui_state`；`answer_cache` 删除。**表数是 7**（5 减 1 加 4 再减 `ui_state`，D65 定案），完整 DDL 与列语义见 architecture.md §13.1。D3 的「砍除六张缓存表」与它列的「离线仪表盘」损失由 D41 修订。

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
- AnswerSource：外部答案注入（章节测验、作业、刷课弹窗题共用）。端口定义保留；「首个实现是 `ZErrorAnswerer`、第二个是 OCS 补库适配」作废，语义与唯一实现方式由 D62 重定。
- 草案让 engine 对 proto 也走 trait，砍除：镜像接口会与 proto 实际 API 漂移，且 proto 已有 Transport 缝可注入假实现，镜像层冗余。损失：无（FakeTransport 穿过 proto 真实代码路径，测试更真）。

## D6 proto Transport trait：reqwest 实现注入

读请求退避 4/15/45s 重试、写请求不重放、3xx 跳登录页判定为确定未写入、9010 识别，全在 proto 策略层（语义出处 session.py:170-230）。删掉此缝的损失：proto 无法离线测试，engine 无法注入 FakeTransport。

## D7 引擎状态机：8 态（砍草案 Planned，Unconfirmed 升为状态）

Queued→Running（worker 认领）；Queued→Skipped（认领时服务端已通过或策略排除）；Running→Done（服务端 isPassed=true，唯一完成判据）；Running→Unconfirmed（上报到位后复查仍未通过即停，不轰炸）；Running→Paused（captcha|manual|window 三因，`risk` 已撤销，D47）；Running→Failed（Transport 错误）；Failed→Queued（退避重排，attempts<5）；Failed→Dead（attempts≥5）；Paused→Queued（解除条件满足）；Unconfirmed→Queued（仅人工 study resume）。每次转移一条 SQLite 事务，恢复 = 读表重建（沿用草案 6.3）。

- Planned 砍除理由：plan 构建期的内存瞬态，不落库。损失：无。
- 复查方式：重拉 knowledge/cards 读服务端任务点标记（读请求可重试，不违反「上报不重放」铁律）；cards 是否携带可靠 isPassed 字段未验证，M1 spike 核实；若无，Unconfirmed 留人工 study resume 重跑。
- isPassed 双形态（bool 或 0/1）由 serde untagged 处理，fixture 锁死（草案 §4 理由 1）。

## D8 错误分类与退出码（沿用草案 6.2，旧码出处 cli.py:3）

Transport=1（读退避重试）、Auth=2（整账号重登一次）、Captcha=3（账号暂停，人工解除）、Risk=4（暂停等人工）、ParseDrift=1（报 fixture diff）、UncertainWrite=1（落 pending_writes，不重放）、Unconfirmed=5（单次复查即停）、SIGINT=130（checkpoint 落盘退出）。

**数值映射已被 D40 取代**，其中 8 的语义又被 D50 改写；本节只保留「错误分成哪几类」，码值统一走 D40 的表。

## D9 pacing 默认值（沿用草案 6.3 表；间隔数值已由 D34、D47 取代）

上报间隔 uniform(30,90)s 每跳重掷、章节并发 2 上限 4、倍速 1.0 上限 2.0、video-log 2 req/s、课程级最小间隔 4s、历史查询重试 1.5s×5。出处：Samueli924/chaoxing config_template.ini 与 video_log_limiter、本仓库 session.py STUMIDDLE_MIN_INTERVAL。诚实声明（沿用草案 §7）：生态无任何封号率/检测命中率公开数据，以上是保守起点非统计结论，首月观察期后修。

R2 的六类预算（架构 §12.2）同样是本地初值，不是协议事实：只有 `Media` 的 2100ms 能追到旧实现 `STUMIDDLE_MIN_INTERVAL=4` 的一半（`session.py:50-58`），其余五类自定且未验证；Page 与 Media 两个争议值由 H1/H2 实验裁定，实验挂 roadmap §11 的 M4。

## D10 并发模型：账号内 worker 池

study start 默认 2 并发章节、上限 4（Samueli924 jobs=4 出处）。daemon --accounts 默认 1（无人值守保守），上限 4。删掉上限的损失：风控面不可控。

## D11 daemon：flag 配置，无配置文件（砍草案 6.5 的配置文件）

xxtd --window 02:00-07:00 --accounts 1（修订 2026-12-07：砍 --order，任务点作业无 deadline 字段，该排序无数据支撑；消化顺序固定为 jobs.created_at 先进先出；删掉它的损失：无）。control 表轮询 5s；单实例文件锁；与 CLI 共库走 WAL。删掉配置文件的损失：无（全可由 flag 表达，无第二消费场景）。

## D12 命令面：旧命令超集 + 弃用别名转发（沿用草案 6.6，出处 scout「命令面」节）

组：账号（login/logout/profile/migrate/doctor/status/whoami）、读（courses/progress/chapters/hw list-show-info/notice/today-next-week-ics/materials/download/pan/exam list）、写（hw probe-answer-export-submit-upload-audio）、刷（brush plan-start-pause-resume-status-watch）、考试（exam show-export-assist）、AI（ai、ai ask、hw answer、exam answer）。弃用别名（hw-ls/hw-info/probe/upload/submit/answer/audio download）转发到新面并提示，一个版本周期后移除。

D12 的 AI 组（`ai`、`ai ask`、`hw answer` 的 `--ai*`）已废止，命令面以 D65、D67 与架构 §14 为准：作业与考试侧是 `homework questions|files|submit` 与 `exam questions|files|submit`，没有 `ai` 前缀（D52）。组内旧名（`courses`、`hw list`、`pan` 等）按 D67 改名为资源前缀形态。

## D13 TUI：三屏（已废止：D52 取消 TUI）

状态：废止。TUI 从交付面与命令面移除，`xxt ui` 不存在；本节只作历史记录。

主面板（课程/作业/刷课 + 通知课表摘要）、刷课监视（watch 明细）、验证码（9010 图片半字符渲染 + 输入）。入口是 `xxt ui`（D35 定为唯一人类入口，`--tui` 已删除），与 CLI 同体二进制；`xxt ui --attach` 为只读尾随入口，显式指定、不做锁文件自动探测（自动探测会在使用者想本地起引擎时误入只读模式）；buffer snapshot 测试。

布局改由 D39 定义：单屏三列取代三屏，验证码从独立屏改为模态层，图片仍在内存渲染、不落 PNG（D49）。

## D14 考试 assist（沿用草案 6.7）

examcode/examlist 与 preview 导出入注册表；assist 走 chromiumoxide optional feature 驱动本机浏览器注 cookie，客观题自动点选，滑块与交卷人工确认。HTTP 自动交卷不做：公开生态无端点（草案 §2 researcher 结论）。

## D15 AI 实践：平台侧任务类型协议未发现（修订 R3）

状态：部分废止。第二所指（xxt 自己的 AI 答题链）作废，D42 到 D46 全部 superseded。

「AI 实践」有两个所指，必须分开。一是学习通平台侧的 AI 实践任务类型：全仓库与公开生态零端点证据，仍标「协议未发现」，M8 抓包出结论或明确不可行（结论口径见 D66）。二是 xxt 自己的 AI 答题链：已废止，xxt 不内置任何模型调用（D52）。前者不阻塞后者，也不能用后者冒充前者。

命令命名：平台侧任务不占命令前缀，`aipractice` 与 `ai` 两个前缀一并释放（D66）。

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

M0 骨架+登录+课程+fixture 框架 → M1 刷课协议 spike → M2 读侧全量 → M3 作业 Agent 契约与写侧 → M4 引擎 v1（含外部答案暂停与恢复） → M5 契约硬化（资产、验证码、CLI 一致性） → M6 daemon → M7 考试 assist 复用同一契约 → M8 AI 实践协议取证（只出结论）。

- spike 从草案 M3 前置到 M1 的理由：isdrag 取值（3/4 与 0 两说）与 multimedia/log 路径前缀两未知直接决定引擎默认值与注册表写法，是全计划最难未知；spike 只依赖 M0 登录底座，前置不阻塞读写侧（并行轨）。
- 平台侧 AI 实践任务类型排最后且标注协议未发现（D15、D66）；xxt 自己不排任何答题链里程碑（D52），M5 由原 TUI 改为契约硬化。
- 验收命令与期望输出归 roadmap-prd.md。

## D21 生态证据缺口（记录）

Gitee 检索 API 返回空（草案 §2）；封号率无公开数据（草案 §7）；xxt pip 包上游源码不在本机（scout「未验证项」）。已知缺口，后续以抓包与实测补。

## D22 plan 幂等与 Dead/Unconfirmed 复活（新增，裁定 worker 执行中提出的开放点）

- study plan 对同一课程重跑 = INSERT OR IGNORE：已存在 (profile_id, knowledge_id, jobid) 的行一律不动，state 保持原样。理由：plan 重跑必须无副作用，否则一次误操作就把人工暂停的作业重新排队。
- 复活路径唯一且人工：study plan --retry 把 Failed/Dead/Unconfirmed 行重排为 Queued（attempts 归零），Done/Skipped/Paused 不动。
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
- 读侧 9010 与写侧 9010 同等处理：立刻退出码 8（`type=Captcha`，见 D50），不再重试；当天不再打该端点的真账号请求，其他端点与命令照常（D47）。报告里如实记剩余未答项（docs/design/m1-spike.md §6）。
- 删掉这条纪律的损失：一次探针跑完成功刷课，账号进人机验证队列。

## D28 notice 五键归一与读侧 JSON 形状（M2 实施裁定）

- notice 输出五键 {title,sender,time,unread,content}；wire 的 isread "0"/"1" 归一为 unread 布尔（xuexitong_mcp/client.py:1026-1034 的字符串语义）。PRD §4 的「has(\"isread\")」单键抽检废弃，改为 has(\"sender\")/has(\"unread\")。
- ics 除落盘外补 --json {path, events}（旧实现只写文件，cli.py 无 JSON 形态）；events 数与正文 VEVENT 数一致。
- 删掉 unread 归一的损失：脚本消费方要自己认 "0"/"1" 字符串，与 courses.active 的布尔形态不一致。

## D29 courses.active 判据收窄为「本周有课」

- 旧读侧的 ★ 是整学期课表内出现过的课名（cli.py:287 `_term_schedule` → `fetch_schedule_full`，冷启动 20+ 请求 + store.json 缓存）；新实现 courses.active = 本周课表（schedule 单请求，src/app/read.rs `active_names`）。星标变少是接受的代价。
- 旧语义的冷拉还要把课表 JSON 回写 store.json，违反 D3「服务端是真源不缓存」；新语义一次请求、零缓存，「这周要上课」对用户也更直白。
- 删掉这条偏差记录的损失：parity 复跑时 courses 的 active 列永远 DIFF，查不出原因。

## D30 账号级读节流（M3 写侧动工前完成；口径由 D34 细化，冷却部分由 D47 取代）

- 证据：2026-12-07 progress 全量扫描 42 门课背靠背 84 个请求（每门课两跳：先课程页取 workEnc，再 work/list，`docs/design/acceptance/20261207-M2.md:12`），数分钟内撞 9010；D9 的课程级 4s 对「每课两次」的扫描几乎无贡献。
- 裁定：session 层加账号级最小间隔（读请求之间 1-2s 抖动，或 1 req/s 令牌桶 burst 3），课程级 4s 保留（同课多请求场景）；实现挂 M3 之前，写侧请求密度更高、更需要它。细化口径与取代关系见 D34。
- 删掉它的损失：M2 命令逐条单跑没事，全量扫描（`course progress`/`schedule export`/`homework list --all`）必撞 9010，账号反复进人机验证队列。

## D31 读侧 9010/未登录中止整条命令，其余错误单课聚合

- `fatal_for_account`（src/app/read.rs）：`ProtoError::Captcha|Auth` 直接向上抛（退出码 8 与 3，见 D40），不再当「这门课没拉到」继续打剩余课；其他错误（解析漂移、单课 404）保留 failed 聚合，命令照常出结果。
- exam list 的 term_start 拉取同纪律：致命错误抛出，非致命（解析漂移）降级为不过滤。
- 删掉这条的损失：账号被风控后，一条 courses 扫描把剩余 30 门课挨个再打一遍，风控加深。

## D32 单根目录与写集白名单

- 全部落盘收敛到单根：Windows `%LOCALAPPDATA%\xxt`，其他 `$XDG_DATA_HOME/xxt`，`XXT_HOME` 覆盖。根下只有 `config.json`、`master.key`、`data/`、`state/`、`logs/`。
- `config.json` 可选：只有用户改过默认值或登录时需要落非默认项才存在。`master.key` 只在 keyring 不可用时出现（`src/creds.rs:207-233`），它解密旧库，不清理。
- 缓存与限流状态都在 `data/xxt.db`（`cache_page`/`cache_negative`/`rate_state`），不建 `cache/` 目录，不写 `state/ui.json` 与 `state/cooldown.json`；`ui_state` 随 TUI 取消删除（D52、D65）。
- 单根内不建 PID 文件，唯一例外是 `state/xxtd.lock`：它同时是 xxtd 的单实例锁与 `study status` 的判活凭据，内容写 pid/window/accounts，进程退出删除。不把锁放 `$XDG_RUNTIME_DIR`，因为那会把写集拆到单根外，重启后也拿不到判活信息。
- 下载与导出是用户产物，落到 `%USERPROFILE%\Downloads\xxt`（其他平台 `~/Downloads/xxt`），`-o` 覆盖；内部根不藏用户文件。
- 命令的允许写集写死在 architecture.md §3.2 的表里；CWD 只读，内部根之外的字节只写 `<temp>/xxt/`（D56：题目资料、验证码图片、暂存）。开库设 `PRAGMA temp_store = MEMORY`，关库时 `wal_checkpoint(TRUNCATE)`，任何 JSON 落盘走同目录 `*.tmp.<pid>` + rename（`src/config.rs:89` 现在的直接 `fs::write` 违反这条）。
- 根目录换路径不允许静默新建：旧根存在而新根不存在时拒绝启动并打印两条绝对路径，或 `xxt account migrate --move` 搬 `config.json` 与 `master.key`（库可从服务端与 keyring 重建，`src/store/schema.rs:4`）。删掉这条的损失：降级到文件主密钥的机器搬完根后旧库解不开，新库是空的，用户看不出发生了什么。
- 删掉它的损失：卸载等于删一个目录这条不成立；用户半年后在 `%APPDATA%` 与 CWD 里各发现一堆来历不明的目录。

## D33 删除 `out/` 与用户产物落点

- 移除 `src/cli/mod.rs:171-173` 的默认 `out`：`download` 的 `--out` 默认改为 `%USERPROFILE%\Downloads\xxt`，代码里不再有 `out/` 这个相对路径。
- `out/m1-isdrag.jsonl` 与 `out/halt-<status>.html` 改到 `state/probe/`，保留期 7 天，由下次写 probe 时按 mtime 自清；不引入 `xxt gc` 这类清理命令。
- halt 正文保留全文，不截 200 字节：2026-12-07 留 200 字节的教训是查不出是哪一层拦的（`src/app/probe.rs:428-431`）。stderr 仍只打印前 200 字节摘要与文件路径。probe JSONL 里含 `enc` 签名，7 天保留期同时是它的泄露窗口，可接受（单机目录，权限随用户）。
- Windows 文件名清洗：替换 `\ / : * ? " < > |` 与控制字符、去掉结尾空格与点、单段 ≤120 字符、全路径 ≤240 字符、保留名前缀 `_`、重名加 `(n)`；完整规则在 architecture.md §3.3。
- 删掉它的损失：改版排查时要重新抓一次页面。代价可接受，因为同类项目的 `chaoxing.log` 每天产 10MB 级日志并塞整段 HTML（`api/logger.py:39`、`api/base.py:651`）。

## D34 AccountGate 六类预算与 strikes（细化 D30；冷却与停摆条款由 D47 取代）

- 位置：`src/run/gate.rs`。proto 只保留端点级重试与错误分类（`crates/xxt-proto/src/transport.rs:305-330` 已经在做），跨端点的账号预算、节奏与 strikes 全在 run 层。先后固定：先 gate 拿许可，再进 transport，transport 内部重试不重新申请许可。
- 六类请求的间隔与 burst 见 architecture.md §12.2，那六个数字是本地初值、不是协议事实：`Media` 的 2100ms 从旧实现 `STUMIDDLE_MIN_INTERVAL=4` 的一半取来（`session.py:50-58`），其余五类是自定且未验证。争议值由 H1/H2 实验裁定，实验挂 roadmap §11 的 M4。抖动 ±40% 只加在 `Page`、`List`、`Media`（900±360、600±240、2100±840），`Auth`、`Binary`、`Write` 固定。
- 跨进程状态落 `rate_state` 表，列定义见 D48（`scope`、`class`、`next_at`、`backoff_until`、`strikes`、`last_hit`）：请求前 `BEGIN IMMEDIATE` 读改写，两个进程不会同时认为「可以发」。不设计 `state/gate.json`。
- **账号级冷却条款已撤销（D47）**：不存在 `class = 'account'` 的全局停摆行，也没有按分钟递增的整体冷却。撞风控只在命中端点写 `backoff_until`（§12.3 第五步），`strikes` 只作该端点的连续命中计数；连续 24 小时无新增命中则归零。
- 锁的作用域只到单次写：study 只在真正发 `multimedia/log` 或作业写请求的瞬间取 `state/write.lock`，取到即发、发完即放；读页面、取图、答题、checkpoint 落库不持锁。其他写命令只在写事务与 POST 期间持锁。代价：两条并发写各自等待，请求数仍是两份；收益：刷课跑几小时不阻塞 `homework submit`。
- `Media` 的 2100ms 取代 `crates/xxt-engine/src/pacing.rs:26` 的 `MEDIA_LOG_PER_SEC = 2`，常量与 `:54-56` 锁住它的测试删除；D9 的「video-log 2 req/s」由本节取代。
- 与 D30 的差异：D30 的「1 req/s burst 3」只保留给 `List` 且间隔改为 600ms，`Page` 与 `Media` 更保守。
- 删掉它的损失：`progress` 扫 42 门课背靠背 84 个请求，数分钟内撞 9010（`docs/design/acceptance/20261207-M2.md:12`），冷却状态又无人持久化，下一条命令继续打。

## D35 零参数即答案

状态：部分废止。`xxt ui` 与 TUI 随 D52 取消，零参数出摘要不实现（保留帮助行为），退出码段由 D55 取代，命令迁移表见 D67 与架构 §14.1。以下原文保留。

- 任何顶层名词不带参数时的输出必须是结果集，不是帮助文本。`xxt` 本身打印今日摘要并退出，不自动进 TUI；`xxt ui` 是进 TUI 的唯一入口。
- 名词优先的代价要明说：现有 clap 结构（`src/cli/mod.rs:98-101` 的 `Hw { command }`、`:182-187` 的 `Exam`、顶层 `Login`）解析不了 `xxt hw`、`xxt hw 高数 3`、`xxt auth login`（旧名，D67 已改为 `homework`、`captcha image`）。子命令改成可选位置参数，旧名留一个版本的弃用别名，映射表在 architecture.md §14.1。
- 退出码 8（需人工处理平台侧拦截）单列：它不是网络失败，也不是协议漂移，与 1、4 分开。细分见 D55（D40 的码值已作废，D50 已 superseded）。
- 删掉它的损失：脚本无法区分「网络抖了一下」与「账号被闩住两小时」，只能靠人读 stderr。

## D36 engine 不依赖 proto，执行器在根 package 的 run 层

- 采纳代码现状（`crates/xxt-engine/Cargo.toml:9-10` 只有 `thiserror`），修订 `docs/design/architecture.md:61-78` 的 `ENG --> PROTO` 与 `:78` 的「engine 只依赖 proto」。
- `JobRecord` 继续只带 `id/state/paused_reason/checkpoint_secs/attempts`；学习通语义由 `src/run/study.rs` 在 `Pool::run` 的闭包里映射。
- 删掉它的损失：engine 要么吃进 reqwest/scraper/aes 整条依赖链，要么文档与代码长期互相否认。

## D37 写侧两段式与 pending intent

- 依次序：取详情 → 写 `pending_writes`（intent + 请求体摘要）→ 发写请求 → **回查**（作业用 `record-list`/`record-detail`）→ 标记已解决。
- 以回查结果作为对用户的结论，POST 的 200 不构成成功。没有 `--yes` 时只做 dry-run 并退出 0。
- 删掉它的损失：超时重放就是重复提交；用户看到「提交成功」而后台仍是未交，这是同类项目 issue 区的主要来源。

## D38 验证码处置（已被 D49 取代，D49 又被 D63 取代）

状态：废止。自动识别路径全部移除，见 D63。

原裁定是「只做人工、不做 OCR」。撤销理由有两条：ZError 已在本机提供视觉通道，自动识别一次的成本从「引入推理库与模型文件」降到「一次回环 HTTP 请求」；9010 的图片验证码是 4 位字母数字，识别失败有明确的回退路径（人工输入），不会卡死。保留一条历史结论：xxt 不内置 OCR 模型，任何识别都走外部视觉服务，识别率的好坏由服务方与平台改版决定，xxt 不承诺。

现行口径见 D63：验证码图片物化后交给外部 Agent，人用 `xxt captcha image` 取图、用 `xxt captcha answer` 回填。

## D39 TUI 三列 + 快照启动（已废止：D52 取消 TUI）

状态：废止。`ui_state` 表不进 schema，键位与快照测试全部取消。

- `docs/design/architecture.md:592-637` 的「三屏」改为单屏三列：左上下文、中列表、右详情，底部一行常驻状态。
- 快照存 `ui_state` 表（不是 `state/ui.json`）：一行一视图，JSON 列，整表上限 256KB；左栏 40 门课、中栏 200 行、右栏正文 20KB，超出按这个顺序截断并标 `truncated`。启动读快照出首帧，网络刷新在后台，按键不被网络阻塞；无快照时首帧显示空状态加 `r` 重试。
- 键位：`1`-`5` 对应作业、课程、通知、课表、考试；`tab` 换栏、`j/k` 移动、`enter` 详情、`esc` 退层、`?` 键位表、`q` 退出。
- 不做自定义键位文件、不做鼠标、不做秒级刷新的面板。窄于 100 列降为两列（80 列时中栏约 30 列，中文 15 字），宽度用 `unicode-width` 计算；首帧耗时用 `XXT_TRACE_FRAME=1` 打印，验收读这个数。
- 删掉它的损失：冷启动要等一轮网络往返；中文课程名按字节宽度排版会让每行错两格。

## D40 退出码重定（取代 D8 的数值映射；本条的码值已被 D55 取代）

- 0 成功；1 传输或网络重试后失败；2 用法错误；3 未登录或登录态失效；4 协议漂移或解析失败；5 写结果未确认；6 选择歧义；7 多项部分失败；8 需人工处理平台侧拦截；130 SIGINT。8 的内部细分由 D50 定义。
- D8 的 Auth=2、Captcha=3、Risk=4 作废：`src/cli/exit.rs:30-36` 按本表重写，`src/app/read.rs:1033-1036` 里 9010 走 3 的路径改到 8。错误信封的 `type` 仍然区分 Auth 与 Captcha，要细分时看 type。
- 2 从「Auth」改成「用法错误」是必要的：脚本里 `case $? in 2)` 现在会去重登，而重登对用法错误毫无用处。
- `architecture.md` §8 的映射表已按本表重写，D8 的索引描述由 D40 与 D50 承接。
- 删掉它的损失：4 与 8 合并会让「升级 xxt」与「等两小时」两个动作不可区分。

## D41 读侧 SQLite 快照缓存

状态：部分修订。`ui_state` 由 D52、D65 删除，目标表数 7；`cache_page`、`cache_negative`、`rate_state` 与 TTL 条款仍生效。

- 服务端仍是权威：快照只带 `fetched_at` 与 TTL，过期即视为没有。`--fresh` 强制联网并回写，`--offline` 只读快照，无快照时退出码 1（表示需要网络），`--max-age` 单次覆盖。
- TTL：课表 / 课程 / 章节 / 资料 6 小时，考试 30 分钟，作业 5 分钟，通知 3 分钟。写操作与提交前的详情永远 fresh，`--offline` 下写命令退出码 2。
- 表在 `data/xxt.db`（`cache_page`、`cache_negative`），不产生散文件；负缓存只记「这个读结果已知不存在或不可用」的短 TTL（`not_found`/`gone`），不存正文，也不承担退避：captcha、401、403 一律归 `rate_state.backoff_until`（D48）。
- 这条修订 D3：表数 5 → 8（删 `answer_cache`，加 `cache_page`、`cache_negative`、`rate_state`、`ui_state`），其中 `ui_state` 已由 D52、D65 删除，目标表数 7；D3 列的「离线仪表盘、二次打开的秒级提速」从已接受损失变成目标；新的代价是多一套失效逻辑，用 TTL 与 `--fresh` 控住。
- 删掉它的损失：热路径每次都要整轮请求（`xxt` 冷启动 3+2N，N=2 时 7 个），按 D34 的间隔光是等待就要数秒；缓存把重复调用压到 0 个请求。

## D42 AI 适配层：`src/ai` 与 `ZErrorAnswerer`（已废止：D52）

状态：superseded。`src/ai`、`ZErrorAnswerer`、`/query` 契约全部移除，xxt 不连接任何模型后端。

- 新增 `src/ai` 模块，不新增 crate、不新增 bin。职责：题型归一化成 `QuestionBundle`，调一个 `AnswerSource`，产出 `AnswerDraft`。`ZErrorAnswerer` 实现 engine 的 `AnswerSource`，是首个实现（`crates/xxt-engine/src/port.rs:70-72`）。
- trait 入参是 engine 自己定义的普通数据 `AnswerQuestion { title, options, kind, image_urls, source }`（字段表见 architecture.md §5.1）：`image_urls` 只带 URL，不带字节，所以 engine 不依赖 proto、不发请求；图由 `ZErrorAnswerer` 自己经 Binary gate 拉。现状 `AnswerQuery`（`port.rs:51-59`）只有 `stem/kind/options`，M3 按上表改名并扩字段。
- 首选通道：本机 `POST http://127.0.0.1:<port>/query`。端口只有一套口径：默认 3000（`src/services/app/settings.ts:88`），启动时按 `--ai-url` → `zerror config get network.serverPort`（子命令名未验证，§12.3）→ `/api/status` 探 3000 与 8080 的顺序解析；8080 只是 GUI 设置对话框的回退值（`PortConfigDialog.vue:93`），不当第二真相。三路全失败退出码 1，提示先启动 ZError 桌面进程。成功判定 `code == 1`（`src-tauri/src/types.rs:210-234`）。进度用 `Accept: text/event-stream` 的六段（`src-tauri/src/server/query_progress.rs:8-21`），只作展示，不参与答案判定。
- `zerror-cli` 只作探测与工具补充，不作图片题主路径：`agent.run` 只收 `text` 与 `sessionId`（`src/services/cli/contracts.ts:42`），图片与附件进不去。
- 不碰内部 `/rpc`：随机端口加每次启动轮换的 64 位十六进制 Bearer（`src-tauri/src/cli/client/transport.rs:108-141`、`src-tauri/src/cli/broker.rs:163-181`），是未公开实现细节，跟着发版改。
- xxt 不保存任何模型密钥，不接管 ZError 的模型、搜索与题库配置；xxt 只看到返回的答案文本。
- 删掉这条的损失：三个入口各写一遍 HTTP、超时与占位符处理，图片题的做法分叉三份。

## D43 三个入口共用 `AnswerService`，Agent 走 CLI 契约（已废止：D52、D54）

状态：superseded。「共用服务层」作废；「Agent 走 CLI 加 `--json`」这条方向被 D54 继承并收紧为十一份 schema。

- CLI、TUI、外部 Agent 共用同一个 `AnswerService`；入口只决定「谁来触发」和「输出到哪」，不重写业务。
- Agent 不新增 MCP 服务：`xxt ... --json --no-input`，配稳定退出码。`--json` 的字段名只增不改；`--no-input` 遇交互直接退出（验证码 8、歧义 6、确认 2），不等 stdin。
- MCP 进 backlog。理由：MCP 要一层协议适配、工具表与生命周期管理，收益只是省一次子进程调用；`--json` 已是可脚本化的机器接口。
- 删掉这条的损失：多一层需要长期跟随规范改版的协议面，且三处入口各长一套答案处理。
- 待 spike：agent 框架对「stdout 为单个 JSON 对象」的容忍度；流式命令（`study watch`）一行一对象，与非流式形态不同，需实测。

## D44 `QuestionBundle`：多模态在 xxt 侧归一化（已废止：D52、D57）

状态：superseded。`QuestionBundle` 与 `[图片N]` 占位符作废，改用 `[asset:aN]` 与 asset-manifest（D57、D58）。

- 题干与附件在 xxt 侧归一化成 `QuestionBundle`（字段表见 architecture.md §5.2），后端只看到文本与 base64 数组。
- 图片：URL 经 Binary gate 拉取，内存转 base64，按 `[图片N]` 占位符给 ZError。占位符与数组顺序不一致时整题判 `unsupported`，不猜。
- 文档：docx/pdf/xlsx 在 xxt 侧抽文本（`/query` 无附件入参），拼进 `suggestion_title` 的「附件正文」段。
- 音频：走独立 `Transcriber` 端口，优先可配置的 OpenAI 兼容 `POST /audio/transcriptions`；字节入内存，不落临时文件；未配置即 `unsupported` 并转 manual，不假装支持。
- 视频内题目：可选 ffmpeg 从 stdin 读、stdout 出帧，转 base64；一题最多 6 帧，均匀抽样。
- 扫描版 PDF 与图片型附件的 OCR 标 spike，首版只对没有文本层的附件报 `unsupported`，不承诺识别率。
- 删掉这条的损失：每种题型各写一套输入拼装，图片、音频、附件的失败方式散在三个入口，且临时文件会跑进 `%TEMP%`。

## D45 ZError 的缺陷与硬依赖（已废止：D52）

状态：superseded。下表只作历史证据；xxt 不再接入 ZError，端口探测、`autoAddToQuestionBank`、SSE 阶段全部移出交付面。

| 缺陷 | 影响 | xxt 的处置 |
|---|---|---|
| 附件无入参 | `/query` 没有任何文件字段 | xxt 侧抽文本（D44） |
| 无 ASR | `QueryRequest` 无音频字段，全仓 grep `whisper/speech/transcri` 无相关命中 | `Transcriber` 端口，未配置即 unsupported |
| 视觉模型必须在 GUI 指定 | `urlQuestion.ts:418-428` 在 `globalSelectedVisionModel` 为空时直接报错 | `xxt ai` 显示「未知」，图片题失败即降级；文档写明必须在 ZError 桌面里先选 |
| 无 headless | 全仓 grep `headless` 零命中，服务由前端 `invoke('start_server')` 触发（`src/services/cli/handlers/server.ts:10`） | 硬依赖：必须有桌面进程常驻；服务端与 CI 里没有这条路，写进 doctor 与 `xxt ai` |
| `/query` 无鉴权且 CORS 全开 | `http.rs:490` 的 `allow_any_origin` | xxt 只连回环地址，不监听、不代理、不转发 |
| 最坏 180/210 秒 | `server/model.rs:7-25` 的预算：文本 180 秒，图片与 URL 题 210 秒 | 客户端超时 240 秒，串行 1；考试场景靠 SSE 阶段给进展 |
| `autoAddToQuestionBank` 默认 true | `settings.ts:80`，每次提问都沉淀进用户 ZError 题库 | xxt 只提示 `zerror config set autoAddToQuestionBank false`，不承诺控制；能否用 CLI 关掉待 M3 实测（roadmap §11） |
| SSE 只有阶段级进度 | `query_progress.rs` 六段，没有逐字输出 | UI 只显示阶段与耗时，不伪造打字机 |
| 答案返回选项正文 | 下游按字母匹配会错 | xxt 自己做正文到字母的映射，失败标 `needs_review`（architecture.md §5.4） |
| 模型与题库是全局状态 | CLI 只能设 `answer/summary/agent` 三种角色（`contracts.ts:23`），视觉不在其中 | xxt 不接管，也不提供按请求选模型的开关 |

- 删掉这张表的损失：用户按「ZError 能答题」的直觉配好，第一次图片题或第一次音频题才撞墙，且报错来源在另一个进程里。

## D46 AI 答案先进 draft，提交仍走两段式（已废止：D59、D61）

状态：superseded。`AnswerDraft` 作废，外部答案以 `xxt.answer-set/v1` 进入，先校验出 `xxt.write-preview/v1` 再 `--yes`（D59、D61）。

- AI 产出是 `AnswerDraft`，只存在于内存与 stdout/`--json`，不落库、不落盘。
- 只有 `--yes` 才进入两段式：写 `pending_writes`（intent 与请求体摘要）→ 发写请求 → 回查 → 标记已解决（D37）。
- 刷课弹窗题与章节测验没有交互预览：`study` 命中 `quiz` 任务点时直接走 `AnswerSource`，写库的只有任务状态与 checkpoint。
- 答案不落库：`answer_cache` 删除后不复活，一次命令内只做进程内 memo。
- 删掉这条的损失：模型答案被当成事实直接写进服务端；或答案缓存长成第二真源，与服务端成绩对不上时无法解释。

## D47 风控五步，删掉全局冷却（取代 D34 的冷却条款）

- 顺序固定：防触发 → 纠因 → 换路 → 验证 → 端点级退避。每步的具体动作见 architecture.md §12.3。
- AccountGate 继续存在，只按端点与类别管理自适应节奏；不做账号级全局停摆，不存在 `class = 'account'` 的行。
- 9010 只对命中端点记 backoff（实证案例 `visit/stucoursemiddle`）；先服务 TTL 内的旧快照与已实证路由，再按可配置探测间隔恢复；其他命令不受影响。
- 挑战页立即走验证码解决路径，不等冷却。
- CDN 403 先修 Referer；3xx 到登录页走重认证；`/work/validate` 返回 `status=1` fail fast。写操作仍不重放。
- 删掉这条的损失：一次 9010 冻结整个客户端，包括与风控无关的 notice、pan、下载与本地查看；用户也分不清「账号被闩住」与「服务不可用」。

## D48 `rate_state` 语义与七张表（D65）

状态：部分修订。`rate_state` 列语义保留；目标表数 7（`ui_state` 删除），其余由 D65 定案。

- 表的列：`scope`、`class`、`backoff_until`、`strikes`、`last_hit`，外加一个 `next_at` 节奏游标（原 `last_at` 与 `next_at` 一对压成一列，只表达「下一次最早可发时刻」）。
- `scope` 取 `class:<Class>` 或 `endpoint:<id>`；`class` 只用于选节奏，不用于停摆；`backoff_until` 只出现在 `endpoint:` 行。
- 表数确定 7（D65 再删 `ui_state`）：`profiles`、`jobs`、`pending_writes`、`control`、`cache_page`、`cache_negative`、`rate_state`。`answer_cache` 删除，迁移走 `SCHEMA_VERSION = 2`，`pending_writes.intent` 走 3。
- 表数算术：5 − 1 + 4 = 8，再减 `ui_state` 得 7；全文按 7 统一。完整 DDL 在 architecture.md §13.1。
- 四张新表逐张回答「删掉会损失什么」（`ui_state` 已随 D52 废止，保留记录）：
- `cache_page`：每次读都打真站，进度、课表、作业列表的 TTL 快照消失，断网时 `xxt schedule today` 直接空掉。
- `cache_negative`：已知不存在或不可用的读结果每次重试都真的发一遍请求，碰上全量扫描就是同一页面重复打 N 次；它只管读，不管退避（退避在 `rate_state`）。
- `rate_state`：跨进程节奏消失，CLI 与 xxtd 同时发请求时各自的 `next_at` 互不可见，`strikes` 也无处累计。
- `ui_state`：TUI 首帧必须等网络，150ms 出帧这条承诺作废；不从 `cache_page` 渲染的理由是页面 JSON 与视图不是一一对应，首帧要解析 N 个端点缓存才能拼一屏。
- `cache_negative` 与 `rate_state` 分工固定：前者管「读结果已知不存在」（短 TTL，读用例查），后者管「何时允许发请求」（gate 查，含 `backoff_until`）。captcha、401、403 只进 `rate_state`，不进 `cache_negative`，避免长出两条冷却路径。
- 删掉这条的损失：表数算不清，下一轮修订继续在 8 与 9 之间漂，迁移脚本跟着漂。

## D49 9010 端点退避与 `CaptchaSolver`（已废止：D63）

状态：superseded。端点退避条款被 D47 与架构 §12.3 继承，`CaptchaSolver` 删除，验证码改成交接契约（D63）。

- 退避只写命中端点：`backoff_until = now + probe_after`，`probe_after` 默认 60 秒、连续命中 ×2、上限 1800 秒；连续 24 小时无新增命中则 `strikes` 归零。探测间隔可配（`config.json` 的 `gate.probe_after_secs`）。
- `CaptchaSolver` 是一个端口，第一实现用视觉模型（可接 ZError `/query` 的 `images`，前提是视觉模型已配），也可以是独立视觉 HTTP。最多自动尝试 2 次，失败进入 `xxt auth verify` 手工输入。
- 验证成功后由调用方重试读请求。写请求不自动重放，也不凭挑战拦截判为「确定未写入」；已发出且结果未知的写仍落 pending，验证码解决不改变这条。
- 验证码失败不消耗写重试预算，也不触发账号级停摆。
- 退出码 8，提示 `xxt auth verify`；失败 2 次后 job 停在 `paused(captcha)`。
- 删掉这条的损失：挑战页把整条命令卡死等人开浏览器，或反过来用重试硬撞，把一次验证码拖成账号标记。

## D50 退出码 8 改义（修订 D40；已被 D55 取代）

状态：superseded。全部码值按 D55 重定，8 的含义收窄为「平台侧挑战，需要人交答案」。

- 8 的含义从「冷却中或需人工验证」改成「需人工处理平台侧拦截」。`type` 分两种：`Captcha`（验证码，可当场解）与 `AccountFlag`（`/work/validate` 返回 `status=1`，账号被平台标记，重试与重登都无效）。
- 冷却不再是任何退出码的触发条件。D40 表里除 8 之外的码值不变。
- `AccountFlag` 走 fail fast：不重试、不自动换账号、不自动重登，stderr 一行说明账号状态，用户自己决定下一步。
- 删掉这条的损失：脚本把「等 60 秒再试」与「这个账号废了」当成同一个动作，重试循环会把一个账号问题放大成整批失败。

## D51 写集与命令面补 AI（已废止：D52、D56）

状态：superseded。写集规则由 D56 重写（临时文件进 Temp、内容寻址），命令面的 AI 组取消。

- 写集（架构 §3.2 的表同步补四行）：AI 请求与响应不落盘；图片、音频、附件字节只在内存或用户显式 `--out` 的目录；转写与抽帧不写 `%TEMP%`，走内存 body 与 stdout 管道；ZError 自身题库写入属于外部应用状态，xxt 只能提示 `autoAddToQuestionBank`，不能承诺控制。
- 命令面：`xxt ai`（后端、地址、视觉、转写、抽帧状态）、`xxt ai ask <问题>`（单轮问答）、`xxt hw <课程> <序号> answer`、`xxt exam <课程> <序号> answer`；`brush` 遇到 `quiz` 任务点自动走 `AnswerSource`；TUI 详情页 `a` 键对当前题调 AI，右栏显示 SSE 阶段。
- 旗标三个：`--ai`（本次启用，默认取 `ai.backend`）、`--ai-url`（只接受回环地址，非回环退出码 2；端口探测顺序见架构 §5.3）、`--ai-timeout`（默认 240 秒，接受 30 到 600 秒，越界退出码 2；低于 240 不拒绝，只在 human 输出与 `--json` 的 `warnings` 数组里提示「可能早于 ZError 最坏预算返回」）。全仓只有这一套口径。
- 不加的旗标：`--ai-model`（模型是 ZError 全局状态，xxt 不接管）、`--ai-key`（xxt 不存密钥）。每个不加的旗标都要说清原因，否则下一轮又会被加回来。
- 删掉这条的损失：AI 产物落进临时目录，卸载后残留；agent 靠猜退出码与输出形态。

## D52 xxt 是协议适配层，不是答题大脑（新增，取代 D13、D39、D42 到 D46、D51）

- 删除内置答题链：`AnswerService`、`ZErrorAnswerer`、`Transcriber`、`CaptchaSolver`、`src/ai`、题库适配、`xxt ai`、`xxt aipractice`、TUI，全部不进交付面。保留的能力是四件：学习通协议、题目与资料提取、asset 物化、answer-set 校验与两段式写入。
- 外部 Agent 与 xxt 之间只有一条通道：进程边界上的 CLI 加严格 JSON。没有 MCP 服务端，没有回环 HTTP，没有 socket，也没有共享内存。
- ZError 一句历史结论：GUI 绑定、无 headless、无音频通道。外部 Agent 若需要可自行调用，xxt 不代劳，也不探测它的端口。
- 删掉这条的损失：三个入口各写一遍 HTTP、超时与占位符处理；xxt 每次发版都要跟随外部模型 API 与 ZError 的内部改动；临时文件、密钥与模型配置混进协议层。

## D53 schema 是一等交付物

- 十一份 `schema_version`，v1 形状：`xxt.question-set/v1`、`xxt.asset-manifest/v1`、`xxt.answer-set/v1`、`xxt.write-preview/v1`、`xxt.write-result/v1`、`xxt.captcha-challenge/v1`、`xxt.captcha-answer/v1`、`xxt.captcha-result/v1`、`xxt.job-status/v1`、`xxt.operation-result/v1`、`xxt.error/v1`。字段表在架构 §4 到 §10 与 §14.2。
- 没有专属字段集的命令只用 `xxt.operation-result/v1` 与 `xxt.job-status/v1`（架构 §4.5），文档里不许出现表外的 `schema_version`；`schemas/` 少一份就是缺陷。M2 的读命令原来输出裸数组，没有 `schema_version`，按本条包进 `data.items`，元素键集不变，parity 与验收命令随之取 `.data.items[]`。
- v1 一律 `additionalProperties:false`。未知字段、未知 `schema_version`、相对路径、重复 qid、多出来的 qid 一律拒收，退出码 2，不落任何写。
- `schemas/` 落机器可读 JSON Schema，`src/contract` 持有同一份字段表；两者用 `tests/fixtures/contract/` 的 golden fixture 比对，一致性由一条测试断言（架构 §15.1）。
- 版本策略：v1 内字段只增不改；要改语义时新开 v2，旧版本继续接受一个里程碑周期。原因是外部 Agent 的发版节奏不在 xxt 手里。
- 删掉这条的损失：字段靠口口相传，调用方靠试错；一次字段改名就静默丢答案，而且退出码还是 0。

## D54 stdout/stderr 契约

- `--json` 时 stdout 只放对应 schema 的 JSON，不出现任何非 JSON 字节，包括 warning、进度与弃用提示。人读诊断、进度、warning 走 stderr。流式命令（`study probe`、`study watch`）一行一个完整对象，行内自带 `schema_version`。
- 错误也必须是 `xxt.error/v1` 对象，出现在 stdout，同时设置退出码。调用方不许靠 stderr 文本分支。
- 同一命令的 `--json` 输出不含时间戳、pid、耗时等易变字段，`write-result.submitted_at` 除外（它是业务事实）。
- 删掉这条的损失：Agent 要同时解析 stdout 与 stderr，一次 warning 就把 JSON 解坏；错误分类只能靠匹配文案，平台一改文案就全错。

## D55 退出码重定（取代 D40、D50 的数值映射，也与当前代码冲突）

| 码 | 语义 | `type` |
|---|---|---|
| 0 | 成功 | `Ok` |
| 1 | 传输或内部错误 | `Transport` |
| 2 | 用法错误，含 answer-set 与 artifact 校验失败 | `Usage`、`InputInvalid` |
| 3 | 未登录或登录态失效 | `Auth` |
| 4 | 协议漂移或解析失败 | `ParseDrift` |
| 5 | 写结果不确定 | `WriteUncertain` |
| 6 | 目标歧义（课程名或序号命中多条） | `AmbiguousTarget` |
| 7 | 部分成功（asset 部分失败、题部分未答） | `PartialResult` |
| 8 | 平台侧挑战，需要人交答案 | `Captcha` |
| 9 | 等外部答案（刷课 quiz） | `WaitingExternalAnswer` |
| 10 | 9010 命中且端点退避未到期 | `RiskControl` |
| 130 | 中断 | `Interrupted` |

- 这条明确 supersede 当前代码：`src/cli/exit.rs:12-37` 现在是 `0/1/2 Auth/3 Captcha/4 Risk/5 Unconfirmed/130`，本表的 Auth=3、Captcha=8、RiskControl=10 与新增的 2/6/7/9 全部不同。`tests/exit_codes.rs:11-53` 锁的是旧码，实现期按本表重写并同步测试。
- 2 从 Auth 改成用法与输入校验是必要的：脚本里 `case $? in 2)` 现在会去重登，而重登对答案包写错毫无用处；把「答案包错」与「没登录」混在一个码里，Agent 的重试策略只能是错的。
- 9 单独成码，是因为它需要 Agent 做事（生成答案），而 5 与 10 需要人或时间。混在一起，Agent 会对着一个等答案的 job 反复重试。
- 删掉这条的损失：调用方认错每一个错误类别，把「等答案」当「网络抖动」重试，把「账号失效」当「参数错」直接放弃。

## D56 临时文件与 asset 物化

- 根是 `std::env::temp_dir()/xxt/`，`XXT_TMP` 可覆盖；子目录至少 `assets/`、`captcha/`、`probe/`、`staging/`；Unix 上目录 0700、文件 0600。
- asset 内容寻址：`assets/<sha256>.<ext>`；原始文件名只进 manifest 的 `filename`，不进路径。扩展名按 mime 推断，推断不出用 `bin`。
- 只有显式物化命令（`homework files`、`exam files`、`study start` 的物化阶段）与 `captcha image` 写文件；`captcha image` 写的挑战图不随命令删除，留到 `temp clean`、OS 清 Temp 或被同一 `challenge_id` 覆盖，否则 Agent 读不到图；CWD 零写入；`probe` 输出默认也在 Temp 的 `probe/`，除非用户显式给 `--report`。
- `xxt temp clean --older-than 7d --json` 清理；OS 也可能清 Temp，所以每次使用前必须重新 `stat` 与复算 sha256，不匹配即记 `failed`，退出码 7，不猜内容。
- 用户显式 `--out` 或报告路径属于用户产物，不受隐式临时文件规则约束。Agent 传来的 artifact 是输入文件：xxt 只读、不复制进私有目录、不删除；需要 staging 时只建在 Temp。
- 删掉这条的损失：卸载后残留、同名附件互相覆盖、中文文件名与保留名炸路径、临时字节被算进用户备份。

## D57 question-set 字段级

- 顶层五字段：`schema_version`、`target`、`content_format`、`questions`、`assets`。`target.kind` 取 `homework`、`exam`、`study_quiz`，并按 kind 带课程、作业、考试、job 标识（字段表见架构 §5.1）。
- `content_format` 固定 `plain_text_asset_refs_v1`，正文规范化七条写死在架构 §5.5：HTML 归一为纯文本、段落 `\n\n`、`<br>` 变 `\n`、asset 用 `[asset:aN]` 保位、填空规范成 `【1】`、不输出原始 HTML。
- `Question` 八字段：`qid`、`number`、`kind`、`answer_type`、`stem`、`options`、`response`、`children`。`options[]` 必须同时给 `key`（提交用）与 `label`（页面显示字母），`randomOptions` 下两者可能不同。
- `response.type` 七值：`choice`、`multi_choice`、`judge`、`fill_blank`、`text`、`composite`、`unsupported`。未知 `answer_type` 保留原码到 `response.raw_type` 并标 `unsupported`，不许压成 `text`。
- `answer_type=19` 是组合题，`children[]` 每项有 `id`（子题 uuid）、`number`、`kind`、`answer_type`、`stem`、`options`、`response`；子题不再嵌套；父题可以挂 audio asset。
- `AssetRef` 十一字段与八个 role 见架构 §5.6；question-set 阶段 `bytes`、`sha256` 为 null，`status` 固定 `referenced`，不给 `path`。
- 删掉这条的损失：题干图片与音频在解析时静默消失，听力题只剩一句 based on the following news item；`randomOptions` 下选项与字母错位；新题型被当简答提交，平台回 200 而题是空的。

## D58 asset-manifest 字段级

- 顶层四字段：`schema_version`、`target`、`assets`、`stats`；`target` 与 question-set 逐字段相等。
- 每项十三字段：`id`、`qid`、`child_id`、`role`、`option_key`、`source`、`status`（`materialized` 或 `failed`）、`path`、`filename`、`mime`、`bytes`、`sha256`、`error`。`option_key` 让选项图片不必回 question-set 做 join，`source` 让 manifest 单读时能知道字节从哪来。
- `path` 必须是绝对路径且位于 Temp 根下；`failed` 项 `path`、`bytes`、`sha256` 为 null，`error` 给原因。
- 部分失败整体仍输出完整 manifest，退出码 7；全部成功 0；`stats` 至少有 `requested`、`materialized`、`failed`、`bytes`。
- 删掉这条的损失：调用方不知道哪些文件成功，只能全量重试；重试又可能触发一次 9010。

## D59 answer-set 字段级

- 顶层三字段：`schema_version`、`target`、`answers`。`target` 必须从 question-set 逐字段复制，任一字段不等即拒收（退出码 2）。只比 qid 会漏掉「同一份答案贴到另一门课」。
- 六种 tagged union 与约束（架构 §7.2）：`choice` 恰好 1 个 key；`multi_choice` 至少 1 个、去重、由 xxt 排序；`judge` 布尔；`fill_blank` 的 `blanks` 是 `{index, text}` 且 index 从 1 起；`text` 是纯文本加可空 `artifacts`；`composite` 的子答案用 `id` 不用 qid，类型只允许五种基础类型。
- `artifact` 五字段：`kind`（`image`/`file`）、绝对 `path`、可选 `filename`、`mime`、`sha256`。校验顺序固定：存在、普通文件、非空、上限 200MiB、sha256（若给）、扩展名与 kind 不冲突。
- 缺题默认失败，只有 `--allow-partial` 放行缺题；多出来的 qid 永远失败；artifact 失败即使在 `--allow-partial` 下也不降级。
- 删掉这条的损失：答案贴错作业、单选多选混淆、填空整体错一位、附件交成空文件，而平台全部回 200。

## D60 附件上传与答案嵌入

- 作业与考试共用 `POST /upload-ans/ueditorupload/attachment`；query 五参 `uploadtype=work`、`source=1`、`enc2={uploadEnc}`、`t={uploadTimeStamp}`、`uid={userId}`；multipart 带 `upfile` 与 `name`/`type`/`lastModifiedDate`；`Referer` 为作答页；上限 200MiB；成功判定 `state` 大写等于 `SUCCESS`，`objectid` 缺失时从 `url` 的 `/star4/` 或 `objectId=` 截取。
- 凭据来自作答页隐藏域，与页面绑定。提交前必须重新拉作答页与 `uploadEnc`，不得跨作业复用。dry-run 绝不上传，上传本身是写操作。
- 嵌入形式固定两种：图片 `<img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/{objectid}/origin.png">`（class 照抄 `upload.py:56-60`，平台渲染是否依赖它未验证，不省）；非图片 `<a href="/mooc-ans/ueditorupload/read?objectId={objectid}">{filename}</a>`。不用 iframe 或文件卡片，因为没有已交样本证明它能过 validate。
- 删掉这条的损失：附件被拒、答案里出现空链接、复用旧 `enc` 导致 403，而错误文案与 `enc` 毫无关系，排查会走错方向。

## D61 两段式在新契约下的形态

- 顺序写死：answer-set 校验 → 重拉作答页 → `/work/validate` → 逐题比对 qid 与 answer_type → `write-preview`（dry-run 到此为止）→ `--yes` → 上传 artifact → 落 intent → POST 提交 → 回查 → `write-result`。
- POST 不重放。3xx 跳登录页判为确定未写入；5xx、超时、非 JSON 判为不确定，落 `pending_writes`，进 pending 恢复。响应断连后不盲目重试。
- journal 记录每个 artifact 的 `objectid` 与嵌入 HTML 摘要。重发时不能重新上传一份，否则服务端留两份孤儿附件。
- 验证以重新读取页面或列表为准，不以 POST 回执为准。列表与详情冲突时降级 `unknown`，退出码 5。
- 删掉这条的损失：重复提交、双份孤儿附件、把 200 当成功，以及一次断网之后再也说不清作业到底交没交。

## D62 刷课改为外部答案注入

- `AnswerSource` 语义改为读外部预载答案，xxt 内部没有任何实现调用模型，也没有第二个答案来源。`AnswerQuery` 至少带 `qid`、`answer_type`、`kind`、`stem`、`options`；材料理解发生在 engine 之外。
- 命中 `quiz` 任务点且无预载答案时：先 checkpoint，把该任务点题目写成 question-set 输出，退出码 9，job 停 `paused(manual)`。
- 恢复唯一入口是 `xxt study answer <job-id> --input answers.json --json`，输出 `xxt.job-status/v1`（job 回到 `queued`），不提交也不回查。`study resume` 保留给不需要新答案的暂停，不接受答案文件；不并存 feed 与 resume 两套词。
- 删掉这条的损失：刷课到章节测验就卡死，或者反过来把外部答案直接当成事实写进平台而没有校验与回查。

## D63 验证码改成交接契约

- 删除 `CaptchaSolver` 与一切自动识别（含 OCR 与滑块）。挑战页到达时物化图片，输出 `xxt.captcha-challenge/v1`（`challenge_id`、`endpoint`、`reason`、`image`、`expires_at`），退出码 8。
- 图片落 `<temp>/xxt/captcha/<challenge_id>.png`，命令结束不删：Agent 是在命令返回之后才读这张图，删了交接就断了。它与其它临时产物同寿命，由 `xxt temp clean`、OS 清 Temp 或同一 `challenge_id` 覆盖来处理。
- 人或 Agent 返回 `xxt.captcha-answer/v1`（`challenge_id`、`text`），由 `captcha answer --input` 校验：`challenge_id` 必须匹配，`text` 1 到 8 字符；成功输出 `xxt.captcha-result/v1`（`challenge_id`、`endpoint`、`verified`、`notes`、`hint`）；`notes` 是人读的下一步说明，不再有 `replayed` 计数。
- 读请求验证成功后由调用方重试。写请求一律不自动重放：即使挑战拦在业务写入之前，也不当作「确定未写入」的依据，因为写集还会扩大、这个顺序假设未验证；调用方要重新执行 `homework submit` 或 `exam submit`，让命令重新拉页、重新校验、重新生成写计划。已发出且结果未知的写仍按 `write_uncertain` 落表。
- 删掉这条的损失：无头环境卡在挑战页等人开浏览器；或者用重试硬撞，把一次验证码拖成账号标记。

## D64 考试复用同一契约，提交映射不承诺

- 考试侧 `exam questions`/`exam files`/`exam submit` 与作业同形，`target.kind=exam`，`work_id` 为 null，`exam_id` 有值。
- 已知差异：考试选项选择器是 `span.addChoice[data]`，组合子题字段名是 `answer{qid}{uuid}`；参考实现只做浏览器内点击，不直接 POST（`exam.py:202-248`）。
- M7 只做取证与只读契约，提交路径一律标未验证，不声称已完成。考试提交映射（组合子题字段 `answer{qid}{uuid}`）在作业侧没有对应字段，架构 §8.1 的表里不写它，只在 §16.3 登记为未验证；M7 之前不出验收命令。
- 删掉这条的损失：把作业字段名直接套到考试，交出一份空的整卷，而且退出码是 0。

## D65 存储七张表与模块划分

- 目标表七张：`profiles`、`jobs`、`pending_writes`、`control`、`cache_page`、`cache_negative`、`rate_state`。删除 `answer_cache`（答案不落库）与 `ui_state`（TUI 取消）。
- 当前代码只有五张（`src/store/schema.rs:9-67`），`cache_page`、`cache_negative`、`rate_state` 是实现缺口，M3 动工前补齐（架构 §13.1 有完整 DDL）。
- 模块：`src/contract/` 管 schema 类型与校验；`src/app/` 下分 `questions.rs`、`assets.rs`、`answers.rs`、`write.rs`、`temp.rs`、`captcha.rs`、`study.rs`、`exam.rs`，读侧沿用 `read.rs`、`account.rs`、`probe.rs`、`replay.rs`。删除 `src/ai`、`src/tui`、`src/answerer`。
- `proto` 负责解析并保留 asset 引用、options key、composite 结构；`engine` 只认识外部答案注入，不依赖 proto 的解析细节。
- 删掉这条的损失：缓存与限流状态无法跨进程共享；challenge 与答案校验散在 cli 里，每个命令各写一遍。

## D66 AI 实践只做取证；ZError 与 TUI 的处置

- AI 实践只是学习通平台的一种任务类型，不代表 xxt 内置 AI。无协议证据前不实现命令，M8 只留取证方法、抓包记录与结论（可行或不可行）。
- ZError：不接入，不探测端口，不读写它的配置。历史结论一句：GUI 绑定、无 headless、无音频通道。
- TUI：取消，不保留只读模式，不做 `--attach` 类入口。人类入口就是 CLI。
- `ZErrorAnswerer`、`Transcriber`、`CaptchaSolver`、`xxt ai ask` 四个名字不再出现在设计正文，只允许作为本文件的废止记录。
- 删掉这条的损失：M8 变成「猜一个端点然后写命令」，把一个没有证据的功能做成一半，下一次修订还要再拆一遍。

## D67 命令命名：homework / study / files / submit / captcha / temp

- 旧名的问题不是风格。`hw` 是缩写，`brush` 是「刷」的直译，`tmp`、`gc` 是实现词，`hw answer` 让人以为 xxt 在答题。命令是外部 Agent 唯一见到的接口，名字错了，调用方只能靠猜。
- 命令面迁到「资源 + 动作」的全词形态：`xxt course list|progress|chapters|materials|download`、`xxt notice list`、`xxt schedule today|next|week|export`、`xxt cloud-drive list`、`xxt homework questions|files|submit`、`xxt exam questions|files|submit`、`xxt study start|plan|pause|resume|status|pending|watch|answer`、`xxt captcha image|answer`、`xxt temp clean`、`xxt account status|migrate`。逐条理由与旧名对照表在 architecture.md §14.1。
- `files` 取代 `assets`：用户与 Agent 拿到的是本地文件路径，`asset` 是协议术语，留在 question-set 与 asset-manifest 的字段里（D57、D58）。两者是同一件事的两面，不是两套概念。
- `homework submit` 取代 `hw answer`：xxt 不生产答案，只把 answer-set 交给平台。`study answer` 保留，因为它给暂停的任务喂答案，不直接提交整份作业。
- `study` 取代 `brush`：`brush` 语义为空；`study` 指把章节任务点跑完（视频、音频、文档、阅读、测验），不表示模型学习。文档第一次出现 `study` 时要写明这一句。
- `captcha image|answer` 取代 `auth challenge|verify`：对象是验证码，动作是取图与交答案；`auth` 会让人以为这是登录命令。
- `temp clean` 取代 `tmp gc`；`account status` 取代裸 `status`，免得与 `study status` 撞名。
- 迁移节奏：M3 一次做完 canonical 面，旧名作为 transition alias 保留到 M5 并打弃用提示，M5 删除。alias 期间 `--json` 与 canonical 逐字段相同；Agent 契约只承诺 canonical 名，alias 不进 schema 示例与验收命令。
- `hw upload` 与 `hw audio` 不迁移，直接删除：上传是 `submit` 的内部步骤，音频物化归 `files`，xxt 不做语音转写。
- 删掉这条的损失：同一个动作在文档与代码里各叫一套，每改一次名要在四份文档里追一遍；Agent 侧写死的调用名与文档不一致，出错时先怀疑网络而不怀疑命令名。

## D68 填空编号只信真实输入控件

- `plain_text_asset_refs_v1` 的 `【1】`、`【2】` 只按作答页真实 `<input>` / `<textarea>` 控件的出现顺序生成。下划线、连续全角空格、连续半角空格只是排版线索，不再自动改写成填空编号。
- 原因：Wave1 复审发现题干排版空白与填空控件不是同一证据。控件顺序是页面行为；下划线可能只是印刷样式。把排版空白改成编号会让 Agent 把空位数量认错。
- 代价：少数只用下划线、没有控件的填空题会失去显式编号。没有真实页面样本前不为它们发明规则；拿到样本后再开新决策。
- 删掉这条的损失：题干里普通空格被改成 `【1】`，答案校验按错误 blank_count 拒绝，或者直接错位提交。

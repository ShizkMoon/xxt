# xxt 架构设计（定稿）

- 日期：2026-12-07。状态：设计定稿，对应 decisions.md D0-D22。
- 本文是架构正文：结构、边界、数据流、状态机、存储、命令面、测试。产品取舍的裁定理由归 decisions.md，里程碑与验收命令归 roadmap-prd.md。三者冲突时以 decisions.md 为准（D0 基准规则）。

结论：xxt 是一个 Rust workspace，两个库 crate（xxt-proto、xxt-engine）加一个根 package（xxt，含 `xxt` 与 `xxtd` 两个 bin）。依赖单向：根 → engine → proto，反向无边。SQLite 是唯一持久层，daemon 与 CLI/TUI 共库并发。首版覆盖读、写、刷三段；任务点级 checkpoint 与 9010 事件化人机协同是公开生态里没有的两项。

## 0 范围与目标

### 0.1 目标与非目标

读段复刻旧读侧 17 个子命令（`xuexitong_mcp/cli.py:1062-1194`，scout 命令面节）；写段复刻旧写侧全题型、暂存、dry-run、pending 恢复与题库（`submit.py` 684 行、`upload.py`、`answerer.py`）；刷段覆盖视频、音频、文档、阅读、章节测验五类任务点，协议在草案 §2 已双仓互证。前端是 CLI 与 TUI 同体二进制加 xxtd 调度 daemon（D2、D13）；质量目标是六目标交叉编译、fixture 快照测试、ParseDrift 带 diff（草案 §8、D18）。

非目标六项：签到一切形态（草案 §10）、HTTP 自动交卷（D14）、多租户与代刷服务化（草案 §10）、直播任务点（D16）、daemon 配置文件（D11）、socket IPC 与离线缓存表（D11、D3）。

读侧与写侧的端点全集见草案 §1、§2 与 scout 端点清单，本文不重复列举；端点注册表结构见 §3 的 `endpoint.rs` 与 §10.1。

### 0.2 「全方位超越」维度表

「生态最好水平」一列取自草案 §2 的 15 项目调研（2026-12-07 GitHub API 与仓库源码）与 scout 勘察。最后三行诚实标注：这三项本设计不比生态更好，只求不落后或不假装有结论。

| 维度 | 生态最好水平（项目名+出处） | 本设计 | 验证方式 |
|---|---|---|---|
| 解析正确性 | 生态普遍用正则或子串切分；hyskr/chaoxing-go 的 `internal/chaoxing` 分层最干净，但仓库无测试目录（草案 §2） | 每页一个 parser struct，serde/scraper 类型化；字段缺失抛 ParseDrift 并附 fixture diff（D1） | `cargo test -p xxt-proto` 全绿，改版时 diff 可读 |
| 任务点级 checkpoint | SuperAutoStudy 声称断点续学但无粒度说明；hyskr 以服务端 PlayTime 为准、本地零写入（草案 §2 空白 3） | jobs 表单任务点一行，每跳写 checkpoint_secs，逐跳事务（D3、D7） | engine 状态机测试：执行中 drop 后重读库恢复 |
| 验证码处理 | 草案 §2 的 15 个项目无一记录 9010 处理路径；ocsjs 靠浏览器注入绕开（草案 §2） | 事件化人机协同：检测即账号级暂停，TUI/CLI 出验证码屏，人工解除后 resume（D8、D13） | FakeTransport 返回 9010 响应，断言 Paused(captcha) 事件与该账号 job 全停 |
| daemon 形态 | 最接近的是 SuperAutoStudy 的微服务常驻（SpringBoot+Dubbo+MQ+Redis，草案 §2），部署要四件中间件 | xxtd 单进程 + control 表命令通道 + 与 CLI 共库 WAL（D3、D11） | 双进程测试：CLI 写 control，daemon 一个轮询周期内消费 |
| TUI | 15 个项目零 TUI（草案 §2 空白 1） | ratatui 三屏：主面板、刷课监视、验证码（D13） | buffer snapshot 测试 + Windows Terminal 手工跑 |
| 读写刷一体 | 无单一实现：刷课项目不提交，提交项目不刷课（草案 §2 空白 4） | 三个 package 覆盖三段，共用一份 store | 单账号端到端脚本：courses → hw submit → brush → status |
| 多账号 | Samueli924 多账号串行跑（草案 §2） | profiles 表 + 账号内 worker 池，xxtd `--accounts` 默认 1 上限 4（D10） | 两账号 fixture 并发测试 |
| 交叉编译 | hyskr/chaoxing-go 六目标产物（草案 §2、§4） | CI 六目标矩阵，Windows 单文件走 crt-static | GitHub Actions matrix（§10.4） |
| 上传内存 | 同类实现整文件读进内存（参考实现 `upload.py:75`） | 流式 body，200MB 上限沿用 `upload.py:23` 作校验值（D17） | 未验证，M3 用 200MB 文件测峰值 RSS |
| 测试基建 | 本仓库 100 个 `test_` 全离线 mock，无真站契约测试（scout 痛点节） | insta 快照 + FakeTransport 穿 proto 真实路径 + `doctor --online`（D5、D6、D18） | CI 绿 + `doctor --online` 人工跑 |
| 防封数据 | 无封号率与命中率公开数据（草案 §7、D21） | 保守默认值（§9），不宣称更优 | 首月观察期记录，无统计基线 |
| AI 实践与直播任务点 | AI 零端点证据（D15）；直播仅生态源码证据、未实测（D16） | 均不进 v1，AI 标注「协议未发现」 | M8 抓包出结论或明确不可行；直播留 backlog |

## 1 总体架构

### 1.1 依赖图

```mermaid
flowchart TB
  subgraph BIN["bin"]
    CLIBIN["xxt：clap CLI 与 ratatui TUI"]
    DBIN["xxtd：时间窗调度 daemon"]
  end
  subgraph ROOTPKG["xxt 根 package（lib）"]
    APP["app 用例编排"]
    STORE["store rusqlite"]
    ANS["answerer 题库"]
    CRE["creds keyring"]
  end
  subgraph CRATES["库 crate"]
    ENG["xxt-engine 状态机与执行器"]
    PROTO["xxt-proto 端点与解析"]
  end
  NET["学习通 HTTP"]
  CLIBIN --> APP
  DBIN --> APP
  DBIN --> ENG
  APP --> ENG
  APP --> STORE
  APP --> ANS
  APP --> CRE
  APP --> PROTO
  ENG --> PROTO
  STORE -.->|实现 engine 的 trait| ENG
  PROTO --> NET
```

虚线表示 trait 实现方向（D5）：`CheckpointStore`、`EventSink`、`AnswerSource` 定义在 engine，实现在根 package。

### 1.2 依赖方向不变量

六条，全部可在 CI 用命令断言，不靠 review 记性。

1. proto 不依赖 engine 与根 package。proto 的 `[dependencies]` 里不出现 `xxt-engine`、`xxt`。
2. engine 只依赖 proto。engine 的 `[dependencies]` 里不出现 rusqlite、reqwest、clap、ratatui、crossterm（D2 禁止事项）。
3. 根 package 依赖两者，反向无边；`cargo metadata` 的依赖图无环。
4. proto 不开终端、不自建 socket；除 `fetch_binary` 按调用方给定路径流式写下载文件外不落盘（落盘位置由根 package 指定，proto 不自选）。允许 `tracing` 事件（D2）。cookie 持久化走注入的 `CookiePersist` trait，实现在根 package。
5. 唯一持久层的写入只发生在根 package 的 `store` 模块。这一条是模块纪律，已接受损失见 D2 的「xxt-store」行。
6. 协议层不打印响应正文（照 hyskr/chaoxing-go 的分层纪律移植，草案 §5 末段）。

断言命令与期望输出：

```bash
cargo tree -p xxt-engine --edges normal --prefix none | grep -E '^(rusqlite|reqwest|clap|ratatui|crossterm) '
# 期望：无输出
cargo tree -p xxt-proto --edges normal --prefix none | grep -E '^(ratatui|clap|rusqlite) '
# 期望：无输出
```

## 2 crate 划分与职责

### 2.1 三个 package

| package | 职责 | 禁止事项 |
|---|---|---|
| xxt-proto | 类型（课程/章节/任务点/作业/题型/状态枚举）、端点注册表、HTML/JSON 解析、cxfont 字形反混淆、登录 AES、enc 计算、cookie jar、Transport trait 与退避/重试/写不重放/9010 识别 | 落盘、开终端、自行开 socket；除 `tracing` 事件外无副作用 |
| xxt-engine | 刷课与作业执行：8 态状态机、pacing、worker 池、事件发布 | import rusqlite/reqwest/clap/ratatui；直接读写文件 |
| xxt（根 package） | app 用例编排、SQLite store（实现 engine 的三个 trait）、CLI、TUI、题库 answerer、keyring 凭据、两个 bin | 让 proto/engine 反向依赖自己 |

engine 与存储、题库、前端之间只走三个 trait（D5）：`CheckpointStore`（状态转移、checkpoint、事务边界）、`EventSink`（进程内 broadcast 与 daemon tracing 两实现）、`AnswerSource`（章节测验与作业共用题库）。草案曾让 engine 对 proto 也走 trait，已砍（D5）：镜像接口会与 proto 真实 API 漂移，而 proto 已有 Transport 缝可注入假实现。

### 2.2 草案 6 crate 到 3 package 的映射

| 草案单元 | 归宿 | 理由 | 已接受损失 | 编号 |
|---|---|---|---|---|
| xxt-proto | xxt-proto 原样 | 职责单一，边界即依赖方向 | 无 | D2 |
| xxt-engine | xxt-engine 原样 | 全状态机测试不需要网络与数据库 | 无 | D2 |
| xxt-core | 类型归 proto，状态机与 pacing 归 engine | 「零 IO 纯度」已由 proto/engine 两条边界各自承担，第三层冗余 | 无实质损失 | D2 |
| xxt-session | proto 的 `session` 模块 | 登录与 cookie 就是学习通协议本身，拆开只是把一个 HTTP 层变两个 | 无（不存在非学习通协议的复用场景） | D2 |
| xxt-store | 根 package 的 `store` 模块 | 唯一消费者是根 package；engine 走 trait，独立 crate 没有第二消费者 | 「唯一持久层」从 crate 边界降为模块纪律，靠 schema 测试与 review 守 | D2 |
| xxt-app | 根 package 的 lib 本身 | CLI/TUI/daemon 三前端共用的编排就是根 lib 的定义 | 无 | D2 |

草案的 daemon 配置文件（D11）、sessions 表与六张缓存表（D3）、`age` 依赖（D19）同批砍除；chromiumoxide 从默认依赖降为 optional feature（D19）。

### 2.3 每条边界的成本

proto 独立：crate 边界在编译期强制「协议层零 IO」。删掉这条边界会损失什么：协议层混进终端输出与文件写入后，Parser 单测要先 mock 一个终端，痛点 10（协议装在 site-packages 变黑盒）的口子重新打开，纯度只剩口头约定（D2）。

engine 独立：反向 trait 边界在编译期挡住「引擎直连 SQLite/reqwest」。删掉这条边界会损失什么：engine 测试要么连真库要么连真网，8 态全路径测试失去可行性；daemon 与 CLI 各自长出第二套引擎，两份语义漂移（D2）。

根 package 合而不拆：app/store/CLI/TUI 互调不设 pub 边界，少一层接口设计。删掉这条边界会损失什么：没有损失，拆开反而多三层 crate 与三套 mock（D2）。

## 3 目录树

```text
C:\Repos\xxt\
├─ Cargo.toml                       # [workspace] members = ["crates/xxt-proto", "crates/xxt-engine", "."]
├─ Cargo.lock
├─ rust-toolchain.toml              # 固定 channel 与 rustfmt/clippy 组件
├─ rustfmt.toml
├─ deny.toml                        # cargo-deny：许可证与重复依赖
├─ AGENTS.md
├─ README.md
├─ docs/
│  ├─ input/REDESIGN-v1.md          # 只读输入，草案
│  └─ design/
│     ├─ decisions.md               # 权威裁定 D0-D22
│     ├─ architecture.md            # 本文件
│     └─ roadmap-prd.md             # 里程碑与验收命令（D20）
├─ crates/
│  ├─ xxt-proto/
│  │  ├─ Cargo.toml                 # tokio(time,rt) reqwest(rustls) scraper serde thiserror aes cbc md-5 ttf-parser tracing rand
│  │  ├─ src/
│  │     ├─ lib.rs
│  │     ├─ endpoints.rs            # 端点注册表：id、方法、URL 模板、必需参数、parser、fixture 名
│  │     ├─ transport.rs            # Transport trait；reqwest 实现；4/15/45s 退避；写不重放；9010 判定
│  │     ├─ session/
│  │     │  ├─ mod.rs               # CookieJar、CookiePersist trait、登录态探测（i.chaoxing.com/base）
│  │     │  └─ login.rs             # AES-128-CBC 的 fanyalogin
│  │     ├─ model/                  # course.rs chapter.rs taskpoint.rs homework.rs question.rs status.rs
│  │     ├─ parse/                  # 一页一文件：courses chapters hw_list work_list dowork notice schedule materials pan exam cards media
│  │     ├─ cxfont.rs               # font-cxsecret 字形哈希到字符映射
│  │     ├─ enc.rs                  # workEnc/openc/enc 与 multimedia log 的 enc
│  │     └─ error.rs                # ProtoError（thiserror）
│  │  └─ tests/
│  │     ├─ parse_fixtures.rs       # 每页一条 insta 快照 + fixture 清单测试（20 页登记）
│  │     ├─ enc_vector.rs          # enc/workEnc/openc 拼接顺序向量
│  │     └─ throttle.rs             # 课程级 4s 限流
│  └─ xxt-engine/
│     ├─ Cargo.toml                 # 仅 thiserror；禁 rusqlite/reqwest/clap/ratatui/tokio（D2）
│     ├─ src/
│     │  ├─ lib.rs                  # 对外导出面
│     │  ├─ error.rs                # EngineError：IllegalTransition 等
│     │  ├─ job.rs                  # JobState 8 态 + DB 编解码 + PausedReason 四因
│     │  ├─ state.rs                # LEGAL_EDGES 10 合法边 + transition 穷尽匹配
│     │  ├─ port.rs                 # 引擎端口：CheckpointStore / EventSink / AnswerSource（D5）
│     │  ├─ pacing.rs               # §9 默认值，每跳重掷
│     │  ├─ pool.rs                 # 账号内 worker 池：并发 2/4、hop 间隔、delayed 满载不自旋
│     │  ├─ orphan.rs               # 崩溃残留 Running 行的认领与复位
│     │  └─ event.rs                # 事件枚举：Progress / Passed / Paused(reason) / Error
│     └─ tests/
│        ├─ pool.rs                 # 池调度与 Risk/Window 暂停分支（注入 fake clock）
│        ├─ orphan.rs               # 认领与复位
│        ├─ state_machine.rs        # 10 合法边 + 非法边全矩阵双向比对
│        └─ support/mod.rs          # MemStore 测试替身（含 profile_id / last_error 契约）
├─ src/                             # 根 package xxt
│  ├─ main.rs                       # bin xxt：clap 解析，--tui 分流
│  ├─ bin/xxtd.rs                   # bin xxtd
│  ├─ lib.rs
│  ├─ app/                          # 用例编排：read.rs write.rs brush.rs exam.rs migrate.rs
│  ├─ store/                        # rusqlite：mod.rs schema.rs jobs.rs profiles.rs pending.rs answer_cache.rs control.rs migrate.rs
│  ├─ cli/                          # account.rs read.rs write.rs brush.rs exam.rs alias.rs
│  ├─ tui/                          # app.rs dashboard.rs monitor.rs captcha.rs
│  ├─ answerer/                     # OCS 题库协议 + AnswerSource 实现 + 7 天缓存（answerer.py:38）
│  ├─ creds.rs                      # keyring 主密钥 + AES-256-GCM 加解密（D4）
│  └─ doctor.rs                     # 含 --online 单请求探测
└─ tests/
   ├─ fixtures/
   │  ├─ pages/                     # 从 xuexitong-submit 迁入的 20 个采集页（仓库根 15 + .tmp_pages/ 5），原名照搬
   │  │                             #   根：biz-dowork.html biz-u6-dowork.html biz-hw.html biz-final-quiz.html
   │  │                             #   biz-u6-result.html hw_detail.html oo-exp9.html evallist.html
   │  │                             #   evallist-after.html evallist-exp9.html evalmark-3394078.html
   │  │                             #   evalmark-3394079.html evalmark-exp9-3447403.html
   │  │                             #   evalview-3394078.html evalview-3394079.html
   │  │                             #   .tmp_pages/：biz2.html db1.html exam-look.html exam-start.html hp1.html
   │  ├─ empty/                     # 空响应回放（--replay 调试与 doctor 自检）
   │  ├─ captcha_9010/              # 9010 页与响应序列
   │  ├─ multimedia_log/            # 上报响应双形态（M1 spike 录，≥6 份）
   │  ├─ json/                      # biz-final-quiz.json biz-questions.json option_map.json quiz_answers.json quiz_parsed.json
   │  ├─ answerer/                  # answerer.example.json mock_bank.json
   │  └─ recorded/                  # D18 新录：cards.json status.json log.json work.json addwork.json processverify.html
   ├─ cli_e2e.rs                    # 命令面端到端（不触网，走 FakeTransport 构建的 app）
   ├─ pending_write.rs              # UncertainWrite 落表与恢复（M3）
   ├─ upload_stream.rs              # 流式上传不整读入内存（M3）
   └─ tui_snapshot.rs               # 三屏 buffer 快照
```

`tests/fixtures/` 是唯一一份 fixture，两个 crate 用 `include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/..."))` 读，不复制第二份。pages 的 20 个页面（仓库根 15 + .tmp_pages/ 5，含考试页）是作答页、结果页、考试页与状态渲染的解析原料，json 那批是题型编码与答案拼装的回归样本，`recorded/` 是 D18 列的新录六项（knowledge/cards、ananas/status、multimedia/log、mooc-ans/api/work、addStudentWorkNewWeb、processVerify 页）。端点改版时只动注册表一行加一个 fixture（D18）。

## 4 关键数据流

### 4.1 登录与凭据加载

```mermaid
sequenceDiagram
  participant U as CLI/TUI
  participant C as creds
  participant K as OS keyring
  participant P as proto session
  participant X as 学习通
  participant S as store
  U->>C: 请求主密钥（32B）
  C->>K: 读 xxt.masterkey
  alt keyring 可用
    K-->>C: 密钥
  else keyring 不可用
    C-->>U: 降级读 0600 密钥文件，doctor 输出警告（D4）
  end
  U->>S: SELECT cookie_blob_enc FROM profiles WHERE phone=?
  S-->>U: 密文
  U->>C: AES-256-GCM 解密
  C-->>U: cookie 映射
  U->>P: CookieJar::from_map，注入 CookiePersist
  P->>X: GET i.chaoxing.com/base
  X-->>P: 用户页或 302 到 passport2/login
  alt 未登录
    U->>K: 读密码（keyring，绝不落库）
    U->>P: login(phone, password)
    P->>X: POST passport2.chaoxing.com/fanyalogin（AES-128-CBC，key 与 IV 同字面量，xuexitong_mcp/client.py:41）
    X-->>P: 200
    P->>X: GET i.chaoxing.com/base 复核，取 uid 与 fid
  end
  P-->>U: CookieJar
  U->>C: 加密 jar
  U->>S: UPDATE profiles SET cookie_blob_enc=?, last_login_at=?
```

凭据现状是三处散落（草案 §1 痛点 4）：site-packages 的 `config.json` 与 `session_cookies.json`、`~/.xxsubmit/config.json`、`answer_cache.json`。v1 用 `xxt migrate` 非破坏导入三处，导入后原文件不动（D4）。旧实现把 cookie 以明文写文件（`xuexitong_mcp/client.py:462-468`），家目录被 OneDrive 同步就等于会话被同步，这是加密落盘的直接理由。

### 4.2 作业提交

```mermaid
sequenceDiagram
  participant A as app write
  participant P as proto
  participant S as store
  participant X as 学习通
  A->>P: stucoursemiddle(courseid, clazzid, cpi)
  Note over P: 课程级限流 4s，会话内缓存 workEnc/openc/enc（session.py:57、61-109）
  P->>X: GET /visit/stucoursemiddle
  X-->>P: 课程页 HTML
  A->>P: GET mooc2/work/list
  P-->>A: task 链接列表
  A->>P: GET task 链接，不跟随重定向
  P->>X: GET task
  X-->>P: 302 Location
  alt Location 含 /work/preview
    P-->>A: Err(ReadOnlyWork)
    A-->>A: 退出码 1，不拼 answerId 硬打 dowork（session.py:355-381 注释）
  else 正常作答页
    A->>P: GET 目标页并 parse_dowork
    P-->>A: DoworkPage，字段缺失即 ParseDrift
    A->>P: GET mooc-ans/work/validate
    P->>X: GET /mooc-ans/work/validate
    X-->>P: status 3 正常，2 要验证码，1 账号异常（submit.py:434-441）
    A->>P: POST addStudentWorkNewWeb（不重放）
    P->>X: POST
    alt 2xx 且 JSON status=1
      P-->>A: Ok
      A->>S: 状态落库，清理 pending_writes 中同键未决行
    else 5xx、超时、非 JSON、缺 status
      P-->>A: Err(UncertainWrite)
      A->>S: INSERT pending_writes(kind='hw_submit', payload_json)
      A-->>A: 退出码 1，提示 hw submit --resume
    end
  end
```

写请求不重放的规则在 proto 策略层，不在 app（D6）：POST 一律单次发出，3xx 跳登录页判定为确定未写入（`session.py:170-230`），5xx 与超时判定为不确定。不确定就落 `pending_writes`，旧实现落 `~/.xxsubmit/pending/` 目录（`submit.py:650-676`，`_save_pending`），v1 改成表（D3）。

### 4.3 刷课单跳

```mermaid
sequenceDiagram
  participant E as engine brush
  participant P as proto
  participant S as CheckpointStore
  participant X as 学习通
  E->>P: knowledge/cards，num 从 0 试到 6
  P->>X: GET mooc-ans/knowledge/cards
  X-->>P: cards JSON
  P-->>E: Taskpoint(knowledge_id, jobid, objectid, kind)
  E->>P: ananas/status/{objectid}?k={fid}&flag=normal
  P->>X: GET
  X-->>P: status success、duration、dtoken
  alt status 不是 success
    E->>S: transition(Failed)
    Note over E: attempts 累加，达 5 转 Dead（D7）
  else 可播放
    Note over E: 起点取服务端 PlayTime，重跑以服务端为准（草案 §2）
    loop 直到 isPassed 或播放到尾
      E->>E: 等待 uniform(30,90)s，每跳重掷（§9）
      E->>P: enc(clazzId, userid, jobid, objectId, playingTime, duration)
      E->>P: GET multimedia/log，路径前缀按配置（草案 §6.2）
      P->>X: GET
      X-->>P: isPassed 为 true 或 0 或 1
      P-->>E: serde untagged 解析双形态（D7）
      E->>S: checkpoint(jobid, secs)，单条事务
      alt isPassed 为真
        E->>S: transition(Done)
      end
    end
    alt 上报到位但 isPassed 未达成
      E->>S: transition(Unconfirmed)
      Note over E: 退避后单次复查即停，不轰炸（D7）
    end
  end
```

完成判据只有一条：服务端 `isPassed`。本地 checkpoint 只回答「下次从哪继续」，不是完成凭据（草案 §0 三条铁律）。

### 4.4 9010 人机协同

```mermaid
sequenceDiagram
  participant E as engine
  participant P as proto
  participant U as TUI/CLI
  participant S as store
  participant X as 学习通
  P->>X: GET /visit/stucoursemiddle
  X-->>P: 302 antispiderShowVerify 或正文含 9010
  P-->>E: Err(Captcha)
  E->>S: 该账号全部 Running 转 Paused(paused_reason=captcha)
  E->>U: Paused(captcha) 事件
  U->>P: GET processVerifyPng.ac?t=rand
  P->>X: GET
  X-->>P: PNG 与 Set-Cookie
  Note over P: 验证码绑定会话，取图后立即持久化 cookie（xuexitong_mcp/client.py:724-725）
  U->>U: TUI 半块字符渲染，或落文件给终端兜底
  U->>P: POST html/processVerify.ac（ucode）
  P->>X: POST
  alt 通过
    P-->>U: Ok
    U->>E: resume(captcha)
    E->>S: 该账号 paused 转 queued
  else 连错 3 次
    U->>E: 置 risk
    E->>S: paused_reason=risk，等人工
  end
```

9010 的唯一触发点是 `stucoursemiddle`，所以风险面收敛在一个入口加课程级 4s 限流（`session.py:57`、`61-109`）。旧实现把图存盘就结束，任何自动化撞上即卡死（草案 §1 痛点 6）；v1 把它做成事件，引擎让位给人。

### 4.5 daemon 控制循环

```mermaid
sequenceDiagram
  participant D as xxtd
  participant E as engine
  participant S as store
  participant C as CLI
  D->>S: 启动：单实例文件锁，PRAGMA journal_mode=WAL
  C->>S: INSERT control(command='pause')
  loop 每 5s 轮询
    D->>S: SELECT * FROM control WHERE consumed_at IS NULL
    alt 有命令
      D->>E: 应用 pause 或 resume 或 stop
      D->>S: UPDATE control SET consumed_at
    end
    alt 在时间窗内（--window 02:00-07:00）
      D->>S: SELECT jobs WHERE state='queued' ORDER BY created_at
      D->>E: 认领并执行，账号并发 --accounts（默认 1 上限 4）
    else 窗外
      D->>S: 该账号 Running 全部转 Paused(window)
    end
  end
```

control 表是跨进程命令通道，理由是 Windows 没有可靠信号机制（D3）。CLI 只做短事务，daemon 的每跳 checkpoint 立刻提交，睡眠 30 到 90 秒期间不持有事务，否则 CLI 的读会被锁住。v1 无 socket IPC（D11）。作业消化顺序固定为 jobs.created_at 先进先出（D11 修订：砍除 --order，任务点作业无 deadline 字段，排序无数据支撑；删掉它的损失：无）。

## 5 刷课引擎状态机

### 5.1 八态

| 态 | 语义 | 进入条件 | 退出条件 |
|---|---|---|---|
| queued | 待认领 | 入队；Failed 退避重排；Paused 解除；Unconfirmed 人工 resume | worker 认领转 running；认领时发现已通过或策略排除转 skipped |
| running | 执行中 | worker 认领 | isPassed 转 done；上报未确认转 unconfirmed；captcha/risk/manual/window 转 paused；Transport 错误转 failed |
| paused | 暂停，四因之一 | running 命中 captcha、risk、manual 或窗口结束 | 解除条件满足转 queued |
| unconfirmed | 上报到位但复查未通过 | running 上报后复查 isPassed 仍为假 | 仅人工 brush resume 转 queued |
| done | 完成 | 服务端 isPassed 为真，唯一完成判据 | 终态 |
| failed | 传输类失败 | Transport 错误 | attempts 小于 5 退避转 queued；达 5 转 dead |
| dead | 放弃 | attempts 达 5 | 终态 |
| skipped | 跳过 | 认领时服务端已通过，或策略排除 | 终态 |

草案的 Planned 态已砍：plan 构建期的内存瞬态，不落库，损失为零（D7）。Unconfirmed 从草案的标记升为独立状态，理由是它要能被 `brush status` 查询、被人工 resume，且与 failed 的处置完全不同（D7）。

### 5.2 转移图

```mermaid
stateDiagram-v2
  [*] --> queued
  queued --> running: worker 认领
  queued --> skipped: 已通过或策略排除
  running --> done: isPassed 为真
  running --> unconfirmed: 上报后复查未通过
  running --> paused: captcha 或 risk 或 manual 或 window
  running --> failed: Transport 错误
  failed --> queued: attempts 小于 5，退避重排
  failed --> dead: attempts 达到 5
  paused --> queued: 解除条件满足
  unconfirmed --> queued: 仅 brush resume
  done --> [*]
  skipped --> [*]
  dead --> [*]
```

### 5.3 转移合法矩阵

行是起点，列是终点，对勾为合法边。矩阵即 `JobState::transition` 的 match 表，穷尽匹配，非法转移返回 `Err(IllegalTransition)` 而不是 panic。

| from \ to | queued | running | paused | unconfirmed | done | failed | dead | skipped |
|---|---|---|---|---|---|---|---|---|
| queued | · | ✓ | · | · | · | · | · | ✓ |
| running | · | · | ✓ | ✓ | ✓ | ✓ | · | · |
| paused | ✓ | · | · | · | · | · | · | · |
| unconfirmed | ✓ | · | · | · | · | · | · | · |
| done | · | · | · | · | · | · | · | · |
| failed | ✓ | · | · | · | · | · | ✓ | · |
| dead | · | · | · | · | · | · | · | · |
| skipped | · | · | · | · | · | · | · | · |

十条合法边，与图一致。三条刻意堵死的边：paused 不能直接回 running（必须先 queued，保证 worker 重新认领时重读库里的 checkpoint 与 attempts）；unconfirmed 不能直接回 running（复查由 queued 重入触发，路径唯一）；done、dead、skipped 无出边（终态，避免状态被悄悄改写）。

dead 无自动复活，复活路径唯一且人工：`brush plan --retry` 把 Failed/Dead/Unconfirmed 行重排为 Queued（attempts 归零），Done/Skipped/Paused 不动（D22）。`brush plan` 对同一课程重跑 = INSERT OR IGNORE，已存在 (profile_id, knowledge_id, jobid) 的行一律不动，理由：plan 重跑必须无副作用，否则一次误操作就把人工暂停的作业重新排队（D22）。状态机无遗留开口。

### 5.4 恢复语义

恢复等于读库重建，没有内存快照，没有 journal 回放（D7）。

1. 启动时 `SELECT ... FROM jobs WHERE profile_id=? AND state IN ('queued','running','paused','unconfirmed')`。
2. running 一律按 queued 处理：进程已死，认领权失效。checkpoint_secs 保留，用于进度展示与「从哪继续」的加速。
3. 真实起点以服务端 PlayTime 为准（草案 §2，hyskr 语义）。本地 checkpoint 落后于服务端不会导致重播，超前于服务端不会被信任。
4. paused(window) 在窗口重开时转 queued；paused(captcha|risk) 不动，等人工。
5. unconfirmed 不动，等 `brush resume`。
6. 每次转移一条 SQLite 事务，崩溃点前后的状态自洽：要么转移已提交，要么没发生。

## 6 存储模型

### 6.1 五张表

唯一持久层，五张表，全部在 `src/store/schema.rs`（D3）。

```sql
CREATE TABLE profiles (
  id              INTEGER PRIMARY KEY,
  phone           TEXT    NOT NULL UNIQUE,
  name            TEXT    NOT NULL DEFAULT '',
  uid             TEXT    NOT NULL,
  fid             TEXT    NOT NULL,
  cookie_blob_enc BLOB    NOT NULL,          -- AES-256-GCM 密文，密钥在 keyring（D4）
  created_at      INTEGER NOT NULL,
  last_login_at   INTEGER
);

CREATE TABLE jobs (
  id              INTEGER PRIMARY KEY,
  profile_id      INTEGER NOT NULL REFERENCES profiles(id),
  course_id       TEXT    NOT NULL,
  course_name     TEXT    NOT NULL,
  knowledge_id    TEXT    NOT NULL,
  jobid           TEXT    NOT NULL,
  kind            TEXT    NOT NULL CHECK (kind   IN ('video','audio','document','read','quiz')),
  state           TEXT    NOT NULL CHECK (state  IN ('queued','running','paused','unconfirmed','done','failed','dead','skipped')),
  paused_reason   TEXT            CHECK (paused_reason IN ('captcha','risk','manual','window')),
  checkpoint_secs INTEGER NOT NULL DEFAULT 0,
  attempts        INTEGER NOT NULL DEFAULT 0,
  last_error      TEXT,
  created_at      INTEGER NOT NULL,
  updated_at      INTEGER NOT NULL,
  UNIQUE (profile_id, knowledge_id, jobid)
);
CREATE INDEX idx_jobs_profile_state ON jobs (profile_id, state);

CREATE TABLE pending_writes (
  id           INTEGER PRIMARY KEY,
  profile_id   INTEGER NOT NULL REFERENCES profiles(id),
  kind         TEXT    NOT NULL CHECK (kind IN ('hw_submit','hw_temp_save')),
  payload_json TEXT    NOT NULL,
  created_at   INTEGER NOT NULL,
  resolved_at  INTEGER
);

CREATE TABLE answer_cache (
  question_hash TEXT    PRIMARY KEY,
  answer_json   TEXT    NOT NULL,
  source        TEXT    NOT NULL,
  created_at    INTEGER NOT NULL,
  expires_at    INTEGER NOT NULL            -- TTL 7 天（answerer.py:38）
);

CREATE TABLE control (
  id          INTEGER PRIMARY KEY,
  command     TEXT    NOT NULL CHECK (command IN ('pause','resume','stop')),
  arg         TEXT,
  created_at  INTEGER NOT NULL,
  consumed_at INTEGER
);
```

课程级进度不进表：对 jobs 按 `course_id` 聚合，`SELECT COUNT(*) ... state='done'` 除以总数（D3）。这换来零失效同步代码，代价是每次 `progress` 多一次聚合查询。写入时机逐表一句：profiles 在登录与 cookie 刷新时单行 upsert；jobs 在入队、每次状态转移、每跳 checkpoint 时各写一条，一条转移一条事务；pending_writes 在写结果不确定时插入，恢复成功写 resolved_at；answer_cache 命中后 upsert；control 插入后由 daemon 打时间戳。

### 6.2 WAL 与单实例锁

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous  = NORMAL;
PRAGMA busy_timeout = 5000;
PRAGMA foreign_keys = ON;
```

前两条与第四条约在 D3，`busy_timeout` 是两进程并发所需的实现参数，decisions.md 未列，写在 store 初始化处。

xxtd 用单实例文件锁：Windows 在 `%LOCALAPPDATA%\xxt\xxtd.lock`，其余平台在 `$XDG_RUNTIME_DIR/xxt/xxtd.lock`，独占打开，进程退出删除。锁文件同时是 TUI 判断「是否已有 daemon 在跑」的依据（§8.4）。具体加锁 crate 未定，M0 选型（未验证项）。

### 6.3 砍掉的表

sessions 表：与 profiles 一对一，cookie 密文内嵌列，损失是多历史会话并存，无此需求（D3）。courses、chapters、taskpoints、homework、materials、notices 六张缓存表：服务端是真源，旧实现也不缓存，TUI 打开时按课程级限流现拉，代价是离线仪表盘与二次打开的秒级提速（D3）。jobs 父表：任务点单表已含全部状态，损失为零（D3）。job_events 表：状态转移即 jobs 行变更，事件流水由 tracing 日志承担，代价是 SQL 可查询的事件史（D3）。

## 7 错误分类与退出码

七类错误。旧实现的码是 0 成功、1 一般、2 未登录、3 触发 9010、130 Ctrl+C（`cli.py:3`），v1 在旧码上追加 Risk=4 与 Unconfirmed=5，其余码沿用（D8）。

| 类 | 语义 | 处置 | 退出码 |
|---|---|---|---|
| Transport | 网络、5xx、超时 | 读请求按 4/15/45s 退避重试；写请求不重放 | 1 |
| Auth | 登录失效 | 整账号重登一次，再失败即退出 | 2 |
| Captcha | 9010 或 antispider | 该账号暂停，人工在 TUI/CLI 解除（§4.4） | 3 |
| Risk | 风控标记 | 暂停等人工，不自动重试 | 4 |
| ParseDrift | 端点改版 | 报 fixture diff，退出前打印命中的端点 id 与差异字段 | 1 |
| UncertainWrite | 写结果不确定 | 落 pending_writes，不重放，提示 `--resume` | 1 |
| Unconfirmed | 上报到位但 isPassed 未达成 | 退避后单次复查即停 | 5 |

SIGINT 不在七类内，它是信号不是错误：抓到 Ctrl+C 时 checkpoint 落盘后退出，码 130（D8）。新旧码的差别只有新增 4 与 5 两条，其余码义不变，已有脚本不用改。

错误类型化：proto 与 engine 用 thiserror，各自定义 `ProtoError`、`EngineError`；根 package 用 anyhow 汇总并在 CLI 边界映射到上表的码（D19）。退出码映射只写一处，在 `src/main.rs`。

## 8 命令面与 TUI

### 8.1 命令组（旧命令超集，D12）

| 组 | 命令 | 覆盖的旧实现 |
|---|---|---|
| 账号 | login、logout、profile、migrate、doctor、status、whoami | doctor、status、whoami 见 `cli.py:762-1009`；login/logout/profile/migrate 为新增 |
| 读 | courses、progress、chapters、hw list/show/info、notice、today、next、week、ics、materials、download、pan、exam list | `xuexitong_mcp/cli.py:1062-1194` 的 17 个子命令 |
| 写 | hw probe、answer、export、submit、upload、audio | `cli.py:762-1009` 的 `hw` 八个动作 |
| 刷 | brush plan、start、pause、resume、status、watch | 新增，旧实现明确不做（README.md:461-463） |
| 考试 | exam show、export、assist | `exam.py` 的 CDP 填答；assist 走 optional feature（D14） |

全部命令支持 `--json`，字段名与旧版一致（D20 的 M0 与 M2 验收口径）。提交参数全集沿用旧面：`--text --text-file --attach --answer-json --choice --blank --auto --answerer --cache --temp-save --resume --dry-run`（`cli.py:740-759`）。

### 8.2 弃用别名

| 旧命令 | 转发到 | 行为 |
|---|---|---|
| hw-ls | hw list | 执行后 stderr 一行提示，一个版本周期后移除（D12） |
| hw-info | hw show | 同上 |
| probe | hw probe | 同上 |
| upload | hw upload | 同上 |
| submit | hw submit | 同上 |
| answer | hw answer | 同上 |
| audio download | hw audio | 同上 |

转发实现在 `src/cli/alias.rs`，一处映射表，不做 alias 的 alias。

### 8.3 TUI 三屏

主面板（课程、作业、刷课摘要，加通知与课表）：

```text
┌ xxt ─────────────────────────────────────────────────┐
│ 账号 138**** │ 课程 36 │ 作业未交 4 │ 刷课进行 2      │
├───────────────────────────────┬──────────────────────┤
│ 课程            进度    作业  │ 刷课                 │
│ 高等数学(二)    62%     2 未交│ 概率论 ch3           │
│ 大学英语        88%     0     │   58s ▕███░░░░░░░▏   │
│ 数据结构        41%     1 未交│ 大学物理 ch5 暂停    │
├───────────────────────────────┴──────────────────────┤
│ 通知 3 未读 │ 课表：今天 2 节                        │
└──────────────────────────────────────────────────────┘
```

刷课监视屏（单课程明细）：

```text
┌ brush watch - 大学物理 ──────────────────────────────┐
│ ch5.2 泊松分布视频  00:07:41/00:12:30 ▕███░░░░░░░░  │
│ ch5.3 习题讲评文档  45%              ▕██░░░░░░░░░░░  │
│ 下一跳 38s │ isPassed 未达成 │ 上报 12 次全 200       │
│ 事件 18:02:11 Captcha 已解除（人工输入）             │
└──────────────────────────────────────────────────────┘
```

验证码屏（9010 命中时自动切到前台）：

```text
┌ captcha - 账号 138**** ──────────────────────────────┐
│ 触发：GET mooc1.chaoxing.com/visit/stucoursemiddle   │
│ 状态：该账号 2 个任务点已暂停（captcha）              │
│                                                      │
│   ▄▀▄ ▄▀  ▀▄▀▄  ▄▀▄▀  （半块字符渲染 4 位）          │
│                                                      │
│ 输入验证码：____   Enter 提交   Esc 放弃并置 risk     │
└──────────────────────────────────────────────────────┘
```

渲染用 ratatui 半块字符（`▀`、`▄`、`█`）把 PNG 降到字符网格，失败时退回打印文件路径（D13）。

### 8.4 入口

`xxt --tui` 进 TUI，与 CLI 同体二进制，同一份 app 用例层（D2、D13）。`xxtd` 无 TUI。

TUI 有两种 attach：进程内直连（自己拉 engine 的事件流）与读库尾随（尾随 daemon 写的 jobs 行）。入口显式：`--tui` 直连，`--tui --attach` 只读尾随；不做锁文件自动探测，daemon 在跑时自动尾随会让想本地起引擎的使用者误入只读模式（D13）。

## 9 防封与 pacing 默认值

全部默认值来自生态源码引用，不经统计验证（D9）。

| 项 | 默认 | 出处 |
|---|---|---|
| 上报间隔 | uniform(30,90)s，每跳重掷 | Samueli924/chaoxing `config_template.ini` |
| 并发章节 | 2，上限 4 | Samueli924 `jobs=4` |
| 倍速 | 1.0，上限 2.0 | FuckXuexitongPro README（倍速越高风控概率越大） |
| video-log 限速 | 2 req/s | Samueli924 `video_log_limiter` |
| 课程级最小间隔 | 4s | 本仓库 `session.py:57`，`STUMIDDLE_MIN_INTERVAL = 4.0` |
| 历史查询重试 | 1.5s × 5 | Samueli924 `record-list` |
| 读请求退避 | 4/15/45s，三次 | 本仓库 `session.py:170-230` |
| daemon 账号并发 | 1，上限 4 | D10 |

封号率、检测命中率、账号存活时长没有任何公开数据（草案 §7、D21）。上表每一条都是别人源码里的保守常数，不是统计结论。首月按此跑并记录命中次数，观察期后再修；本文不宣称防御效果优于任何项目，只保证默认值不比引用来源更激进。

风控面收敛手段有三条，都有旧实现依据：9010 唯一触发点 `stucoursemiddle` 加课程级限流（`session.py:57`、`61-109`）；写请求不重放（`session.py:170-230`）；作业状态措辞收敛成枚举且先认「未交」再认「已交」，避免子串交叉命中（`status.py:41-52`）。

## 10 测试策略

### 10.1 fixture 体系

来源三批：pages 的 20 个采集页（仓库根 15 + .tmp_pages/ 5）、5 个 JSON，`recorded/` 的 6 项新录响应（D18）。每个 parser 一个 `insta` 快照测试，解析失败抛 ParseDrift 并打印与快照的 diff，不再把缺字段静默成空串（旧实现 `models.py:125-129` 的 `field()` 返回默认空串）。

```bash
cargo test -p xxt-proto --test parse_fixtures
cargo insta review           # 有意改版时人工确认，不盲接
```

### 10.2 FakeTransport 全路径

proto 的 Transport trait 允许注入（D6），FakeTransport 按脚本返回响应序列，engine 的 clock 也注入（`crates/xxt-engine/src/clock.rs`）。覆盖范围是 §5.3 的 10 条合法边各一条用例，加三条刻意堵死的边（paused 回 running、unconfirmed 回 running、终态任意出边）各一条反例，断言返回 `IllegalTransition`，再加 9010 注入后的账号级暂停与恢复。

```bash
cargo test -p xxt-engine --test state_machine
```

### 10.3 TUI 快照与 doctor --online

TUI：ratatui 的 TestBackend 渲染到 buffer，断言整屏字符与样式，三屏各一张快照（D13）。doctor：单请求契约探测，登录态（i.chaoxing.com/base）加 courselistdata，一次跑完就退，不在 CI 里跑，人工对着真账号跑（草案 §8）。

```bash
cargo test -p xxt --test tui_snapshot
cargo run -q -- doctor --online --json
```

### 10.4 CI 六目标

linux、darwin、windows 各 amd64 与 arm64，六个 target：`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-apple-darwin`、`aarch64-apple-darwin`、`x86_64-pc-windows-msvc`、`aarch64-pc-windows-msvc`。矩阵照 hyskr 的产物矩阵（草案 §8）。Windows 单文件走 crt-static，具体参数未验证，M0 定（草案 §11）。

```bash
cargo build --release --target x86_64-pc-windows-msvc
cargo deny check
cargo audit
```

本地验收顺序：`cargo test --workspace` 全绿，然后 `cargo clippy --workspace -- -D warnings`，然后 §1.2 的两条依赖断言，最后 `cargo deny check`。

## 11 引用与证据索引

输入、裁定与下游文档的关系：

| 文件 | 角色 | 冲突时 |
|---|---|---|
| docs/input/REDESIGN-v1.md（草案） | 输入稿：生态对比、协议证据、痛点行号、默认值表 | 让位于 decisions.md |
| scout 全量勘察（路径见草案 §12） | 原始证据库：端点清单、命令面、痛点路径:行号、未验证项 | 只作证据，不作裁定 |
| docs/design/decisions.md | 权威裁定 D0-D22，每条分沿用、砍除、新增三类 | 本文与它冲突时以它为准 |
| docs/design/roadmap-prd.md | 里程碑 M0-M8 与验收命令（D20） | 验收口径以它为准 |

行号约定：不写仓库前缀的 `xxx.py:行号` 指 `C:\Repos\xuexitong-submit\xuexitong_submit\` 下的旧写侧实现；写 `xuexitong_mcp/client.py` 的指读侧 pip 包（`site-packages/xuexitong_mcp/client.py`）。两者都是只读参照，本项目不改它们。

D 编号索引（本文引用到的）：D0 决策形态、D1 语言、D2 三 package、D3 存储五表、D4 凭据、D5 三 trait、D6 Transport、D7 八态、D8 错误与退出码、D9 pacing、D10 并发、D11 daemon、D12 命令面、D13 TUI、D14 考试 assist、D15 AI 实践、D16 直播、D17 上传流式、D18 fixture、D19 依赖、D20 里程碑、D21 证据缺口、D22 plan 幂等与复活、D23-D27 M1 spike 结论、D28-D31 M2 实施裁定。

未验证项集中在草案 §11 与 D21：isdrag 取值、multimedia/log 路径前缀、AI 实践端点、考试交卷端点、封号率、ratatui 在 Windows 老 conhost 的表现、Rust crt-static 参数、Gitee 生态数据。本文凡涉及这些处均标「未验证」，实现期以 spike 结论追加 D23 起的条目。

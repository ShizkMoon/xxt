# xxt 架构设计（Agent-first，R3）

- 日期：2026-12-08（修订 R3：Agent-first 重写）。状态：设计定稿。
- 本文是唯一架构正本，不另立 v2 文档。与 decisions.md 冲突时以 decisions.md 为准；验收口径与里程碑顺序以 roadmap-prd.md 为准。
- 输入：docs/input/REDESIGN-v1.md（只读）、三份勘察报告（代码现状、写侧协议、fixture 素材）、参考实现 `C:\Repos\xuexitong-submit`（只读参照）。
- 行号约定：不带仓库前缀的 `xxx.py:行号` 指 `C:\Repos\xuexitong-submit\xuexitong_submit\` 下的旧写侧实现，`biz-dowork.html:行号` 等指 `tests/fixtures/pages/` 下的采集页。

## 0 定位与范围

### 0.1 三件事与一条边界

xxt 是学习通协议适配层，做三件事：

1. 读：课程、章节、作业列表与详情、课表、通知、资料、考试安排、任务点。
2. 出材料：把题目整理成 question-set，把题干内联图片、选项图片、音频、视频、附件物化成 asset-manifest。
3. 写：校验 Agent 返回的 answer-set，dry-run 预览，上传 artifact，两段式提交，回读验证。

边界只有一条：xxt 不判断答案对错。答案由调用方提供，xxt 只负责把它变成平台能收的请求，并把结果如实回报。模型选择、OCR、ASR、转写、题库检索全部发生在 xxt 之外。

这条边界换来三样东西：协议层可以离线测试（FakeTransport 覆盖全部路径）；答案来源改变时 xxt 不需要改一行；任何一次提交的字节都能由 answer-set 与页面 HTML 复算出来。

### 0.2 角色分工

| 角色 | 输入 | 输出 | 不做什么 |
|---|---|---|---|
| 人 | 课程名、作业序号、确认 `--yes` | 命令与参数 | 不手工拼答案 JSON |
| 外部 Agent | question-set + asset-manifest | answer-set（含 artifact 路径） | 不接触 cookie，不直接发学习通请求 |
| xxt | 页面 HTML、answer-set、artifact 文件 | question-set、asset-manifest、write-preview、write-result、xxt.error | 不调用模型，不判断对错，不自动重放写 |
| 学习通 | HTTP 请求 | HTML、JSON、附件字节 | 无 |

Agent 与 xxt 之间只有一个通道：进程边界上的 CLI 加严格 JSON。没有 MCP 服务端，没有 socket，没有共享内存，没有回环 HTTP。

### 0.3 「全方位超越」维度表

「生态最好水平」一列取自草案 §2 的 15 个项目调研（2026-12-07 GitHub API 与仓库源码）与 scout 勘察。最后三行诚实标注：这三项不比生态更好，只求不落后或不假装有结论。

| 维度 | 生态最好水平 | 本设计 | 验证方式 |
|---|---|---|---|
| 解析正确性 | 生态普遍用正则或子串切分；hyskr/chaoxing-go 的 `internal/chaoxing` 分层最干净，但仓库无测试目录 | 每页一个 parser，serde/scraper 类型化；字段缺失抛 ParseDrift 并附 fixture diff（D1） | `cargo test -p xxt-proto` 全绿 |
| Agent 接口 | 旧实现是 MCP server（17 工具）；新生态无统一接入面 | CLI + 十一份带 `schema_version` 的 JSON 契约 + 严格拒收 + 稳定退出码 | golden fixture 往返测试，§15.1 |
| schema 严格性 | 生态无 schema，字段随手加减 | `additionalProperties:false`，未知字段、未知版本、相对路径、重复 qid 一律拒收 | `schemas/` 落 JSON Schema，测试断言拒收 |
| 临时文件 | 同类实现把附件写进 CWD 或私有目录 | 全部在系统 Temp 的 `xxt/` 下，内容寻址，0700，`temp clean` 可清，用前重校验 hash | 写集审计脚本，§15.4 |
| 风控策略 | 生态普遍是固定间隔或全局 sleep | 六类预算加五步处置，无账号级停摆；9010 只对命中端点记 backoff（D47） | 固定 seed + 假时钟，§15.3 |
| 任务点 checkpoint | SuperAutoStudy 声称断点续学但无粒度说明 | jobs 表一任务点一行，每跳写 checkpoint_secs，逐跳事务 | 执行中 drop 后重读库恢复 |
| 刷课遇题暂停 | 生态直接把模型答案写进平台 | 无预载答案即 checkpoint、出 question-set、退出码 9，答案回来后从 `study answer` 继续 | §9.2 的三段验收 |
| 验证码交接 | 生态无一记录 9010 处理路径 | 挑战页物化成 captcha asset，交 xxt.captcha-challenge，退出码 8，写请求不自动重放 | 回放 antispider 序列，§10.2 |
| 上传内存 | 同类实现整文件读进内存（`upload.py:75`） | 流式 body，200MiB 上限沿用 `upload.py:20-23`（D17） | 200MiB 文件测峰值 RSS |
| 读写刷一体 | 无单一实现：刷课项目不提交，提交项目不刷课 | 三个 package 覆盖三段，共用一份 store 与一套契约 | 单账号端到端脚本 |
| 多账号 | Samueli924 多账号串行跑 | profiles 表 + 账号内 worker 池，`--accounts` 默认 1 上限 4（D10） | 两账号 fixture 并发测试 |
| 交叉编译 | hyskr/chaoxing-go 六目标产物 | CI 六目标矩阵，Windows 单文件走 crt-static（参数未验证） | GitHub Actions matrix |
| 考试 | 生态靠浏览器注入 | 复用作业契约，考试提交映射未验证处一律标未验证（D64） | M7 取证后再写验收 |

## 1 总体架构

### 1.1 分层与依赖图

```mermaid
flowchart TB
  subgraph BIN["bin"]
    CLIBIN["xxt：clap CLI"]
    DBIN["xxtd：study 的 worker"]
  end
  subgraph ROOTPKG["xxt 根 package（lib）"]
    CLI["cli：参数、排版、退出码"]
    APP["app：questions / assets / answers / write / tmp / captcha"]
    CONTRACT["contract：schema 类型与校验"]
    RUN["run：用例编排与 AccountGate"]
    STORE["store：rusqlite 仓储"]
  end
  subgraph CRATES["库 crate"]
    ENG["xxt-engine：8 态状态机与池"]
    PROTO["xxt-proto：端点、解析、Transport"]
  end
  NET["学习通 HTTP"]
  FS["系统 Temp 的 xxt/"]
  CLIBIN --> CLI
  DBIN --> RUN
  CLI --> APP
  APP --> CONTRACT
  APP --> RUN
  APP --> FS
  RUN --> ENG
  RUN --> PROTO
  RUN --> STORE
  ENG --> PROTO
  PROTO --> NET
```

app 层是新增的：它持有「一条命令做一次业务」的编排，cli 只把参数翻成 app 调用并把结果排版。`contract` 只依赖 serde 与 thiserror，不碰网络、不碰文件。

### 1.2 依赖方向不变量

七条，全部可 grep 断言：

1. `xxt-proto` 不 import `rusqlite`、`clap`、`std::fs` 写操作。
2. `xxt-engine` 不 import `rusqlite`、`reqwest`、`clap`，也不 import `xxt-proto` 以外的 IO crate（`crates/xxt-engine/src/lib.rs:3` 已有同类注释）。
3. `contract` 不 import `reqwest`、`rusqlite`、`xxt-proto`。
4. 写请求只从 `src/app/write.rs` 发出，其他模块没有 `POST`。
5. 临时文件只由 `src/app/temp.rs` 造路径，其他模块不拼 `temp_dir()`。
6. 退出码只在 `src/cli/exit.rs` 映射，其他模块返回类型化错误。
7. `app` 不直接 `println!`，输出经 `cli` 的渲染函数。

```bash
# 期望：无输出
grep -rn "rusqlite\|reqwest\|clap" crates/xxt-proto/src crates/xxt-engine/src
grep -rn "temp_dir()" src crates | grep -v "src/app/temp.rs" | grep -v "^src/config.rs"
grep -rn "std::process::exit\|ExitCode::from" src | grep -v "src/cli/exit.rs" | grep -v "src/main.rs"
```

第二条里 `src/config.rs` 是例外：它算私有根目录，不是临时目录。

## 2 crate 划分与职责

### 2.1 三个 package 与根内模块

| 单元 | 职责 | 禁止 |
|---|---|---|
| `xxt-proto` | 端点注册表、HTML/JSON 解析、cxfont、登录 AES、enc 计算、cookie jar、Transport trait 与重试/退避/写不重放/9010 识别；解析结果保留 asset 引用、options key、composite 结构 | 落盘、开终端、自行开 socket |
| `xxt-engine` | 刷课状态机、pacing、worker 池、事件发布；经 `CheckpointStore`/`EventSink`/`AnswerSource` 三个 trait 与外部解耦 | import rusqlite/reqwest/clap，直接读答案文件 |
| `xxt`（根 package） | `contract`（schema 类型与校验）、`app`（六条业务用例）、`run`（编排与 gate）、`store`（实现 engine 的 trait）、`cli`、`creds`、`doctor`；双 bin：`xxt`、`xxtd` | 不新增 crate，不新增 bin |

`contract` 是这一轮新增的模块，对应 D53。它把「schema_version、字段名、拒收规则」集中在一处，app 与 cli 都从它取类型。

### 2.2 每条边界的成本

- proto 独立：crate 边界在编译期强制「协议层零 IO」，删掉则纯度只剩口头约定。
- engine 独立：反向 trait 边界在编译期挡住「引擎直连 SQLite/reqwest」，engine 全状态机测试不需要网络与数据库；删掉则 daemon 与 CLI 各自长出第二套引擎。
- 根 package 合而不拆：app/store/cli 互调不设 pub 边界，少一层接口设计；恢复独立 app crate 的损失是多一层无消费者的 pub 接口。
- contract 单独成模块而不单独成 crate：唯一消费者是根 package 内的 app 与 cli，独立 crate 会多一次发布与版本协调；模块纪律靠 `grep` 断言与 schema 测试守住。

## 3 目录树与写集

### 3.1 目录树

```text
C:\Repos\xxt\
├─ Cargo.toml                       # [workspace] members = ["crates/xxt-proto", "crates/xxt-engine", "."]
├─ Cargo.lock
├─ rust-toolchain.toml
├─ rustfmt.toml
├─ deny.toml
├─ AGENTS.md
├─ README.md
├─ schemas/                         # 机器可读 JSON Schema（D53）
│  ├─ question-set.v1.json
│  ├─ asset-manifest.v1.json
│  ├─ answer-set.v1.json
│  ├─ write-preview.v1.json
│  ├─ write-result.v1.json
│  ├─ captcha-challenge.v1.json
│  ├─ captcha-answer.v1.json
│  ├─ captcha-result.v1.json
│  ├─ job-status.v1.json
│  ├─ operation-result.v1.json
│  └─ error.v1.json
├─ docs/
│  ├─ input/REDESIGN-v1.md          # 只读输入，草案
│  └─ design/
│     ├─ decisions.md               # 权威裁定 D0-D67
│     ├─ architecture.md            # 本文件，唯一架构正本
│     ├─ roadmap-prd.md             # 里程碑与验收命令（D20）
│     ├─ m1-spike.md                # 刷课协议实测
│     └─ acceptance/                # 真账号验收记录
├─ crates/
│  ├─ xxt-proto/
│  │  ├─ Cargo.toml                 # tokio(time,rt) reqwest(rustls) scraper serde thiserror aes cbc md-5 ttf-parser tracing rand
│  │  ├─ src/
│  │  │  ├─ lib.rs
│  │  │  ├─ endpoints.rs            # 端点注册表：id、方法、URL 模板、必需参数、parser、fixture 名、class
│  │  │  ├─ transport.rs            # Transport trait；reqwest 实现；4/15/45s 退避；写不重放；9010 判定
│  │  │  ├─ session/                # mod.rs（CookieJar、CookiePersist、登录态探测）login.rs（fanyalogin）
│  │  │  ├─ model/                  # course chapter taskpoint homework question material exam status
│  │  │  ├─ parse/                  # 一页一文件：courses chapters hw_list work_list dowork notice schedule materials pan exam cards media antispider
│  │  │  ├─ cxfont.rs
│  │  │  ├─ enc.rs                  # workEnc/openc/enc 与 multimedia log 的 enc
│  │  │  └─ error.rs                # ProtoError（thiserror），含 Captcha { endpoint }
│  │  └─ tests/                     # parse_fixtures.rs enc_vector.rs throttle.rs
│  └─ xxt-engine/
│     ├─ Cargo.toml                 # 仅 thiserror
│     ├─ src/                       # lib.rs error.rs job.rs state.rs port.rs pacing.rs pool.rs orphan.rs event.rs clock.rs
│     └─ tests/                     # pool.rs orphan.rs state_machine.rs support/mod.rs
├─ src/
│  ├─ main.rs                       # bin xxt：clap 解析，分发到 cli
│  ├─ bin/xxtd.rs                   # bin xxtd
│  ├─ lib.rs
│  ├─ contract/                     # D53
│  │  ├─ mod.rs                     # schema_version 常量与统一错误
│  │  ├─ question_set.rs            # QuestionSet/Question/Option/Response/AssetRef
│  │  ├─ asset_manifest.rs
│  │  ├─ answer_set.rs              # Answer/Artifact/target 回贴校验
│  │  ├─ write.rs                   # write-preview 与 write-result
│  │  ├─ captcha.rs
│  │  └─ error.rs                   # xxt.error/v1
│  ├─ app/                          # D65
│  │  ├─ mod.rs
│  │  ├─ account.rs                 # login/whoami/account status/doctor（现状保留）
│  │  ├─ read.rs                    # 课程、进度、章节、资料、通知、课表、云盘（现状保留）
│  │  ├─ probe.rs                   # 任务点探针（现状保留，落盘改道 Temp）
│  │  ├─ replay.rs                  # --replay 回放（现状保留，仅 debug 构建）
│  │  ├─ questions.rs               # 取作答页 → question-set
│  │  ├─ assets.rs                  # 物化 → asset-manifest
│  │  ├─ answers.rs                 # answer-set 校验 → preview / 提交
│  │  ├─ write.rs                   # 两段式、上传、回查、pending
│  │  ├─ study.rs                   # engine 端口实现与任务点映射
│  │  ├─ temp.rs                    # 临时根、内容寻址、temp clean
│  │  ├─ captcha.rs                 # 挑战页物化与 captcha answer
│  │  └─ exam.rs
│  ├─ run/                          # 用例编排与闸门（D36）
│  │  ├─ mod.rs
│  │  ├─ gate.rs                    # AccountGate：六类预算、rate_state、端点 backoff（D47）
│  │  ├─ verify.rs                  # 挑战处置：物化挑战 → 等 captcha-answer（D63）
│  │  ├─ read.rs                    # 读用例与快照新鲜度
│  │  ├─ write.rs                   # 两段式：intent → POST → 回查（D37）
│  │  └─ migrate.rs
│  ├─ store/                        # rusqlite：mod.rs schema.rs jobs.rs profiles.rs pending.rs control.rs cache.rs rate.rs migrate.rs
│  ├─ cli/                          # mod.rs account.rs read.rs write.rs study.rs exam.rs captcha.rs temp.rs alias.rs exit.rs
│  ├─ config.rs
│  ├─ creds.rs                      # keyring 主密钥 + AES-256-GCM（D4）
│  └─ doctor.rs                     # 含 --online 单请求探测，无副作用
└─ tests/
   ├─ fixtures/
   │  ├─ pages/                     # 25 个采集页，原名照搬
   │  ├─ empty/                     # 空响应回放
   │  ├─ captcha_9010/              # 9010 页与响应序列
   │  ├─ multimedia_log/            # 上报响应双形态
   │  ├─ json/                      # 题型编码与答案拼装回归样本
   │  ├─ contract/                  # 十一份 schema 的 golden fixture（D53）
   │  └─ recorded/                  # 新录响应
   ├─ cli_e2e.rs
   ├─ contract_roundtrip.rs         # golden fixture 往返 + 拒收用例
   ├─ schema_reject.rs              # 未知字段、未知版本、相对路径、重复 qid
   ├─ pending_write.rs
   ├─ upload_stream.rs
   ├─ asset_temp.rs                 # 内容寻址、0700、gc、hash 重校验
   ├─ gate_clock.rs                 # 假时钟：预算、backoff、无全局停摆
   └─ study_external_answer.rs      # 退出码 9 与 study answer 恢复
```

删除的目录：`src/ai/`、`src/tui/`、`tests/ai/`、`tests/ai_bundle.rs`、`tests/ai_zerror.rs`、`tests/ai_media.rs`、`tests/tui_snapshot.rs`。`src/answerer/` 一并删除：题库检索属于调用方，xxt 不需要第二个答案来源（D62）。

`tests/fixtures/` 是唯一一份 fixture，两个 crate 用 `include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/..."))` 读。

### 3.2 单根目录与写集白名单

私有根只放「跨命令要有状态」的东西：Windows `%LOCALAPPDATA%\xxt`，其他 `$XDG_DATA_HOME/xxt`，`XXT_HOME` 覆盖。

| 路径 | 何时创建 | 上限 | 谁清理 |
|---|---|---|---|
| `config.json` | 可选：用户改过默认值 | 小于 1KB | 不清理 |
| `master.key` | keyring 不可用时的文件主密钥（`src/creds.rs:37-61`） | 小于 100B | 不清理，删了旧库解不开 |
| `xxt.db` | 首次读快照或写库 | 常规小于 5MB | 超过 20MB 时下次开库 `VACUUM` |
| `xxt.db-wal` | 写事务进行时 | 关闭时 `wal_checkpoint(TRUNCATE)` | 进程退出 |
| `state/write.lock` | 每次写请求前后 | 0 字节 | OS 释放 |
| `state/xxtd.lock` | `xxtd` 启动 | 小于 1KB，含 pid/window/accounts | 进程退出删除 |
| `logs/` | 默认关闭，`XXT_LOG=debug` 才写 | 5MB × 7 天 | 下次开日志时按 mtime 自清 |

物化出来的字节不进私有根，全部进系统临时根（D56）：

| 路径 | 内容 | 上限 | 谁清理 |
|---|---|---|---|
| `<temp>/xxt/assets/<sha256>.<ext>` | 题干图片、选项图片、音频、视频、附件 | 单文件 200MiB，整目录 2GiB 后 `temp clean` 报警 | `xxt temp clean`，或 OS 清 Temp |
| `<temp>/xxt/captcha/<challenge_id>.png` | 挑战页图片，给本次 `captcha image` 与随后的 `captcha answer` 读 | 单文件 1MiB | `xxt temp clean` 或 OS 清 Temp；同一 `challenge_id` 覆盖 |
| `<temp>/xxt/probe/<name>.jsonl` | `study probe` 报告、停跑页 | 2MiB，7 天 | 下次写 probe 时按 mtime 自清 |
| `<temp>/xxt/staging/<sha256>/<filename>` | artifact 上传前的临时副本，仅当源文件在不可读位置时才建 | 单文件 200MiB | 上传结束即删 |

Unix 上 `<temp>/xxt/` 与四个子目录一律 `0700`，文件 `0600`。Windows 依赖 `%TEMP%` 的 ACL。

六条配套规则：

1. 内容寻址：asset 文件名是 `<sha256>.<ext>`，同一份字节只有一条路径；原始文件名只进 manifest 的 `filename`，不进路径。扩展名按 mime 推断，推断不出用 `bin`。
2. 只有 `homework files`、`exam files`、`study start`（物化阶段）与 `captcha image` 写 asset。其他命令不在任何目录写隐式文件。
3. 不在 CWD 写任何东西。`probe` 默认输出到 `<temp>/xxt/probe/`，除非用户显式给 `--report <path>`。
4. 使用前重校验：OS 可能随时清 Temp，读到 asset 前必须 `stat` 加 `sha256` 复算，不匹配即 `status=failed`，不猜内容。
5. 用户显式 `--out` 或报告路径属于用户产物，不受临时文件规则约束（§3.3）。
6. Agent 传来的 artifact 是输入文件：xxt 只读，不复制进私有目录，不删除；需要 staging 时只建在 `<temp>/xxt/staging/`，用完删。

原子写：任何 JSON 落盘走 `<final>.tmp.<pid>` + rename，临时文件与目标同目录（`src/config.rs:89` 现在的直接 `fs::write` 违反这条）。删除失败不吞：`src/doctor.rs:92-96` 现在的 `let _ = fs::remove_file` 改为失败即报。

### 3.3 用户产物：下载与导出

下载与导出是用户显式要的产物，不算运行时垃圾。

- 默认目录 `%USERPROFILE%\Downloads\xxt`（其他平台 `~/Downloads/xxt`），结构 `<课程名>/<文件名>`；`-o` 覆盖。`xxt schedule export --format ics` 不带 `-o` 时写这里。
- Windows 文件名清洗：把 `\ / : * ? " < > |` 与控制字符替换为 `_`；去掉结尾空格与点；单段截断到 120 个 UTF-16 码元；全路径截断到 240 字符；命中 `CON`、`PRN`、`AUX`、`NUL`、`COM1-9`、`LPT1-9` 时前缀加 `_`；重名加 `(n)`（`src/app/read.rs:1307-1312` 的 `unique_path` 已有后两条）。
- report、`write-result` 的 `--out` 落点同规则。

### 3.4 删除与改道的落盘物

| 现在的落盘物 | 出处 | 处置 |
|---|---|---|
| `out/halt-<status>.html` | `src/app/probe.rs:424-437` | 改写到 `<temp>/xxt/probe/halt-<status>.html`，留全文；stderr 打印前 200 字节摘要与路径 |
| `out/m1-isdrag.jsonl` | `src/app/probe.rs:29` | 改写到 `<temp>/xxt/probe/`，7 天自清 |
| `answer_cache` 表 | `src/store/schema.rs:52-58` | 删表，答案不落库（D65） |
| `ui_state` 表 | 本文 R2 版 §7.1 | 删，TUI 取消（D52） |
| 验证码 PNG | 现状 `src/app/probe.rs` 落盘给终端 | 改到 `<temp>/xxt/captcha/`，留到 `xxt temp clean`；不再「不落盘」（D63） |
| `state/cooldown.json` | 旧草案 | 不建文件：退避与 strikes 进 `rate_state` 表 |
| 明文旧凭据 | 参考实现遗留 | `xxt account migrate` 导入后打印原路径，由用户决定是否删 |

## 4 Agent 契约总则

### 4.1 schema 清单与版本形状

`schema_version` 的取值形状是 `<product>.<name>/v1`，v1 内字段只增不改；增到要改语义时新开 `v2`，旧版本继续被接受一个里程碑周期。

| `schema_version` | 产出方 | 消费方 | 命令 |
|---|---|---|---|
| `xxt.question-set/v1` | xxt | Agent | `homework questions`、`exam questions`、`study start`（物化 quiz 时） |
| `xxt.asset-manifest/v1` | xxt | Agent | `homework files`、`exam files` |
| `xxt.answer-set/v1` | Agent | xxt | `homework submit --input`、`exam submit --input`、`study answer --input` |
| `xxt.write-preview/v1` | xxt | 人、Agent | `homework submit --dry-run`、`exam submit --dry-run` |
| `xxt.write-result/v1` | xxt | 人、Agent | `homework submit --yes`、`exam submit --yes` |
| `xxt.captcha-challenge/v1` | xxt | 人、Agent | `captcha image` |
| `xxt.captcha-answer/v1` | 人、Agent | xxt | `captcha answer --input` |
| `xxt.captcha-result/v1` | xxt | 人、Agent | `captcha answer` 成功后 |
| `xxt.job-status/v1` | xxt | 人、Agent | `study start`、`study status`、`study pending`、`study plan`、`study watch`、`study answer` |
| `xxt.operation-result/v1` | xxt | 人、Agent | `login`、`whoami`、`account status`、`account migrate`、`doctor`、读命令、`task resume`、`temp clean` |
| `xxt.error/v1` | xxt | 调用方 | 任意命令失败 |

表里十一份是全部。任何命令的 `--json` 输出都必须落在其中一份上，没有「单命令内联形状」的例外；`schemas/` 里少一份、或者文档里出现表外的 `schema_version`，都算缺陷。没有专属字段集的命令用 §4.5 的两个通用 schema，不另造。

`schemas/` 下每个版本一份机器可读 JSON Schema（draft 2020-12），由 `src/contract` 的类型生成或手写后加一致性测试。运行期不读 schema 文件：校验逻辑在 `src/contract`，schema 文件用来给外部 Agent 与编辑器用，两者用 golden fixture 比对（§15.1）。

### 4.2 stdout/stderr 契约

| 模式 | stdout | stderr | 退出码 |
|---|---|---|---|
| `--json` 成功 | 恰好一个该命令对应 schema 的 JSON 对象 | 人读进度与 warnings，可为空 | 0 |
| `--json` 失败 | `xxt.error/v1` 对象，唯一一个 | 同一错误的人读摘要，可选 | 非 0，见 §11 |
| `--json` 流式（`study probe`、`study watch`） | 一行一个完整 JSON 对象，每行独立可解析且自带 `schema_version` | 同上 | 结束码 |
| 人读模式 | 排版后的文本 | 错误与进度 | 非 0 |

三条不可违反：

1. `--json` 时 stdout 不出现任何非 JSON 字节，包括 warning、进度条、弃用提示。弃用提示走 stderr。
2. 调用方判断成功与否只看退出码与 `xxt.error/v1` 的 `error.type`，不解析 stderr 文本。
3. 同一命令的 `--json` 输出不含时间戳、pid、耗时等易变字段，除非 schema 里明确定义（`write-result.submitted_at` 是例外，它是业务事实）。

### 4.3 拒收规则

所有输入侧 schema（`xxt.answer-set/v1`、`xxt.captcha-answer/v1`）与 xxt 自己产出的对象在回读时都按这张表拒收。命中任一条即退出码 2，`error.type` 为 `InputInvalid`，不落任何写。

| 情况 | 处理 | 错误码 |
|---|---|---|
| 未知字段（`additionalProperties:false`） | 拒收，报字段路径 | 2 |
| 缺必填字段 | 拒收 | 2 |
| 未知 `schema_version` | 拒收，报见过的版本列表 | 2 |
| 相对路径、`~` 开头、Windows 盘符缺省的路径 | 拒收，要求绝对路径 | 2 |
| 重复 qid（或组合题里重复 child id） | 拒收 | 2 |
| qid 不在对应 question-set 里 | 拒收，多出来的 qid 永远失败 | 2 |
| 题未作答且没有 `--allow-partial` | 拒收，列缺题 | 2 |
| 答案类型与页面 `answer_type` 不兼容 | 拒收，例如对 `answer_type=19` 给 `type=choice` | 2 |
| 单选给 2 个 key | 拒收 | 2 |
| 多选给 0 个 key，或 key 重复 | 拒收 | 2 |
| 填空 `index` 从 0 起、重复、超出页面空数 | 拒收 | 2 |
| artifact 不存在、不是普通文件、为空、超过 200MiB | 拒收 | 2 |
| artifact 的 `sha256` 与实际不符 | 拒收 | 2 |
| artifact 的 `kind` 与扩展名/mime 冲突（`kind=image` 但 `.pdf`） | 拒收 | 2 |
| `target` 与当前作业不一致 | 拒收，这是防贴错作业的唯一手段 | 2 |

### 4.4 错误信封

```json
{
  "schema_version": "xxt.error/v1",
  "ok": false,
  "error": {
    "type": "InputInvalid",
    "code": 2,
    "message": "answers[2].choices: 未知字段 \"letters\"",
    "hint": "xxt.answer-set/v1 的字段名是 choices，见 schemas/answer-set.v1.json"
  }
}
```

`type` 的取值与 `code` 一一对应（§11 的表）。`message` 带字段路径，`hint` 可选，只给能直接照做的下一步。老信封 `{"ok":false,"error":{"type","message"}}`（`src/cli/exit.rs:82-99`）被这一版取代：多了 `schema_version` 与 `code`，字段只增。

### 4.5 通用输出：operation-result 与 job-status

两个 schema 承接没有专属字段集的命令，避免出现表外的形状。

`xxt.operation-result/v1`：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `schema_version` | string | 是 | 固定 `xxt.operation-result/v1` |
| `ok` | boolean | 是 | 命令是否达成目的 |
| `action` | string | 是 | 命令 id，例如 `temp.clean`、`task.resume`、`course.list` |
| `data` | object \| null | 是 | 该命令自己的载荷；键集按命令固定，写在该命令的 schema fixture 里 |
| `count` | integer \| null | 是 | 列表类命令的元素数，动作类为 null |
| `notes` | array | 是 | 人读字符串数组，可为空 |

`data` 里不出现 token、cookie 与带 query 的完整 URL。列表类命令把数组放在 `data.items`，元素键集由命令决定，同一命令的元素键集一经发布只增不改。M2 交付的读命令以前直接输出数组、没有 `schema_version`，现在统一包进 `data.items`，元素键集不变；parity 与验收命令取 `.data.items[]`。

`xxt.job-status/v1`：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `schema_version` | string | 是 | 固定 `xxt.job-status/v1` |
| `event` | string \| null | 是 | 流式行给值：`progress`、`passed`、`captcha`、`backoff`、`paused`、`error`；非流式为 null |
| `jobid` | string \| null | 是 | 事件所属 job；非流式为 null |
| `play_time` | integer \| null | 是 | 秒；`progress` 与 `passed` 有值 |
| `duration` | integer \| null | 是 | 秒；同上 |
| `is_passed` | boolean \| null | 是 | 同上 |
| `daemon` | object \| null | 是 | `{alive, pid, window}`；只有 `study status` 给，其余 null |
| `jobs` | array | 是 | `{jobid, kind, state, paused_reason, checkpoint_secs, attempts, course_id}`；状态类命令给全量，事件行给空数组 |

`jobid` 一律字符串。`jobs.jobid` 在 SQLite 里是 TEXT，平台返回值也不保证是整数，用数字会把 `"3394078"` 与 `3394078` 记成两行。

## 5 question-set 契约

### 5.1 顶层字段

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `schema_version` | string | 是 | 固定 `xxt.question-set/v1` |
| `target` | object | 是 | 见下表，必须原样出现在 answer-set 里 |
| `content_format` | string | 是 | 固定 `plain_text_asset_refs_v1` |
| `questions` | array | 是 | 按页面顺序，可为空（空卷也输出） |
| `assets` | array | 是 | AssetRef 数组，可为空 |

`target` 的字段：

| 字段 | 类型 | 必填 | homework | exam | study_quiz |
|---|---|---|---|---|---|
| `kind` | string | 是 | `homework` | `exam` | `study_quiz` |
| `course_id` | string | 是 | 课程 id | 课程 id | 课程 id |
| `course_name` | string | 是 | 课程名 | 课程名 | 课程名 |
| `clazz_id` | string | 是 | 班级 id | 班级 id | 班级 id |
| `work_id` | string \| null | 是 | 作业 id | null | null |
| `exam_id` | string \| null | 是 | null | 考试 id | null |
| `job_id` | string \| null | 是 | null | null | 任务点 jobid |
| `index` | integer \| null | 是 | 作业序号 | 考试序号 | null |
| `title` | string | 是 | 作业标题 | 考试标题 | 任务点标题 |

`content_format` 只有一个值，原因是 v1 的正文规范化规则写死在 §5.5。将来要加 Markdown 或保留原始 HTML 时新开 `..._v2`，不在 v1 里加字段。

### 5.2 Question 字段

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `qid` | string | 是 | 页面 `data`/`itemId`，提交与答案匹配的唯一键 |
| `number` | integer | 是 | 页面内序号，从 1 起 |
| `kind` | string | 是 | `typeName` 原样，例如 `单选题`、`简答题`、`听力题` |
| `answer_type` | integer | 是 | 平台 `answertype` 隐藏域的原始数字码，不归一化 |
| `stem` | string | 是 | 归一化题干，asset 位置用 `[asset:aN]` |
| `options` | array | 是 | 元素为 `{key, label, text}`，无选项时为空数组 |
| `response` | object | 是 | 归一化作答形态，见 §5.3 |
| `children` | array | 是 | 组合题子题，非组合题为空数组 |

`options[]` 的字段：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `key` | string | 是 | `div.answerBg > span.num_option` 的 `data` 属性，提交只用它 |
| `label` | string | 是 | 页面显示字母，`randomOptions` 时可能与 `key` 不同 |
| `text` | string | 是 | 选项正文，同样支持 `[asset:aN]` |

`key` 与 `label` 必须同时给，原因是两者都可能与页面顺序不一致。`biz-final-quiz.html:735-747` 是 qid `406606706` 的四个选项：DOM 顺序与 `data` 依次是 C、D、A、B，显示字母依次是 A、B、C、D。`randomOptions` 打开时这个错位是常态，只给一个字段，调用方一定会拿错。

### 5.3 response 归一

`response.type` 的七个取值与平台 `answer_type` 的对应：

| `answer_type` | `response.type` | 平台语义 | `response` 附加字段 |
|---|---|---|---|
| 0 | `choice` | 单选 | 无 |
| 1 | `multi_choice` | 多选 | 无 |
| 2 | `fill_blank` | 填空 | `blanks`：页面已知空数时给整数，未知给 null |
| 3 | `judge` | 判断 | 无 |
| 4、5、6、7、8、18 | `text` | 简答、论述、其它 | 无 |
| 9 | `text` | 编程（按简答处理，`submit.py:140-147`，未验证） | 无 |
| 19 | `composite` | 组合、听力 | 无，子题在 `children` |
| 其它 | `unsupported` | 未知题型 | `raw_type`：原始数字码的字符串形式 |

`unsupported` 必须保留原码，不许悄悄压成 `text`。原因是压成 `text` 后 xxt 会用一个错字段名提交，平台回 200，作业看起来交了，题是空的。

### 5.4 组合题与听力

`answer_type=19` 的题是父题，`children[]` 每一项：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | string | 是 | 子题 uuid（页面 `itemId`），答案里也用它，不用 qid |
| `number` | integer | 是 | 子题在父题内的序号，从 1 起 |
| `kind` | string | 是 | 子题的 `typeName` |
| `answer_type` | integer | 是 | 子题原始码，只允许 0、1、2、3、4、5、6、7、8、18 |
| `stem` | string | 是 | 子题题干 |
| `options` | array | 是 | 子题选项 |
| `response` | object | 是 | 同 §5.3，不允许 `composite` 与 `unsupported` |

两条硬约束：子题不允许再嵌套 `children`；父题自己不携带选项，题干可能只有一句 `based on the following news item`，真正的问题在子题与音频里。

听力题的音频是父题的 asset：`AssetRef.qid` 是父题 qid，`child_id` 为 null，`role` 为 `audio`。音频在页面上是 `iframe.ans-insertaudio-module`，objectid 在 `data` 属性而不是 `objectid`（合成页 `tests/test_listening.py:29`）。真实听力作业页面样本为零，这一段的 DOM 形态属未验证（§16.3）。

### 5.5 正文规范化

`content_format=plain_text_asset_refs_v1` 的七条规则：

1. HTML 归一为 UTF-8 纯文本，只取文本节点，丢掉全部标签与属性。
2. 段落之间用 `\n\n`，`<br>` 与 `<br/>` 变成单个 `\n`。
3. 题干里的 `<img>` 换成 `[asset:aN]`，位置保留在文中的原位。`hp1.html:332` 的图夹在两句说明之间，丢位置信息就没法回填。
4. 题干里的 `iframe.attach-iframe` 也换成 `[asset:aN]`，`role` 为 `attachment`。
5. 填空编号只从页面真实的 `<input>` / `<textarea>` 控件顺序生成 `【1】`、`【2】`，序号从 1 起。下划线、连续全角空格、连续半角空格不再自动推断成填空位，防止把排版空白误判成答案位置。页面已有编号时保留页面编号。
6. 行内连续空白压成一个空格，行首尾空白去掉，空行最多保留一个。
7. 不输出原始 HTML dump，不保留 class、style、事件属性。题目原文里的尖括号与 `&` 原样保留，不转义（它是纯文本字段，不是 HTML）。

### 5.6 AssetRef

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | string | 是 | `a1`、`a2`，按出现顺序编号，同一 question-set 内唯一 |
| `qid` | string | 是 | 所属题 qid；组合题的音频与附件仍记父题 qid |
| `child_id` | string \| null | 是 | 子题 uuid，父题级 asset 为 null |
| `role` | string | 是 | `stem_image`、`option_image`、`audio`、`video`、`attachment`、`instructions`、`captcha`、`other` |
| `option_key` | string \| null | 是 | `role=option_image` 时给选项 key，其余 null |
| `source` | object | 是 | tagged：`{"kind":"objectid","objectid":"<32hex>"}` 或 `{"kind":"direct_url","url":"https://..."}` |
| `filename` | string \| null | 是 | 页面上写的文件名，可能带 `../` 前缀 |
| `mime` | string \| null | 是 | 由扩展名推断，推断不出为 null |
| `bytes` | integer \| null | 是 | question-set 阶段一律 null |
| `sha256` | string \| null | 是 | question-set 阶段一律 null |
| `status` | string | 是 | question-set 阶段固定 `referenced` |

question-set 阶段不给 `path`，不给 `bytes`，不给 `sha256`。原因是这三样只有物化之后才存在，提前给会诱导调用方以为文件已经在磁盘上。

两套 id 体系不能合并：题干附件是 32 位小写 hex 的 `objectid`，资料区是整数 `data_id`（`mooc2-ans_coursedata_stu-datalist.html:10`；解析在 `crates/xxt-proto/src/parse/materials.rs:22-41`）。前者走 `/ananas/status/<objectid>` 或 `ueditorupload/read?objectId=`，后者走 `coursedata/downloadData` 再 302 到 CDN。

### 5.7 完整示例

示例里的 qid、objectid、sha256、题目正文、课程与作业编号均为示意值，不对应任何真实页面，形状与字段名与实现一致。

```json
{
  "schema_version": "xxt.question-set/v1",
  "target": {
    "kind": "homework",
    "course_id": "23456789",
    "course_name": "高等数学(二)",
    "clazz_id": "1122334",
    "work_id": "4556677",
    "exam_id": null,
    "job_id": null,
    "index": 3,
    "title": "第三章 习题"
  },
  "content_format": "plain_text_asset_refs_v1",
  "questions": [
    {
      "qid": "406563152",
      "number": 1,
      "kind": "单选题",
      "answer_type": 0,
      "stem": "Which word means the same as [asset:a1]?",
      "options": [
        {"key": "A", "label": "A", "text": "manipulate"},
        {"key": "C", "label": "B", "text": "engage"},
        {"key": "D", "label": "C", "text": "restore"}
      ],
      "response": {"type": "choice"},
      "children": []
    },
    {
      "qid": "406450999",
      "number": 2,
      "kind": "填空题",
      "answer_type": 2,
      "stem": "在 Frame 窗体上有一个红色的正方形，边长【1】，面积【2】。",
      "options": [],
      "response": {"type": "fill_blank", "blanks": 2},
      "children": []
    },
    {
      "qid": "406700011",
      "number": 3,
      "kind": "听力题",
      "answer_type": 19,
      "stem": "based on the following news item",
      "options": [],
      "response": {"type": "composite"},
      "children": [
        {
          "id": "8b1c2d3e-0000-4000-8000-000000000001",
          "number": 1,
          "kind": "单选题",
          "answer_type": 0,
          "stem": "What is the news mainly about?",
          "options": [
            {"key": "A", "label": "A", "text": "a trade deal"},
            {"key": "B", "label": "B", "text": "a court ruling"}
          ],
          "response": {"type": "choice"}
        },
        {
          "id": "8b1c2d3e-0000-4000-8000-000000000002",
          "number": 2,
          "kind": "判断题",
          "answer_type": 3,
          "stem": "The news mentions a deadline.",
          "options": [],
          "response": {"type": "judge"}
        }
      ]
    }
  ],
  "assets": [
    {
      "id": "a1",
      "qid": "406563152",
      "child_id": null,
      "role": "stem_image",
      "option_key": null,
      "source": {
        "kind": "direct_url",
        "url": "https://p.ananas.chaoxing.com/star3/origin/d8e39ce0f9e7420846a3ef254f03af9e.png"
      },
      "filename": "图片1.png",
      "mime": "image/png",
      "bytes": null,
      "sha256": null,
      "status": "referenced"
    },
    {
      "id": "a2",
      "qid": "406700011",
      "child_id": null,
      "role": "audio",
      "option_key": null,
      "source": {
        "kind": "objectid",
        "objectid": "3f9a1c2b4d5e6f708192a3b4c5d6e7f8"
      },
      "filename": "../sample.mp3",
      "mime": "audio/mpeg",
      "bytes": null,
      "sha256": null,
      "status": "referenced"
    }
  ]
}
```

## 6 asset 物化与临时文件

命令叫 `homework files`：用户与 Agent 拿到的是本地文件。协议术语仍叫 asset，因为它描述的是题目资产（题干图片、选项图片、音频、视频、附件），不是 xxt 的产物。两者指同一批字节，manifest 的字段名不因命令改名而动。

### 6.1 临时根

根是 `std::env::temp_dir()/xxt/`，`XXT_TMP` 可覆盖。四个子目录：`assets/`、`captcha/`、`probe/`、`staging/`。根与子目录在 Unix 上 `0700`；文件 `0600`；创建时用 `create_dir_all` 后 `set_permissions`，已存在时也要复核权限，不复核就等于让上一次的 0777 留在那里。

`xxt` 不在私有根下造 asset 目录，也不把 asset 字节写进 SQLite。媒体字节进数据库的代价是每次备份与每次 `VACUUM` 都拖着几百 MB，而它随时可以重新下载。

### 6.2 内容寻址

`assets/<sha256>.<ext>`，`sha256` 是小写 64 位 hex，`ext` 由 mime 推断（`image/png`→`png`，`audio/mpeg`→`mp3`，`application/pdf`→`pdf`），推断不出用 `bin`。同一份字节重复物化时直接复用已有路径，不重写文件。

原始文件名只出现在 manifest 的 `filename` 字段。路径里出现中文文件名会带来编码、长度、大小写与保留名四类问题，而 manifest 已经能给出人类可读的名字。

### 6.3 asset-manifest

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `schema_version` | string | 是 | 固定 `xxt.asset-manifest/v1` |
| `target` | object | 是 | 与 question-set 完全一致，逐字段相等 |
| `assets` | array | 是 | 顺序与 question-set 的 `assets` 一致 |
| `stats` | object | 是 | 见下 |

`assets[]` 的字段：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | string | 是 | 与 question-set 的 `id` 相同 |
| `qid` | string | 是 | 同 question-set |
| `child_id` | string \| null | 是 | 同 question-set |
| `role` | string | 是 | 同 question-set |
| `option_key` | string \| null | 是 | 同 question-set；`role=option_image` 时给选项 key |
| `source` | object | 是 | 同 question-set 的 tagged 形状：`{"kind":"objectid","objectid":"<32hex>"}` 或 `{"kind":"direct_url","url":"https://..."}` |
| `status` | string | 是 | `materialized` 或 `failed` |
| `path` | string \| null | 是 | 绝对路径，必须位于临时根下；`failed` 时为 null |
| `filename` | string \| null | 是 | 原始文件名 |
| `mime` | string \| null | 是 | 物化时探测到的 mime |
| `bytes` | integer \| null | 是 | 实际字节数，`failed` 时为 null |
| `sha256` | string \| null | 是 | 实际内容哈希，`failed` 时为 null |
| `error` | string \| null | 是 | `failed` 时的原因，`materialized` 时为 null |

`stats` 至少有 `requested`、`materialized`、`failed`、`bytes` 四个整数，`bytes` 是成功物化的字节总和。

部分失败仍然输出完整 manifest：`status=failed` 的项带 `error`，命令退出码 7。全部成功退出码 0。整体失败（例如作答页都取不到）走 `xxt.error/v1`，退出码 1 或 4。

### 6.4 完整示例

```json
{
  "schema_version": "xxt.asset-manifest/v1",
  "target": {
    "kind": "homework",
    "course_id": "23456789",
    "course_name": "高等数学(二)",
    "clazz_id": "1122334",
    "work_id": "4556677",
    "exam_id": null,
    "job_id": null,
    "index": 3,
    "title": "第三章 习题"
  },
  "assets": [
    {
      "id": "a1",
      "qid": "406563152",
      "child_id": null,
      "role": "stem_image",
      "option_key": null,
      "source": {
        "kind": "direct_url",
        "url": "https://p.ananas.chaoxing.com/star3/origin/d8e39ce0f9e7420846a3ef254f03af9e.png"
      },
      "status": "materialized",
      "path": "C:\\Users\\Administrator\\AppData\\Local\\Temp\\xxt\\assets\\9c1f0a2b3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8.png",
      "filename": "图片1.png",
      "mime": "image/png",
      "bytes": 18422,
      "sha256": "9c1f0a2b3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8",
      "error": null
    },
    {
      "id": "a2",
      "qid": "406700011",
      "child_id": null,
      "role": "audio",
      "option_key": null,
      "source": {
        "kind": "objectid",
        "objectid": "3f9a1c2b4d5e6f708192a3b4c5d6e7f8"
      },
      "status": "failed",
      "path": null,
      "filename": "../sample.mp3",
      "mime": "audio/mpeg",
      "bytes": null,
      "sha256": null,
      "error": "status 接口返回 403：缺 Referer 或 source 已过期"
    }
  ],
  "stats": {
    "requested": 2,
    "materialized": 1,
    "failed": 1,
    "bytes": 18422
  }
}
```

### 6.5 gc 与失效重校验

```bash
xxt temp clean --older-than 7d --json
```

输出 `xxt.operation-result/v1`：`{"schema_version":"xxt.operation-result/v1","ok":true,"action":"temp.clean","data":{"removed":12,"bytes":48213,"kept":3},"count":12,"notes":[]}`。`--older-than` 接受 `Nh`、`Nd`、`Nw`，默认 `7d`；`--dry-run` 只报数不删。清理只动 `<temp>/xxt/` 下的四个子目录，不碰私有根、用户产物、Agent 的 artifact。

三条硬规则：

1. 使用前重校验：读 asset 前 `stat` 加 `sha256` 复算。文件不在或哈希不符，该项在 manifest 里记 `failed`，`error` 写「临时文件已被清理或改写」，命令退出码 7，不重新下载（物化命令才下载）。
2. 不跨命令假设文件还在。`homework files` 与 `homework submit` 之间可能隔着几小时，OS 清 Temp 的时机不可控。
3. artifact 是另一边：Agent 给的路径属于调用方，xxt 只读，不 gc，不复制进私有目录。

## 7 answer-set 契约

### 7.1 顶层与 target 回贴

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `schema_version` | string | 是 | 固定 `xxt.answer-set/v1` |
| `target` | object | 是 | 从 question-set 逐字段复制 |
| `answers` | array | 是 | 见 §7.2 |

`target` 必须与当前取到的 question-set 的 `target` 逐字段相等，任一字段不等即拒收（退出码 2）。这条是防贴错作业的唯一手段：两个作业的题号可能都是 1 到 20，qid 却不同；只比 qid 会漏掉「同一份答案贴到另一门课」的情况。

### 7.2 六种答案类型

每种是 tagged union，`type` 之外的字段由 `type` 决定，未知字段一律拒收。

| `type` | 字段 | 约束 | 提交时映射 |
|---|---|---|---|
| `choice` | `qid`、`choices` | `choices` 恰好 1 个元素，值是 option 的 `key` | `answer{qid}` = 该 key |
| `multi_choice` | `qid`、`choices` | 至少 1 个元素，元素互不重复；顺序由 xxt 排序 | `answer{qid}` = key 升序连写 |
| `judge` | `qid`、`value` | 布尔 | `answer{qid}` = `true`/`false` 字符串 |
| `fill_blank` | `qid`、`blanks` | 元素为 `{index, text}`，`index` 从 1 起、不重复、不超过页面空数 | `answerEditor{qid}{index}` = 每空一段 HTML |
| `text` | `qid`、`text`、`artifacts` | `text` 是纯文本，可为空串；`artifacts` 可为空数组；两者同时为空拒收 | `answer{qid}` = 生成的 HTML |
| `composite` | `qid`、`children` | 子答案 `{id, type, ...}`，`type` 只能是 `choice`、`multi_choice`、`judge`、`fill_blank`、`text` | `answer{qid}` = 原生 JSON 串 |

`composite` 的子答案用 `id` 而不是 `qid`，字段名与 question-set 的 `children[].id` 一致。子题的 `type` 必须与页面的 `answer_type` 兼容，覆盖即报错。

`multi_choice` 的排序由 xxt 做，提交用 `key` 不用 `label`。原因是 `randomOptions` 打开时页面会对字母串排序（`biz-dowork.html` 的 `sortMultiAnswer()`），答案顺序与页面显示顺序不一致，回查比对时会变。

`fill_blank` 的 `blanks` 必须是「空位序号到文本」的映射，不是从 0 起的数组下标。平台字段是 `answerEditor{qid}{n}`，`n` 从 1 起；用 0 起会整体错一位。

### 7.3 artifact

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `kind` | string | 是 | `image` 或 `file` |
| `path` | string | 是 | 绝对路径，指向调用方机器上的普通文件 |
| `filename` | string \| null | 是 | 可选，缺省用路径的文件名部分 |
| `mime` | string \| null | 是 | 可选，缺省按扩展名推断 |
| `sha256` | string \| null | 是 | 可选，给了就校验 |

校验顺序固定：存在 → 是普通文件（不跟随符号链接） → 非空 → 不超过 200MiB → `sha256`（若给） → 扩展名与 `mime` 不与 `kind` 冲突。任一步失败退出码 2，错误带 `qid` 与路径。

`kind=image` 只接受 `png`、`jpg`、`jpeg`、`gif`、`webp`、`bmp`；`kind=file` 接受其余，但拒绝可执行扩展名（`exe`、`dll`、`msi`、`bat`、`cmd`、`ps1`、`sh`）。拒绝可执行文件不是安全策略，是因为平台侧不渲染它，交上去等于交一个空答案。

### 7.4 拒收与部分提交

| 情况 | 行为 |
|---|---|
| 缺题（question-set 有、answer-set 没有） | 默认拒收，退出码 2，列出缺的 `qid` 与 `number` |
| 缺题但给了 `--allow-partial` | 允许，未答的题按平台原生「不填」处理；`write-preview` 与 `write-result` 的 `warnings` 列出缺题 |
| 多出来的 `qid` | 永远拒收，`--allow-partial` 也不放行 |
| 重复 `qid` 或重复 child id | 拒收 |
| 答案类型与 `answer_type` 不兼容 | 拒收 |
| artifact 校验失败 | 拒收；即使 `--allow-partial` 也不降级，因为交一个空附件比不交更糟 |

`--allow-partial` 的作用域只有「缺题」。它不改变多题、重复、类型不兼容、附件失败这四类，这四类的性质是「答案包本身错了」，不是「少交了一题」。

### 7.5 完整示例

与 §5.7 的 question-set 对应。

```json
{
  "schema_version": "xxt.answer-set/v1",
  "target": {
    "kind": "homework",
    "course_id": "23456789",
    "course_name": "高等数学(二)",
    "clazz_id": "1122334",
    "work_id": "4556677",
    "exam_id": null,
    "job_id": null,
    "index": 3,
    "title": "第三章 习题"
  },
  "answers": [
    {
      "qid": "406563152",
      "type": "choice",
      "choices": ["C"]
    },
    {
      "qid": "406450999",
      "type": "fill_blank",
      "blanks": [
        {"index": 1, "text": "6"},
        {"index": 2, "text": "36"}
      ]
    },
    {
      "qid": "406700011",
      "type": "composite",
      "children": [
        {
          "id": "8b1c2d3e-0000-4000-8000-000000000001",
          "type": "choice",
          "choices": ["A"]
        },
        {
          "id": "8b1c2d3e-0000-4000-8000-000000000002",
          "type": "judge",
          "value": true
        }
      ]
    }
  ]
}
```

带 artifact 的 `text` 答案：

```json
{
  "qid": "406650000",
  "type": "text",
  "text": "实验步骤见截图。",
  "artifacts": [
    {
      "kind": "image",
      "path": "C:\\Users\\Administrator\\Pictures\\exp9-step3.png",
      "filename": "exp9-step3.png",
      "mime": "image/png",
      "sha256": null
    }
  ]
}
```

## 8 写路径：上传与两段式

### 8.1 答案的物理形态

xxt 不发明答案格式。提交的是作答页 `#submitForm` 的原生字段值（`biz-dowork.html:676` 起的表单，`submit.py:190-246` 的 `build_request`）：

| 题型 | 字段名 | 值 |
|---|---|---|
| 单选 | `answer{qid}` | 单个字母 `A` |
| 多选 | `answer{qid}` | 字母连写 `AD`，无分隔符，升序 |
| 判断 | `answer{qid}` | 字符串 `true` / `false` |
| 填空 | `answerEditor{qid}{n}` | 每空一段 HTML，`n` 从 1 起 |
| 简答、论述、其它 | `answer{qid}` | 富文本 HTML |
| 组合、听力 | `answer{qid}` | 原生 JSON 串 `[{"<子题uuid>":{"type":0,"answer":"A"}}]` |

其余字段从页面透传，不手抄：`courseId`、`classId`、`knowledgeid`、`cpi`、`workRelationId`、`workAnswerId`、`jobid`、`standardEnc`、`enc_work`、`totalQuestionNum`、`answerwqbid`、`mooc2`、`randomOptions`、`workTimesEnc`。`answerwqbid` 是全部 qid 的尾随逗号串，页面 JS 在提交前填（`biz-dowork.html:1973`）。`workTimesEnc` 例外地不是常量：初值空串，只有 `/work/verify/code` 成功后才由响应的 `data.enc` 填入（`biz-final-quiz.html:248-250`），没走验证码就保持空串，不许提前生成或复用上一次的值。

URL 后缀两套（`submit.py:30-35`）：

| 模式 | 后缀 |
|---|---|
| 提交 | `&ua=pc&formType=post&saveStatus=1&version=1` |
| 暂存 | `&pyFlag=1&ua=pc&formType=post&saveStatus=1&version=1` |

表单里的 `pyFlag` 暂存时为 `1`，提交时为空串。

### 8.2 附件上传

一个接口包办图片与普通文件：

- endpoint：作答页 `#submitForm` 的 host 加 `upload-ans/ueditorupload/attachment`；路径优先取页面 `fileUrl` 正则（缺省 `/ueditorupload/attachment`），正则与拼接在 `pages.py:250-255`，multipart 构造在 `upload.py:75-81`，页面侧隐藏域见 `biz-dowork.html:602-603`。
- query：`uploadtype=work`、`source=1`、`enc2={uploadEnc}`、`t={uploadTimeStamp}`、`uid={userId}`。
- multipart：`upfile` 字段带文件名、字节、mime；表单附加 `name`、`type`、`lastModifiedDate`（格式 `%a %b %d %Y %H:%M:%S GMT+0800 (China Standard Time)`）。
- header：`Referer` 为作答页 URL，`Origin` 为学习通主站，超时 120s。
- 上限 200MiB。最长边尺寸与大小上限是平台策略，不是 schema 约束，先按 200MiB 实现。
- 成功判定：响应 `state` 字段 `.upper() == "SUCCESS"`，`objectid` 缺失时从 `url` 里按 `/star4/` 或 `objectId=` 截取。
- 字节流式发送，不整文件读进内存（D17，反例 `upload.py:75`）。

凭据来源：`uploadEnc`、`uploadTimeStamp`、`userId` 是作答页的 hidden input（`biz-dowork.html:691-693`），也出现在 `window["uploadEnc"]` 等 JS 变量里。`enc` 与页面绑定，换作业必须重新取。提交前必须重新拉一次作答页与 `uploadEnc`，不得跨作业复用。

dry-run 绝不上传。上传本身是写操作，会改变服务端对象存储，`--dry-run` 的预览里只列「将要上传哪些文件」，不动网络。

### 8.3 答案中的嵌入形式

| artifact 类型 | 嵌入 HTML |
|---|---|
| 图片 | `<img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/{objectid}/origin.png">` |
| 非图片 | `<a href="/mooc-ans/ueditorupload/read?objectId={objectid}">{filename}</a>` |

`class="ans-ued-img"` 照抄参考实现（`upload.py:56-60`）。平台侧渲染是否依赖这个 class 未验证，去掉它省不了多少字节，不能省。

不用 iframe 或文件卡片形式：题干附件确实用 `insertCloud` iframe，学生答案侧没有任何已交样本证明 iframe 能过 `/work/validate`（`evalview-*.html`、`biz-u6-result.html` 里 `ueditorupload` 计数为 0，只有一条实现声明与二手佐证）。这条属于未验证（§16.3），M3 的验收要用一次真提交确认。

纯文本答案的 HTML 生成：按 `\n` 分段，每段包 `<p>`，空行丢弃，HTML 特殊字符转义。`text` 字段不接受原始 HTML，xxt 负责转义与分段。

### 8.4 两段式

```mermaid
sequenceDiagram
  participant A as Agent
  participant C as CLI
  participant W as app/write
  participant P as proto
  participant S as store
  participant X as 学习通
  A->>C: answer-set 文件
  C->>W: 读取并校验（§4.3、§7.4）
  W-->>C: 拒收则退出码 2，不触网
  W->>P: GET 作答页（重新拉，不复用缓存）
  P->>X: GET task 链接
  X-->>P: 302 到作答页
  P-->>W: DoworkPage 加 hidden 字段
  W->>P: GET mooc-ans/work/validate
  P-->>W: status 3 正常，2 要验证码，1 账号异常
  W->>W: 逐题比对 qid、answer_type、选项 key
  W-->>C: write-preview（dry-run 到此为止，退出码 0）
  C->>W: --yes
  loop 每个 artifact
    W->>P: POST upload-ans/ueditorupload/attachment
    P->>X: multipart
    X-->>P: state=SUCCESS 与 objectid
    W->>S: 记录 objectid 到本次 journal
  end
  W->>S: INSERT pending_writes(intent, payload_json)
  W->>P: POST addStudentWorkNewWeb（不重放）
  P-->>W: 200 / 超时 / 非 JSON
  W->>P: GET 作业列表与详情回查
  P-->>W: 已交与时间戳，或未交
  W->>S: UPDATE pending_writes SET resolved_at
  W-->>C: write-result（以回查结论为准）
```

五条不可省：

1. 校验先于触网。answer-set 自身的问题（字段、路径、类型）在发第一个请求前就退出码 2。
2. 每次提交前重新拉作答页与 `uploadEnc`。缓存里的 `enc` 属于上一次作业，复用会失败。
3. 先落 intent 再发请求。`pending_writes.intent` 写人要读懂的动作描述，`payload_json` 写入参，写前插入。
4. 以回查为准。POST 的 200 不算成功；回查读列表与详情，状态落 `submitted` 或 `graded` 才算。
5. 写请求不重放。POST 单次发出，3xx 跳登录页判为确定未写入，5xx 与超时判为不确定，落 `pending_writes`，进 pending 恢复。响应断连后不盲目重试。

### 8.5 write-preview 与 write-result

`xxt.write-preview/v1`：

| 字段 | 类型 | 说明 |
|---|---|---|
| `schema_version` | string | 固定值 |
| `target` | object | 从 answer-set 复制 |
| `mode` | string | 固定 `dry_run` |
| `questions` | array | `{qid, number, kind, type, planned, warnings}`，`planned` 是该题将写入的字段与人读值 |
| `uploads` | array | `{qid, path, filename, mime, bytes, action}`，`action` 固定 `would_upload` |
| `validation` | object | `{valid: boolean, issues: [{qid, field, message}]}` |
| `warnings` | array | 字符串数组，列出 `--allow-partial` 放过的缺题等非致命提示，可为空 |
| `will_write` | object | `{endpoint_path, field_count, mode: "submit" 或 "temp_save"}`，路径脱敏 |

`xxt.write-result/v1`：

| 字段 | 类型 | 说明 |
|---|---|---|
| `schema_version` | string | 固定值 |
| `target` | object | 从 answer-set 复制 |
| `mode` | string | `submit` 或 `temp_save` |
| `uploads` | array | `{qid, filename, objectid, url}`，`url` 是嵌入用的最终地址 |
| `request` | object | `{field_count, endpoint_path}`，不含任何 token |
| `verification` | object | `{state, source, detail}`，`state` 取 `pending`、`submitted`、`graded`、`unknown` |
| `warnings` | array | 同 preview |
| `pending_id` | integer \| null | 进 pending 恢复时给 `pending_writes.id` |
| `submitted_at` | integer | unix 秒 |

`verification.state=unknown` 表示回查不可信，退出码 5，写 `pending_writes`，不重放。

### 8.6 回查、pending 与 journal

回查只读：刷新作业列表拿 `status` 文案，再读详情页拿得分与状态标记。列表与详情冲突时降级 `unknown` 而不是猜（`status.py:18-37`）。以「重新读取页面或列表」为准，不以 POST 回执为准。

pending 的三种结局：

| 情况 | 行为 |
|---|---|
| 回查确认已交 | `pending_writes.resolved_at` 写入，命令退出码 0 |
| 回查确认未交 | 保留 pending 行，退出码 5，提示用 `xxt account status --probe` 复核后人工决定是否重发 |
| 回查本身失败 | 退出码 5，不改 pending 行 |

journal 记录 artifact 的 `objectid`：`pending_writes.payload_json` 里带 `uploads[]`，每项有 `objectid` 与嵌入 HTML 摘要。原因是一次提交若中途断连，重发时不能重新上传一份，否则服务端会留两份孤儿附件。

`xxt task resume`（D37 的入口）在 v1 只做两件事：列出 pending、标记人工复核完成。它不发写请求。

## 9 study：章节任务点的自动化完成

`study` 指「把一门课的章节任务点跑完」：视频、音频、文档、阅读、测验五类，不是模型学习，也不涉及课程内容理解。答案侧只认外部注入，见 §9.1。

### 9.1 AnswerSource 的语义

端口保留，语义改变：它从「查题库」变成「读外部预载答案」。xxt 内部没有任何实现调用模型，也没有第二个答案来源。

```rust
pub struct AnswerQuery<'a> {
    pub qid: &'a str,
    pub answer_type: u32,
    pub kind: &'a str,
    pub stem: &'a str,
    pub options: &'a [OptionItem],
}

pub trait AnswerSource: Send + Sync {
    fn lookup(&self, query: &AnswerQuery<'_>) -> Result<Option<Answer>, EngineError>;
}
```

`AnswerQuery` 至少带 `qid`、`answer_type`、`kind`、`stem`、`options`。材料理解发生在 engine 之外：engine 只问「这个 qid 有没有答案」，不读页面、不下载音频、不理解题干。

`Answer.values` 的语义收窄为「页面字段值」：单选一个字母，多选字母升序，判断 `true`/`false`，填空第 n 空，简答 HTML。它不再是「模型返回的文本」。

### 9.2 quiz 任务点的暂停与恢复

```mermaid
stateDiagram-v2
  [*] --> queued
  queued --> running: worker 认领
  running --> paused: 命中 quiz 且无预载答案
  running --> done: isPassed 为真
  running --> failed: Transport 错误
  paused --> queued: study answer 写入答案
  paused --> queued: study resume（人工解除）
  failed --> queued: attempts 小于 5
  failed --> dead: attempts 达 5
  queued --> skipped: 已通过或策略排除
  done --> [*]
  dead --> [*]
  skipped --> [*]
```

命中 `quiz` 任务点且 `AnswerSource` 返回 `None` 时：

1. 先把 checkpoint 落库（`jobs.state = paused`，`paused_reason = manual`）。
2. 把该任务点的题目写成 question-set，同一份同时写入 `<temp>/xxt/probe/` 便于复查，并在 stdout 输出（`--json` 时是唯一对象）。
3. 退出码 9，`error.type = WaitingExternalAnswer`，`error.hint` 给出下一步命令。

恢复只有一条命令：

```bash
xxt study answer <job-id> --input answers.json --json
```

它校验 answer-set（§7），把答案写进进程内答案表，把 job 置回 `queued`，输出 `xxt.job-status/v1`，然后由 worker 重认领。这条命令不提交、不回查，所以输出不是 write-result。`study resume` 保留给不需要新答案的暂停（窗口、人工解除），不带 `--input`。两套词的分工写死：带答案的恢复只有 `study answer`，`study resume` 不接受答案文件。M3 没有常驻 worker，所以「写进进程内答案表」要到 M6 有 daemon 后才成立：无存活 worker 时 `study answer` 退出码 2、答案不落库，恢复走 `study start --answers`（实施计划 §11 第 2 条的默认值 (a)，票 B7 第 4 条）。

### 9.3 状态机与 checkpoint

八态沿用（D7）：`queued`、`running`、`paused`、`unconfirmed`、`done`、`failed`、`dead`、`skipped`。`paused_reason` 三值（`captcha`、`manual`、`window`），其中 `manual` 覆盖「等外部答案」。

完成判据只有一条：服务端 `isPassed`。本地 checkpoint 只回答「下次从哪继续」。恢复等于读库重建，没有内存快照，没有 journal 回放。running 一律按 queued 处理（进程已死，认领权失效），真实起点以服务端 `PlayTime` 为准。

## 10 验证码

### 10.1 挑战契约

挑战页到达（302 到 `/antispiderShowVerify.ac`，或正文含 9010）时，xxt 不尝试识别，把挑战物化成一张图片并交出去。

`xxt.captcha-challenge/v1`：

| 字段 | 类型 | 说明 |
|---|---|---|
| `schema_version` | string | 固定值 |
| `challenge_id` | string | 本次挑战的 uuid，`captcha-answer` 必须回贴同一个 |
| `endpoint` | string | 命中的端点 id，例如 `visit/stucoursemiddle` |
| `reason` | string | `antispider`、`9010`、`work_validate` |
| `image` | object | `{path, mime, bytes, sha256}`，`path` 在 `<temp>/xxt/captcha/` 下 |
| `expires_at` | integer | unix 秒，挑战页自身的有效期；页面没给时按 120 秒 |

命令 `xxt captcha image --json` 输出它，退出码 8。图片落在 `<temp>/xxt/captcha/<challenge_id>.png`，与其它临时产物同寿命：命令结束不删，留到 `xxt temp clean`、OS 清 Temp，或被同一 `challenge_id` 覆盖。外部 Agent 要在命令返回之后才读这张图，命令收尾删文件等于把交接做废（D63）。

`xxt.captcha-answer/v1`：

| 字段 | 类型 | 说明 |
|---|---|---|
| `schema_version` | string | 固定值 |
| `challenge_id` | string | 必须与 challenge 一致 |
| `text` | string | 1 到 8 个字符，去空白后非空 |

命令 `xxt captcha answer --input captcha-answer.json --json` 提交它，输出 `xxt.captcha-result/v1`：

| 字段 | 类型 | 说明 |
|---|---|---|
| `schema_version` | string | 固定值 |
| `challenge_id` | string | 回贴的挑战 id |
| `endpoint` | string | 被拦的端点 id |
| `verified` | boolean | 平台是否接受这次提交 |
| `notes` | array | 人读的一到三条说明，例如「读请求请重试」「写请求不自动重放，请重新 submit」 |
| `hint` | string \| null | 失败时的下一步提示 |

验证通过退出码 0；被拒退出码 8，`error.type=Captcha`，可以再交一次，不做自动重试。写请求一律不自动重放：`captcha answer` 成功之后，调用方要重新执行 `homework submit` 或 `exam submit`（§10.2，D63）。

### 10.2 重试边界

| 场景 | 行为 |
|---|---|
| 读请求被挑战拦截 | 验证成功后由调用方重试原请求；xxt 不替调用方重放 |
| 写请求被挑战拦截 | 不重放，也不判「确定未写入」；调用方重新 `homework submit` / `exam submit`，生成一份新的写计划 |
| 写请求已发出且结果未知 | 仍按 `write_uncertain` 落 pending，验证码解决不改变这条 |
| 验证码错误 | `captcha answer` 退出码 8，`error.type=Captcha`，可以再交一次；不做自动重试 |
| 无 `--json` 且交互式 | 打印图片路径与提示，读一行输入，走同一套校验 |

不做自动识别、不做 OCR、不做滑块。原因写在 D63 与 D52：识别率的好坏由外部服务与平台改版决定，xxt 不承诺；把这件事放进 xxt 会把一个协议层变成推理层。

## 11 错误分类与退出码

| `type` | 语义 | 处置 | 码 |
|---|---|---|---|
| `Ok` | 成功 | 打印结果 | 0 |
| `Transport` | 网络、5xx、超时、内部错误 | 读请求按 4/15/45s 退避重试；写请求不重放 | 1 |
| `Usage` | 参数不合法、缺必填旗标、未知子命令 | 打印用法到 stderr | 2 |
| `InputInvalid` | answer-set / captcha-answer / artifact 校验失败 | 打印字段路径，不触网 | 2 |
| `Auth` | 3xx 到登录页，登录态失效 | 整账号重登一次，再失败即退出 | 3 |
| `ParseDrift` | 端点改版，字段缺失或形状变化 | 打印端点 id 与差异字段 | 4 |
| `WriteUncertain` | 写结果不确定 | 落 `pending_writes`，不重放 | 5 |
| `AmbiguousTarget` | 课程名或作业序号命中多条 | 打印候选 | 6 |
| `PartialResult` | 多项部分失败（asset 部分失败、题部分未答） | stderr 清单，stdout 仍是完整对象 | 7 |
| `Captcha` | 平台侧挑战页，需要人交答案 | 输出 challenge，等 answer | 8 |
| `WaitingExternalAnswer` | 刷课 quiz 需要外部答案 | 输出 question-set，等 `study answer` | 9 |
| `RiskControl` | 9010 命中且端点退避未到期 | 打印端点与到期时刻 | 10 |
| `Interrupted` | SIGINT / Ctrl+C | checkpoint 落盘后退出 | 130 |

这张表 supersede 当前代码与两份旧文档：`src/cli/exit.rs:12-37` 现在是 `0/1/2 Auth/3 Captcha/4 Risk/5 Unconfirmed/130`，与本文的 Auth=3、Captcha=8、Risk=10、新增 2/6/7/9 全部不同；D40 与 D50 的数值映射作废，由 D55 取代。`tests/exit_codes.rs:11-53` 锁的是旧码，实现期按本表重写并同步测试。

`Unconfirmed` 不再单独占一个码：它属于 `WriteUncertain`（写侧）或 `waiting_manual`（刷课），按 `type` 细分。

错误类型化：proto 与 engine 用 thiserror，根 package 用 anyhow 汇总并在 `src/cli/exit.rs` 映射到上表。映射只写一处。

## 12 风控

### 12.1 四套机制分开处理

风控不是一层，是四套独立机制，成本与对策差两个数量级（D47）。

| 机制 | 现象 | 证据 | 对策 |
|---|---|---|---|
| 端点级突发限流（9010） | `visit/stucoursemiddle` 返回 202 与「【9010】操作异常，请稍后再试」 | `session.py:50-58`、`README.md` 的 9010 节 | 六类预算 + 端点级 backoff + 挑战交接 |
| 挑战页 | 302 到 `/antispiderShowVerify.ac` | issue #510 的原始 HTML | captcha-challenge / captcha-answer（§10） |
| CDN 403 | 资源与 mp4 直链在缺 Referer 或 Referer 为外站时 403 | `cnblogs.com/skypeng/p/16692034.html` 单源实测 | 纠因：按来源页设 Referer 后重发 |
| 客户端签名 | web 端 `workEnc/openc/enc` 是服务端渲染的 hidden 字段 | `session.py:335-350`、`M7` | 按序取、及时用、不跨会话复用；不逆向 |

app 侧的 `inf_enc`（查询串排序 MD5）与 JSBridge 的 `CLIENT_FORM_SIGN` 只服务手机端考试，没有证据表明 web 端点认这套，不做无依据迁移。GeeTest 滑块不自动过：需要完整 JS 环境与轨迹模型，收益只在一个入口（`exam.py:1-5` 的工程结论）。

### 12.2 AccountGate 六类预算

位置 `src/run/gate.rs`。proto 只保留端点级重试与错误分类（`crates/xxt-proto/src/transport.rs:305-330`），跨端点的预算与退避在 run 层。顺序固定：先 gate 拿许可，再进 transport，transport 内部重试不重新申请许可。

| 类 | 端点举例 | 最小间隔 | burst | 抖动 | 出处 |
|---|---|---|---|---|---|
| Auth | `fanyalogin`、登录态探测 | 2s | 1 | 无 | 自定，未验证 |
| Page | 课程页、作业页、章节页、挑战页取图 | 900ms | 2 | ±40%（900±360） | 自定，未验证（H2） |
| List | 课表、作业列表、通知列表 | 600ms | 3 | ±40%（600±240） | 自定，未验证 |
| Media | `multimedia/log` 上报 | 2100ms | 1 | ±40%（2100±840） | 自定：取旧实现 `STUMIDDLE_MIN_INTERVAL=4` 的一半（`session.py:50-58`），H2 |
| Binary | 附件、资料、视频分片、asset 物化 | 400ms | 2 | 无 | 自定，未验证 |
| Write | 提交、上传 | 3s | 1 | 无 | 自定，未验证（按 dry-run 耗时预估取整） |

这六个数字是本地初值，不是协议事实。没有一条来自超星文档或可复现的限流实验。删掉「本地初值」这个定位的损失：读者会把 900ms 当成服务端规则，后续改值变成「违背规格」。

抖动只加在 Page、List、Media：固定节奏更容易被识别；Auth、Binary、Write 固定是因为写侧 dry-run 的时间预估需要确定值。

跨进程状态落 `rate_state`，请求前 `BEGIN IMMEDIATE` 读改写 `next_at`，两个进程不会同时认为「可以发」。

验收必须是确定性的：假时钟 + 注入固定 jitter seed（`Pacing::with_seed(42)`），不加真随机源。断言两条：100 次 Page 请求的每个相邻间隔 ≥ 540ms（900−360 的硬下界），且总窗口落在 [83, 95] 秒的闭区间内。期望是 99 个间隔 × 900ms = 89.1s，单项抖动在 [540, 900] ms 上均匀分布，σ ≈ 208ms，99 项合计 σ ≈ 2.1s；±3σ 界为 [82.8, 95.4]，取整后写成 [83, 95]。禁止写成「≥ 88 秒」：89.1 秒就是期望值本身。

锁的作用域只到单次写：study 只在真正发 `multimedia/log` POST 或作业写请求的瞬间取 `state/write.lock`，取到即发、发完即放。读页面、取图、checkpoint 落库都不持锁。锁等待不设超时，因为持锁期只有一次 HTTP 写（秒级）；SQLite 事务另有 `busy_timeout=5000`。

### 12.3 处置顺序：防触发 → 纠因 → 换路 → 验证 → 端点级退避

撞上风控时按这个顺序走，前一步没结论才走下一步（D47）。顺序固定，因为越靠前的步骤越便宜、越不伤账号。

1. 防触发。请求顺序状态机：`work/list` → task 链接 → 跟随 302 → `dowork`，`dowork` 的 URL 只能由上一步产出，不接受外部拼装（`M6`：跳过 task 直接拼 `answerId` 会被判操作异常）。签名值按 `(courseid, clazzid)` 缓存，收到「没有此页面访问权限」立即失效重取，不原地重试。headers 每次从模板重建，不复用上一次的字典。Referer 精确到来源页。失败先分类：`ReadOnlyWork` 是永久态，`ParseFailed` 是瞬时态，`AntiSpider` 需要人。
2. 纠因。403 先看 Referer，修好后重发一次；3xx 到登录页走 `Auth` 重认证；`/work/validate` 返回 `status=1` 立即 fail fast。这三类都不是频率问题，退避救不了。
3. 换路。读命令先用 TTL 内的旧快照回答，stderr 一行标 `stale` 与 `fetched_at`；已有实证的替代路由（例如 `multimedia/log` 的两个前缀，D23）可以切换。写与刷课不换路：写换路等于换一个提交面，风险大于收益。
4. 验证。挑战页立即物化并交出 captcha-challenge，不自动识别（§10）。这一步的失败不消耗重试预算，也不改变写不重放的规则。
5. 端点级退避。只对命中的那个端点写 `backoff_until = now + probe_after`，`probe_after` 默认 60 秒、每次连续命中 ×2、上限 1800 秒；连续 24 小时无新增命中则 `strikes` 归零。到点先打一次探测，成功即清 `strikes` 与 `backoff_until`。探测间隔可配置（`config.json` 的 `gate.probe_after_secs`）。

9010 的实证案例是 `visit/stucoursemiddle`：命中即写 `scope = 'endpoint:visit/stucoursemiddle'` 那一行。其他端点不因这次命中被预置退避，也不假设哪一类安全；哪一类先被实证命中，就按同一机制记在它自己的 scope 上。不存在 `class = 'account'` 的全局停摆行，删掉它的收益是：一次 9010 不再冻结与风控无关的 notice、pan、下载与本地查看。

### 12.4 恢复节奏与可观测

- `xxt account status` 的状态行显示当前退避：`退避 端点:visit/stucoursemiddle 到 18:02:41（第 2 次）`。
- `xxt doctor` 只读 `rate_state`，不发请求。
- `study status` 的 paused 行不带风控原因，风控信息在 gate，两处不重复存。
- 退避期间其他端点照常工作，这是可观测性的前提：用户能继续看课表、交别的作业，才分得清风控与故障。

### 12.5 挑战与验证

| 步骤 | 行为 |
|---|---|
| 识别 | transport 层判 302 到 antispider 或正文含 9010，抛 `ProtoError::Captcha { endpoint }`，带上端点 id |
| 物化 | 取挑战页的验证码图片，写到 `<temp>/xxt/captcha/<challenge_id>.png`，算 sha256 |
| 交接 | 输出 `xxt.captcha-challenge/v1`，退出码 8；`reason` 区分 antispider、9010、work_validate |
| 接收 | `captcha answer --input` 读 `xxt.captcha-answer/v1`，`challenge_id` 必须匹配，`text` 1 到 8 字符 |
| 成功 | 调用方可重试读请求；写请求不重放，见下段。成功即清该端点的 `strikes` 与 `backoff_until` |
| 失败 | 退出码 8，可再交一次；不做自动重试，不消耗写重试预算 |
| 无人值守 | job 停 `paused(captcha)`，等 `study resume` 或下一次 `captcha image` |

写请求与挑战的交互规则（D63）：读请求验证成功后可由调用方重试；写请求一律不自动重放。挑战拦截确实发生在请求未到达业务端点时（302 到 antispider，正文无业务响应），但这条只说明这一次没有写入，不说明重放是安全的：写集还会扩大，「挑战一定先于业务写入」是未验证假设。写被拦后 `captcha answer` 只回 `verified`，调用方要重新执行 `homework submit` 或 `exam submit`，让命令重新拉作答页、重新校验 answer-set、重新生成写计划。已发出且结果未知的写仍按 `write_uncertain` 落表。

### 12.6 不承诺清单

以下五条没有证据，不写进实现，也不写进验收：

1. 绕过 9010 而不降频。所有可查到的实现最终都落到降频、退避、人工过码。
2. 换 IP 或代理池解封。零证据，且与「突发限流通常 10-30 秒自愈」的观测矛盾。
3. 逆向 app 签名用于 web。两套体系（服务端下发与客户端计算）无交叉证据。
4. 自动过 GeeTest。`exam.py` 用 CDP 等人工，是工程结论。
5. 设备指纹伪造。只找到 `decryptDeviceInfo` 与 `cryptUserAgent` 的痕迹，没有独立上报端点，没有作用对象。

## 13 存储模型

### 13.1 七张表

唯一持久层，七张表，全部在 `src/store/schema.rs`（D65）。当前代码是五张（`profiles`、`jobs`、`pending_writes`、`answer_cache`、`control`），`cache_page`、`cache_negative`、`rate_state` 是实现缺口。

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
  paused_reason   TEXT            CHECK (paused_reason IN ('captcha','manual','window')),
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
  kind         TEXT    NOT NULL CHECK (kind IN ('homework_submit','homework_temp_save','study_quiz')),
  intent       TEXT    NOT NULL,             -- 人可读的动作描述（D37）
  payload_json TEXT    NOT NULL,             -- 含 artifacts[] 的 objectid
  created_at   INTEGER NOT NULL,
  resolved_at  INTEGER
);

CREATE TABLE control (
  id          INTEGER PRIMARY KEY,
  command     TEXT    NOT NULL CHECK (command IN ('pause','resume','stop')),
  arg         TEXT,
  created_at  INTEGER NOT NULL,
  consumed_at INTEGER
);

CREATE TABLE cache_page (
  key          TEXT    PRIMARY KEY,          -- 端点 id 加参数摘要
  fetched_at   INTEGER NOT NULL,
  ttl_secs     INTEGER NOT NULL,
  payload_json TEXT    NOT NULL
);

CREATE TABLE cache_negative (
  key       TEXT    PRIMARY KEY,
  kind      TEXT    NOT NULL CHECK (kind IN ('not_found','gone')),
  until_at  INTEGER NOT NULL,
  note      TEXT
);

CREATE TABLE rate_state (
  profile_id    INTEGER NOT NULL REFERENCES profiles(id),
  scope         TEXT    NOT NULL,            -- 'class:Page' | 'endpoint:visit/stucoursemiddle'
  class         TEXT    NOT NULL,            -- Auth/Page/List/Media/Binary/Write（§12.2 六类）
  next_at       INTEGER NOT NULL DEFAULT 0,  -- 节奏游标
  backoff_until INTEGER,                     -- 端点级退避到期，NULL 表示无
  strikes       INTEGER NOT NULL DEFAULT 0,
  last_hit      INTEGER,
  PRIMARY KEY (profile_id, scope)
);
```

课程级进度不进表：对 jobs 按 `course_id` 聚合。写入时机逐表一句：profiles 在登录与 cookie 刷新时单行 upsert；jobs 在入队、每次状态转移、每跳 checkpoint 时各写一条；pending_writes 在写前插入 intent，回查后写 resolved_at；control 插入后由 daemon 打时间戳；cache_page 与 cache_negative 由读用例写；rate_state 由 gate 在请求前写。

`cache_negative` 与 `rate_state` 不是两套冷却：

- `rate_state` 管「什么时候允许发请求」。gate 在每次请求前查，按 `scope` 判 `next_at` 与 `backoff_until`，命中就等待或改道。captcha、401、403 全部归它，写在命中端点的行上。
- `cache_negative` 管「这个读结果已知不存在或不可用」。读用例在发请求前查，命中就直接返回空结果、不发请求，TTL 短（分钟级）。它挡的是重复读一个必定为空的端点，不参与任何退避判定。

两张表都不记账号级状态，也没有 `class='account'` 的行。

不存的：`answer_cache`（答案不落库）、`ui_state`（TUI 取消）、media/asset 字节（在 Temp）、转写与抽帧中间产物（不存在，因为不做转写）。

### 13.2 WAL 与单实例锁

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous  = NORMAL;
PRAGMA busy_timeout = 5000;
PRAGMA foreign_keys = ON;
PRAGMA temp_store   = MEMORY;
```

`temp_store = MEMORY` 保证 SQLite 不往临时目录写排序文件，与 §3.2 的写集约束一致。

xxtd 用单实例文件锁：路径固定为私有根下的 `state/xxtd.lock`，内容写 pid/window/accounts 供 `study status` 读，独占打开，进程退出删除。具体加锁 crate 未定，M0 选型（未验证）。

### 13.3 迁移

- `SCHEMA_VERSION = 1` 是现状（`src/store/schema.rs:9`）。
- 2：`DROP TABLE IF EXISTS answer_cache`，建 `cache_page`、`cache_negative`、`rate_state`。
- 3：`pending_writes` 加 `intent` 列，`kind` CHECK 放宽到三值。
- 4：删 `ui_state`（若曾建过）。
- 5：`pending_writes.kind` 的 CHECK 换成 `homework_submit`、`homework_temp_save`、`study_quiz`（随 D67 改名；M3 之前该表没有数据行，直接改约束）。

库版本高于程序时直接报错，不做向下迁移。

## 14 命令面

### 14.1 命名原则与迁移

三条原则：完整英文词优先，缩写只在本身就是通用词时保留（`ics` 是文件格式名，不是缩写）；资源用名词、动作用动词，读起来是一句话；Agent 契约只承诺 canonical 名，旧名最多做一版 transition alias，alias 不进 schema 示例，也不进验收命令。

| 旧命令 | canonical | 为什么改 |
|---|---|---|
| `courses` | `xxt course list` | 一个词既当资源又当动作，加子命令后才能长出 `progress`、`chapters` |
| `progress` / `chapters` / `materials` / `download` | `xxt course progress` / `chapters` / `materials` / `download` | 这些都属于某门课，主命令必须带资源 |
| `notice` | `xxt notice list` | `notice` 单数读起来像「看一条通知」 |
| `today` / `next` / `week` | `xxt schedule today` / `next` / `week` | 三个都是时间副词，没有 `schedule` 就不知道在说什么 |
| `ics` | `xxt schedule export --format ics` | 动作与格式分开，格式是参数不是命令名 |
| `pan` | `xxt cloud-drive list` | `pan` 是平台内部叫法，用户看到的是云盘 |
| `hw` | `xxt homework` | `hw` 是缩写；作业与考试是两类资源，得分开 |
| `hw list` / `hw show` / `hw info` | `xxt homework list` / `show` / `info` | 动词统一 |
| `hw assets` | `xxt homework files` | 用户与 Agent 拿到的是本地文件；`asset` 留在 schema 术语里（§6.3） |
| `hw answer` | `xxt homework submit` | xxt 不生产答案，只把 answer-set 交给平台；`answer` 会让人以为这条命令在答题 |
| `hw upload` / `hw audio` | 删除 | 上传是 `submit` 的内部一步；音频物化归 `files`，xxt 不做语音转写 |
| `brush` | `xxt study` | `brush` 是「刷」的直译，语义为空；`study` 指把章节任务点跑完的自动化任务 |
| `brush answer` | `xxt study answer` | 保留：给暂停的任务喂答案，不是提交整份作业 |
| `auth challenge` / `auth verify` | `xxt captcha image` / `xxt captcha answer` | `captcha` 说明对象，`image`/`answer` 说明动作 |
| `tmp gc` | `xxt temp clean` | `tmp` 与 `gc` 都是实现词，用户看到的是临时目录 |
| `status` | `xxt account status` | 与 `study status` 撞名，加资源前缀才分得清 |
| `auth migrate` | `xxt account migrate` | 搬的是账号数据（`config.json`、`master.key`），资源前缀用 `account` |
| `hw-ls` / `hw-info` | 删除（M5） | M2 留下的历史别名，随 `hw` 一起退役 |

迁移节奏：M3 一次做完 canonical 命令，旧名在 M3 到 M5 之间保留为 transition alias，命中时 stderr 打一行弃用提示；M5 删除 alias。alias 期间 `--json` 输出与 canonical 逐字段相同，不做差异。

### 14.2 命令表

| 命令 | 输出 | 说明 | 码 |
|---|---|---|---|
| `xxt login` | `xxt.operation-result/v1` | 账号密码登录，写 profile | 0/3/8 |
| `xxt whoami --json` | `xxt.operation-result/v1` | 当前 profile 与登录态 | 0/3 |
| `xxt account status [--probe] --json` | `xxt.operation-result/v1` | 登录态、预算与端点退避；`--probe` 追一次活探测 | 0/3/10 |
| `xxt account migrate [--move] --json` | `xxt.operation-result/v1` | 把旧根的凭据导入当前根；`--move` 连 `config.json` 与 `master.key` 一起搬，并打印原路径 | 0/1/2 |
| `xxt doctor [--online] --json` | `xxt.operation-result/v1` | 本地自检 | 0/1 |
| `xxt course list --json` | `xxt.operation-result/v1` | 课程列表 | 0/3/10 |
| `xxt course progress [<课程>] --json` | `xxt.operation-result/v1` | 各课进度 | 0/3/10 |
| `xxt course chapters <课程> --json` | `xxt.operation-result/v1` | 章节目录 | 0/3/10 |
| `xxt course materials <课程> --json` | `xxt.operation-result/v1` | 资料区列表 | 0/3/10 |
| `xxt course download <课程> [--out <dir>] --json` | `xxt.operation-result/v1` | 下载资料到用户产物目录 | 0/3/7 |
| `xxt notice list [--limit <n>] --json` | `xxt.operation-result/v1` | 通知，最多翻 5 页 | 0/3/10 |
| `xxt schedule today\|next\|week --json` | `xxt.operation-result/v1` | 课表 | 0/3/10 |
| `xxt schedule export --format ics [--out <file>]` | `xxt.operation-result/v1` | 导出课表 | 0/2 |
| `xxt cloud-drive list --json` | `xxt.operation-result/v1` | 云盘 | 0/3/10 |
| `xxt homework list <课程> --json` | `xxt.operation-result/v1` | 作业列表 | 0/3/10 |
| `xxt homework show <课程> <序号> --json` | `xxt.operation-result/v1` | 作业详情 | 0/3/10 |
| `xxt homework info <课程> <序号> --json` | `xxt.operation-result/v1` | 剩余次数、时限等元信息 | 0/3/10 |
| `xxt homework questions <课程> <序号> [--allow-partial] --json` | `xxt.question-set/v1` | 作答页 → 题目包，不下载字节 | 0/2/3/4/7/8/10 |
| `xxt homework files <课程> <序号> --json` | `xxt.asset-manifest/v1` | 物化 asset 到 Temp | 0/3/7/8/10 |
| `xxt homework submit <课程> <序号> --input answers.json --dry-run --json` | `xxt.write-preview/v1` | 校验加预览，不上传不提交 | 0/2/3/8/10 |
| `xxt homework submit <课程> <序号> --input answers.json --yes [--allow-partial] --json` | `xxt.write-result/v1` | 上传、提交、回查 | 0/2/3/5/7/8/10 |
| `xxt exam list <课程> --json` | `xxt.operation-result/v1` | 考试列表 | 0/3/10 |
| `xxt exam questions <课程> <序号> --json` | `xxt.question-set/v1` | M7 起；协议未验证部分不承诺 | 0/2/3/4/8/10 |
| `xxt exam files <课程> <序号> --json` | `xxt.asset-manifest/v1` | 同上 | 0/3/7/8/10 |
| `xxt exam submit <课程> <序号> --input answers.json --dry-run\|--yes --json` | `xxt.write-preview/v1` 或 `xxt.write-result/v1` | M7 起；提交映射未验证 | 0/2/3/5/7/8/10 |
| `xxt exam assist <课程> <序号> --json` | `xxt.operation-result/v1` | 浏览器内点选辅助，不提交（D14） | 0/2 |
| `xxt study plan [--course <课程>] --json` | `xxt.job-status/v1` | 只列任务点与策略，不跑 | 0/4 |
| `xxt study start <课程> [--answers answers.json] [--concurrency <n>] --json` | `xxt.job-status/v1` 或 `xxt.question-set/v1` | 建 job 并启动；无预载答案遇 quiz 暂停 | 0/8/9/10 |
| `xxt study pause [<job-id>] --reason <captcha\|manual\|window> --json` | `xxt.job-status/v1` | 人工暂停，不带 job-id 时暂停全部 | 0/2 |
| `xxt study resume [<job-id>] --json` | `xxt.job-status/v1` | 解除暂停，不接受 `--input` | 0/2 |
| `xxt study status [<job-id>] --json` | `xxt.job-status/v1` | 单 job 或全部 job，含 daemon 元数据 | 0/2 |
| `xxt study pending --json` | `xxt.job-status/v1` | 列出等外部答案的 job | 0 |
| `xxt study watch [--course <课程>] --json` | `xxt.job-status/v1` 流 | 一行一个事件对象 | 结束码 |
| `xxt study answer <job-id> --input answers.json --json` | `xxt.job-status/v1` | 外部答案的唯一入口；只恢复 job，不提交不回查 | 0/2 |
| `xxt study probe [--course <课程>] --json` | `xxt.operation-result/v1` 流 | M1 探针，报告落 `<temp>/xxt/probe/` | 结束码 |
| `xxt captcha image [--course <课程>] --json` | `xxt.captcha-challenge/v1` | 取一次挑战并物化图片 | 8 |
| `xxt captcha answer --input captcha-answer.json --json` | `xxt.captcha-result/v1` | 交答案；读请求由调用方重试，写请求不重放 | 0/8 |
| `xxt task resume <job-id> --json` | `xxt.operation-result/v1` | 列 pending、标人工复核完成；不发写请求 | 0/2 |
| `xxt temp clean [--older-than 7d] [--dry-run] --json` | `xxt.operation-result/v1` | 清 `<temp>/xxt/` | 0 |

旗标边界：`--input` 只接受绝对路径或相对 CWD 的路径（CLI 这一层允许相对，读进来立刻 `canonicalize`，schema 里的 `path` 仍必须是绝对路径）。`--dry-run` 与 `--yes` 互斥，缺两个都视为 `--dry-run` 并在 stderr 提示。`--allow-partial` 只与 `--yes` 同用时有意义。`--out` 固定在子命令位置参数之后、`--json` 之前：`xxt course download <课程> --out <dir> --json`。

### 14.3 删除的命令

`xxt ai`、`xxt ai ask`、`xxt aipractice`、`xxt ui`，以及迁移表里标删除的 `hw upload`、`hw audio`。前三个随 D52 与 D66 废止，`xxt ui` 随 TUI 取消废止；后两个的理由在 §14.1 的表里，上传是 `submit` 的内部步骤，音频物化归 `files`。

`logout` 与 `profile` 不进 v1，理由不是改名：单 profile 场景下 `logout` 只是删一份本地凭据，`profile` 的内容由 `whoami` 与 `account status` 覆盖。换账号用 `xxt login` 覆盖同一 profile，要清空则删 `~/.xxt/`。

`xxt` 零参数当前打印帮助（`src/cli/mod.rs:18` 的 `arg_required_else_help = true`），D35 的「零参数即答案」随 D35 部分废止一并作废：保留帮助行为，文档不再承诺零参数出摘要。


## 15 测试策略

### 15.1 schema 契约测试

```bash
cargo test -p xxt --test contract_roundtrip
cargo test -p xxt --test schema_reject
```

`contract_roundtrip` 对十一份 schema 各跑 golden fixture：`tests/fixtures/contract/` 下每个 v1 文件读入、序列化、再读入，断言字节稳定与字段集不变。`schema_reject` 是一串反例，每条断言退出码 2 与 `error.type=InputInvalid`：未知字段、缺必填、未知 `schema_version`、相对路径、重复 qid、多出来的 qid、单选两个 key、填空 index 从 0 起、artifact 超过 200MiB、`target` 不匹配。

`schemas/*.json` 与 `src/contract` 的一致性用一条测试断言：把 golden fixture 喂给 `jsonschema` crate 校验，同时喂给手写校验，两者结论必须相同。这条测试失败意味着文档里的字段表与代码分叉，属于必须修的缺陷。

### 15.2 fixture 体系

来源：pages 的 25 个采集页、3 个 JSON、`recorded/` 的新录响应、`multimedia_log/` 的 8 份上报响应。每个 parser 一个 `insta` 快照测试，解析失败抛 ParseDrift 并打印 diff。

```bash
cargo test -p xxt-proto --test parse_fixtures
cargo insta review
```

素材覆盖面必须诚实登记：题干内联图片 4 处（`hp1.html:180,332,566,650`），题干 PDF 附件 5 处，docx 附件 1 处；选项图片、真实音频页、视频播放页、xls/ppt/zip 附件、作业级说明附件在 fixture 里零样本（§16.3）。

### 15.3 状态机、假时钟与外部答案

```bash
cargo test -p xxt-engine --test state_machine
cargo test -p xxt --test gate_clock
cargo test -p xxt --test study_external_answer
```

`state_machine` 覆盖 10 条合法边各一条用例，三条刻意堵死的边各一条反例，断言 `IllegalTransition`。`gate_clock` 的断言见 §12.2 与「注入一次 9010 后只有 `endpoint:visit/stucoursemiddle` 出现 `backoff_until`；连续命中三次后 `probe_after` 翻到 240 秒；24 小时无命中后 `strikes` 归零」。`study_external_answer` 断言：无预载答案时 job 落 `paused(manual)` 且退出码 9；`study answer` 之后 job 回 `queued`；`study resume` 不接受 `--input`。

### 15.4 写集审计与资产路径

```bash
cargo test -p xxt --test asset_temp
```

`asset_temp` 四条断言：同一份字节两次物化得到同一路径；文件名是 64 位小写 hex 加扩展名；Unix 上目录 0700、文件 0600；删掉文件后读取该项变 `failed` 且退出码 7。

手工审计（M3 与 M5 各一次）：

```bash
find "$XXT_HOME" "$USERPROFILE/Downloads/xxt" "$TEMP/xxt" -type f 2>/dev/null | sort > /tmp/before.txt
xxt homework questions <course> 1 --json > /dev/null
xxt homework files <course> 1 --json > /dev/null
find "$XXT_HOME" "$USERPROFILE/Downloads/xxt" "$TEMP/xxt" -type f 2>/dev/null | sort > /tmp/after.txt
diff /tmp/before.txt /tmp/after.txt
```

期望差异只有 `$TEMP/xxt/assets/` 下的新文件与 `data/xxt.db` 及其 `-wal`。`homework questions` 一行都不该新增。

### 15.5 CI 与本地验收

```bash
cargo test --workspace
cargo clippy --workspace -- -D warnings
cargo deny check
cargo audit
cargo run -q -- doctor --online --json
```

doctor 单请求契约探测，不进 CI。六目标矩阵：`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-apple-darwin`、`aarch64-apple-darwin`、`x86_64-pc-windows-msvc`、`aarch64-pc-windows-msvc`。Windows 单文件走 crt-static，参数未验证，M0 定。

## 16 引用与证据索引

### 16.1 文档关系

| 文件 | 角色 | 冲突时 |
|---|---|---|
| docs/input/REDESIGN-v1.md | 输入稿：生态对比、协议证据、痛点行号 | 让位于 decisions.md |
| docs/design/decisions.md | 权威裁定 D0-D67 | 本文与它冲突时以它为准 |
| docs/design/roadmap-prd.md | 里程碑与验收命令（D20） | 验收口径以它为准 |
| docs/design/m1-spike.md | 刷课协议实测记录 | 与本文冲突时以本文与 decisions.md 为准，实测记录本身不改 |

### 16.2 决策索引

D0 决策形态、D1 语言、D2 三 package、D3 存储、D4 凭据、D5 三 trait、D6 Transport、D7 八态、D8 错误分类（码值作废）、D9 pacing、D10 并发、D11 daemon、D12 命令面、D13 TUI（废止）、D14 考试 assist、D15 AI 实践（改写）、D16 直播、D17 上传流式、D18 fixture、D19 依赖、D20 里程碑、D21 证据缺口、D22 plan 幂等、D23-D27 M1 spike 结论、D28-D31 M2 实施裁定、D32-D33 单根与产物、D34 预算、D35 零参数、D36 engine 边界、D37 两段式、D38 验证码（废止）、D39 TUI 三列（废止）、D40 退出码（作废）、D41 快照缓存、D42 AI 适配层（废止）、D43 三入口（废止）、D44 QuestionBundle（废止）、D45 ZError 缺陷（废止）、D46 draft（废止）、D47 风控五步、D48 rate_state（部分修订）、D49 CaptchaSolver（废止）、D50 退出码 8（作废）、D51 写集与命令面补 AI（废止）；D52 定位、D53 schema、D54 stdout/stderr、D55 退出码、D56 临时文件、D57 question-set、D58 asset-manifest、D59 answer-set、D60 上传与嵌入、D61 两段式、D62 刷课外部答案、D63 验证码、D64 考试、D65 存储与模块、D66 AI 实践取证、D67 命令命名。

### 16.3 未验证清单（本文范围内）

| 项 | 状态 | 处置 | 位置 |
|---|---|---|---|
| 判断题的 `true`/`false` 编码 | 来自页面 JS 与参考实现，本账号无判断题作业，无真实回执（`README.md:237`） | M3 用一题真提交确认 | §8.1 |
| 填空题 `blankNum{qid}` 与 `input[name=tiankongsize{qid}]` 两个变量名并存 | 无样本确认真实页面取哪个 | 取页面存在的那个，两个都不存在则 `blanks=null` | §5.3 |
| 非图片附件的 `<a href=".../read?objectId=">` 写法 | 已交答案样本里零实例，只有实现声明 | M3 真提交一次确认 | §8.3 |
| 答案图片的 `class="ans-ued-img"` | 参考实现带这个 class（`upload.py:56-60`），平台渲染是否依赖它无样本 | 照抄带 class，M3 真提交时看一眼渲染 | §8.3 |
| 学生答案里的 iframe 或文件卡片能否过 validate | 无证据 | 不用该形式 | §8.3 |
| 真实听力作业页面 | 只有合成页（`tests/test_listening.py:23-45`） | 采一份真实页替换 fixture | §5.4 |
| 视频任务点页面 DOM | 只有上报响应与卡片参数 | 采一份播放页 | §5.6 |
| 选项图片 | 全 fixture 零例（`div.answerBg` 内含图片计数 0） | 出现时按 `option_image` 加 `option_key` | §5.6 |
| 作业级说明附件 | 零例，附件只出现在 `h3` 题干内 | 不设这个类型，出现时归 `attachment` | §5.6 |
| 多附件同题 | 零例（每题最多 1 个） | 实现按多附件写，fixture 缺样本 | §5.6 |
| `answer_type=9`（编程）按简答处理 | `submit.py:140-147` 的实现声明 | 真账号遇到再核 | §5.3 |
| 考试提交映射（`answer{qid}{uuid}` 与 `span.addChoice`） | 参考实现只在浏览器内点击，不直接 POST（`exam.py:202-248`） | M7 只做取证，不承诺提交 | §14.2 |
| 9010 的计数维度是会话还是 IP | 两种可能都有旁证 | H1：同 IP 换账号打 20 次 | §12.2 |
| Page 900ms 与 Media 2100ms 是否为安全下界 | 六类预算是本地初值 | H2：每类按 1/2/4/8 倍间隔各打 20 次 | §12.2 |
| `/work/validate` 的 `status=3` | 来自源码注释的实测 | 真账号提交前记录一次 | §8.4 |
| `crt-static` 参数 | 官方文档页未取到 | M0 末定 | §15.5 |
| 单实例锁 crate 选型 | 未定 | M0 定 | §13.2 |
| AI 实践平台任务端点 | 零证据 | 抓包，只出结论（D66） | M8 |

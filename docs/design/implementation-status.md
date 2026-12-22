# 实现状态（v2）

更新时间：2026-12-22。本文记录当前 v2 实现与验证证据；设计契约见 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)，已实现结构见 [architecture.md](architecture.md)，旧 R3 状态已被本文取代。

## 总状态

- 工作树已包含 v2 实现：2 个 package（`crates/xxt-core` + 根 package `xxt`）、1 个 bin `xxt`、30 条 Agent 命令 + 隐藏 `__worker`、本机 / 远程 CLI、`xxt agent run`、`xxt serve`、`xxt mcp`、部署制品与运维文档。
- 管理命令 `serve`、`key create/list/revoke`、`notify test`、`agent run`、`mcp` 不进 manifest；MCP 工具名 `xxt_<命令 id 中 . 换 _>`，共 30 个。
- 唯一契约源位于 `crates/xxt-core/src/contract/v2`；旧 v1 contract 与 `schemas/`（11 个 JSON）已删除，JSON Schema 由 `schemars` 从契约类型派生，经 `xxt schema <id>` 或 manifest 获取，不再维护手写文件。
- R3 旧模块（`src/app`、`src/run`、`src/engine`、`src/store` 等）已随并行清理移除；`src/proto` 保留为学习通协议层（端点、模型、解析器、会话与 transport）。
- 验证以离线 fixture、fake / replay transport 与脚本化 HTTP mock 为主；真实账号做了有限验证（Document 2 个任务点与 `--detach` 自动通过 11 个 Document 任务点、`checkin list` 8 个课程 / 班级、`homework.result` 3 个已批阅样本、20 门课程 535 条章节全量 GET、视频 99s / 339s / 552s 默认 `fast` 与旧 2901s / 91s 上报试验，见下表）。
- 当前质量门禁全部通过：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --no-fail-fast`（35 个测试目标合计 721 passed / 0 failed / 1 ignored；`perf_budget` 手工性能基线显式忽略；另有 2 个 0 用例 doc-test 套件，共 37 个 `test result` 行）、`cargo build --bin xxt`。
- `tests/agent_runner.rs` 的并发测试按进程隔离 profile 与 run id，修复并发 flaky，并已用 60 个并发进程验证。
- CLI 复核修复：非 TTY 密码只读 stdin 首行；TTY 隐藏输入并在中断时恢复终端；远程 `agent run` 先做 manifest 预检；`base_url` 拒绝 userinfo 且 Debug 脱敏；blob 覆盖改为原子替换；asset 写入校验 `bytes`。
- 运行时补齐：事件提交唤醒 `events.wait`（同进程毫秒级，事务后通知，100ms 兜底）；`/metrics` 增加 HTTP 延迟、gate 等待、run 状态、outbox 投递、events wait、租约接管等固定标签指标；JSON 行日志仅写 stderr，`XXT_LOG` 控级并过滤敏感字段；详见 [operations.md](../operations.md)。
- 新增能力：通用 antispider / 9010 图形挑战（取图入 CAS、主备回退、302 / 202 判定，未现网实测）；8 条纯读命令的无 run challenge 交接（`course.list/show/materials`、`homework.list/show/questions/result`、`checkin.list`，返回 `xxt.challenge/v1`，解后重跑，未现网实测）；`homework.result` 只读批阅结果（`xxt.homework-result/v1`）；`xxt mcp` stdio 服务端；旧 quiz checkpoint 题干迁移 CAS 并清理明文；worker 租约认领后重新观察状态。
- 本轮新增 / 调整：
  - `[study.video]` 默认 `fast` 1.6–2.0x、hop 30–90s、jitter 2000ms、`auto_solve=true`、`instant_probe=false`（仅显式 `instant` 且 `instant_probe=true` 才探测，失败回退 `fast`）；真实账号默认 `fast` 在 99 秒、339 秒、552 秒视频验证通过：99s 为 3 次上报、约 81–103 秒、课程进度 1/27→2/27；339s 为 `playing_secs=309/339`、`reports=5`（恢复前 1 次 + 续跑新增 4 次）、`card_page=2`、续跑观察约 86–148s；552s 为 `playing_secs=520/552`、`reports=6`、约 ≤4 分 47 秒；后两者所在课程进度 11/20→13/20（剩余 7 video pending），>552s 长视频与完整 20 点课程未跑完；执行期间无 `waiting(answer)` / `Captcha` / `Risk` / `Auth` / `ParseDrift` / `Unsupported` 错误。
  - discovery 固定全量扫描 7 页（`0..=6`）、按 `dedupe_key` 去重；达到 `MAX_KNOWLEDGE_CARDS=256` 后继续扫剩余页检测新唯一卡，超过 256 返回 `Conflict`（details 含 `knowledge_id` / `limit` / `page`），重复卡跳过；不提前结束翻页、不静默截断（此前 dev 实测在空页 / 无新卡时早停可到 67.93 秒，该策略已取消，不再作为默认保证；正确性优先）；章节只跳过明确 `Completed` 且无未完成标记的条目。
  - quiz 缺 `jtoken` / 回查先目标页未命中再整章扫描，`TaskPoint.card_page` 兼容旧 checkpoint；确认通过 `commit_pass` 在同一 `BEGIN IMMEDIATE` 事务完成 intent `Confirmed` + checkpoint 推进 + 清 `waiting/not_before/lease` + run `Running`（有后续任务点，清租约待重新认领）或 `Done` + result（全部通过）+ `RunDone` 事件（提交后 `notify_event_written`）；`finish_after_submit` 确认分支不再独立 `runs.complete` / `continue_running`，不再确认后 `fail_prepared`。`commit_pass` 事务失败后由 `recover_commit_pass_unknown` 在独立 best-effort 事务把 intent（仅 `Intent` / `Unknown`）置 `Unknown`（`response_ref=commit:unknown`）、保留当前 quiz、phase 置 `QuizCaptcha`、run 保持 `Running` 且清租约，不置 `failed`；恢复写失败则保持 `Intent` + `QuizSubmit` checkpoint 并返回原错误。只读对账接受 `QuizSubmit` 与 `QuizCaptcha`，租约过期后 `run resume` / `__worker` 回查任务卡：确认通过则 `Confirmed` 并推进 checkpoint / `Running` 或 `Done`，明确未通过则 `Failed` + `waiting(answer, cause=reconciled)`，无法判读保持未知等待，全程无第二次平台 POST。`reconcile_running_unknown_quiz` / `resume_study_run` / worker waiting(captcha) 对账确认 `Running` 后直接继续执行，避免第二次 resume（worker waiting(captcha) 同轮推进下一题有直接测试）；`study.files` 同 `objectid` 复用；连续 `Passed` 合并持久化。
  - 生产解析器 `src/chaoxing/dowork.rs:399` 与 proto 解析器 `src/proto/parse/dowork.rs:159` 题型语义统一：隐藏 `answertype` 键存在但值为空 / 仅空白时优先返回空串（即使有 `reading_answer` 子题），经库路径映射 `RAW_ANSWER_TYPE_MISSING=-1`（未知 / `unsupported`）；只有键完全缺失且存在 `reading_answer` 子题才推断 raw `19`；键缺失且无子题 → `ParseDrift`；非空值取该值。答案启用 raw `{0,1,2,3,4,6,19}`（4 short / 6 long / 19 听力父子题），其余 fail-closed；`tests/answer_types.rs` 覆盖移除隐藏域推断 raw 19，以及键存在但空且带 `reading_answer` 子题时双解析器保持空串并映射 `-1` / `unsupported`。
  - `--detach` 实际拉起隐藏 `__worker`：本机 CLI 与本地 MCP 在 `study.start` / `course.download` / `homework.files` 且 `detach=true` 成功返回非终态 `xxt.job-status/v1` 时，仅 `state=running` 或 `waiting(captcha|rate|window)` 才 spawn 同 bin `__worker <run-id>`；`waiting(answer|manual|auth)` 不拉起；显式 `--data-dir` / `--config` 作为全局参数位于 `__worker` 之前；子进程 stdin / stdout / stderr 为 null，后台线程回收，spawn 失败返回 `Internal`，非法 run id 拒绝；`tests/detach_spawn.rs` 6 项；真实账号已验证 `study start --detach` 返回 `state=running`、自动拉起 `__worker`、自动通过 11 个 document 任务点（0/20→11/20）、暂停后 worker ≤5 秒退出无遗留进程。
  - 媒体 403/9010 严格恢复（最多 `MAX_TASK_RECOVERIES=2`，解 challenge 后刷新 `dtoken`，摘要未变不重放）；discovery / media / quiz 全程租约心跳；Agent runner 仅 `Submitted` 立即重查，失败 / 瞬时错误 200ms 起退避、上限 `max(poll,2s)`；driver 探测按路径 / 大小 / mtime 缓存并在失败时清缓存；HTTP 转写 3 路并发、同 sha 去重、整批绝对 deadline、command 转写杀进程树；`write_private_file` 原子覆盖；serve profile 解析在读 body 前完成；`/readyz` 轻量只读探测；事件 / outbox 即时唤醒 + 200ms 兜底；`homework.list` 重复 URL deadline 去重；8 条纯读命令的读 challenge；`checkin` 三条命令与 `PhoneOnly` / `LocationRequired` 边界。
- 测试新增 / 调整：`tests/answer_types.rs` 新增 `production_parser_infers_reading_answer_type_19_without_hidden_input` 与 `both_parsers_keep_empty_answer_type_when_reading_children_exist`（两解析器空串与 `build_question_set`→`-1` / `unsupported`）；`tests/detach_spawn.rs` 6 项；`tests/study_pack.rs` 新增 `quiz_pass_event_failure_rolls_back_intent_and_checkpoint_together`、`quiz_pass_run_update_failure_rolls_back_confirmed_intent_and_checkpoint`、`resume_after_captcha_unknown_reconcile_continues_to_next_task_point`、`quiz_commit_pass_failure_resume_read_only_confirms_without_repost`、`quiz_worker_waiting_captcha_unknown_reconcile_continues_to_second_quiz`、`quiz_commit_pass_and_recovery_write_failure_keeps_intent_then_resume_reconciles`；`study_discovery_speed` 调整。

## 模块完成情况

| 模块 | 状态 | 说明 |
|---|---|---|
| `crates/xxt-core` 契约 | 已实现 | 契约源 `crates/xxt-core/src/contract/v2`；错误码 33 个、退出码 / HTTP 映射、manifest、question-set / answer-set / challenge / events / job / `xxt.homework-result/v1` 等 v2 契约与派生 JSON Schema |
| `kernel/store` | 已实现 | 9 表 + 8 索引 DDL、`user_version=2` 迁移（v1→v2 新增 `checkin_locations`）、WAL / busy_timeout 等 PRAGMA |
| `kernel/{config,secrets}` | 已实现 | TOML 配置校验、密钥引用（`secret_file` 0600 / `secret_env`）、AES-256-GCM 主密钥与加解密 |
| `kernel/{gate,runs,challenge,solver}` | 已实现 | 六类预算与退避、Permit；runs 租约 / checkpoint / 活跃唯一索引；challenge 生命周期（含 antispider context、profile 级无 run 读挑战去重）；Solver 链 |
| `kernel/{cas,temp,events,notify}` | 已实现 | 200 MiB / 2 GiB CAS、固定 TempRoot 与保护集清理；事件与 outbox 同事务；Webhook 签名、重试、死信 |
| `proto` | 已实现（部分协议未验证） | 学习通端点常量、模型、解析器、登录加密与会话传输；通用 antispider 端点与错误注册表；章节完成状态解析（`icon_yiwanc` / `catalog_points_yi` / `未完成` 文本，冲突 Unknown）；「章节未开放」ParseDrift fail-closed；页面 fixture 覆盖解析分支 |
| `chaoxing` | 已实现（部分协议未验证） | Platform 会话池、加密 cookie、GateTransport、作答页 / 任务卡 / 资产 / 结果页解析、签到提交与通用 antispider 取图 / 交码；登录二次校验未取证 |
| `packs/account` | 已实现 | `account.login` / `account.status` / `account.doctor`；密码只在内存 |
| `packs/library` | 已实现（结果页 3 个真实只读样本） | 课程、资料、作业列表 / 详情 / 题目 / 资产物化、`homework.result` 只读结果页；8 条纯读命令遇 antispider 时返回 challenge；`homework.list` 同列表重复 URL 的 deadline 只查一次（含失败缓存） |
| `packs/answer` | 已实现 | `homework.submit` 两段式（`--dry-run` / `--yes`）、`write_intents` 幂等与回查 |
| `packs/study` | 已实现（部分协议未验证） | `study start/pending/claim/answer/files/pause`、视频 / 音频上报（认服务端 `isPassed`）、`[study.video]` 默认 fast 与 instant 探针回退、discovery 固定全量 7 页扫描 / 256 溢出 Conflict / 去重 / 心跳、只跳过明确 `Completed` 章节、quiz 认领 / 提交（启用 raw `0/1/2/3/4/6/19`，类型 19 children 仅 0/1/3；缺 `jtoken` / 回查先目标页再整章；确认通过单事务 `commit_pass` 原子推进 intent/checkpoint/run/事件，事务失败转只读对账恢复（不置 `failed`，不重发 POST）；双解析器题型语义统一；旧 checkpoint 题干迁移 CAS）、`study.files` 同 `objectid` 复用、连续 Passed 合并持久化、媒体 403/9010 严格恢复（最多 2 次）、全程租约心跳；document / reading 完成上报并严格确认响应（`ParseDrift` fail-closed）；Reading 仅离线 fixture |
| `packs/captcha` | 已实现（部分协议未验证） | `captcha pending/answer` 与 Solver 链；通用 antispider 302 / 202 判定；登录二次校验返回 `Unsupported` |
| `packs/checkin` | 已实现（真实写未验证） | `checkin.list` 实时 `activelist`、`checkin.answer` 仅无需拍照的点击（`otherId=0` 且 `ifphoto=0`）与已保存位置的定位签到（`otherId=4`）、`checkin.location` 按 profile 读写位置；手机专属类型返回 `PhoneOnly`，未保存位置返回 `LocationRequired`；不写 events / outbox |
| `packs/control` | 已实现 | `run status/resume`、`events wait`、`temp clean`、隐藏 `__worker`；本机 `--detach` 成功后仅对 `running` 或 `waiting(captcha\|rate\|window)` 拉起 `__worker <run-id>`，`waiting(answer\|manual\|auth)` 不拉起 |
| `agent` | 已实现（真机 driver 与外部转写未验证） | runner、本机 / 远程端口、TempRoot 工作区、Pi / Codex / command driver、env 白名单与进程树清理；`audio_mode=transcribe` 默认，`native` 当前对所有驱动预检拒绝；`[agent.transcribe]` 支持 `none` / `http` / `command`（HTTP 3 路并发、sha256 去重、整批绝对 deadline；command 超时杀进程树），转写文本只写当前 attempt 工作区 `transcripts/<sha256>.txt`；`Submitted` 立即重查、失败 / 瞬时退避 200ms 起；driver 探测按路径 / 大小 / mtime 缓存，失败清缓存；工作区原子覆写 |
| `mcp` | 已实现（真实客户端 / 远程外网未验证） | `xxt mcp` stdio JSON-RPC 2.0 服务端；30 个 `xxt_<id>` 工具；协议版本 2025-11-25 / 2025-06-18 / 2025-03-26 / 2024-11-05；在途 `tools/call` 16、待调度 256、EOF 宽限 200 ms；复用 dispatcher / RemoteClient |
| `serve` | 已实现 | HTTP `/v1`、鉴权 / 作用域 / 限流、worker supervisor、outbox dispatcher、GC、`serve.lock`、内嵌 agent 预检；命令 body 读取前完成 profile 解析；`/readyz` 轻量只读 DB 探测；事件 / outbox 即时唤醒 + 200ms 兜底；管理命令不在 manifest |
| `cli` | 已实现 | 30 条命令映射、本机 / 远程分发、管理面 `serve/key/notify/agent/mcp`、JSON-only 输出 |
| `deploy/**` | 已新增 | systemd unit、Dockerfile、.dockerignore、配置样例、部署指南 |
| docs | 已更新 | README、架构、实现状态、运维速查；R3 decisions / roadmap 保留原文并加历史提示 |

## 验证记录

本轮执行的质量门禁：

| 命令 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo build --bin xxt` | 通过 |
| `cargo test --workspace --no-fail-fast` | 通过；35 个测试目标合计 721 passed / 0 failed / 1 ignored；另有 2 个 0 用例 doc-tests 套件，共 37 个 `test result` 行 |

实现期已执行并核对的功能与部署命令：

| 命令 | 结果 |
|---|---|
| `cargo run --quiet --bin xxt -- --help` | 通过；显示 v2 命令树与全局选项（`--profile`、`--data-dir`、`--config`、`--server`、`--key-file`、`--allow-insecure`） |
| `./target/debug/xxt.exe manifest` | 通过；`xxt.manifest/v1`，30 条命令；逐条核对 id、CLI 词、scope、effect、durable、pauses |
| `xxt <各子命令> --help` | 通过；核对 `study start/claim/answer/pause`（`study pause <run> --reason manual` 为位置参数，`--run` 不被接受）、`course download`、`homework result`、`homework submit`、`events wait`、`temp clean`、`serve`、`key create`、`notify test`、`agent run`、`mcp`、`run status/resume` 参数 |
| `XXT_HOME=<临时目录> xxt --config deploy/xxt.toml.example doctor` | 通过；退出码 0，`ok=true`，db / temp / key 三项检查通过；证明配置样例可解析通过 |
| `XXT_HOME=<临时目录> xxt --config deploy/xxt.toml.example key create --label docs-test --scope read,act` | 通过；输出一次性明文 `xxt_<prefix>_<secret>` 与摘要；`key list` 输出 `xxt.key-list/v1` 且不含明文与哈希 |
| `XXT_HOME=<临时目录> xxt --config <临时配置, listen=127.0.0.1:0> serve` | 通过；输出 `xxt.serve/v1` 就绪对象；`GET /healthz` 200、`GET /readyz` 200、`GET /metrics` 200 Prometheus 文本；随后停止进程 |
| `XXT_HOME=<临时目录> xxt course list`（未给 `--profile`） | 返回 `ProfileRequired`、退出码 2，符合设计 |
| `xxt key list --config deploy/xxt.toml.example --data-dir <临时目录>` | 通过；验证全局选项在子命令后可用 |
| `cargo metadata --locked --no-deps --format-version 1` | 通过；`Cargo.lock` 与 `Cargo.toml` 一致（Dockerfile 的 `--locked` 前提） |
| `cargo check --quiet --bin xxt` | 通过 |
| 真实账号：Document 完成上报 | 通过；验证 2 个 Document 任务点，写后卡片 `job` 字段消失；Reading 未做真实页验证 |
| 真实账号：`checkin list` 只读 | 通过；8 个 course / class 均成功，当时无活动；`checkin answer` 未真实提交 |
| 真实账号：`homework.result` 只读 | 3/3 已批阅样本成功解析（单选、多选、听力各 1；听力样本答案字段为空），另 2 个只读 / 待批阅样本返回 Conflict，1 次读请求遇 Captcha（仅验证返回错误，未现网解挑战）；不输出题目与答案 |
| 真实账号：章节完成状态只读验证 | 20 门课程、535 条章节全量 GET；`Completed` 188 条全部真实无未完成，危险误判 0；`Unfinished` 且真实有未完成 147 条（`catalog_points_yi` 1–9）；`Unfinished` 但真实无未完成 200 条（`catalog_points_yi` 文本 `"0"`）；`Unknown` 0；跳过仅明确 `Completed` 且无未完成，fail-closed |
| 真实账号：视频上报试验（旧默认与 99s） | 2901s 视频旧默认 `instant` + `fast` 8–16x 共 30 次上报（`instant` 1 次 + `fast` 29 次），约 390 秒 worker 时间后 `playing_secs` 达 2901/2901，平台仍未 `isPassed`，最终 `Conflict`；91s 视频 `standard` 1x 4 次上报通过；参考实现 2x 稳定、3/4x 被播放器重置；默认 `fast` 1.6–2.0x + hop 30–90s 已在 99 秒视频验证通过：3 次上报，约 81–103 秒，目标 `passed`，课程进度 1/27→2/27，无错误码、无遗留进程 |
| 真实账号：默认 `fast` 长视频与续跑 | 另一门课程（此前 11 个 document 自动通过，进度 11/20）：339s 视频通过，`playing_secs=309/339`，`reports=5`（恢复前已有 1 次、续跑新增 4 次），`card_page=2`，续跑观察约 86–148s；随后 552s 视频通过，`playing_secs=520/552`，`reports=6`，约 ≤4 分 47 秒；进度 13/20（2 video passed，剩余 7 video pending）；暂停时第 14 个任务点 316s 视频 pending 已播放 207s。执行期间无 `waiting(answer)` / `Captcha` / `Risk` / `Auth` / `ParseDrift` / `Unsupported` 错误；未做 `study claim/answer`、作业提交、签到或真实测验答案；>552s 长视频与完整 20 点课程未跑完。手动暂停后前台 `run resume` 以 `Conflict(lease_heartbeat: lost)` 退出（暂停回收租约的预期结果），最终 run `waiting(manual)`、租约清空、无遗留 `xxt.exe` |
| 真实账号：`study start --detach` | 通过；命令返回 `xxt.job-status/v1` `state=running`，无需手动 `__worker`；`tasklist` 出现新 `xxt.exe` 子进程、租约 `worker:*` 写入；自动通过 11 个 document 任务点，进度 0/20→11/20；另一门首次复用过期 running run 的课程因首个任务点 quiz 快速失败（未提交，正常安全停止）；暂停后 worker ≤5 秒退出、无遗留进程 |

测试目标与通过数（计数来源：本轮 `cargo test --workspace --no-fail-fast` 输出逐行 `test result:`，按目标汇总；35 个测试目标含 0 用例的 `xxt` main 与 `xxt-core` lib，另 2 个 0 用例 doc-test 套件）：

| 测试目标 | 通过数 | 测试目标 | 通过数 | 测试目标 | 通过数 |
|---|---|---|---|---|---|
| `xxt` 单元测试（lib） | 189 | `xxt` main 单元测试 | 0 | `xxt-core` 单元测试 | 0 |
| `agent_runner` | 45 | `answer_pack` | 12 | `answer_types` | 10 |
| `checkin_pack` | 16 | `cli_surface` | 22 | `control_pack` | 24 |
| `detach_spawn` | 6 | `enc_vector` | 4 | `kernel_commands` | 3 |
| `kernel_runs` | 10 | `kernel_store` | 13 | `library_pack` | 49 |
| `mcp` | 12 | `media_report` | 3 | `observability` | 9 |
| `parse_fixtures` | 40 | `perf_budget` | 0（1 ignored） | `serve_http` | 21 |
| `session_redirect` | 5 | `study_discovery_speed` | 11 | `study_lease_unknown` | 15 |
| `study_media_recovery` | 12 | `study_optimizations` | 17 | `study_pack` | 70 |
| `study_real_fixes` | 9 | `study_video_fast` | 21 | `throttle` | 3 |
| `transport_binary` | 2 | `transport_policy` | 8 | `v2_packs` | 20 |
| `write_form` | 14 | `xxt-core` v2_question_contract | 26 | | |

合计 721 passed / 0 failed / 1 ignored（`perf_budget` 性能基线显式忽略）；doc-tests 0（2 个套件）。

## 未验证项与已知残留

- 真实账号只做了有限验证：Document 2 个任务点、`--detach` 自动通过 11 个 document 任务点、`checkin list` 8 个课程 / 班级、`homework.result` 3 个已批阅样本（1 个听力样本答案字段为空）、20 门课程 535 条章节全量 GET、视频 99s / 339s / 552s 默认 `fast` 与旧 2901s / 91s 上报试验（见下条）；`study start --detach` 的机制与自动拉起已验证；>552s 长视频与完整 20 点课程未跑完（当前 13/20，剩余 7 video pending）；`study claim/answer`、`checkin answer`、作业提交、真实测验答案、验证码解与重跑、风控退避与真 DFS 文件下载均未跑过。
- `[study.video]` 默认（`fast` 1.6–2.0x、hop 30–90s、jitter 2000ms、`auto_solve=true`、`instant_probe=false`）已在真实账号 99 秒、339 秒、552 秒视频验证通过：99s 为 3 次上报、约 81–103 秒、进度 1/27→2/27；339s 为 `playing_secs=309/339`、`reports=5`（恢复前 1 次 + 续跑新增 4 次）、`card_page=2`、续跑观察约 86–148s；552s 为 `playing_secs=520/552`、`reports=6`、约 ≤4 分 47 秒；后两者所在课程进度 11/20→13/20（剩余 7 video pending），暂停时第 14 个任务点 316s 视频 pending 已播放 207s；执行期间无 `waiting(answer)` / `Captcha` / `Risk` / `Auth` / `ParseDrift` / `Unsupported` 错误；>552s 长视频与完整 20 点课程未跑完。旧证据：2901s 视频旧默认 `instant` + `fast` 8–16x 共 30 次上报（`instant` 1 次 + `fast` 29 次），约 390 秒 worker 时间后 `playing_secs` 达 2901/2901，平台仍未 `isPassed`，最终 `Conflict`；91s 视频 `standard` 1x 4 次上报通过；参考实现 2x 稳定、3/4x 被播放器重置。
- 章节跳过只对明确 `Completed` 且无未完成标记的章节生效；`Unfinished` 与 `Unknown` 保持全量扫描。其他真实页面模板形态与 `toOld` DOM 全量对应未在所有账号验证。
- 视频 403/9010 触发 `MAX_TASK_RECOVERIES=2` 的严格恢复、摘要比较、自动解挑战与租约心跳只有离线测试 / mock；真实账号只验证了旧默认与 99s / 339s / 552s `fast` 默认的上报结果，403/9010 实际恢复链未现网验证。
- 真实听力页 fixture 缺失，类型 19 组合题仅由合成 fixture 与页面 JS 覆盖；`[study] listening_auto` 默认 `false`，带音频题不自动认领但可人工作答。
- 真实外部转写服务与 Pi 原生音频未打通：Pi 1.10.0 只有 text/image 输入，无音频附件通道；`audio_mode = "native"` 在配置与启动预检拒绝；`[agent.transcribe]` 只有离线 mock / helper 验证，未连接真实外部转写服务或本地模型；`listening_auto = true` 且 `provider = "none"` 时 Agent 启动预检失败。
- 通用 antispider / 9010 图形挑战只有离线 mock 与回归测试；302 通过、202 错答与 302 跳登录归 `Auth` 的现网交互未实测。8 条纯读命令遇 Captcha 时创建无 run challenge、取图、`captcha answer` 后重跑读命令已离线覆盖，真实读 challenge 交码与重跑未实测；读路径内嵌 Solver 链自动解并重试尚未实现，当前交 Agent。
- 登录二次校验协议未取证：`purpose=login` challenge 校验返回 `Unsupported`。
- `document` / `reading` 完成上报已实现，Reading 只有离线 fixture，未在真实页验证；未知任务类型 fail closed。历史 work/view 结果页题目未解析。
- 旧 quiz checkpoint 题干迁移 CAS 与明文清理有回归测试；未在真实旧库上执行迁移。
- M1 刷课上报：`isdrag` 最终取值未定（`isdrag=3` 未翻 `isPassed`），`multimedia/log` 全部必需参数未逐项实证；见 [m1-spike.md](m1-spike.md)。
- Pi / Codex 真机端到端未验证；只用假 driver 验证了探测、参数、超时、进程树清理与答案校验。
- `xxt mcp` 的 stdio 协议、并发上限与远程路由由测试覆盖（本机 + 脚本化 HTTP mock）；真实 MCP 客户端、真实账号与外网远程未验证。
- `xxt serve` 不内置 TLS：非回环监听需反代或显式 `--allow-insecure`。
- 跨进程 CAS 配额、Gate 并发与令牌桶压测未做（只有单进程与单库测试）。
- Linux systemd / Docker 未实机运行：`deploy/Dockerfile` 未实际执行 `docker build`，`deploy/xxt.service` 未执行 `systemd-analyze verify` 或启动验证。
- 登录二次校验之外的考试、AI 实践等核心外项保持原状。

## 下一次接手

1. 在 Linux 主机验证 `deploy/xxt.service`（`systemd-analyze verify`、启动、SIGTERM 停机）与 `docker build -f deploy/Dockerfile .`；验证真实外部转写服务（`http` / `command`）与 Pi 原生音频前提。
2. 跑完当前课程剩余 7 个 video 任务点（当前 13/20）并验证 403/9010 严格恢复链（解 challenge 后刷新 `dtoken`、摘要未变不重放；默认 `fast` 已在 99s / 339s / 552s 视频通过）；在更多真实账号上复核章节完成状态模板；证据回填本文。
3. 补齐真实听力页 fixture 与真实转写链路、真 DFS 文件下载；收口 `isdrag` / `multimedia/log` 未答项；收口前保持 `listening_auto=false`。
4. 有活动签到时用真实账号验证 `checkin.answer`（先只读 `checkin list`，再按类型提交允许的签到），并验证真实 Reading 页面；在真实账号上验证 8 条纯读命令的读 challenge 交码与重跑、登录二次校验协议、真实 MCP 客户端与外网远程模式；在真实旧库副本上演练 quiz checkpoint 迁移。
5. 用真实账号补一次端到端冒烟（读、`--dry-run`、低风险写提交与回查）；`study start --detach` 的自动拉起与 11 个 document 任务点已实证，剩余 quiz 人工作答与完整课程收尾继续验证；把证据回填本文。

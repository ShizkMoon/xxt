# 实现状态（v2）

更新时间：2026-12-21。本文记录当前 v2 实现与验证证据；设计契约见 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)，已实现结构见 [architecture.md](architecture.md)，旧 R3 状态已被本文取代。

## 总状态

- 工作树已包含 v2 实现：2 个 package（`crates/xxt-core` + 根 package `xxt`）、1 个 bin `xxt`、29 条 Agent 命令 + 隐藏 `__worker`、本机 / 远程 CLI、`xxt agent run`、`xxt serve`、部署制品与运维文档。
- 唯一契约源位于 `crates/xxt-core/src/contract/v2`；旧 v1 contract 与 `schemas/`（11 个 JSON）已删除，JSON Schema 由 `schemars` 从契约类型派生，经 `xxt schema <id>` 或 manifest 获取，不再维护手写文件。
- R3 旧模块（`src/app`、`src/run`、`src/engine`、`src/store` 等）已随并行清理移除；`src/proto` 保留为学习通协议层（端点、模型、解析器、会话与 transport）。
- 验证以离线 fixture、fake / replay transport 与脚本化 HTTP mock 为主；真实账号只做了有限验证（Document 2 个任务点与 `checkin list` 只读，见下表）。
- 当前质量门禁全部通过：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --no-fail-fast`（25 行 `test result: ok`：21 个 `xxt` 目标 + 2 个 `xxt-core` 目标 + 2 个 doc-test 目标，合计 494 passed / 0 failed / 1 ignored）。
- `tests/agent_runner.rs` 的并发测试按进程隔离 profile 与 run id，修复并发 flaky，并已用 60 个并发进程验证。
- CLI 复核修复：非 TTY 密码只读 stdin 首行；TTY 隐藏输入并在中断时恢复终端；远程 `agent run` 先做 manifest 预检；`base_url` 拒绝 userinfo 且 Debug 脱敏；blob 覆盖改为原子替换；asset 写入校验 `bytes`。
- 运行时补齐：事件提交唤醒 `events.wait`（同进程毫秒级，事务后通知，100ms 兜底）；`/metrics` 增加 HTTP 延迟、gate 等待、run 状态、outbox 投递、events wait、租约接管等固定标签指标；JSON 行日志仅写 stderr，`XXT_LOG` 控级并过滤敏感字段；详见 [operations.md](../operations.md)。

## 模块完成情况

| 模块 | 状态 | 说明 |
|---|---|---|
| `crates/xxt-core` 契约 | 已实现 | 契约源 `crates/xxt-core/src/contract/v2`；错误码 33 个、退出码 / HTTP 映射、manifest、question-set / answer-set / challenge / events / job 等 v2 契约与派生 JSON Schema |
| `kernel/store` | 已实现 | 9 表 + 8 索引 DDL、`user_version=2` 迁移（v1→v2 新增 `checkin_locations`）、WAL / busy_timeout 等 PRAGMA |
| `kernel/{config,secrets}` | 已实现 | TOML 配置校验、密钥引用（`secret_file` 0600 / `secret_env`）、AES-256-GCM 主密钥与加解密 |
| `kernel/{gate,runs,challenge,solver}` | 已实现 | 六类预算与退避、Permit；runs 租约 / checkpoint / 活跃唯一索引；challenge 生命周期；Solver 链 |
| `kernel/{cas,temp,events,notify}` | 已实现 | 200 MiB / 2 GiB CAS、固定 TempRoot 与保护集清理；事件与 outbox 同事务；Webhook 签名、重试、死信 |
| `proto` | 已实现（部分协议未验证） | 学习通端点常量、模型、解析器、登录加密与会话传输；页面 fixture 覆盖解析分支 |
| `chaoxing` | 已实现（部分协议未验证） | Platform 会话池、加密 cookie、GateTransport、作答页 / 任务卡 / 资产解析；登录二次校验未取证 |
| `packs/account` | 已实现 | `account.login` / `account.status` / `account.doctor`；密码只在内存 |
| `packs/library` | 已实现 | 课程、资料、作业列表 / 详情 / 题目 / 资产物化 |
| `packs/answer` | 已实现 | `homework.submit` 两段式（`--dry-run` / `--yes`）、`write_intents` 幂等与回查 |
| `packs/study` | 已实现（部分协议未验证） | `study start/pending/claim/answer/files/pause`、视频 / 音频上报（认服务端 `isPassed`）、quiz 认领与提交（类型 19 组合题仅 children raw 0/1/3 启用）、document / reading 完成上报并严格确认响应（`status` / `success` / `isPassed` 为真或 `code` 成功；纯 `msg` / 无正向信号为 `ParseDrift`）；Reading 仅离线 fixture |
| `packs/captcha` | 已实现（部分协议未验证） | `captcha pending/answer` 与 Solver 链；登录二次校验返回 `Unsupported` |
| `packs/checkin` | 已实现（真实写未验证） | `checkin.list` 实时 `activelist`、`checkin.answer` 仅无需拍照的点击与已保存位置的定位签到、`checkin.location` 按 profile 读写位置；手机专属类型返回 `PhoneOnly`，未保存位置返回 `LocationRequired`；不写 events / outbox |
| `packs/control` | 已实现 | `run status/resume`、`events wait`、`temp clean`、隐藏 `__worker` |
| `agent` | 已实现（真机 driver 与外部转写未验证） | runner、本机 / 远程端口、TempRoot 工作区、Pi / Codex / command driver、env 白名单与进程树清理；`audio_mode=transcribe` 默认，`native` 当前对所有驱动预检拒绝；`[agent.transcribe]` 支持 `none` / `http` / `command`，转写文本只写当前 attempt 工作区 `transcripts/<sha256>.txt` |
| `serve` | 已实现 | HTTP `/v1`、鉴权 / 作用域 / 限流、worker supervisor、outbox dispatcher、GC、`serve.lock`、内嵌 agent 预检 |
| `cli` | 已实现 | 29 条命令映射、本机 / 远程分发、管理面 `serve/key/notify/agent`、JSON-only 输出 |
| `deploy/**` | 已新增 | systemd unit、Dockerfile、.dockerignore、配置样例、部署指南 |
| docs | 已更新 | README、架构、实现状态、运维速查；R3 decisions / roadmap 保留原文并加历史提示 |

## 验证记录

本轮执行的质量门禁：

| 命令 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo test --workspace --no-fail-fast` | 通过；27 行 `test result: ok`，合计 494 passed / 0 failed / 1 ignored |

实现期已执行并核对的功能与部署命令：

| 命令 | 结果 |
|---|---|
| `cargo run --quiet --bin xxt -- --help` | 通过；显示 v2 命令树与全局选项（`--profile`、`--data-dir`、`--config`、`--server`、`--key-file`、`--allow-insecure`） |
| `./target/debug/xxt.exe manifest` | 通过；`xxt.manifest/v1`，29 条命令；逐条核对 id、CLI 词、scope、effect、durable、pauses |
| `xxt <各子命令> --help` | 通过；核对 `study start/claim/answer/pause`、`course download`、`homework submit`、`events wait`、`temp clean`、`serve`、`key create`、`notify test`、`agent run`、`run status/resume` 参数 |
| `XXT_HOME=<临时目录> xxt --config deploy/xxt.toml.example doctor` | 通过；退出码 0，`ok=true`，db / temp / key 三项检查通过；证明配置样例可解析通过 |
| `XXT_HOME=<临时目录> xxt --config deploy/xxt.toml.example key create --label docs-test --scope read,act` | 通过；输出一次性明文 `xxt_<prefix>_<secret>` 与摘要；`key list` 输出 `xxt.key-list/v1` 且不含明文与哈希 |
| `XXT_HOME=<临时目录> xxt --config <临时配置, listen=127.0.0.1:0> serve` | 通过；输出 `xxt.serve/v1` 就绪对象；`GET /healthz` 200、`GET /readyz` 200、`GET /metrics` 200 Prometheus 文本；随后停止进程 |
| `XXT_HOME=<临时目录> xxt course list`（未给 `--profile`） | 返回 `ProfileRequired`、退出码 2，符合设计 |
| `xxt key list --config deploy/xxt.toml.example --data-dir <临时目录>` | 通过；验证全局选项在子命令后可用 |
| `cargo metadata --locked --no-deps --format-version 1` | 通过；`Cargo.lock` 与 `Cargo.toml` 一致（Dockerfile 的 `--locked` 前提） |
| `cargo check --quiet --bin xxt` | 通过 |
| 真实账号：Document 完成上报 | 通过；验证 2 个 Document 任务点，写后卡片 `job` 字段消失；Reading 未做真实页验证 |
| 真实账号：`checkin list` 只读 | 通过；8 个 course / class 均成功，当时无活动；`checkin answer` 未真实提交 |

测试目标与通过数（计数来源：本轮 `cargo test --workspace --no-fail-fast` 输出逐行 `test result:`，按目标汇总）：

| 测试目标 | 通过数 | 测试目标 | 通过数 |
|---|---|---|---|
| `xxt` 单元测试（lib） | 163 | `media_report` | 3 |
| `xxt` main 单元测试 | 0 | `observability` | 9 |
| `agent_runner` | 32 | `parse_fixtures` | 31 |
| `answer_pack` | 11 | `perf_budget` | 0（1 ignored） |
| `checkin_pack` | 15 | `serve_http` | 19 |
| `cli_surface` | 22 | `session_redirect` | 5 |
| `control_pack` | 24 | `study_pack` | 35 |
| `enc_vector` | 4 | `throttle` | 3 |
| `kernel_commands` | 3 | `transport_policy` | 8 |
| `kernel_runs` | 10 | `v2_packs` | 20 |
| `kernel_store` | 13 | `write_form` | 14 |
| `library_pack` | 25 | `xxt-core` 单元测试 | 0 |
| `v2_question_contract` | 25 | doc-tests（2 个目标） | 0 |

27 行 `test result: ok`：23 个 `xxt` 目标 + 2 个 `xxt-core` 目标 + 2 个 doc-test 目标，合计 494 passed / 0 failed / 1 ignored（`perf_budget` 性能基线显式忽略）。

## 未验证项与已知残留

- 真实账号只做了有限验证：Document 2 个任务点与 `checkin list` 只读；`checkin answer` 未提交，其余真实外网读、写提交、验证码验证、风控退避与真 DFS 文件下载均未跑过。
- 真实听力页 fixture 缺失，类型 19 组合题仅由合成 fixture 与页面 JS 覆盖；`[study] listening_auto` 默认 `false`，带音频题不自动认领但可人工作答。
- 真实外部转写服务与 Pi 原生音频未打通：Pi 1.10.0 只有 text/image 输入，无音频附件通道；`audio_mode = "native"` 在配置与启动预检拒绝；`[agent.transcribe]` 只有离线 mock / helper 验证，`listening_auto = true` 且 `provider = "none"` 时 Agent 启动预检失败。
- 登录二次校验协议未取证：`purpose=login` challenge 校验返回 `Unsupported`。
- `document` / `reading` 完成上报已实现，Reading 只有离线 fixture，未在真实页验证；未知任务类型 fail closed。历史 work/view 结果页题目未解析。
- M1 刷课上报：`isdrag` 最终取值未定（`isdrag=3` 未翻 `isPassed`），`multimedia/log` 全部必需参数未逐项实证；见 [m1-spike.md](m1-spike.md)。
- Pi / Codex 真机端到端未验证；只用假 driver 验证了探测、参数、超时、进程树清理与答案校验。
- `xxt serve` 不内置 TLS：非回环监听需反代或显式 `--allow-insecure`。
- 跨进程 CAS 配额、Gate 并发与令牌桶压测未做（只有单进程与单库测试）。
- Linux systemd / Docker 未实机运行：`deploy/Dockerfile` 未实际执行 `docker build`，`deploy/xxt.service` 未执行 `systemd-analyze verify` 或启动验证。
- 登录二次校验之外的考试、AI 实践等核心外项保持原状。

## 下一次接手

1. 在 Linux 主机验证 `deploy/xxt.service`（`systemd-analyze verify`、启动、SIGTERM 停机）与 `docker build -f deploy/Dockerfile .`。
2. 按 [m1-spike.md](m1-spike.md) 的未答项在真账号上收口 `isdrag` / `multimedia/log`、真实听力 fixture、真实转写链路与真 DFS 文件下载；收口前保持 `listening_auto=false`。
3. 有活动签到时用真实账号验证 `checkin.answer`（先只读 `checkin list`，再按类型提交允许的签到），并验证真实 Reading 页面；证据回填本文。
4. 用真实账号补一次端到端冒烟（读、`--dry-run`、低风险写提交与回查），把证据回填本文。

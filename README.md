# xxt

学习通适配层与 Agent 原生单二进制：`xxt` 是唯一平台出口，负责会话、协议、文件物化、节奏风控、挑战、状态、证据与送达；看题、听音频、理解与出答案交给外部 Agent。

- 2 个 package：纯库 `xxt-core` + 运行时 `xxt`；1 个 bin `xxt`。
- 两种运行模式：本机一次性 CLI；`xxt serve` 常驻 HTTP 服务（Bearer key + 作用域 + 限流）。
- 30 条 Agent 命令 + 隐藏 `__worker`；管理命令 `serve` / `key` / `notify` / `agent run` 与 MCP stdio 服务端 `mcp` 不进 manifest。
- 本地 / 远程解题 runner：`xxt agent run` 认领 `study claim`，驱动 Pi / Codex / command，答案只经内存提交，不落库。
- stdout 只有 JSON（`events wait` 为单页 JSON，HTTP `stream=1` 为 NDJSON）；诊断、进度与警告走 stderr。
- 不内置模型、OCR 或答题；听力转写可选外部 HTTP / 命令服务（默认关闭）；不存密码、答案、验证码答案；只存加密 cookie。
- 产品边界：手机端只做手机专属签到、位置选择与上传、向服务器派发刷课任务 / 查看状态 / 处理人工与验证码；手机不在本地执行刷课，刷课 worker 只在电脑或服务器运行。

## 核心能力

| 面 | 内容 |
|---|---|
| 看 | 课程、资料、章节任务点、作业与已批阅结果（`homework result`）、question-set；稳定 id 与分页游标 |
| 取 | 资产物化为 `path` + `sha256` + `bytes` + `mime` + `role`；CAS 单文件 200 MiB、每 profile 2 GiB |
| 做 | 作业两段式提交（`--dry-run` / `--yes`）；study 五类任务点推进（视频 / 音频认服务端 `isPassed`，文档 / 阅读认完成响应确认，quiz 认领与提交）；本机 `--detach` 成功后拉起隐藏 `__worker` 后台推进，`waiting(answer\|manual\|auth)` 不自动拉起 |
| 签到 | `checkin list` 实时活动；仅提交无需拍照的点击签到与已保存位置的定位签到；手机专属类型返回 `PhoneOnly` |
| 过 | 统一 challenge 生命周期 + Solver 链（`agent` / `http:<name>` / `command:<name>`）；通用 antispider / 9010 图形挑战；Gate 六类预算与退避 |
| 报 | `events` 日志 + 事务 outbox + Webhook（HMAC-SHA256、指数退避、死信）；`events wait` 长轮询 |
| 接 | HTTP `/v1`：manifest / schema / commands / events / runs / blobs；健康与 Prometheus 指标；`xxt mcp` stdio 服务端（30 个 `xxt_<id>` 工具） |

## 构建与安装

需要 Rust 1.88+（`Cargo.toml` 的 `rust-version`）与 C 编译器（bundled SQLite、rustls/ring）。

```bash
cargo build --release --locked --bin xxt
```

生成的二进制在 `target/release/xxt`，可直接安装或按 [deploy/README.md](deploy/README.md) 部署为 systemd 服务或容器。仓库 `rust-toolchain.toml` 固定的是 Windows 开发宿主工具链；Linux 主机用 rustup 构建时加 `RUSTUP_TOOLCHAIN=stable`，或直接用 `deploy/Dockerfile`。

## 本机用法

最小路径：登录 → 选 profile → 读 → 提交。`--profile` 在本机接受数字 id、`profiles.name` 或手机号；除 `login`、`doctor`、`manifest`、`schema`、`captcha`、`temp clean` 外都需要它。

```bash
# 登录：TTY 隐藏输入密码；非 TTY 从 stdin 第一行读。密码不落盘，只存加密 cookie。
xxt login --phone 13800000000

# 账号与课程
xxt account status --profile 13800000000
xxt course list --profile 13800000000
xxt course show <course> --profile 13800000000
xxt course materials <course> --profile 13800000000
xxt course download <course> --material <id> --profile 13800000000

# 作业：列表、详情、题目、资产、两段式提交
xxt homework list <course> --profile 13800000000
xxt homework show <course> 1 --profile 13800000000
xxt homework questions <course> 1 --profile 13800000000 > questions.json
xxt homework files <course> 1 --profile 13800000000
xxt homework result <course> 1 --profile 13800000000   # 已批阅结果与逐题得分
xxt homework submit <course> 1 --input answers.json --dry-run --profile 13800000000
xxt homework submit <course> 1 --input answers.json --yes --profile 13800000000

# 刷课：不带 --detach 同步推进到 waiting / done / failed；--detach 拉起隐藏 __worker
xxt study start <course> --profile 13800000000
xxt study start <course> --detach --profile 13800000000
xxt study pending --profile 13800000000
xxt study files <run> --profile 13800000000
xxt study claim --run <run> --lease 600 --profile 13800000000
xxt study answer <run> --input answers.json --profile 13800000000
xxt study pause <run> --reason manual --profile 13800000000

# 签到：实时列表、保存当前 profile 位置、提交允许的服务端签到
xxt checkin list <course_id> <class_id> --profile 13800000000
xxt checkin location --latitude 30.000000 --longitude 120.000000 --address '<地址>' --profile 13800000000
xxt checkin location --profile 13800000000          # 读取已保存位置
xxt checkin answer <course_id> <class_id> <active_id> --profile 13800000000

# 状态、续跑、事件与验证码
xxt run status <run> --profile 13800000000
xxt run resume <run> --profile 13800000000
xxt events wait --run <run> --after <cursor> --timeout 30 --profile 13800000000
xxt captcha pending --profile 13800000000
xxt captcha answer <challenge> --input challenge-answer.json --profile 13800000000

# 临时目录
xxt temp clean --dry-run
xxt temp clean --older-than 7d
```

`homework submit` 的 `--dry-run` 与 `--yes` 互斥；只预览用前者，确认提交用后者。`homework result` 只读，未提交或待批阅 / 只读查看页不提供批阅结果时返回 `Conflict`。`study answer` 不接受 `--detach`，当场提交并回查；含音频的 quiz 在 `[study] listening_auto = false` 时不发放自动 claim，人工仍可提交。`checkin answer` 只提交无需拍照的点击签到或已保存位置的定位签到，其他类型返回 `PhoneOnly`，未保存位置返回 `LocationRequired`，写请求单发不重放。

本机 CLI 与本地 MCP 共用同一入口：`study.start` / `course.download` / `homework.files` 且 `detach=true` 成功返回 `xxt.job-status/v1` 时，仅 `running` 或 `waiting(captcha|rate|window)` 才拉起同 bin `__worker <run-id>`；`waiting(answer|manual|auth)` 与终态不拉起。显式 `--data-dir` / `--config` 作为全局参数放在 `__worker` 前，子进程 stdin / stdout / stderr 为 null，后台线程负责回收；spawn 失败返回 `Internal`，非法 run id 拒绝。真实账号 `study start --detach` 已验证：返回 `xxt.job-status/v1` `state=running`，自动拉起 `__worker`（`tasklist` 出现新 `xxt.exe`、租约 `worker:*` 写入），自动通过 11 个 document 任务点（进度 0/20→11/20）；暂停后 worker ≤5 秒退出、无遗留进程。

## 远程部署调用

服务端按 [deploy/README.md](deploy/README.md) 部署，由反代终止 TLS。key 明文只在 `xxt key create` 输出一次，保存在权限 `0600` 的文件里或环境变量 `XXT_API_KEY`。

```bash
# 远程调用：--server + --key-file（或 XXT_API_KEY）
xxt --server https://xxt.example.invalid --key-file ~/.config/xxt/api.key manifest
xxt --server https://xxt.example.invalid --key-file ~/.config/xxt/api.key \
  --profile <profile id 或名称> course list
xxt --server https://xxt.example.invalid --key-file ~/.config/xxt/api.key \
  --profile <profile id 或名称> homework files <course> 1

# 或环境变量
export XXT_API_KEY='xxt_<prefix>_<secret>'
xxt --server https://xxt.example.invalid --profile <profile id 或名称> course list
```

- `--key-file` 必须与 `--server` 同时使用；远程 `--profile` / HTTP 头 `X-XXT-Profile` 只接受数字 id 或 profile 名称。
- 绑定 profile 的 key 固定该 profile，可省略 `--profile`；未绑定 key 必须显式给出。
- 非回环 HTTP 需要 `--allow-insecure`；生产只用 HTTPS。
- `xxt.asset-manifest/v1` 里的 blob 自动下载到调用端本机 TempRoot 并本地化 `path`；服务端路径不出现在响应中。
- scope 精确匹配：只读客户端给 `read`；Agent 与写操作给 `read,act`。

本机管理面：

```bash
xxt serve --config /etc/xxt/xxt.toml        # 默认监听 127.0.0.1:7777
xxt serve --metrics off                     # 关闭 /metrics，返回 404
xxt key create --label agent --scope read,act --profile <profile id 或名称>
xxt key list
xxt key revoke <key id>
xxt notify test
xxt notify test ops
xxt agent run --driver pi --profile <profile> --once
xxt agent run --driver command --driver-path /usr/local/bin/my-agent --once
xxt mcp                                                              # 本机 MCP stdio 服务端
xxt --server https://xxt.example.invalid --key-file ~/.config/xxt/api.key --profile <profile> mcp
```

`xxt agent run` 默认常驻循环，`--once` 只处理一轮；可加 `--server` + `--key-file` 走远程 HTTP。stdout 只输出 `xxt.agent-pass/v1` NDJSON，诊断走 stderr。`xxt serve` 启动后输出一行 `xxt.serve/v1` 就绪 JSON，收到 SIGINT / SIGTERM 优雅停机。

`xxt mcp` 从 stdin 读 JSON-RPC 2.0（一行一条），stdout 只写协议响应。工具来自同一 manifest：名称 `xxt_<命令 id 中 . 换 _>`，共 30 个；`serve` / `key` / `notify` / `agent run` / `mcp` 不在 manifest，不暴露为工具。支持协议版本 2025-11-25 / 2025-06-18 / 2025-03-26 / 2024-11-05；在途 `tools/call` 上限 16、待调度上限 256、stdin EOF 宽限 200 ms。

## 配置与数据目录

数据目录优先级：`--data-dir` > `XXT_HOME` > `[server].data_dir` > 平台默认（Unix `$XDG_DATA_HOME/xxt` 或 `~/.local/share/xxt`，Windows `%LOCALAPPDATA%\xxt`）。配置文件路径：`--config` 优先，否则 `<数据目录>/config.toml`；默认路径缺文件时用内置默认值，显式路径缺文件报错。

数据目录只放 `xxt.db`、`master.key`、`config.toml`（可选）、`serve.lock`。`master.key` 首次使用自动生成（32 字节，`0600`），是 cookie 与登录 challenge 上下文的唯一加密层；备份时与 `xxt.db` 分开保管。

临时文件固定写到系统临时目录下的 `xxt/`（Unix `/tmp/xxt` 或 `$TMPDIR/xxt`，Windows `%TEMP%\xxt`），不设应用级覆盖；资产按 sha256 内容寻址，Agent 工作区固定 24 小时 TTL，`temp clean` 按保护集清理。配置字段与取值范围见 [deploy/xxt.toml.example](deploy/xxt.toml.example)。

本地 Agent 默认 `[agent] audio_mode = "transcribe"`；`[agent.transcribe].provider` 默认 `none`，可配外部 `http`（OpenAI 兼容 `POST /audio/transcriptions`）或 `command`（无 shell argv）。转写文本只写入当前 attempt 工作区的 `transcripts/<sha256>.txt`，不进入 CAS、数据库、事件或日志。`audio_mode = "native"` 当前对所有驱动都拒绝；`listening_auto = true` 且未配置转写时 Agent 启动预检失败。

视频快进 `[study.video]` 默认 `mode = "fast"`、`speed_min = 1.6`、`speed_max = 2.0`、`hop_min_secs = 30`、`hop_max_secs = 90`、`jitter_ms = 2000`、`auto_solve = true`、`instant_probe = false`。范围校验：倍速 `1.0..=64.0`、hop `1..=90`、jitter `0..=3000`，且 `speed_min <= speed_max`、`hop_min_secs <= hop_max_secs`。仅显式 `mode = "instant"` 且 `instant_probe = true` 才发一次全时长探测，失败回退 `fast`；`instant_probe = false` 直接走 `fast`。默认 `fast` 已在真实账号 99 秒、339 秒、552 秒视频验证通过：99s 为 3 次上报、约 81–103 秒、课程进度 1/27→2/27；339s 为 `playing_secs=309/339`、`reports=5`（恢复前 1 次 + 续跑新增 4 次）、`card_page=2`、续跑观察约 86–148s；552s 为 `playing_secs=520/552`、`reports=6`、约 ≤4 分 47 秒；后两者所在课程进度 11/20→13/20（剩余 7 video pending），>552s 长视频与完整 20 点课程未跑完；执行期间无 `waiting(answer)` / `Captcha` / `Risk` / `Auth` / `ParseDrift` / `Unsupported` 错误。

## 文档

- [docs/design/architecture.md](docs/design/architecture.md)：已实现架构（模块、存储、状态机、API、30 命令、MCP、未验证项）。
- [docs/design/implementation-status.md](docs/design/implementation-status.md)：当前实现状态与验证证据。
- [docs/design/ai-core-architecture-proposal.md](docs/design/ai-core-architecture-proposal.md)：v2 设计契约（方案）。
- [docs/design/decisions.md](docs/design/decisions.md)：历史决策记录（R3，已被 v2 取代）。
- [docs/design/roadmap-prd.md](docs/design/roadmap-prd.md)：历史 Roadmap PRD（R3，已被 v2 取代）。
- [docs/design/m1-spike.md](docs/design/m1-spike.md)：M1 刷课协议实测记录（含未验证项）。
- [docs/operations.md](docs/operations.md)：运维速查（表、备份、Webhook 死信、清理、轮换、故障排查）。
- [deploy/README.md](deploy/README.md)：从零部署（systemd、Docker、反代 TLS、API key、备份升级）。
- [deploy/xxt.toml.example](deploy/xxt.toml.example)：配置样例。

## 测试

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

最近一次全量：35 个测试目标合计 721 passed / 0 failed / 1 ignored（`perf_budget` 手工性能基线；另 2 个 0 用例 doc-test 套件，共 37 个 `test result` 行）；`cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 通过。逐目标明细见 [docs/design/implementation-status.md](docs/design/implementation-status.md)。

测试以页面 fixture、fake / replay transport 与脚本化 HTTP mock 为主，不访问真实外网学习通。

## 已知边界（未验证）

- 真实听力页 fixture 缺失：quiz 类型 19 组合题仅由合成 fixture 与页面 JS 覆盖，children 仅 0/1/3 启用；`[study] listening_auto` 默认 `false`，带音频题不自动认领但可人工作答。
- 真实外部转写服务与 Pi 原生音频未打通：Pi 1.10.0 只有 text/image 输入，`audio_mode = "native"` 在配置与启动预检对所有驱动拒绝；`http` / `command` 转写只有离线 mock / helper 测试，未连接真实外部服务或本地模型；`listening_auto = true` 且 `provider = "none"` 会预检失败。
- 登录二次校验协议未取证：`purpose=login` 的短信 / 图形校验 challenge 返回 `Unsupported`，不能自动续跑登录。
- `document` / `reading` 已完成上报并严格确认响应（`status` / `success` / `isPassed` 为真或 `code` 成功；纯 `msg` 或无显式正向信号按 `ParseDrift` fail-closed）：真实账号验证了 2 个 Document 任务点（写后卡片 `job` 字段消失），Reading 只有离线 fixture；未知任务类型 fail closed。
- 真实只读章节验证：20 门课程、535 条章节全量 GET；`Completed` 188 条全部真实无未完成；`Unfinished` 且真实有未完成 147 条（`catalog_points_yi` 1–9）；`Unfinished` 但真实无未完成 200 条（`catalog_points_yi` 文本 `"0"`）；`Unknown` 0。章节跳过只对明确 `Completed` 且无未完成标记的章节生效，其余全量扫描任务卡，fail-closed。
- 视频快进 `[study.video]` 默认（`fast` 1.6–2.0x、hop 30–90s、jitter 2000ms、`auto_solve = true`、`instant_probe = false`）已在真实账号 99 秒视频验证通过：3 次上报，约 81–103 秒，目标 `passed`，课程进度 1/27→2/27，无错误码、无遗留进程；339 秒（`playing_secs=309/339`，`reports=5`，`card_page=2`，续跑观察约 86–148s）与 552 秒（`playing_secs=520/552`，`reports=6`，约 ≤4 分 47 秒）视频也通过，所在课程进度 11/20→13/20（剩余 7 video pending，>552s 长视频与完整 20 点课程未跑完）；执行期间无 `waiting(answer)` / `Captcha` / `Risk` / `Auth` / `ParseDrift` / `Unsupported` 错误。手动暂停后前台 `run resume` 以 `Conflict(lease_heartbeat: lost)` 退出（暂停回收租约的预期结果），最终 run `waiting(manual)`、租约清空、无遗留 `xxt.exe`。真实证据：2901s 视频用旧默认 `instant` + `fast` 8–16x 共 30 次上报（`instant` 1 次 + `fast` 29 次），约 390 秒 worker 时间后 `playing_secs` 达 2901/2901，平台仍未返回 `isPassed`，最终 `Conflict`；91s 视频 `standard` 1x 4 次上报通过；参考实现 2x 稳定、3/4x 会被播放器重置。
- 通用 antispider / 9010 图形挑战（`processVerifyPng` 取图、`processVerify` 校验、主备端点回退、CAS 取图）只有离线 mock 与回归测试；302 通过 / 202 错答 / 302 跳登录归 `Auth` 的现网交互未实测。8 条纯读命令（`course.list/show/materials`、`homework.list/show/questions/result`、`checkin.list`）的读 challenge 取图、交码与重跑只有离线覆盖，现网未实测。
- 真实账号 `checkin list` 仅只读验证 8 个 course / class 均成功，当时无活动；`checkin answer` 未做真实提交，位置读写与签到协议仅由离线测试 / 合成 fixture 验证。
- `homework result` 已有 3 个真实只读已批阅样本成功解析（单选、多选、听力各 1；听力样本答案字段为空），另 2 个只读 / 待批阅样本返回 `Conflict`，1 次读请求遇 Captcha（仅验证返回错误，未现网解挑战）；不输出题目与答案。
- `xxt mcp` 的 stdio 协议、并发上限与远程路由由测试覆盖（本机 + 脚本化 HTTP mock）；真实 MCP 客户端、真实账号与外网远程未验证。
- 旧 quiz checkpoint 的题干迁移 CAS 与明文清理有回归测试；未在真实旧库上执行迁移。
- M1 刷课上报：`isdrag` 最终取值与 `multimedia/log` 全部参数是否必需仍未完全验证（`isdrag=3` 未翻 `isPassed`，见 [docs/design/m1-spike.md](docs/design/m1-spike.md)）。
- Pi / Codex driver 未在真机完成端到端认领→作答→提交；测试用假 driver 验证探测、超时、进程树清理与答案校验。
- 真实学习通账号只做了有限验证：Document 2 个任务点、`--detach` 自动通过 11 个 document 任务点、`checkin list` 8 个 course / class 只读、`homework.result` 3 个已批阅样本、20 门课程 535 条章节全量 GET 与视频 99s / 339s / 552s 默认 `fast` 上报试验；`study claim/answer`、`checkin answer`、作业提交、真实测验答案、验证码验证与真 DFS 文件下载仍只按 fixture / mock 验证。
- `xxt serve` 不内置 TLS：非回环监听必须由本机反代终止 TLS，或在可信网络下显式 `--allow-insecure`。
- Linux systemd / Docker 未在实机运行；历史 work/view 结果页题目未解析。
- 跨进程 CAS 配额（每 profile 2 GiB、单文件 200 MiB）与 Gate 并发未做多进程压测；配额与限流逻辑有单进程测试。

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
| 看 | 课程、资料、章节任务点、作业与已批阅结果（`homework result`）、question-set；稳定 id 与分页游标；`homework list` 过滤后按 `item.index` 稳定排序、先分页再仅对当前页 pending 补 deadline |
| 取 | 资产物化为 `path` + `sha256` + `bytes` + `mime` + `role`；CAS 单文件 200 MiB、每 profile 2 GiB；下载错误分级（401/登录页 Auth、429/5xx 耗尽 Rate、418/antispider Captcha、404/410 单项失败） |
| 做 | 作业两段式提交（`--dry-run` / `--yes`，文本题与组合题文本子题支持 D60 附件上传与嵌入）；study 五类任务点推进（视频 / 音频认服务端 `isPassed`，文档 / 阅读认完成响应确认，quiz 认领与提交）；本机 `--detach` 成功后拉起隐藏 `__worker` 后台推进，`waiting(answer\|manual\|auth)` 不自动拉起 |
| 签到 | `checkin list` 实时活动；仅提交无需拍照的点击签到与已保存位置的定位签到；手机专属类型返回 `PhoneOnly` |
| 过 | 统一 challenge 生命周期 + Solver 链（`agent` / `http:<name>` / `command:<name>`）；通用 antispider / 9010 图形挑战；物化 run（`--detach` 的 `course download` / `homework files`）遇 antispider 绑定 run 的 image challenge 并转 `waiting(captcha)`，supervisor 跳过仍有开放 challenge 的 run；8 条纯读命令遇 antispider 建无 run challenge，默认链 `["agent"]` 人工交码，首个策略为 `http` / `command` 时自动求解并最多重放原读一次；Gate 六类预算与退避 |
| 报 | `events` 日志 + 事务 outbox + Webhook（HMAC-SHA256、指数退避、死信）；`events wait` 长轮询 |
| 接 | HTTP `/v1`：manifest / schema / commands / events / runs / blobs（GET/PUT）；健康与 Prometheus 指标；`xxt mcp` stdio 服务端（30 个 `xxt_<id>` 工具） |

## 手机端

原生 Android 客户端位于 [android/](android/README.md)，设计与服务端接力方案见 [docs/design/mobile.md](docs/design/mobile.md)。v1 直接复用本仓库的 HTTP 命令面，覆盖签到、位置选择、任务派发与验证处理。

## 构建与安装

需要 Rust 1.89+（`Cargo.lock` 的 `rusqlite 0.43` 要求；`Cargo.toml` 声明 `rust-version = 1.88`）与 C 编译器（bundled SQLite、rustls/ring）。

```bash
cargo build --release --locked --bin xxt
```

生成的二进制在 `target/release/xxt`，可直接安装或按 [deploy/README.md](deploy/README.md) 部署为 systemd 服务或容器。仓库 `rust-toolchain.toml` 固定的是 Windows 开发宿主工具链；Linux 主机用 rustup 构建时加 `RUSTUP_TOOLCHAIN=stable`，或直接用 `deploy/Dockerfile`。

## 本机用法

最小路径：登录 → 选 profile → 读 → 提交。`--profile` 在本机接受数字 id、`profiles.name` 或手机号；除 `login`、`doctor`、`manifest`、`schema`、`captcha`、`temp clean` 外都需要它。

```bash
# 登录：TTY 隐藏输入密码；非 TTY 从 stdin 第一行读。密码不落盘，只存加密 cookie。
xxt login --phone 13800000000

# cookie 导入兜底（仅本机）：浏览器导出的 Netscape cookies.txt；- 从 stdin 读
xxt login --cookie-file cookies.txt --phone 13800000000
xxt login --cookie-file - --profile 13800000000 --replace

# 账号与课程
xxt account status --profile 13800000000
xxt course list --profile 13800000000
xxt course show <course> --profile 13800000000
xxt course materials <course> --profile 13800000000
xxt course download <course> --material <id> --profile 13800000000

# 作业：列表、详情、题目、资产、两段式提交、已批阅结果
xxt homework list <course> --profile 13800000000
xxt homework show <course> 1 --profile 13800000000
xxt homework questions <course> 1 --profile 13800000000 > questions.json
xxt homework files <course> 1 --profile 13800000000
xxt homework result <course> 1 --profile 13800000000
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
xxt checkin location --profile 13800000000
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

`login --cookie-file` 仅本机执行：只接受 Netscape `cookies.txt`（去 BOM、`#HttpOnly_`、域过滤、过期过滤，1 MiB / 4096 数据行上限，拒绝目录与符号链接），经 `i.chaoxing.com/base` 探测并核对 uid 后写入现有加密 cookie 存储；已有会话覆盖需 `--replace`，`--server` 直接拒绝，不新增 Agent 命令。`homework submit` 的 `--dry-run` 与 `--yes` 互斥；只预览用前者，确认提交用后者。

文本作答（顶层 raw `4/5/6/7/8/18` 等文本题与组合题文本子题）可用 D60 `TextAnswer.artifacts`：提交前重新获取作答页 `uploadEnc`，`POST /upload-ans/ueditorupload/attachment` 带五 query 与 multipart `upfile` / `name` / `type` / `lastModifiedDate`、200 MiB、Referer、单次不重试；上传成功后才持久化 intent，`--dry-run` 只调 `/work/validate`，平台不上传不提交（远程 CLI 仍校验附件并改写为 `blob:<sha>`，但不上传 blob 字节）；3xx 登录为确定未写，`Accepted` 经回读确认才转 `Submitted` 否则 `Unknown`；quiz 每次上传成功写 checkpoint、重试复用 `objectid`，上传失败返回 `waiting(answer)`；空 `artifacts` 与省略字段 digest 等价。`homework result` 只读，未提交或待批阅 / 只读查看页不提供批阅结果时返回 `Conflict`。`study answer` 不接受 `--detach`，当场提交并回查；含音频的 quiz 在 `[study] listening_auto = false` 时不发放自动 claim，人工仍可提交。`checkin answer` 只提交无需拍照的点击签到或已保存位置的定位签到，其他类型返回 `PhoneOnly`，未保存位置返回 `LocationRequired`，写请求单发不重放。

本机 CLI 与本地 MCP 共用同一入口：`study.start` / `course.download` / `homework.files` 且 `detach=true` 成功返回 `xxt.job-status/v1` 时，仅 `running` 或 `waiting(captcha|rate|window)` 才拉起同 bin `__worker <run-id>`；`waiting(answer|manual|auth)` 与终态不拉起。显式 `--data-dir` / `--config` 作为全局参数放在 `__worker` 前，子进程 stdin / stdout / stderr 为 null，后台线程负责回收；spawn 失败返回 `Internal`，非法 run id 拒绝。真实账号 `study start --detach` 已验证：返回 `state=running`，自动拉起 `__worker`（`tasklist` 出现新 `xxt.exe`、租约 `worker:*` 写入），自动通过 11 个 document 任务点（0/20→11/20）；暂停后 worker ≤5 秒退出、无遗留进程。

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

`--key-file` 必须与 `--server` 同时使用；非回环 HTTP 需要 `--allow-insecure`，生产只用 HTTPS；远程 CLI 先取 `/v1/manifest` 校验命令可见性。`xxt.asset-manifest/v1` 的 blob 下载到调用端 TempRoot 并本地化 `path`。远程附件只接受 `blob:<64hex>`（本地绝对路径仅 `Local` 可用）；远程 CLI 发送前校验并改写为 `blob:<sha>`，`--yes` / `study.answer` / `study.start` 再 `PUT /v1/blobs/{sha256}` 上传，`--dry-run` 只声明不上传。详见 [docs/design/architecture.md §3.8](docs/design/architecture.md)。

## 管理命令与 MCP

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
xxt mcp --profile <profile>                 # stdio JSON-RPC 2.0；30 个 xxt_<id> 工具
```

`xxt mcp` 传输为 stdin / stdout 每行一条 JSON-RPC 2.0（单行 ≤8 MiB），stdout 只写协议响应；在途 `tools/call` 上限 16、待调度 256；`--server` 可接远程 HTTP。管理命令不在 manifest，也不暴露为 MCP 工具。

## 契约、边界与当前状态

- 30 条命令、scope / effect / durable / pauses、9 表 schema、HTTP 路由、错误信封与退出码、配置默认值见 [docs/design/architecture.md](docs/design/architecture.md)；运维步骤见 [docs/operations.md](docs/operations.md)；部署步骤见 [deploy/README.md](deploy/README.md)。
- 配置默认拒绝未知字段；数据目录解析顺序 `--data-dir` > `XXT_HOME` > `[server].data_dir` > 平台默认；TempRoot 固定 `<系统临时目录>/xxt`（同机 CLI 与 serve 共用，serve 不开 `PrivateTmp`）；CAS 单文件 200 MiB、每 profile 2 GiB；命令 body 1 MiB、最多 64 并发连接、每 key 默认 120 req/min；Webhook 单次超时 10 秒。
- 答案、验证码答案、密码只在内存；checkpoint 拒绝敏感键且上限 1 MiB；日志只写 stderr、默认 `warn`、对 URL 凭据与敏感键值打码；签到位置与转写文本按 profile 隔离，不进事件、日志或数据库（转写文本只写 attempt 工作区）。
- 设计契约与决策理由见 [docs/design/ai-core-architecture-proposal.md](docs/design/ai-core-architecture-proposal.md)、[docs/design/decisions.md](docs/design/decisions.md)；历史路线与 spike 证据见 [docs/design/roadmap-prd.md](docs/design/roadmap-prd.md)、[docs/design/m1-spike.md](docs/design/m1-spike.md)。
- 当前实现状态与真实账号验证 / 未验证范围以 [docs/design/implementation-status.md](docs/design/implementation-status.md) 为准，含质量门禁与逐目标测试计数。真实账号已验证：Document 2 个任务点、`study start --detach` 11 个 document 任务点 0/20→11/20、`checkin list` 8 个 course / class 无活动、`homework result` 3 个已批阅样本（2 个无结果样本 `Conflict`、1 次 Captcha）、20 门课程 535 条章节完成状态（`Completed` 188 危险误判 0）及 99 / 339 / 552 秒视频 `fast` 默认通过（目标课程 20/20）。`study claim/answer`、`checkin answer`、作业真实写提交、验证码验证与风控退避、403/9010 恢复、登录二次校验、真实读 solver、D60 真实上传、远程 blob 往返、systemd 与 Pi / Codex 真机端到端仍未真实验证；Docker 构建 / 非 root / 持久化 / health / metrics / 优雅停机已实机验证。

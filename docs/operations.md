# xxt 运维速查

面向已按 [deploy/README.md](../deploy/README.md) 部署后的日常操作。数据目录优先级：`--data-dir` > `XXT_HOME` > `[server].data_dir` > 平台默认（Unix `$XDG_DATA_HOME/xxt` 或 `~/.local/share/xxt`，Windows `%LOCALAPPDATA%\xxt`）。示例用 `XXT_HOME=/var/lib/xxt` 与 `--config /etc/xxt/xxt.toml`。

## 1 目录与数据

数据目录只放持久状态：

| 文件 | 作用 | 权限 |
|---|---|---|
| `xxt.db`（运行中另有 `-wal` / `-shm`） | SQLite 数据库，WAL 模式 | `0600` |
| `master.key` | 32 字节主密钥，首次使用自动生成；加密 cookie 与登录 challenge 上下文 | `0600` |
| `config.toml` | 未显式 `--config` 时从数据目录读取的可选配置 | 按部署 |
| `serve.lock` | 单实例锁，内容为 PID；文件保留，锁随进程释放 | `0600` |

临时根固定为 `<系统临时目录>/xxt`（Unix `/tmp/xxt` 或 `$TMPDIR/xxt`，Windows `%TEMP%\xxt`），不设应用级覆盖：

| 子目录 | 内容 |
|---|---|
| `assets/<profile id 或 _login>/` | 内容寻址资产与挑战图，文件名 `sha256.<ext>` |
| `staging/<profile id>/` | 上传临时文件，校验通过后原子改名进 CAS |
| `agent/<profile id>/<run>/<attempt-id>/` | 本地 Agent 工作区，固定 24 小时 TTL |

CAS 上限：单文件 200 MiB，每 scope 2 GiB。Agent 答案文件上限 8 MiB。

### 数据表

schema 版本在 `PRAGMA user_version`，当前为 2（v1→v2 新增 `checkin_locations`）。9 张表完整结构见 [architecture.md §2](design/architecture.md)。

| 表 | 用途 |
|---|---|
| `profiles` | profile 与加密 cookie；不存密码 |
| `runs` | study / submit / materialize 持久 run、checkpoint、租约与 claim |
| `gates` | 每 profile、每 scope、每请求类别的节奏游标、退避与 strikes |
| `captchas` | challenge 生命周期、payload、登录续跑上下文（加密） |
| `write_intents` | 跨 run 的写幂等账本；答案与验证码答案不落库 |
| `api_keys` | API key 哈希、前缀、scope、绑定 profile、吊销时间 |
| `events` | 全局递增 seq 的事件日志，保留 7 天或每 profile 最近 10000 行 |
| `outbox` | 事件 × 匹配通道的投递队列，状态 `pending` / `delivering` / `delivered` / `dead` |
| `checkin_locations` | 每 profile 至多一行的签到位置（经纬度、地址、更新时间）；随 profile 删除，签到写请求不产生 events / outbox |

只读检查（在线可执行）：

```bash
sqlite3 -readonly /var/lib/xxt/xxt.db "SELECT state, waiting_reason, COUNT(*) FROM runs GROUP BY 1,2;"
sqlite3 -readonly /var/lib/xxt/xxt.db "SELECT id, state, waiting_reason, not_before, lease_until FROM runs WHERE state IN ('running','waiting');"
sqlite3 -readonly /var/lib/xxt/xxt.db "SELECT state, COUNT(*) FROM outbox GROUP BY state;"
sqlite3 -readonly /var/lib/xxt/xxt.db "SELECT state, COUNT(*) FROM captchas GROUP BY state;"
sqlite3 -readonly /var/lib/xxt/xxt.db "SELECT id, label, key_prefix, scopes, profile_id, last_used_at, revoked_at FROM api_keys ORDER BY created_at;"
```

不要导出 `profiles.cookie_blob_enc`、`captchas.context_enc`、`api_keys.key_hash`、完整 `runs.checkpoint` 或 `checkin_locations` 的 `latitude` / `longitude` / `address`。签到位置属于敏感数据，不写日志、错误或事件。

## 2 健康与日志

```bash
xxt --config /etc/xxt/xxt.toml doctor
xxt account status --config /etc/xxt/xxt.toml
curl -fsS http://127.0.0.1:7777/healthz
curl -fsS http://127.0.0.1:7777/readyz
journalctl -u xxt -n 200 --no-pager
```

- `/healthz`：进程存活，恒返回 `{"ok":true,"status":"ok"}`。
- `/readyz`：后台角色全部正常且轻量只读连接执行 `SELECT 1` 并核对 `PRAGMA user_version` 通过时 200，否则 503。
- `/metrics`：回环访问或 Bearer `admin` key；`--metrics off` 或配置关闭后 404。既有指标保持兼容：`xxt_uptime_seconds`、`xxt_ready`、`xxt_requests_total`、`xxt_errors_total`、`xxt_rate_limited_total`、`xxt_commands_total`、`xxt_active_connections`。
- `/metrics` 新增指标（Prometheus 文本，标签只含固定类别，不含 profile / run_id）：
  - `xxt_http_request_duration_seconds{method,route,status_class}` 与 `xxt_http_requests_total{method,route,status_class}`；`route` 为 `healthz` / `readyz` / `metrics` / `manifest` / `events` / `schema` / `command` / `run` / `blob` / `other`，`status_class` 为 `1xx` 至 `5xx`。
  - `xxt_gate_wait_seconds{reason}` 与 `xxt_gate_waits_total{reason}`；`reason` 为 `wait` 或 `backoff`。
  - `xxt_outbox_delivery_seconds{outcome}`、`xxt_outbox_deliveries_total{outcome}` 与 `xxt_outbox_retries_total`；`outcome` 为 `delivered` / `retry` / `dead`。
  - `xxt_events_wait_seconds{outcome}` 与 `xxt_events_waits_total{outcome}`；`outcome` 为 `event` 或 `timeout`。
  - `xxt_runs{state}` gauge 在 scrape 时从 SQLite 按状态统计（`waiting` / `running` / `failed` / `done` / `dead` / `cancelled`）；读取带 5 s busy timeout，失败保留上次值并写安全 warn；`xxt_run_lease_takeovers_total` 为过期租约接管计数。
  - 指标按数据库路径隔离，不记录手机号、答案、cookie、token、地址。
- `events.wait`：同进程事件提交后即时通知；未通知时每 100 ms 兜底回查并阻塞等待；跨进程或远程输入仍保证本机唤醒 ≤200 ms，超时与游标语义不变。
- `xxt serve` 启动输出一行 `xxt.serve/v1` 就绪 JSON；后台角色异常写 stderr 并触发停机；`xxt agent run` stdout 只输出 `xxt.agent-pass/v1` NDJSON，诊断走 stderr。
- 结构化日志写 stderr，每行一个 JSON：`ts`（Unix 毫秒整数）、`level`、`target`、`message`，白名单字段放 `fields`（`code`、`error_code`、`driver`、`attempt`、`delay_secs`、`error`、`run`、`challenge_id`、`path`）。默认级别 `warn`；`XXT_LOG=off|error|warn|info|debug|trace`（非法值回退 `warn`）。密码、cookie、token、key、答案、手机号、经纬度、地址、context 等字段不输出；白名单字段值与消息文本中的 URL 凭据 / 查询串 / 敏感键值均打码；stdout 不写日志。
- `xxt doctor` 检查 db、临时目录、主密钥加解密；加 `--probe` 才发一次平台请求。

## 3 备份与恢复

必须成对保存且分开保管：`xxt.db` 与 `master.key`。

```bash
sudo systemctl stop xxt
sudo sqlite3 /var/lib/xxt/xxt.db ".backup '/var/backups/xxt/xxt.db'"
sudo cp -a /var/lib/xxt/master.key /var/backups/xxt/master.key
sudo chmod 0600 /var/backups/xxt/*
sudo systemctl start xxt
```

在线备份用 `sqlite3 .backup`，不要直接 `cp xxt.db`（可能漏掉 WAL 中已提交事务）。临时目录不备份，重建资产重新调用物化命令即可。

恢复步骤：

1. `systemctl stop xxt`。
2. 放回同一对 `xxt.db` 与 `master.key`，属主为服务用户，权限 `0600`。
3. 删除旧的 `xxt.db-wal` 与 `xxt.db-shm`。
4. `systemctl start xxt`，检查 `/readyz` 与 `doctor`。

`master.key` 丢失后已存 cookie 与登录 challenge 上下文不可解密；需移除 `xxt.db` 重新初始化并重新登录，或只清理相关行后重新登录。

## 4 Webhook 投递与死信

事件与 outbox 行在同一个事务写入。dispatcher 事件写入提交后立即被唤醒，另有 200 ms 兜底轮询，单次认领一条：

- 成功（2xx）记 `delivered`。
- 失败按退避重试：约 1 秒起指数放大，上限 1 小时，带抖动；次数上限 `notify.max_attempts`（默认 8，范围 1–100）。
- 耗尽记 `dead`，`last_error` 保存脱敏限长摘要。单次请求超时 10 秒，不跟随重定向。
- 签名头：`X-XXT-Signature: v1=<hex HMAC-SHA256(secret, "<timestamp>.<delivery_id>.<raw_body>")>`，另有 `X-XXT-Event`、`X-XXT-Delivery`、`X-XXT-Timestamp`。接收端按 `X-XXT-Delivery` 去重，校验时间戳偏差在 300 秒内。

```bash
xxt --config /etc/xxt/xxt.toml notify test
xxt --config /etc/xxt/xxt.toml notify test ops
sqlite3 -readonly /var/lib/xxt/xxt.db \
  "SELECT id, channel, state, attempts, datetime(next_at,'unixepoch'), last_error FROM outbox WHERE state IN ('pending','delivering','dead') ORDER BY id LIMIT 50;"
sqlite3 -readonly /var/lib/xxt/xxt.db \
  "SELECT seq, type, run_id, datetime(created_at,'unixepoch') FROM events ORDER BY seq DESC LIMIT 50;"
```

重新投递 `dead` 行没有 CLI 命令。先备份数据库，再在停服状态下重置该行，启动后 dispatcher 会重新认领：

```bash
sudo systemctl stop xxt
sqlite3 /var/lib/xxt/xxt.db \
  "UPDATE outbox SET state='pending', attempts=0, next_at=strftime('%s','now'), lease_until=NULL, last_error=NULL WHERE id=<outbox id>;"
sudo systemctl start xxt
```

只重置接收端已修复的行；配置 URL 或密钥改动后先 `notify test` 验证。

## 5 临时目录清理

```bash
xxt temp clean --dry-run
xxt temp clean --older-than 3d
xxt temp clean --older-than 12h
```

- `--older-than` 支持 `Nh` / `Nd` / `Nw`，默认 `7d`。
- `temp clean` 清理 `assets/` 与 `staging/` 中 mtime 早于阈值的文件；`agent/` 残留按固定 24 小时 TTL 清理，不受 `--older-than` 影响。
- 保护集：未消费且未过期 challenge 引用的 blob、非终态 run checkpoint 引用的 blob、活跃 `write_intents` 引用的 blob、有效 `study claim`（`lease_until > now`）引用的 blob 与工作区。
- HTTP 带 profile 的调用只清理该 profile 的 scope，其他 profile 与 `_login` 整体受保护。
- `xxt serve` 每 3600 秒执行一次 GC，同时清理过期 `events`（7 天或每 profile 10000 行；仍有 pending/delivering outbox 的事件保留）。
- `temp clean` 只清临时目录，不删数据库里的 runs / events / outbox。

## 6 密钥与凭据

```bash
xxt --config /etc/xxt/xxt.toml key list
xxt --config /etc/xxt/xxt.toml key create --label ci --scope read --profile <id 或名称>
xxt --config /etc/xxt/xxt.toml key revoke <key id>
```

- 明文 key 只在 `key create` 输出一次；库里只存 SHA-256 与前缀。`key revoke` 幂等，保留首次 `revoked_at`；吊销立即生效。
- 轮换：新建 key → 更新调用方 → 确认 `last_used_at` 已切到新 key → 吊销旧 key。
- scope 精确匹配：`read` 覆盖查询、状态、事件、物化、`study pending/files` 与 `checkin.list`；`act` 覆盖写操作、`study claim/answer/pause`、`run resume`、`captcha answer`、`checkin.answer`、`checkin.location`、`temp clean` 与 blob 上传；`admin` 用于 `/metrics`。需要两者时写 `read,act`。
- Webhook secret 轮换：更新 `secret_file` / `secret_env` 与接收端后重启 `xxt serve`，再 `notify test`。
- Solver 密钥同样只配 `secret_file`（`0600`）或 `secret_env`；HTTP Solver 非回环必须 HTTPS，配置密钥时发 `Authorization: Bearer <secret>`。
- 转写密钥：`[agent.transcribe]`（`provider = "http"`）的 `api_key_env` 与 `api_key_file` 至多配置一个，也可都不配置（此时不发 `Authorization`）；`api_key_file` 权限 `0600`；密钥只用于 `POST /audio/transcriptions` 的 `Authorization: Bearer`，不进入 Agent 工作区、日志或错误输出。
- 主密钥不提供在线轮换命令。更换 `master.key` 会使已存 cookie 与登录 challenge 上下文全部失效，需要重新登录；不要把它与数据库放在同一份备份里。
- 本地登录 cookie 导入兜底：`xxt login --cookie-file <PATH> [--profile ...] [--phone ...] [--replace]` 或 `--cookie-file -` 从 stdin 读；只接受本机 Netscape `cookies.txt`，不经过 `--server`，详见 §8.7。

## 7 升级与回滚

1. 停服前备份 `xxt.db` 与 `master.key`。
2. `systemctl stop xxt`；安装新二进制到 `/usr/local/bin/xxt`。
3. `systemctl start xxt`；检查 `doctor`、`/readyz` 与 `journalctl -u xxt`。
4. schema 版本由 `PRAGMA user_version` 控制。v1→v2 自动迁移新增 `checkin_locations`；旧二进制打开更新版本库会报 `SchemaTooNew`；回滚需同时恢复升级前的数据库快照。

```bash
sudo systemctl stop xxt
sudo install -m 0755 <旧版 xxt> /usr/local/bin/xxt
sudo install -m 0600 -o xxt -g xxt <升级前备份 xxt.db> /var/lib/xxt/xxt.db
sudo rm -f /var/lib/xxt/xxt.db-wal /var/lib/xxt/xxt.db-shm
sudo systemctl start xxt
```

## 8 运行示例与边界

### 8.1 serve 运行边界

```bash
XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml serve
```

- `serve` 单实例（`serve.lock`），默认监听 `127.0.0.1:7777`；非回环监听必须显式 `--allow-insecure`，且进程不内置 TLS，由本机反代终止 TLS。生产只暴露 443 反代，不直接暴露 7777。
- 管理命令 `serve`、`key create/list/revoke`、`notify test`、`agent run`、`mcp` 不在 manifest；HTTP `/v1/commands/{id}` 不提供这些命令。`/v1/manifest` 按 key scope 过滤。
- 请求体上限 1 MiB，读取总超时 15 s，blob 上传 300 s，最多 64 并发连接（超出 503），每 key 默认 120 req/min；停机排空连接 2 s，整体停机等待上限 8 s。
- `POST /v1/commands/{id}` 在读请求体前用短生命周期只读连接完成 profile 解析与校验；profile 错误立即返回，后台排空请求体；读完请求体后才打开可写连接。
- 启动自检失败或后台角色异常退出时 `/readyz` 返回 503 并触发优雅停机；日志写 stderr，请求 body 不写日志。
- 内嵌 Agent 仅在 `[agent] enabled = true` 时启动；`listening_auto = true` 且 `provider = "none"`、`audio_mode = "native"` 或 driver 不可用时，serve 在建监听前预检失败。
- Docker 镜像基于 `rust:1.89-bookworm`，使用 `deploy/Dockerfile.dockerignore` 裁剪构建上下文；已实机验证构建、非 root 运行、`/data` 持久化、health / metrics 与优雅停机。Linux systemd 单元未实机验证；Windows 真实信号停机未自动化。

### 8.2 签到

```bash
xxt --config /etc/xxt/xxt.toml checkin list <course_id> <class_id> --profile <profile>
xxt --config /etc/xxt/xxt.toml checkin location --profile <profile>
xxt --config /etc/xxt/xxt.toml checkin location --latitude <lat> --longitude <lon> --address '<地址>' --profile <profile>
xxt --config /etc/xxt/xxt.toml checkin answer <course_id> <class_id> <active_id> --profile <profile>
```

- `checkin list` 只读实时拉取 `activelist`，不缓存；仅返回签到类且 `status=1` 的活动。
- `checkin answer` 只允许 `otherId=0` 且签到信息严格确认 `ifphoto=0`（相关开关为 0）的直接点击，或 `otherId=4` 使用当前 profile 已保存位置；`otherId` 2 / 3 / 5 / 未知、`ifphoto=1` 或无法确认、人脸 / 拍照 / 二维码 / 手势 / 密码返回 `PhoneOnly`，未保存位置返回 `LocationRequired`。
- 写请求单发不重放，超时或 5xx 为 `WriteUnknown`；不写 `events` / `outbox`。位置只存 `checkin_locations`，不回显、不进日志或事件，随 profile 级联删除。
- 手机端仅做手机专属签到、位置选择与上传、向服务器派发刷课任务 / 查看状态 / 处理人工与验证码；手机不在本地执行刷课。

### 8.3 音频转写

默认 `[agent] audio_mode = "transcribe"`、`[agent.transcribe].provider = "none"`：非音频题照常处理，带音频题自动任务不调用 driver、释放 claim、不写答案；人工 `study answer` 仍可提交。`audio_mode = "native"` 当前对所有驱动在配置 / 启动预检拒绝（Pi 1.10.0 只有 text / image）。

配置见 [deploy/xxt.toml.example](../deploy/xxt.toml.example)：

- `http`：OpenAI 兼容 `POST /audio/transcriptions`（multipart，`response_format=text`），必填 `url` / `model`，可选 `language` / `timeout_ms`（默认 60000，1–300000）/ `max_output_bytes`（默认 1048576，1–8388608），`api_key_env` 与 `api_key_file` 至多一个（也可都不配置，此时不发 Authorization）；非回环必须 HTTPS，不跟重定向，失败 / 超时 / 超限 / 空输出失败。
- `command`：无 shell argv，必须包含 `{audio}`，可选 `{workspace}`；stdout 为转写文本。
- `[study] listening_auto = true` 时自动认领带音频题；`provider = "none"` 时 `xxt agent run` 启动预检失败，内嵌 Agent 启用时 `xxt serve` 启动预检失败。
- 转写文本只写当前 attempt 工作区 `transcripts/<sha256>.txt`（`0600`，随工作区清理），不进 CAS、DB、事件或 `agent-pass`；密钥不写工作区、日志或错误。
- 多题整批转写最多 3 路并发，按音频 `sha256` 去重；整批受绝对 deadline 约束；`command` 超时 / 取消时杀整个进程树。

### 8.4 MCP stdio

```bash
XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml --profile <profile> mcp
xxt --server https://xxt.example.invalid --key-file ~/.config/xxt/api.key --profile <profile> mcp
```

- 本机模式复用同一数据目录 / dispatcher；`--server` 复用 `RemoteClient`；`--key-file` 只与 `--server` 搭配。
- stdin / stdout 每行一条 JSON-RPC 2.0，单行上限 8 MiB；stdout 只写协议响应，诊断与错误写 stderr；不是 HTTP 路由。
- 工具来自 manifest（`xxt_<命令 id 中 . 换 _>`，共 30 个），管理命令不暴露；协议版本 2025-11-25 / 2025-06-18 / 2025-03-26 / 2024-11-05。
- 在途 `tools/call` 上限 16，待调度顶层调用上限 256（超出返回 `-32603`「服务繁忙：待处理的 tools/call 已达上限」）；stdin EOF 后宽限 200 ms 再取消剩余任务；未知工具返回 `-32602`；命令错误以 `isError: true` + `xxt.error/v1` JSON 文本返回，不回显密码、手机号等敏感参数。
- 不要把 `xxt mcp` 直接暴露到网络；远程访问走 HTTPS `xxt serve` + `--server`。

### 8.5 视频快进与恢复

`[study.video]` 默认配置（见 [deploy/xxt.toml.example](../deploy/xxt.toml.example)）：`mode = "fast"`、`speed_min = 1.6`、`speed_max = 2.0`、`hop_min_secs = 30`、`hop_max_secs = 90`、`jitter_ms = 2000`、`auto_solve = true`、`instant_probe = false`。取值范围：速度 `1.0..=64.0`、hop `1..=90`、jitter `0..=3000`，且 `speed_min <= speed_max`。

- `mode = "instant"` 且 `instant_probe = true` 才做一次瞬时探测；探测标记在发送前持久化，探测失败回退 `fast`；`instant_probe = false` 直接走 `fast`。
- 媒体上报遇 `403` / `status=9010` 走严格恢复：最多 `MAX_TASK_RECOVERIES = 2` 次；记录被拒观察摘要（`dtoken|duration|status|本地 playing`）并暂停在 `captcha`（需处理 challenge）。`auto_solve = true` 且 solver 链可自动解题时自动解；解完重新读取 `media_status` 拿新 `dtoken` 并比较摘要，摘要变化才继续且不重放旧上报，摘要未变则恢复计数加一、`RateLimited` 等待 60 s。
- 媒体上报 `401` / 登录失效归属 `Auth`；`429` / 5xx 暂停 `RateLimited` 60 s；其他非 200 归 `Transport`；200 但响应形状不符走 `ParseDrift`；只有严格确认 `isPassed` 才记为通过。
- 真实验证：2901 s 视频用旧默认 `instant` + 8–16x 共 30 次上报，约 390 秒 worker 时间达到 `playing_secs = 2901/2901` 后平台仍未 `isPassed`，最终 `Conflict`；91 s 视频 `standard` 1x 四次上报通过；默认 `fast` 1.6–2.0x + 30–90 s hop 已在 99 秒、339 秒、552 秒视频验证通过（详见 [implementation-status.md](design/implementation-status.md)）；403/9010 恢复链仍仅离线验证。参考实现 2x 稳定、3/4x 会被播放器重置。

### 8.6 `--detach` 与后台 worker

```bash
xxt --config /etc/xxt/xxt.toml study start <course> --detach --profile <profile>
xxt --config /etc/xxt/xxt.toml run status <run> --profile <profile>
xxt --config /etc/xxt/xxt.toml study pause <run> --reason manual --profile <profile>
```

- 本机 CLI 与本地 MCP 共用入口：`study.start` / `course.download` / `homework.files` 且 `detach=true` 成功返回非终态 `xxt.job-status/v1` 后，仅 `state=running` 或 `waiting(captcha|rate|window)` 才以同 bin 拉起隐藏 `__worker <run-id>`；`waiting(answer|manual|auth)` 与终态不拉起。
- 显式 `--data-dir` / `--config` 作为全局参数传给子进程，位于 `__worker` 前；子进程 stdin / stdout / stderr 为 null，父进程后台线程回收；spawn 失败返回 `Internal`，非法 run id 拒绝。
- 需要人工时按 `run status` 输出执行 `captcha answer` / `study answer`，由 `run resume` 或下一次 worker 推进。`study pause` 的 run 是位置参数，不接受 `--run`。
- 真实账号 `study start --detach` 已验证自动拉起、11 个 document 任务点 0/20→11/20、暂停后 worker ≤5 秒退出无遗留进程；手动暂停后前台 `run resume` 可能以 `Conflict(lease_heartbeat: lost)` 退出，最终 run `waiting(manual)`、租约清空。

### 8.7 登录 cookie 导入

```bash
xxt --config /etc/xxt/xxt.toml login --cookie-file ~/cookies.txt --phone <手机号>
xxt --config /etc/xxt/xxt.toml login --cookie-file - --profile <id 或名称> --replace < ~/cookies.txt
```

- 仅本机执行；`--server` 直接拒绝，不新增 Agent 命令。只接受 Netscape `cookies.txt`：去 BOM、识别 `#HttpOnly_` 前缀、按学习通域过滤、丢弃已过期 cookie。
- 文件上限 1 MiB / 4096 数据行；拒绝目录与符号链接，校验 7 个制表符字段与控制字符；`-` 从 stdin 读。`--profile` 与 `--phone` 至少一个，同时给时必须指向同一 profile。
- 导入前经 `i.chaoxing.com/base` 探测并核对 uid，成功后写入现有加密 cookie 存储；已有非空 cookie 需 `--replace`。cookie 轮换写回使用 CAS，不覆盖并发导入。真实浏览器导出格式与真实账号导入未实测。

### 8.8 作业附件上传（D60）与远程附件 blob 契约

- `TextAnswer.artifacts` 在文本作答（raw `4/5/6/7/8/18` 等）与组合题文本子题可用；空 `artifacts` 与省略字段 digest 等价。
- 提交前重新获取作答页确认 `uploadEnc` 与题集未变；上传 `POST /upload-ans/ueditorupload/attachment`，携带 `uploadtype`、`source=1`、`enc2`、`t`、`uid` 五个 query 与 multipart `upfile` / `name` / `type` / `lastModifiedDate`，上限 200 MiB，带 Referer，单次不重试。
- 上传成功后才持久化 intent；`--dry-run` 对平台只调用 `/work/validate`，不上传不提交（远程 CLI 仍校验附件并改写为 `blob:<sha>`，但不上传 blob 字节）。3xx 登录返回确定未写；`Accepted` 仅在回读确认后转 `Submitted`，否则为 `Unknown`。
- quiz 每次上传成功写 checkpoint，重试复用 `objectid`；上传失败返回 `waiting(answer)` 且不判通过。真实附件上传与嵌入 HTML 接受未验证。
- answer-set 的 `artifacts[].path` 只接受 `blob:<64hex>` 或本地绝对路径。本地绝对路径仅 `Local` 调用可用；`Http` / `Agent` 来源拒绝文件系统路径，只接受 `blob:<sha256>`。blob 后须 64 位十六进制（大小写不敏感规范为小写）；附件仍校验非空、≤200 MiB、sha256、blob 必填 `filename`、MIME / 扩展名。
- blob 只从当前 profile CAS 读取：缺失返回 `InputMissing`（422），损坏或摘要不符返回 `ValidationFailed`（422）；错误不回显服务器路径。
- 远程 CLI 对 `homework.submit` / `study.answer` / `study.start` 的 answer-set 在发送前校验、重读比对并把 path 改写为 `blob:<sha>`；`homework.submit --yes`、`study.answer`、`study.start` 再 `PUT /v1/blobs/{sha256}`（`act` scope、300 s、200 MiB，流式落临时文件后入当前 profile CAS）上传。`homework.submit --dry-run` 只改写声明、不上传 blob 字节，服务端预览按声明元数据校验并返回未核对字节的 warning。已是 `blob:` 的 path 只规范化不重传。Agent 提交作答经 port `put_blob` 上传后改写。

### 8.9 纯读挑战与自动 Solver

- 8 条纯读命令（`course.list/show/materials`、`homework.list/show/questions/result`、`checkin.list`）遇 antispider `Captcha` 时创建 profile 级无 run challenge（scope `read.antispider:<command_id>`，TTL 300 秒，不写 `challenge.pending` 事件），返回 `xxt.challenge/v1`，解后重跑原读命令。
- 默认 Solver 链 `["agent"]` 仍人工交码；仅当首个策略为 `http` / `command` 时自动 claim→solve→verify→consume 并最多重放原读一次，失败回退 challenge。真实读 solver 未实测。

### 8.10 物化 antispider 与开放 challenge

- `course download` / `homework files` 遇 418 或 antispider：同步调用直接返回 `Captcha`；`--detach` 的 durable materialize run 在取图入 CAS 后，以 scope `materialize.antispider:<run_id>`（TTL 300 秒）新建或复用绑定该 run 的 `image` challenge，并在同一事务落 `challenge.pending` 与 `waiting(captcha)`（context 加密存入 `captchas.context_enc`）。同一 run 已有开放 challenge 时只复用、不再取图。
- 取图失败：401 / 登录页 → `waiting(auth)`；风控 / 限流 → `waiting(rate)`（带 `not_before`）；其他错误 fail-closed，run 失败并清租约；不会留下空 challenge 或无 challenge 的 `waiting(captcha)`。
- supervisor（200 ms 轮询）跳过仍有开放 challenge（`pending` / `solving` 且未过期）的 `waiting` 与 stale-running run；challenge 被消费、失败或过期后，轮询重新入候选推进。
- 开放 challenge 未解除时 `run resume` 返回 409 `Conflict`（`next` 指向 `captcha pending --run <id>`）；supervisor 不因这种 409 立即自唤醒，退回 200 ms 轮询。
- quiz 的 antispider 采用同一模型，scope 为 `study.antispider:<run_id>:<task_point_key>`，TTL 300 秒。

### 8.11 资产下载错误分级与作业列表

- 资产下载分级：401 / 登录跳转 / 登录页 → `Auth`（run 转 `waiting(auth)`，保留 checkpoint、清租约）；429 → `RateLimited`（`details.status` / `retry_after_s`，`next` 为 retry；当前 `retry_after_s` 固定 60 s 兜底，不读取上游 `Retry-After` 头）；5xx 只读 GET 首次 + 最多 2 次退避重试（500 ms / 1 s），耗尽后 `RateLimited`（同样 60 s 兜底）→ `waiting(rate)`；418 / antispider → `Captcha`（materialize run 绑定 challenge 转 `waiting(captcha)`）；404 / 410 仍按单项失败写入 manifest（`status=failed`），run 完成不暂停。CDN 403 带 Referer 重试一次，202 等待 1500 ms 重试一次，重定向上限 6 跳。
- 物化 run 的 `waiting(rate)` 按 `not_before` 至少等到 now+1 s；`waiting(auth)` 重新登录后 `run resume`。
- `homework list`：先按 `pending || include_finished` 过滤（空状态算 pending，已完成 / 已提交 / 待批阅 / 已批阅 / 已批改算完成），再按列表页 `item.index` 稳定排序，然后按 `limit` / `cursor` 分页（默认与上限 50，游标 `v1:` + base64url(offset)）；只对当前页 `pending` 项请求详情补 `deadline`，页内重复 URL 只查一次（失败结果也缓存为 `None`）；不再跨页按 deadline 全局排序，输出字段与游标保持不变，`brief` 隐藏 `class_id` / `course_id` / `work_id`，`full` 才带。

## 9 安全清单

- 配置与密钥：`xxt.toml` 不含明文密钥；`secret_file` 与 `master.key` 权限 `0600` 且属主为服务用户；systemd drop-in 里的环境变量文件 `0640`。
- 网络：serve 监听 `127.0.0.1:7777`；公网只开 443 给反代；反代屏蔽 `/metrics` 或 `--metrics off`；不把 7777 直接暴露公网；TLS 由反代终止，客户端只用 `https://`。
- API key：按用途分开建 key，最小 scope，尽量绑定 profile；不把 key 写进命令行历史、日志或镜像；离任或泄露立即 `key revoke`。
- 备份：`xxt.db` 与 `master.key` 分开保管并加密；备份文件权限 `0600`。
- 账号：密码只经 TTY 或 stdin 进入，不落盘；日志与错误不含密码、cookie、答案、验证码答案与 key；`login --cookie-file` 仅本机执行，`cookies.txt` 与导出的 cookie 文件按敏感凭据保管。
- 临时目录：`/tmp/xxt` 目录 `0700`、文件 `0600`；同机共享时只给同一用户读写；不要用共享卷跨机挂载。
- 签到位置与转写：`checkin_locations` 坐标与地址按 profile 隔离、随 profile 级联删除，不写入日志或事件；转写文本只写入当前 attempt 工作区 `transcripts/<sha256>.txt`（`0600`），随工作区清理，不进入 CAS、数据库、事件或 CLI 输出。
- MCP：`xxt mcp` 只经本机 stdio 或 HTTPS `--server` 使用；远程 key 文件权限 `0600`；stdout 只写协议响应，诊断不输出敏感参数；管理命令不在 manifest，不暴露为工具。
- 批阅结果与挑战：`homework.result` 只读不写库，结果可能含正确答案，按敏感数据对待；通用 antispider challenge context 加密存储，验证码答案只在内存经过，不写库或日志。
- 升级：保留上一版二进制与升级前数据库备份。

## 10 故障排查

| 错误码 | 退出码 | HTTP | 常见原因与处理 |
|---|---|---|---|
| `Usage` / `InvalidArgs` | 2 | 400 | 参数或 JSON 不符合 schema；对照 `xxt schema <id>` |
| `UnknownCommand` | 2 | 404 | 命令 id 写错或不在 manifest |
| `ProfileRequired` | 2 | 400 | 未绑定 key 调用需要 profile 的命令；加 `--profile` / `X-XXT-Profile` |
| `ConfigInvalid` | 2 | 400 | 配置文件缺失、未知字段或越界；按字段路径修正 |
| `Auth` | 3 | 401 | 未登录、cookie 失效或 API key 无效/吊销 |
| `Forbidden` | 3 | 403 | key 缺 scope、profile 绑定不一致或 admin 命令走 HTTP |
| `Conflict` / `ClaimExpired` / `ClaimHeld` / `RunBusy` | 6 | 409 | 状态冲突、租约被占或 claim 过期；`run status` 后按 `next` 操作 |
| `EventsTruncated` | 6 | 409 | 事件游标早于 7 天或 10000 行窗口；用 `details.latest_cursor` 重等 |
| `ValidationFailed` / `Unsupported` / `InputMissing` | 2 | 422 | 答案校验失败、题型不受支持、引用的 blob 不在 CAS |
| `PhoneOnly` / `LocationRequired` | 2 | 422 | 签到类型仅手机端可完成，或当前 profile 未保存位置；改用手机端签到或先 `checkin location` |
| `RateLimited` / `RiskControl` | 10 | 429 | 令牌桶或平台风控；等待 `Retry-After` / `next.after_s` |
| `WaitingExternalAnswer` | 9 | 409 | quiz 等待答案；`study pending` 取题，`study answer` 提交 |
| `Captcha` | 8 | 409 | 平台挑战；`captcha pending` 取 challenge，`captcha answer` 提交 |
| `ParseDrift` | 4 | 502 | 平台响应形状变化；保留现场，不重试写请求 |
| `WriteUnknown` | 5 | 502 | 写结果不确定；不自动重放，用 `run resume` 只读回查 |
| `Transport` / `Internal` | 1 | 502/500 | 网络、5xx、超时或内部错误；看日志后重试 |
| `Interrupted` | 130 | 503 | 收到 SIGINT 或优雅停机中断 |

具体场景：

- **登录二次校验**：短信 / 图形校验的登录 challenge 尚未取证，`captcha.answer` 返回 `Unsupported`；首登请在同一网络环境完成或等待协议补全。
- **`login --cookie-file` 被拒绝**：仅本机可用，`--server` 会拒绝；只接受 Netscape `cookies.txt`（拒绝目录 / 符号链接 / 非文件，文件 ≤1 MiB / 4096 数据行）；检查 `--profile` / `--phone` 目标与探测到的 uid，已有会话覆盖需 `--replace`；真实浏览器导出格式未实测。
- **`study pending` 的 `blocked_reason`**：`unsupported` 含未取证题型；`listening_auto_disabled` 含音频且 `[study] listening_auto=false`；`exhausted` 自动认领次数耗尽。后两者仍可人工 `study answer`。
- **`document` / `reading` 完成上报报 `ParseDrift`**：平台响应没有 `status` / `success` / `isPassed` 为真或 `code` 成功码（包括只返回 `msg`），xxt 不猜测完成；保留现场，在平台核对任务点状态。
- **签到返回 `PhoneOnly` / `LocationRequired` / `WriteUnknown`**：手机专属类型只允许手机端完成，xxt 不提交；`LocationRequired` 先执行 `checkin location` 保存位置；写请求超时或 5xx 单发不重放，先 `checkin list` 核对活动是否仍在再决定是否人工提交。
- **Agent 提示 `TranscriptionUnavailable` / `TranscriptionFailed`**：前者因音频题需要转写但 `provider = "none"`，配置外部转写或关闭 `listening_auto` 改人工 `study answer`；后者检查服务、`timeout_ms`、`max_output_bytes` 与密钥。`audio_mode = "native"` 被拒绝时保留默认 `transcribe`。
- **`agent` 启动预检失败且 `listening_auto = true`**：`provider = "none"` 时不能自动认领带音频题；配置可用转写或关闭 `listening_auto`。**找不到 driver**：`pi` / `codex` 不在 `PATH`，或改配 `--driver-path` / `[agent.command].argv`。**`agent.pass_env` 校验失败**：禁止透传 `XXT_*`、`CHAOXING_*`；只列模型凭据变量名。
- **同机 CLI 与 serve 看不到同一临时资产**：确认两者使用同一用户、同一系统临时目录，且 serve 未开 `PrivateTmp`。
- **`xxt notify test` 退出码 1**：输出对象里 `delivered=false`，看 `status` 与 `error`；检查 URL、secret 与接收端。
- **通用 antispider / 9010 挑战**：study 写路径遇 9010 时创建绑定 run 的 platform challenge（scope `study.antispider:<run_id>:<task_point_key>`，TTL 300 s）；`captcha pending` 取图，`captcha answer` 交码。302 跳登录归 `Auth` 且不计 attempts，跳 antispider 归 `Captcha`；202 错答使 `attempts+1`，未达上限回 `pending`，达上限 `failed`。现网交互未实测。
- **`homework result` 返回 `Conflict`**：作业未提交，或待批阅 / 旧版只读查看页不提供评分标记；先用 `homework show` 查看状态。
- **`xxt mcp` 返回 JSON-RPC 错误**：未知工具为 `-32602`；待调度 `tools/call` 超过 256 返回 `-32603`「服务繁忙：待处理的 tools/call 已达上限」，在途上限 16；stdout 只输出协议响应，诊断看 stderr。
- **`xxt serve` 内嵌 Agent 启动预检失败**：`[agent] enabled = true` 且 `listening_auto = true` 但转写 `provider = "none"`、`audio_mode = "native"` 或 driver 不可用；修正配置或关闭 `listening_auto` / `enabled`。
- **视频任务点长时间 `Conflict` / 未通过**：先看该视频任务点是否 `isPassed`；旧默认 `instant` + 8–16x 在真实长视频（2901 s）反复上报 30 次仍不通过。当前默认 `fast` 1.6–2.0x + 30–90 s hop 已在 99 / 339 / 552 秒视频通过，勿反复用 `instant` 重试。
- **`--detach` 没启动后台 worker 或返回 `Internal`**：只有 `study.start` / `course.download` / `homework.files` 成功返回 `state=running` 或 `waiting(captcha|rate|window)` 才会拉起 `__worker`；`waiting(answer|manual|auth)`、终态、非法 run id 不拉起；spawn 失败直接报 `Internal`。先 `run status <run>` 核对状态与等待原因。
- **视频上报遇 `403` / `9010`**：保持 `auto_solve = true` 并在 `captcha pending` 查看 challenge；恢复最多 2 次，摘要不变会 `RateLimited` 60 s，不会重放旧上报；无法自动解时人工 `captcha answer` 后继续。
- **纯读命令返回 challenge 而不是数据**：默认 Solver 链 `["agent"]` 时 8 条纯读命令的读 challenge 需人工 `captcha answer` 后重跑原读命令；仅首个策略为 `http` / `command` 时自动求解并最多重放一次。
- **附件上传失败或提交状态为 `Unknown` / `waiting(answer)`**：检查作答页 `uploadEnc` 是否已重新获取（不得跨页面复用）、附件 ≤200 MiB 与 multipart 四字段；上传单次不重试。作业 `Accepted` 需回读确认才转 `Submitted`；quiz 上传失败会保留已有上传并等待 `study answer`。
- **远程提交报 `InputMissing` / `ValidationFailed`**：HTTP / Agent 来源只接受 `blob:<64hex>`，本地绝对路径仅 `Local` 调用可用；确认远程 CLI 已把本地附件 PUT 到当前 profile CAS 且 sha256 匹配，blob 不跨 profile；错误不回显服务器路径。
- **物化停 `waiting(captcha)` 或 `run resume` 返回 409**：物化 run 绑定了 `materialize.antispider:<run_id>` 的 image challenge；按 `captcha pending --run <run-id>` 取图并 `captcha answer`，消费 / 失败 / 过期后由 supervisor 轮询恢复或 `run resume`。
- **物化 `waiting(rate)` 或资产下载返回 429 / 5xx**：先看 `run status` 的 `not_before` 与 `next.retry_after_s`；429 不重试，5xx 只读 GET 最多重试 2 次后转 Rate；当前固定 60 s 兜底，不解析上游 `Retry-After` 头。
- **`homework list` 条目数 / 顺序与预期不同**：先按 `pending`（或 `--include-finished`）过滤并按 `item.index` 稳定排序，只对当前页 pending 项补 `deadline`；用 `--limit` / `--cursor` 翻页，不再按 deadline 全局排序。
- **`study` 章节任务点显示 `Unknown` 或没有跳过**：只有明确 `Completed` 且无未完成子任务点的章节才跳过；`catalog_points_yi` 冲突或未开放按 fail-closed 不跳过，避免漏做。

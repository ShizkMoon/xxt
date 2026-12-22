# xxt 部署指南

面向 Linux 单节点自托管。`xxt serve` 一个进程同时承担 HTTP API、worker supervisor、outbox 派发与 GC；存储是单个 SQLite 文件（WAL）加 `master.key`。TLS 由本机 Caddy / Nginx 终止，xxt 只监听回环 `127.0.0.1:7777`。

产品边界：手机端只做手机专属签到（人脸、扫码、手势、密码等）、位置选择与上传，以及向服务器派发刷课任务 / 查看状态 / 处理人工与验证码；手机不在本地执行刷课。刷课 worker 只运行在电脑或服务器。

## 1 构建与安装

前置：Rust 1.89+（`Cargo.toml` 声明 1.88，但 `Cargo.lock` 中的 `rusqlite` 0.43 要求 rustc 1.89+）、C 编译器（`rusqlite` 的 bundled SQLite 与 `rustls` 的 ring 需要 cc）与 `pkg-config`。仓库的 `rust-toolchain.toml` 固定的是 Windows 开发宿主工具链；Linux 主机用 rustup 时加 `RUSTUP_TOOLCHAIN=stable` 覆盖，或直接用 `deploy/Dockerfile` 构建。

```bash
RUSTUP_TOOLCHAIN=stable cargo build --release --locked --bin xxt
sudo install -m 0755 target/release/xxt /usr/local/bin/xxt
xxt --version
```

在 Windows 开发宿主上直接执行 `cargo build --release --locked --bin xxt`（由 `rust-toolchain.toml` 选择工具链）。

创建服务用户与目录：

```bash
sudo useradd --system --home-dir /var/lib/xxt --shell /usr/sbin/nologin xxt
sudo install -d -m 0750 -o root -g xxt /etc/xxt
sudo install -d -m 0700 -o xxt -g xxt /var/lib/xxt
```

`/var/lib/xxt` 放持久状态：`xxt.db`、`master.key`、`config.toml`（可选）、`serve.lock`。临时文件固定写到系统临时目录的 `xxt/`（通常 `/tmp/xxt`），不进数据目录、不跨机共享。

## 2 配置与密钥

```bash
sudo install -m 0640 -o root -g xxt deploy/xxt.toml.example /etc/xxt/xxt.toml
sudo editor /etc/xxt/xxt.toml
```

按需修改 `[server].listen`、`[notify.webhooks.<name>]` 的 URL 与事件订阅。未知字段与越界值会被拒绝（`ConfigInvalid`）。

密钥只写引用，二选一：

| 方式 | 配置 | 准备 |
|---|---|---|
| 环境变量 | `secret_env = "XXT_WEBHOOK_OPS_SECRET"` | systemd drop-in 或 Docker `-e` 注入 |
| 文件 | `secret_file = "/etc/xxt/webhook-ops.secret"` | 属主 `xxt`，权限必须是 `0600` |

```bash
printf '%s\n' '<webhook secret>' | sudo tee /etc/xxt/webhook-ops.secret >/dev/null
sudo chown xxt:xxt /etc/xxt/webhook-ops.secret
sudo chmod 0600 /etc/xxt/webhook-ops.secret
```

`secret_file` 权限不是 `0600` 时读取直接报错；文件按原始字节参与 HMAC 签名，保留末尾换行。`secret_file` 与 `secret_env` 不能同时配置。

环境变量方式用 systemd drop-in：

```bash
sudo install -d -m 0755 /etc/systemd/system/xxt.service.d
sudo tee /etc/systemd/system/xxt.service.d/env.conf >/dev/null <<'EOF'
[Service]
Environment=XXT_WEBHOOK_OPS_SECRET=<webhook secret>
EOF
sudo chmod 0640 /etc/systemd/system/xxt.service.d/env.conf
```

### 听力转写（可选）

默认 `[agent] audio_mode = "transcribe"`、`[agent.transcribe].provider = "none"`。此时非音频题照常处理，带音频题 fail-closed：自动任务不调用 driver，释放 claim，不写答案；人工 `study answer` 仍可提交。`audio_mode = "native"` 当前对所有驱动都拒绝。

需要自动处理音频题时配置外部转写：

- `provider = "http"`：OpenAI 兼容 `POST /audio/transcriptions` multipart，字段 `url`、`model`，可选 `language`、`timeout_ms`（默认 60000）、`max_output_bytes`（默认 1048576），以及 `api_key_env` 或 `api_key_file`（至多配置一个，也可都不配置，此时不发 Authorization）。非回环地址必须是 HTTPS；不跟随重定向。
- `provider = "command"`：无 shell 的 `argv`，必须包含 `{audio}`，可选 `{workspace}`；stdout 作为转写文本。

```toml
[study]
listening_auto = true

[agent.transcribe]
provider = "http"
url = "https://asr.example.invalid/v1/audio/transcriptions"
model = "whisper-1"
api_key_env = "XXT_TRANSCRIBE_API_KEY"
```

转写密钥只写环境变量名或 `0600` 文件路径，不写入配置正文、Agent 工作区、日志或错误信息。转写文本仅写入当前 attempt 工作区的 `transcripts/<sha256>.txt`（`0600`），随工作区清理，不进入 CAS、数据库、事件或 pass 输出。`[study] listening_auto = true` 且 `provider = "none"` 时，独立 `xxt agent run` 启动预检失败；内嵌 Agent 启用时 `xxt serve` 启动预检失败。整批转写最多 3 路并发，按音频 `sha256` 去重并受绝对 deadline 约束；`command` 超时或取消会杀整个进程树。

### 视频快进（可选）

默认 `[study.video]`：`mode = "fast"`、`speed_min = 1.6`、`speed_max = 2.0`、`hop_min_secs = 30`、`hop_max_secs = 90`、`jitter_ms = 2000`、`auto_solve = true`、`instant_probe = false`。速度范围 `1.0..=64.0`，hop 范围 `1..=90`，jitter 范围 `0..=3000`，且 `speed_min <= speed_max`。示例见 [xxt.toml.example](xxt.toml.example)。

- 只有显式 `mode = "instant"` 且 `instant_probe = true` 才做一次瞬时探测，失败回退 `fast`；`instant_probe = false` 直接走 `fast`。
- 媒体上报遇 `403` / `9010` 最多严格恢复 2 次：记录被拒摘要并暂停处理 challenge，解完重新读取 `media_status` 拿新 `dtoken`，摘要变化才继续且不重放旧上报；摘要未变则等待 60 s。
- 真实证据：2901 s 视频用旧默认 `instant` + 8–16x 上报 30 次仍未 `isPassed`，最终 `Conflict`；91 s 视频 `standard` 1x 四次上报通过；默认 `fast` 1.6–2.0x + 30–90 s hop 已在真实账号 99 / 339 / 552 秒视频验证通过（详见 [docs/design/implementation-status.md](../docs/design/implementation-status.md)）。

启动前自检（创建数据库、临时目录探测与主密钥自检）：

```bash
sudo -u xxt env XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml doctor
```

## 3 登录与 API key

首次登录必须在服务器本机执行。密码从 TTY 隐藏读入，不落库、不进日志；只保存加密后的 cookie。

```bash
sudo -u xxt env XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml login --phone <占位手机号>
```

登录成功会创建 profile。后续用 `xxt account status` 查看 profile id 与名称。profile 选择器 `--profile` 在本机接受数字 id、`profiles.name` 或手机号；HTTP 头 `X-XXT-Profile` 只接受数字 id 或名称。

登录 cookie 导入兜底仅在服务器本机执行：

```bash
sudo -u xxt env XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml login --cookie-file - --phone <占位手机号> < ~/cookies.txt
sudo -u xxt env XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml login --cookie-file ~/cookies.txt --profile <profile id 或名称> --replace
```

- 只接受 Netscape `cookies.txt`（去 BOM、`#HttpOnly_`、域过滤、过期过滤，上限 1 MiB / 4096 数据行，拒绝目录与符号链接）；`-` 从 stdin 读。
- `--profile` 与 `--phone` 至少给一个，同时给时必须指向同一 profile；导入前探测 `i.chaoxing.com/base` 并核对 uid，成功后复用加密 cookie 存储；已有非空 cookie 需 `--replace`，轮换写回使用 CAS。
- `--server` 直接拒绝，不新增 Agent 命令。真实浏览器导出格式与真实账号导入未实测。

创建 API key（明文只输出一次，库里只存 SHA-256 与 8 位前缀）：

```bash
sudo -u xxt env XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml \
  key create --label agent --scope read,act --profile <profile id 或名称>
```

scope 是精确匹配，不隐含继承：只读客户端给 `read`；需要执行写操作或 `study claim/answer` 给 `read,act`；`admin` 只用于 `/metrics` 等管理判断，admin 命令不会通过 HTTP 开放。绑定 profile 的 key 固定看到该 profile；未绑定的 key 必须在每次请求带 `X-XXT-Profile`。`act` key 不能创建或接管新手机号，新 profile 只在本机 `xxt login` 创建。

```bash
umask 077
printf '%s\n' 'xxt_<prefix>_<secret>' > ~/.config/xxt/api.key
chmod 0600 ~/.config/xxt/api.key
```

管理命令只在本机执行：`xxt ... key list`、`xxt ... key revoke <key id>`。

## 4 systemd 运行

```bash
sudo install -m 0644 deploy/xxt.service /etc/systemd/system/xxt.service
sudo systemctl daemon-reload
sudo systemctl enable --now xxt
systemctl status xxt
journalctl -u xxt -f
```

unit 要点：

- `Environment=XXT_HOME=/var/lib/xxt`，`StateDirectory=xxt`（`0700`），`ExecStart=/usr/local/bin/xxt serve --config /etc/xxt/xxt.toml`。
- `ExecStartPre` 执行 `xxt --config /etc/xxt/xxt.toml doctor`，配置或密钥不可用时启动失败。
- `ProtectSystem=strict`、`ReadWritePaths=/var/lib/xxt /tmp`、不开 `PrivateTmp`：同机 CLI 与 serve 必须共享 `/tmp/xxt` 这棵 TempRoot 树。
- `KillSignal=SIGTERM`、`TimeoutStopSec=20`；停机时停止接新请求、worker 在安全点 checkpoint 并释放租约、outbox 限时排空，最多等待 8 秒。

### serve 运行边界

- `serve.lock` 保证单实例；默认监听 `127.0.0.1:7777`，非回环监听必须显式 `--allow-insecure`，且 xxt 不内置 TLS，必须由反代终止 TLS。
- systemd 路径（本节）未在 Linux 实机验证（未执行 `systemd-analyze verify` 或启动）；Windows 真实信号停机未自动化。Docker 路径已实机验证（见 §5）。
- 管理命令 `serve`、`key`、`notify test`、`agent run`、`mcp` 不在 manifest；HTTP `/v1/commands/{id}` 不提供。命令 body 上限 1 MiB，最多 64 并发连接（超出 503），每 key 默认 120 req/min，停机排空连接 2 s。
- `/readyz` 在后台角色异常或 SQLite 不可用时返回 503；日志只写 stderr，请求 body 不写日志。内嵌 Agent 仅在 `[agent] enabled = true` 时启动并做配置 / driver 预检。

本机检查：

```bash
curl -fsS http://127.0.0.1:7777/healthz
curl -fsS http://127.0.0.1:7777/readyz
curl -fsS http://127.0.0.1:7777/metrics | head
```

## 5 Docker 运行

镜像多阶段构建：`rust:1.89-bookworm` 编译（`rusqlite` 0.43 要求 rustc 1.89+），`debian:bookworm-slim` 运行，仅含 CA 证书与二进制，非 root 用户 `xxt`（uid 10001），`XXT_HOME=/data`，卷 `/data`。已实机验证构建、非 root 运行、`/data` 持久化、health / readyz / metrics 与 `SIGTERM` 优雅停机（systemd 路径未实机验证）。

```bash
docker build -f deploy/Dockerfile -t xxt:local .
docker volume create xxt-data
```

构建上下文是仓库根目录；BuildKit 读取与 Dockerfile 同名的 `deploy/Dockerfile.dockerignore`，排除 `.git`、`target`、`out`、测试/文档、凭据、会话与本地数据。

宿主反代访问容器有两种方式：

1. `--network host`（Linux）：配置保持 `listen = "127.0.0.1:7777"`，无需额外参数。

   ```bash
   docker run -d --name xxt --network host --restart unless-stopped \
     -v xxt-data:/data \
     -v /etc/xxt/xxt.toml:/data/config.toml:ro \
     -e XXT_WEBHOOK_OPS_SECRET='<webhook secret>' \
     xxt:local serve
   ```

2. 桥接网络：配置改为 `listen = "0.0.0.0:7777"`，启动命令追加 `--allow-insecure`，端口只发布到宿主回环，由宿主 TLS 反代访问。

   ```bash
   docker run -d --name xxt --restart unless-stopped \
     -v xxt-data:/data \
     -v /etc/xxt/xxt.toml:/data/config.toml:ro \
     -e XXT_WEBHOOK_OPS_SECRET='<webhook secret>' \
     -p 127.0.0.1:7777:7777 \
     xxt:local serve --allow-insecure
   ```

`--allow-insecure` 只允许非回环明文监听；xxt 自身不终止 TLS，必须保证 7777 只暴露给本机反代。若配置放在 `/data/config.toml` 以外路径，追加 `--config <path>`。`secret_file` 挂载进容器时属主必须是 uid 10001 且权限 `0600`。

桥接模式下请求来源是容器网桥网关而不是回环，`/metrics` 需要带 `admin` scope 的 key：`curl -H "Authorization: Bearer <key>" http://127.0.0.1:7777/metrics`（或在反代层屏蔽 `/metrics`）。

容器内登录与建 key（需要 TTY）：

```bash
docker exec -it xxt xxt login --phone <占位手机号>
docker exec xxt xxt key create --label agent --scope read,act --profile <profile id 或名称>
```

## 6 反向代理与 TLS

Caddy：

```caddyfile
xxt.example.invalid {
    reverse_proxy 127.0.0.1:7777
    @metrics path /metrics
    respond @metrics 403
}
```

Nginx：

```nginx
server {
    listen 443 ssl http2;
    server_name xxt.example.invalid;

    ssl_certificate     /etc/letsencrypt/live/xxt.example.invalid/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/xxt.example.invalid/privkey.pem;

    client_max_body_size 201m;

    location = /metrics {
        return 403;
    }

    location / {
        proxy_pass http://127.0.0.1:7777;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_request_buffering off;
        proxy_buffering off;
        proxy_read_timeout 90s;
    }
}
```

参数依据：

- blob 上传上限 200 MiB，`client_max_body_size` 要 ≥ 201m；命令 JSON 请求体上限 1 MiB。
- `events wait` 与 `GET /v1/events?wait=...&stream=1` 是长轮询 / NDJSON，最长 60 秒；`proxy_read_timeout` 要大于 60 秒，并关闭缓冲。
- `/metrics` 对回环 peer 不要求 key。反代连接来自 `127.0.0.1`，因此必须在反代层屏蔽 `/metrics`，或启动时用 `xxt serve --metrics off`。

防火墙只放行 443；`7777` 绑定回环或只发布到宿主回环：

```bash
sudo ufw default deny incoming
sudo ufw allow 443/tcp
sudo ufw enable
```

## 7 远程调用

```bash
export XXT_API_KEY='xxt_<prefix>_<secret>'
xxt --server https://xxt.example.invalid --profile <profile id 或名称> course list
xxt --server https://xxt.example.invalid --key-file ~/.config/xxt/api.key manifest
```

- `--key-file` 必须与 `--server` 同时使用；也可用环境变量 `XXT_API_KEY`。key 不进命令行参数与日志。
- 非回环 HTTP 需要 `--allow-insecure`；生产只用 HTTPS。
- 远程 CLI 先取 `/v1/manifest` 校验命令对当前 key 可见，再调用 `/v1/commands/{id}` 或专用 GET 路由。
- `xxt.asset-manifest/v1` 输出里的 blob 由客户端下载到本机 TempRoot 并本地化 `path`；服务端路径不出现在响应里。
- 远程附件（`homework.submit` / `study.answer` / `study.start` 的 `artifacts[].path`）只接受 `blob:<64hex>`；本地绝对路径仅 `Local` 调用可用，HTTP / Agent 来源拒绝。远程 CLI 在发送前校验并哈希本地附件并把 `path` 改写为 `blob:<sha>`；`homework.submit --yes`、`study.answer`、`study.start` 再 `PUT /v1/blobs/{sha256}`（`act` scope、300 s、200 MiB）写入当前 profile CAS。`homework.submit --dry-run` 只改写声明、不上传 blob 字节，预览按声明元数据校验并给出 warning。blob 只从当前 profile CAS 读取，缺失 `InputMissing`、损坏 `ValidationFailed`，错误不回显服务器路径。
- 未绑定 profile 的 key 每次带 `--profile <id 或名称>`；绑定 key 可省略。

签到、结果页、MCP stdio、音频转写、视频快进、cookie 导入与 challenge 边界的操作细节见 [docs/operations.md](../docs/operations.md) §8；通用错误码与排查表见同文件 §10。

## 8 健康、监控与日志

| 端点 | 鉴权 | 说明 |
|---|---|---|
| `GET /healthz` | 无 | 进程存活，返回 `{"ok":true,"status":"ok"}` |
| `GET /readyz` | 无 | 后台角色正常且 SQLite 可读时 200；否则 503 |
| `GET /metrics` | 回环或 Bearer admin key | Prometheus 文本；`--metrics off` 时 404 |

日志只写 stderr（journald 或 `docker logs`），stdout 只在 `xxt serve` 启动时输出一行 `xxt.serve/v1` 就绪 JSON；后台角色异常写 stderr 并触发优雅停机。请求 body 不写日志，错误不含密码、cookie、答案与 key。日志字段与指标清单见 [docs/operations.md](../docs/operations.md) §2。

## 9 备份与恢复

需要备份：`xxt.db` 与 `master.key`（必须成对，且两者分开保管）、`config.toml` 与 secret 文件。不备份：`serve.lock`、`/tmp/xxt`。`xxt.db` 含 `checkin_locations` 中的 profile 签到经纬度与地址，备份按敏感位置数据保管。

```bash
sudo systemctl stop xxt
sudo install -d -m 0700 /var/backups/xxt
sudo sqlite3 /var/lib/xxt/xxt.db ".backup '/var/backups/xxt/xxt.db'"
sudo cp -a /var/lib/xxt/master.key /var/backups/xxt/master.key
sudo chmod 0600 /var/backups/xxt/*
sudo systemctl start xxt
```

停服复制也可；运行中直接拷贝 `xxt.db` 可能漏掉 WAL 中的提交。数据库与 `master.key` 分开存放：拿到两者的人可以解密 cookie 与登录 challenge 上下文。

恢复：

```bash
sudo systemctl stop xxt
sudo install -m 0600 -o xxt -g xxt /var/backups/xxt/xxt.db /var/lib/xxt/xxt.db
sudo install -m 0600 -o xxt -g xxt /var/backups/xxt/master.key /var/lib/xxt/master.key
sudo rm -f /var/lib/xxt/xxt.db-wal /var/lib/xxt/xxt.db-shm
sudo systemctl start xxt
curl -fsS http://127.0.0.1:7777/readyz
```

`master.key` 丢失或换掉后，已存 cookie 与登录 challenge 上下文无法解密。此时停服移除 `xxt.db` 重新初始化，或重新执行 `xxt login`。

## 10 升级与回滚

```bash
cargo build --release --locked --bin xxt
sudo systemctl stop xxt
sudo install -m 0755 target/release/xxt /usr/local/bin/xxt
sudo systemctl start xxt
sudo -u xxt env XXT_HOME=/var/lib/xxt xxt --config /etc/xxt/xxt.toml doctor
curl -fsS http://127.0.0.1:7777/readyz
```

数据库 schema 版本记录在 `PRAGMA user_version`（当前为 2；v1→v2 自动新增 `checkin_locations`）。旧程序打开更新版本库会报 `SchemaTooNew`，不做降级。回滚前先看 `/readyz` 与 `doctor` 输出；需要回滚时安装旧二进制并恢复升级前的 `xxt.db` 快照。`master.key` 不随升级变化，无需替换。

## 11 常见故障

| 现象 | 原因 | 处理 |
|---|---|---|
| 启动报 `ConfigInvalid` | 显式 `--config` 文件不存在、未知字段或越界值 | 按错误里的字段路径修正；用 `xxt --config ... doctor` 复验 |
| 报 `密钥文件权限过宽（需要 0600）` | `secret_file` 可被组或其他用户读取 | `chmod 0600` 并确保属主是运行用户 |
| 报 `主密钥文件权限过宽` 或长度错误 | `master.key` 被改权限、截断或替换 | 从备份恢复成对的 `master.key`；权限 `0600` |
| 报 `数据目录已有另一个 xxt serve 在运行` | `serve.lock` 被另一进程持有 | 停掉旧进程；锁随进程退出释放，文件本身保留 |
| 报 `非回环监听必须使用 TLS 或本机反向代理` | `listen` 不是回环且未加 `--allow-insecure` | 改回 `127.0.0.1:7777` 交给反代；容器桥接模式按 §5 处理 |
| 容器内登录提示无法读取密码 | `docker exec` 未带 `-it`，无 TTY | 加 `-it`；非 TTY 时从 stdin 第一行读密码 |
| 反代后 `/metrics` 可被外网访问 | 反代连接来自回环被放行 | 在反代屏蔽 `/metrics` 或用 `--metrics off` |
| 同机 CLI 看不到 serve 的临时资产 | CLI 与 serve 的 `TMPDIR` 或用户不同 | 用同一用户、同一系统临时目录运行；不要给 unit 开 `PrivateTmp` |
| `GET /readyz` 返回 503 | 某后台角色异常或 SQLite 不可读 | 看 journal；检查磁盘空间与 `/var/lib/xxt` 权限 |
| Webhook 一直投递失败 | 接收端不可达、签名密钥不一致或超时（10 s） | `xxt notify test` 验证一次；查 `outbox.state='dead'` 与 `last_error` |

其余运行期错误（鉴权、限流、签到、视频、转写、挑战、附件、MCP 与 Agent 预检等）按 [docs/operations.md](../docs/operations.md) §10 处理。

# 实现状态（v2）

更新时间：2026-12-29。本文记录当前 v2 实现与验证证据；设计契约见 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)，实现结构见 [architecture.md](architecture.md)，旧 R3 状态已被本文取代。

2026-12-28 修复：`temp.clean` 保护集匹配改为哈希路径祖先查找，消除 profile 级清理在大量 scope 目录下的平方耗时（`serve` / MCP 的 `temp.clean` 曾因此超时）；`homework.submit` 新增 `--clazzid`，预览 next 与重跑命令保留班号，只读回查按目标课程 / 班号定位，重复 `courseid` 下不再返回 `AmbiguousTarget`。

2026-12-29 工程基线升级：workspace 升级到 Rust edition 2024 与 resolver 3；`xxt-core` 移除文件系统读取，本地附件解析迁到 `src/kernel/artifact.rs`，保持纯契约边界；全部源码模块补齐文件级文档并通过 `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`；根 crate 拒绝未列明的 unsafe，平台 FFI 收敛到 4 个白名单文件；`tests/architecture_boundaries.rs` 新增模块文档、核心纯度、unsafe 白名单三项守卫；release 构建启用 thin LTO、单 codegen unit 与符号剥离。

2026-12-28 结构优化：`control` 从 `packs` 移到顶层 `src/control/`，`RuntimeServices` 移到 `src/services.rs`，能力包共享代码集中在 `src/packs/shared/`；新增 `tests/architecture_boundaries.rs` 固定 kernel 与 packs 的依赖边界；用参数对象与句柄收掉全部 `#[allow(clippy::too_many_arguments)]`（25 → 0）。大模块按职责拆到同名子目录（`packs/answer/submit`、`packs/study/worker`、`packs/study/quiz`、`kernel/config`、`kernel/runs`、`serve/http`、`chaoxing/platform`、`contract/v2/answer_set`）；运行时依赖对齐 RustCrypto 0.10、固定 `hyper-util 0.1.20` 去掉重复 `base64`、移除 `anyhow`。

## 总状态

- 工作树已含 v2：2 个 package（`crates/xxt-core` + 根 package `xxt`）、1 个 bin `xxt`、30 条 Agent 命令 + 隐藏 `__worker`、本机 / 远程 CLI、`xxt agent run`、`xxt serve`、`xxt mcp`、部署制品与运维文档。
- 管理命令 `serve`、`key create/list/revoke`、`notify test`、`agent run`、`mcp` 不进 manifest；MCP 工具名 `xxt_<命令 id 中 . 换 _>`，共 30 个。
- 唯一契约源位于 `crates/xxt-core/src/contract/v2`；旧 v1 contract 与 `schemas/`（11 个 JSON）已删除，JSON Schema 由 `schemars` 从契约类型派生，经 `xxt schema <id>` 或 manifest 获取，不再维护手写文件。
- R3 旧模块（`src/app`、`src/run`、`src/engine`、`src/store` 等）已清理；`src/proto` 保留为学习通协议层（端点、模型、解析器、会话与 transport）。
- 验证以离线 fixture、fake / replay transport 与脚本化 HTTP mock 为主；真实账号做了有限验证（见下表）；目标课程 20/20 完成，其他课程验证受阻。
- 质量门禁：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --no-fail-fast` 与 `cargo build --bin xxt` 本轮全部通过；41 个测试目标，748 passed / 0 failed / 1 ignored（`perf_budget` 显式忽略），含 2 个 doc-test 目标。
- CLI / 运行时补齐：非 TTY 密码只读 stdin 首行，TTY 隐藏输入并在中断时恢复终端；远程 `agent run` 先做 manifest 预检；`base_url` 拒绝 userinfo 且 Debug 脱敏；blob 覆盖改为原子替换；asset 写入校验 `bytes`；事件提交唤醒 `events.wait`（同进程毫秒级，事务后通知，100 ms 兜底）；`/metrics` 增加固定标签指标；JSON 行日志只写 stderr，`XXT_LOG` 控级并过滤敏感字段。

## 模块完成情况

| 模块 | 状态 | 说明 |
|---|---|---|
| `crates/xxt-core` 契约 | 已实现 | 契约源 `crates/xxt-core/src/contract/v2`；33 个错误码、退出码 / HTTP 映射、manifest、question-set / answer-set / challenge / events / job / `xxt.homework-result/v1` 等 v2 契约与派生 JSON Schema；answer-set `artifacts[].path` 接受 Local 绝对路径或 `blob:<64hex>`（Http / Agent 拒绝文件系统路径） |
| `kernel/store` | 已实现 | 9 表 + 8 索引 DDL、`user_version=2` 迁移（v1→v2 新增 `checkin_locations`）、WAL / busy_timeout 等 PRAGMA |
| `kernel/{config,secrets}` | 已实现 | TOML 配置校验、密钥引用（`secret_file` 0600 / `secret_env`）、AES-256-GCM 主密钥与加解密 |
| `kernel/{gate,runs,challenge,solver}` | 已实现 | 六类预算与退避、Permit；runs 租约 / checkpoint / 活跃唯一索引；challenge 生命周期（antispider context、materialize / quiz 绑定 run challenge、`open_challenge_for_run`；profile 级无 run 读挑战去重，`read.antispider:<command_id>` TTL 300 s 且不写 `challenge.pending` 事件）；Solver 链（默认人工交码；首个策略为 `http` / `command` 时自动认领→求解→校验→消费并最多重放原读一次） |
| `kernel/{cas,temp,events,notify}` | 已实现 | 200 MiB / 2 GiB CAS、固定 TempRoot 与保护集清理；answer-set blob 仅当前 profile CAS 解析（缺失 `InputMissing`、损坏 `ValidationFailed`）；事件与 outbox 同事务；Webhook 签名、重试、死信 |
| `services` | 已实现 | 组合根构造 `RuntimeServices`（Gate / Secrets / SolverChain / Platform），经 `Context` 的 `Arc<dyn Any + Send + Sync>` 槽位注入，pack 用 `require_services(ctx)` 取用；kernel 不依赖 `services` |
| `packs/shared` | 已实现 | 跨能力包共享 course / pagination / question / artifact / form / media / tx / validation / read_challenge；只依赖 kernel / proto / chaoxing / xxt-core，不引用任何 pack；边界由 `tests/architecture_boundaries.rs` 校验 |
| `proto` | 已实现（部分协议未验证） | 学习通端点常量、模型、解析器、登录加密与会话传输；通用 antispider 端点与错误注册表；章节完成状态解析（`icon_yiwanc` / `catalog_points_yi` / `未完成` 文本，冲突 Unknown）；「章节未开放」`ParseDrift` fail-closed；页面 fixture 覆盖解析分支 |
| `chaoxing` | 已实现（部分协议未验证） | Platform 会话池、加密 cookie、GateTransport、作答页 / 任务卡 / 资产 / 结果页解析、签到提交与通用 antispider 取图 / 交码；资产下载错误分级；登录二次校验未取证；本地 cookie 导入（Netscape `cookies.txt` 解析、探测 `i.chaoxing.com/base` 并核对 uid、复用加密 cookie 存储、轮换 CAS 写回） |
| `packs/account` | 已实现 | `account.login` / `account.status` / `account.doctor`；密码只在内存；`login --cookie-file` 仅本机导入 Netscape `cookies.txt`，`--server` 拒绝，无新增 Agent 命令 |
| `packs/library` | 已实现（结果页 3 个真实只读样本） | 课程、资料、作业列表 / 详情 / 题目 / 资产物化、`homework.result` 只读结果页；8 条纯读命令遇 antispider 时返回 challenge，或首个策略为 `http` / `command` 时自动求解并重放原读一次；`homework.list` 过滤后按 `item.index` 稳定排序、先分页再只对当前页 pending 补 deadline，页内重复 URL 只查一次（含失败缓存）；物化 run 遇 antispider 绑定 `materialize.antispider:<run_id>` 的 image challenge 并转 `waiting(captcha)` |
| `packs/answer` | 已实现（真实提交未验证） | `homework.submit` 两段式（`--dry-run` / `--yes`）、`write_intents` 幂等与回查；D60 文本题附件上传与嵌入（提交前重取页面确认 `uploadEnc`、200 MiB 单次不重试、成功后才持久化 intent、`Accepted` 经回读确认转 `Submitted` 否则 `Unknown`、3xx 登录为确定未写；`--dry-run` 对平台只调用 `/work/validate` 不上传不提交，远程 CLI 仍校验并改写为 `blob:<sha>`，不上传 blob 字节）；answer-set 远程附件 blob 契约（Local 绝对路径 / `blob:<sha256>`、当前 profile CAS、错误不回显路径） |
| `packs/study` | 已实现（部分协议未验证） | `study start/pending/claim/answer/files/pause`、视频 / 音频上报（认服务端 `isPassed`）、`[study.video]` 默认 fast 与 instant 探针回退、discovery 固定全量 7 页扫描 / 256 溢出 Conflict / 去重 / 心跳、只跳过明确 `Completed` 章节、quiz 认领 / 提交（启用 raw `0..=10`、`14`、`15`、`16`、`18`、`19`；组合题 children 仅 `0..=4`；单题空位上限 128；缺 `jtoken` / 回查先目标页再整章；确认通过单事务 `commit_pass` 原子推进 intent/checkpoint/run/事件，事务失败转只读对账恢复（不置 `failed`，不重发 POST）；quiz 附件每次上传成功写 checkpoint 并复用 `objectid`，上传失败返回 `waiting(answer)`；旧 checkpoint 题干迁移 CAS）、`study.files` 同 `objectid` 复用、连续 Passed 合并持久化、媒体 403/9010 严格恢复（最多 2 次）、全程租约心跳；document / reading 完成上报并严格确认响应（`ParseDrift` fail-closed）；Reading 仅离线 fixture |
| `packs/captcha` | 已实现（部分协议未验证） | `captcha pending/answer` 与 Solver 链；通用 antispider 302 / 202 判定；登录二次校验返回 `Unsupported` |
| `packs/checkin` | 已实现（真实写未验证） | `checkin.list` 实时 `activelist`、`checkin.answer` 仅无需拍照的点击（`otherId=0` 且 `ifphoto=0`）与已保存位置的定位签到（`otherId=4`）、`checkin.location` 按 profile 读写位置；手机专属类型返回 `PhoneOnly`，未保存位置返回 `LocationRequired`；不写 events / outbox |
| `control` | 已实现 | 顶层 `src/control/`：`run status/resume`、`events wait`、`temp clean`、隐藏 `__worker`；本机 `--detach` 成功后仅对 `running` 或 `waiting(captcha\|rate\|window)` 拉起 `__worker <run-id>`，`waiting(answer\|manual\|auth)` 不拉起；`run resume` 对 `waiting(captcha)` 用 `open_challenge_for_run`，开放 challenge 未解除返回 409 且不自唤醒 |
| `agent` | 已实现（真机 driver 与外部转写未验证） | runner、本机 / 远程端口、TempRoot 工作区、Pi / Codex / command driver、env 白名单与进程树清理；`audio_mode=transcribe` 默认，`native` 当前对所有驱动预检拒绝；`[agent.transcribe]` 支持 `none` / `http` / `command`（HTTP 3 路并发、sha256 去重、整批绝对 deadline；command 超时杀进程树），转写文本只写当前 attempt 工作区 `transcripts/<sha256>.txt`；`Submitted` 立即重查、失败 / 瞬时退避 200 ms 起；driver 探测按路径 / 大小 / mtime 缓存，失败清缓存；工作区原子覆写；提交作答前经 port `put_blob` 上传本地附件并改写为 `blob:<sha>`（默认 port 返回 Unsupported；本地 dispatcher 写当前 profile CAS，远程 HTTP PUT） |
| `mcp` | 已实现（真实客户端 / 远程外网未验证） | `xxt mcp` stdio JSON-RPC 2.0 服务端；30 个 `xxt_<id>` 工具；协议版本 2025-11-25 / 2025-06-18 / 2025-03-26 / 2024-11-05；在途 `tools/call` 16、待调度 256、EOF 宽限 200 ms；复用 dispatcher / RemoteClient |
| `serve` | 已实现 | HTTP `/v1`、鉴权 / 作用域 / 限流、worker supervisor、outbox dispatcher、GC、`serve.lock`、内嵌 agent 预检；命令 body 读取前完成 profile 解析；`/readyz` 轻量只读 DB 探测；事件 / outbox 即时唤醒 + 200 ms 兜底；supervisor 跳过仍有开放 challenge 的 waiting / stale-running run，challenge 消费 / 过期后恢复，等待 challenge 的 409 不自唤醒；`PUT /v1/blobs/{sha}` 入当前 profile CAS；管理命令不在 manifest |
| `cli` | 已实现 | 30 条命令映射、本机 / 远程分发、管理面 `serve/key/notify/agent/mcp`、JSON-only 输出；remote CLI 发送前校验 / 哈希本地附件并改写 path 为 `blob:<sha>`（`--dry-run` 只声明不上传；`--yes` / `study.answer` / `study.start` 再 `PUT /v1/blobs/{sha}`） |
| `deploy/**` | 已新增 | systemd unit、Dockerfile、`Dockerfile.dockerignore`、配置样例、部署指南；Docker 已实机验证构建 / 非 root / 持久化 / health / metrics / 优雅停机，systemd 未实机验证 |
| docs | 已更新 | README、架构、实现状态、运维速查；R3 decisions / roadmap 保留决策编号并标注历史，现行事实以本文件与 architecture 为准 |

## 真实验证记录

| 项目 | 结果与证据 |
|---|---|
| Document 完成上报 | 通过；验证 2 个 Document 任务点，写后卡片 `job` 字段消失；Reading 未做真实页验证 |
| `checkin list` 只读 | 8 个 course / class 均成功，当时无活动；`checkin answer` 未真实提交 |
| `homework.result` 只读 | 3/3 已批阅样本成功解析（单选、多选、听力各 1；听力样本答案字段为空），另 2 个只读 / 待批阅样本返回 `Conflict`，1 次读请求遇 `Captcha`；不输出题目与答案 |
| 章节完成状态只读 | 20 门课程、535 条章节全量 GET；`Completed` 188 条全部真实无未完成，危险误判 0；`Unfinished` 且真实有未完成 147 条（`catalog_points_yi` 1–9）；`Unfinished` 但真实无未完成 200 条（`catalog_points_yi` 文本 `"0"`）；`Unknown` 0；跳过仅明确 `Completed` 且无未完成，fail-closed |
| 视频上报（旧默认 / 99s） | 2901 s 视频旧默认 `instant` + `fast` 8–16x 共 30 次上报（`instant` 1 次 + `fast` 29 次），约 390 秒 worker 时间后 `playing_secs` 达 2901/2901，平台仍未 `isPassed`，最终 `Conflict`；91 s 视频 `standard` 1x 4 次上报通过；参考实现 2x 稳定、3/4x 被播放器重置；默认 `fast` 1.6–2.0x + hop 30–90 s 在 99 秒视频通过：3 次上报，约 81–103 秒，目标 `passed`，课程进度 1/27→2/27 |
| 默认 `fast` 长视频与续跑 | 另一门课程（此前 11 个 document 自动通过，进度 11/20）：339 s 视频通过，`playing_secs=309/339`，`reports=5`（恢复前 1 次 + 续跑新增 4 次），`card_page=2`，续跑观察约 86–148 s；随后 552 s 视频通过，`playing_secs=520/552`，`reports=6`，约 ≤4 分 47 秒；继续推进至目标课程 20/20 完成。执行期间无 `waiting(answer)` / `Captcha` / `Risk` / `Auth` / `ParseDrift` / `Unsupported` 错误；未做 `study claim/answer`、作业提交、签到或真实测验答案；其他课程验证受阻。手动暂停后前台 `run resume` 以 `Conflict(lease_heartbeat: lost)` 退出（暂停回收租约的预期结果），最终 run `waiting(manual)`、租约清空、无遗留 `xxt.exe` |
| `study start --detach` | 通过；返回 `xxt.job-status/v1` `state=running`，无需手动 `__worker`；`tasklist` 出现新 `xxt.exe` 子进程、租约 `worker:*` 写入；自动通过 11 个 document 任务点，进度 0/20→11/20；另一门首次复用过期 running run 的课程因首个任务点 quiz 快速失败（未提交，正常安全停止）；暂停后 worker ≤5 秒退出、无遗留进程 |

| 2026-12-28 真实账号冒烟（隔离数据目录） | `login`、`doctor --probe`、`course list --view full`、`homework list`、`homework questions`、`homework submit --dry-run` 成功；本地 `serve` + 远程 CLI（`manifest`、`course list`、`homework questions`、`homework submit --dry-run`）成功；本机 `mcp` 的 `initialize` / `tools/list` / `xxt_course_list` / `xxt_homework_list` 成功。重复 `courseid` 课程提交预览需 `--clazzid`，新增后远程干跑通过课程定位并返回具体 `Conflict`，未再 `AmbiguousTarget`。未执行 `--yes` 真实提交。 |

## 未验证与明确降级

- 真实账号只做有限验证：`study claim/answer`、`checkin answer` 未真实提交，其余写提交、验证码验证与风控退避只有 fixture / mock 证据；真实账号验证项见上表。
- 视频 403/9010 触发 `MAX_TASK_RECOVERIES=2` 的恢复链、摘要比较、自动解挑战与租约心跳只有离线测试 / mock；真实账号仅验证旧默认与 99 s / 339 s / 552 s `fast` 默认的上报结果，403/9010 实际恢复链未现网验证。
- 章节跳过只对明确 `Completed` 且无未完成标记的章节生效；`Unfinished` 与 `Unknown` 保持全量扫描。其他真实页面模板形态与 `toOld` DOM 的全量对应未在所有账号验证。
- 真实听力页 fixture 缺失，类型 19 组合题仅由合成 fixture 与页面 JS 覆盖；`listening_auto` 默认 `false`，带音频题不自动认领但可人工作答。真实外部转写服务与 Pi 原生音频未打通：Pi 1.10.0 只有 text/image，`audio_mode = "native"` 对所有驱动拒绝，`http` / `command` 转写只有离线 mock / helper 验证。
- 通用 antispider / 9010 图形挑战的 302 通过、202 错答与 302 跳登录归 `Auth` 的现网交互未实测（仅离线 mock）；8 条纯读命令的读 challenge 取图 / 交码 / 重跑与首个策略为 `http` / `command` 时的自动求解仅离线覆盖，默认 `["agent"]` 仍人工交码，真实读 solver 未实测；登录二次校验协议未取证：`purpose=login` 的 challenge 校验返回 `Unsupported`，不能自动续跑登录。materialize 遇 antispider 绑定 run challenge（取图失败分类、复用与并发单条）、supervisor 跳过开放 challenge、`run resume` 开放 challenge 409 与 `homework.list` 新排序 / 当前页 deadline 均只有离线测试，未在真实平台验证。
- 题型启用 raw `0..=10`、`14`、`15`、`16`、`18`、`19`，空位上限 `128`，组合题 children `0..=4`；raw `22` 附件题没有答案字段证据，保持 `unsupported`。`5/7/8/10/14/15/16/18` 与组合题 children `2/4` 仅有合成 fixture，真实页 fixture 未验证；D60 附件上传与嵌入只有 fake / replay transport 与脚本化 HTTP mock 覆盖，真实上传、`Accepted` 后回读与嵌入 HTML 接受未验证；远程附件 blob 契约（`blob:<sha>`、remote CLI PUT 改写、Agent `put_blob`、当前 profile CAS）只有单测与脚本化 HTTP mock，真实 serve + 远程 CLI / Agent 往返未端到端验证；资产下载 429 / 5xx 重试耗尽、418 / antispider 分级与上游 `Retry-After` 头解析未在真实 CDN 验证（429 当前固定 60 s 兜底）。
- 本地登录 cookie 导入（`login --cookie-file`）仅有离线测试覆盖：只接受 Netscape `cookies.txt`（1 MiB / 4096 数据行上限，拒绝目录与符号链接），探测 `i.chaoxing.com/base` 核对 uid 后复用加密存储，已有会话需 `--replace`，cookie 轮换写回 CAS；真实浏览器导出格式、真实账号导入与并发轮换未实测，`--server` 被拒绝且不新增 Agent 命令。
- `document` / `reading` 完成上报已实现；Reading 只有离线 fixture，未在真实页验证；未知类型 fail closed（`src/packs/study/worker.rs:515`），完成响应无正向标志按 `ParseDrift`。
- `xxt mcp` 仅由本机与脚本化 HTTP mock 测试覆盖；真实 MCP 客户端、真实账号与外网远程未验证。
- 旧 quiz checkpoint 题干迁移 CAS 与明文清理有回归测试；未在真实旧库上执行迁移。
- 历史 work/view 结果页题目未解析；考试、AI 实践等核心外项保持原状。
- M1 上报协议未决：`isdrag=3` 不翻 `isPassed`，`isdrag` 最终取值与 `multimedia/log` 全部必需参数未完全实证；`MAX_MEDIA_REPORTS=64` 上报仍未通过即失败，不冒充完成。
- Pi / Codex 真机端到端未验证：driver 探测参数与隔离有假 driver 测试，未在真实 Pi / Codex 上跑完整认领 → 作答 → 提交。
- Docker 已实机验证构建、非 root 运行、`/data` 持久化、health / metrics 与优雅停机；Linux systemd 未在实机运行：`deploy/xxt.service` 未做 `systemd-analyze verify` 或启动验证；Windows 真实信号停机未自动化。
- TLS 不在进程内：`xxt serve` 只支持回环监听或被显式 `--allow-insecure` 放行的非回环监听，生产依赖反代。
- 跨进程配额与限流压测未做：200 MiB / 2 GiB CAS 配额、Gate 并发与令牌桶只有单进程测试；多进程共享 `gates` 的正确性由事务语义与单库测试保证，未做负载压测。

## 验证命令与门禁

本轮已执行：

| 命令 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` | 通过 |
| `cargo build --bin xxt` | 通过 |
| `cargo test --workspace --no-fail-fast` | 通过：41 个测试目标，748 passed / 0 failed / 1 ignored（`perf_budget` 显式忽略）；含 2 个 doc-test 目标 |
| `cargo check --quiet --bin xxt`、`cargo metadata --locked --no-deps --format-version 1` | 通过（`Cargo.lock` 与 `Cargo.toml` 一致） |
| `XXT_HOME=<临时目录> xxt --config deploy/xxt.toml.example doctor` | 通过（退出码 0，db / temp / key 三项） |
| `xxt manifest` / `xxt <子命令> --help` | 通过；30 条命令的 id、CLI 词、scope、effect、durable、pauses 已核对；`study pause <run> --reason manual` 为位置参数 |
| `key create` / `key list` / `serve` + `/healthz` / `/readyz` / `/metrics` | 通过；输出 `xxt.key-list/v1` 不含明文与哈希；`serve` 输出 `xxt.serve/v1` 就绪对象；缺 profile 返回 `ProfileRequired`（退出码 2）；全局选项在子命令后可用 |
| `deploy/Dockerfile` 实机验证 | 通过；`rust:1.89-bookworm` 构建、`debian:bookworm-slim` 非 root（uid 10001）、`/data` 持久化、health / readyz / metrics 正常、`SIGTERM` 优雅停机；`Dockerfile.dockerignore` 生效 |

测试目标与通过数：41 个测试目标，748 passed / 0 failed / 1 ignored（`perf_budget` 性能基线显式忽略）。逐目标（结构指标：`src` + `crates/xxt-core/src` 共 203 个 `.rs` 文件、55,568 行，含内联测试；`tests` 共 26,099 行；`#[allow(clippy::too_many_arguments)]` 0 处）：

| 目标 | passed | failed | ignored |
|---|---:|---:|---:|
| `xxt lib` | 139 | 0 | 0 |
| `xxt main` | 0 | 0 | 0 |
| `tests\account_cookie_import.rs` | 13 | 0 | 0 |
| `tests\agent_runner.rs` | 38 | 0 | 0 |
| `tests\answer_pack.rs` | 37 | 0 | 0 |
| `tests\answer_types.rs` | 21 | 0 | 0 |
| `tests\architecture_boundaries.rs` | 5 | 0 | 0 |
| `tests\binary_serve_e2e.rs` | 6 | 0 | 0 |
| `tests\checkin_pack.rs` | 17 | 0 | 0 |
| `tests\cli_surface.rs` | 24 | 0 | 0 |
| `tests\control_pack.rs` | 25 | 0 | 0 |
| `tests\detach_spawn.rs` | 6 | 0 | 0 |
| `tests\enc_vector.rs` | 4 | 0 | 0 |
| `tests\kernel_commands.rs` | 3 | 0 | 0 |
| `tests\kernel_runs.rs` | 10 | 0 | 0 |
| `tests\kernel_store.rs` | 15 | 0 | 0 |
| `tests\library_pack.rs` | 71 | 0 | 0 |
| `tests\mcp.rs` | 9 | 0 | 0 |
| `tests\media_report.rs` | 3 | 0 | 0 |
| `tests\observability.rs` | 9 | 0 | 0 |
| `tests\parse_fixtures.rs` | 36 | 0 | 0 |
| `tests\perf_budget.rs` | 0 | 0 | 1 |
| `tests\serve_http.rs` | 15 | 0 | 0 |
| `tests\session_redirect.rs` | 5 | 0 | 0 |
| `tests\study_discovery_speed.rs` | 6 | 0 | 0 |
| `tests\study_gaps.rs` | 9 | 0 | 0 |
| `tests\study_lease_unknown.rs` | 11 | 0 | 0 |
| `tests\study_media_recovery.rs` | 10 | 0 | 0 |
| `tests\study_optimizations.rs` | 14 | 0 | 0 |
| `tests\study_pack.rs` | 75 | 0 | 0 |
| `tests\study_real_fixes.rs` | 8 | 0 | 0 |
| `tests\study_video_fast.rs` | 15 | 0 | 0 |
| `tests\throttle.rs` | 3 | 0 | 0 |
| `tests\transport_binary.rs` | 2 | 0 | 0 |
| `tests\transport_policy.rs` | 8 | 0 | 0 |
| `tests\v2_packs.rs` | 20 | 0 | 0 |
| `tests\write_form.rs` | 21 | 0 | 0 |
| `xxt-core lib` | 2 | 0 | 0 |
| `xxt-core tests\v2_question_contract.rs` | 33 | 0 | 0 |
| `Doc-tests xxt` | 0 | 0 | 0 |
| `Doc-tests xxt_core` | 0 | 0 | 0 |

## 待办

1. 真实账号补低风险写提交与回查：`homework.submit --yes`、`study.answer`、`checkin.answer` 仍未真实写入；读侧、`--dry-run`、远程 CLI 与本机 MCP 只读已于 2026-12-28 实测。`study start --detach` 的自动拉起与 11 个 document 任务点已实证，目标课程 20/20，剩余 quiz 人工作答与其他课程继续验证。
2. 按未验证清单补现网证据：403/9010 恢复、真实读 solver、登录二次校验、真实听力页、D60 真实上传 / 回读、远程 blob 往返、systemd 实机。

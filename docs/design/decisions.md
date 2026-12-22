# xxt 设计决策记录（摘要）

> **历史文档**。R3 定稿（2026-12-08）原文已压缩为摘要，保留全部决策编号、关键理由与不可逆边界；现行设计以 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)、[architecture.md](architecture.md) 与 [implementation-status.md](implementation-status.md) 为准。未注明「现行」的细节以源码和这三份文档为准。

## 追溯分组

- **仍生效的 v2 骨架**：D1（Rust）、D4（cookie 加密，主密钥落盘为现行实现）、D17（上传流式）、D18（fixture）、D23–D27（多媒体上报协议）、D30/D34/D47（Gate 与风控，现行预算见 architecture §3.1）、D52–D68（v2 契约基调，其中 D55/D65/D67 由现行文档细化）。
- **已被 v2 取代**：R3 的 engine / daemon / AI 适配层 / TUI 路线（D2 的 `ai`、`ui` bin，D7、D11、D13、D15、D35、D39、D42–D46、D51 等）；v2 只有 2 个 package + 1 个 bin，无模型调用、无 TUI、`xxtd` 删除。
- **部分修订**：D3/D41/D48/D65 的表数量与缓存（现行 9 表，无读快照缓存表）；D8/D40/D50 的退出码数值（现行以 `crates/xxt-core/src/contract/v2/error.rs` 与 architecture §5.3 为准）；D12/D35/D67 的命令面（现行 30 条 canonical 命令，旧名删除）。

## 不可逆边界（v2 裁定）

- **D52 xxt 是协议适配层，不是答题大脑**：不连接模型后端、不内置 OCR / 答题；看题与作答交外部 Agent。理由是单二进制不承担模型凭据与推理成本，Agent 才能独立演进。删掉它，xxt 重新变成封闭答题器并锁定模型供应商。
- **D53 schema 是一等交付物**：输入输出先在 `crates/xxt-core::contract` 定义，JSON Schema 由派生得到，`xxt schema <id>` 与 manifest 输出；不手写 schema 副本。
- **D54 stdout / stderr 契约**：stdout 只输出协议 JSON / NDJSON，诊断与告警走 stderr；参数与结果可被 Agent 程序化消费。
- **D55 退出码**：现行 11 个非零数值（12 个非 Ok 类别，用法/输入同为 2）：1 传输/内部、2 用法/输入、3 鉴权、4 解析漂移、5 写不确定、6 歧义/冲突、7 部分结果、8 平台挑战、9 等外部答案、10 风控/限流、130 中断。
- **D56 临时文件与资产物化**：临时文件只进系统临时目录的 `xxt/`（TempRoot），资产内容寻址进 CAS（`sha256` 命名），数据库中不存题干 / 答案 / 二进制。删掉会留下卸载残留，并让 Agent 猜路径。
- **D57–D60 字段级契约**：question-set（D57）、asset-manifest（D58）、answer-set（D59）逐字段固定；D60 附件上传与嵌入另有五 query + multipart 四字段、200 MiB、单次不重试、`uploadEnc` 每次重取、`Accepted` 回读确认等边界。
- **D61 两段式**：先生成只读 `xxt.write-preview/v1`（`--dry-run`），`--yes` 才写；写前落 `write_intents`，以回查结果为准。
- **D62 刷课改为外部答案注入**：quiz 等外部答案时停在 `waiting(answer)`，`study answer` 注入答案，不内置解题。
- **D63 验证码改成交接契约**：自动识别路径全部移除；xxt 交出 challenge，人或 Agent 交码后继续。登录二次校验未取证，返回 `Unsupported`。
- **D64 考试复用同一契约，提交映射不承诺**：只读契约与预览可复用，考试提交不纳入承诺。
- **D65 存储与模块划分**：R3 定 7 张表（`profiles` / `runs` / `gates` / `captchas` / `write_intents` / `events` / `outbox`）；v2 扩为 9 张（新增 `api_keys`、`checkin_locations`），删除 `ui_state` / 读缓存表。
- **D67 命令命名**：canonical 词表为 `homework` / `study` / `files` / `submit` / `captcha` / `temp`；旧别名在 v2 已移除，现行 30 条命令表见 architecture §5.1。
- **D68 填空编号只信真实输入控件**：不从题干猜编号；没有控件证据的题型不发明规则。删掉会让普通空格被改成 `【1】`，按错误 `blank_count` 拒绝或错位提交。

## 全部决策索引

| 编号 | 结论与关键理由 | 现状 |
|---|---|---|
| D0 | 决策记录独立成 `decisions.md`，与设计正文分离以便追溯 | 现行（本文） |
| D1 | 语言选 Rust：解析正确性与状态机可测，单二进制分发 | 现行 |
| D2 | workspace 3 package + 2 bin，砍草案 6 crate | 部分修订（v2：2 package + 1 bin，无 `ai` / `ui`） |
| D3 | SQLite 保留，砍草案缓存表；表数 12→8 | 修订（最终 9 表） |
| D4 | 凭据安全：keyring + cookie 加密落盘 | 现行（v2 `master.key` AES-256-GCM） |
| D5 | 引擎边界：三个 trait 由低层定义，不反向依赖 | 被 v2 模块边界取代 |
| D6 | proto Transport trait 由 reqwest 注入 | 现行（`src/proto` 传输层） |
| D7 | 引擎 8 态（砍 Planned，Unconfirmed 升为状态） | 被 v2 `runs` 状态取代 |
| D8 | 错误分类与退出码初版 | 数值被 D40/D50/D55 取代；分类沿用 |
| D9 | pacing 默认值初版 | 被 D34/D47 取代 |
| D10 | 账号内 worker 池并发模型 | 部分（v2 单节点 + limits.workers） |
| D11 | daemon 用 flag 配置，无配置文件 | 被 v2 `xxt serve` + 配置取代；`xxtd` 删除 |
| D12 | 命令面为旧命令超集 + 弃用别名转发 | 修订：v2 canonical 命令，旧名删除 |
| D13 | TUI 三屏 | 废止（D52） |
| D14 | 考试 assist | 沿用为 D64 契约复用 |
| D15 | AI 实践协议未发现 | 部分废止；D66 只做取证 |
| D16 | 直播任务点进 backlog | 沿用（未实现） |
| D17 | 上传流式 | 现行（200 MiB 流式 / 临时文件） |
| D18 | fixture 体系 | 现行（`tests/fixtures`） |
| D19 | 依赖清单调整 | 部分（以 `Cargo.toml` 为准） |
| D20 | 里程碑重排：spike 前置 | 历史（见 roadmap） |
| D21 | 生态证据缺口记录 | 历史 |
| D22 | plan 幂等与 Dead/Unconfirmed 复活 | 部分（v2 用 `write_intents` 与只读对账） |
| D23 | `multimedia/log` 两前缀都注册，`mooc-ans` 为默认 | 现行（`src/proto/endpoints.rs`） |
| D24 | 上报参数照播放器逐字抄，`videoFaceCaptureEnc` 必带 | 现行（字段顺序锁定） |
| D25 | enc 与拼接顺序锁进 4 个向量 | 现行（`enc_vector` 测试） |
| D26 | 上报响应以 `isPassed` 为唯一必需键，`playTime` 可缺 | 现行（`parse_report`） |
| D27 | 真账号探针预算按跳计，9010 即停跑 | 历史纪律（真账号验证沿用） |
| D28 | notice 五键归一与读侧 JSON 形状 | 部分（旧读命令已由 v2 命令面取代） |
| D29 | `courses.active` 收窄为「本周有课」 | 现行（旧读命令已移除） |
| D30 | 账号级读节流（M3 前） | 细化于 D34；冷却由 D47 取代 |
| D31 | 读侧 9010/未登录中止整条，其余错误单课聚合 | 历史；v2 读命令逐命令处理 |
| D32 | 单根目录与写集白名单 | 现行（TempRoot + 单数据目录） |
| D33 | 删除 `out/` 与用户产物落点 | 现行（临时目录 / CAS） |
| D34 | AccountGate 六类预算与 strikes | 现行骨架；预算见 architecture §3.1 |
| D35 | 零参数即答案 | 部分废止（无 TUI；帮助保留；退出码走 D55） |
| D36 | engine 不依赖 proto，执行器在 run 层 | 历史 |
| D37 | 写侧两段式与 pending intent | 现行（`--dry-run`/`--yes` + `write_intents`） |
| D38 | 验证码自动处置 | 废止（D49，继而 D63） |
| D39 | TUI 三列 + 快照启动 | 废止（D52） |
| D40 | 退出码重定 | 数值被 D55 取代 |
| D41 | 读侧 SQLite 快照缓存 | 部分修订；v2 无读快照缓存表 |
| D42 | AI 适配层 `src/ai` 与 `ZErrorAnswerer` | superseded（D52） |
| D43 | 三入口共用 `AnswerService`，Agent 走 CLI 契约 | superseded；`--json` 方向由 D54 继承 |
| D44 | `QuestionBundle` 多模态归一化 | superseded（改用 asset-manifest） |
| D45 | ZError 缺陷与硬依赖 | superseded（历史证据） |
| D46 | AI 答案先进 draft | superseded（D59/D61 answer-set + 两段式） |
| D47 | 风控五步，删全局冷却 | 现行（退避与暂停语义） |
| D48 | `rate_state` 语义与七张表 | 部分修订（v2 9 表） |
| D49 | 9010 端点退避与 `CaptchaSolver` | superseded（D63 交接契约） |
| D50 | 退出码 8 改义 | superseded（D55） |
| D51 | 写集与命令面补 AI | superseded（D52/D56） |
| D52 | xxt 是协议适配层，不是答题大脑 | 现行核心边界 |
| D53 | schema 是一等交付物 | 现行 |
| D54 | stdout/stderr 契约 | 现行 |
| D55 | 退出码重定 | 现行数值以 v2 `error.rs` / architecture §5.3 为准 |
| D56 | 临时文件与 asset 物化 | 现行 |
| D57 | question-set 字段级 | 现行 |
| D58 | asset-manifest 字段级 | 现行（契约在 xxt-core） |
| D59 | answer-set 字段级 | 现行 |
| D60 | 附件上传与答案嵌入 | 现行（真实上传未验证） |
| D61 | 两段式在新契约下的形态 | 现行（preview / yes / intent / 回查） |
| D62 | 刷课改为外部答案注入 | 现行（`waiting(answer)`） |
| D63 | 验证码改成交接契约 | 现行（默认 `agent` 人工交码） |
| D64 | 考试复用同一契约，提交映射不承诺 | 现行边界 |
| D65 | 七张表与模块划分 | 修订：v2 9 表、无 `ui_state` |
| D66 | AI 实践只做取证；ZError / TUI 处置 | 现行边界 |
| D67 | 命令命名（homework / study / files / submit / captcha / temp） | 现行（30 条命令，旧别名移除） |
| D68 | 填空编号只信真实输入控件 | 现行（`blank_count` 校验） |

## 关联

- v2 设计契约：[ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)
- v2 实现结构：[architecture.md](architecture.md)
- 当前状态：[implementation-status.md](implementation-status.md)
- 历史里程碑：[roadmap-prd.md](roadmap-prd.md)、[m1-spike.md](m1-spike.md)、[implementation-plan.md](implementation-plan.md)

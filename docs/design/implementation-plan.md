# xxt Agent-first 实施计划（R3，历史）

> **历史文档。** 本计划及原 `docs/design/tickets/agent-first-v1/` 的 16 张票属于 R3（2026-12-09）实施批次，已被 v2 设计 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)、现行结构 [architecture.md](architecture.md) 与 [implementation-status.md](implementation-status.md) 取代。原 16 个 ticket 文件的内容已压缩合并到本文（原文件已删除），保留作追溯；文中的 `schemas/`、`src/contract`、`src/app`、`pending_writes`、`rate_state` 等路径与表名属于 R3 设计，不要再按它们新增代码。现行实现以 architecture.md 与源码为准。

- 日期：2026-12-09。基线：设计定稿 commit `5567316`；当时代码停在 M0/M1/M2（`082d2f1`），无契约类型、无 `schemas/`、无 Temp 根、无 Gate。
- 上游：R3 `architecture.md`、[roadmap-prd.md](roadmap-prd.md)、[decisions.md](decisions.md)（D0–D67）。后续 v2 决策见 decisions.md 与 ai-core-architecture-proposal.md。

## 1 目标与可观察结果

| 主线 | 可观察结果（R3） | 涉及票 |
|---|---|---|
| Agent contract | 恰好 11 份 schema；每个 `--json` 输出落在 schema 内，失败为 `xxt.error/v1`；错误类别到退出码统一映射（12 个非 Ok 类别，11 个非零数值）；warning 只走 stderr | A1、B3、C1、C2 |
| 协议一致 | homework 读写字段来自页面 / fixture；无证据字段标未验证；`submitForm` 15+2N 字段、`uploadEnc`、`/work/validate` 三态、回查响应 | A4、A5、B1、B2、B4 |
| 风控 | 六类预算假时钟断言；9010 只写命中端点退避（60 s 起翻倍、上限 1800 s、24 h 归零）；写请求不重放；三条读路径每请求在 Permit 期内 | A3、B1、B4、B5、B6 |
| 自动化 | questions → files → 校验 → submit → 回查五步可跑；study 遇 quiz 暂停并可用外部答案恢复；`temp clean` 可清 | B1–B7、C1、C3 |

范围外：TUI、ZError、内置模型、`xxt ai`（D52/D66）；学习侧端点实现（M1 证据不足）；OCR / 滑块自动过（D63）；新 crate / 新 bin。`xxtd` daemon、`exam` 组与四类 study runner 留到后续里程碑。

## 2 实施原则

1. **tracer bullet 先于广度**：每票至少有一条命令或测试从输入走到可观察输出（A1 的子弹是 `whoami --json`）。
2. **宽阔改造走 expand-contract，退出码例外**：命令名可用别名过渡；退出码共用一张表，A1 一次切到新码表。
3. **并行为 lane ownership 服务**：一票一主 lane，跨 lane 只读；同 wave 改同一文件须拆票或固定合并序。
4. **schema 与 fixture 先行**：契约与 golden fixture 在 A1 就位；协议字段先出 fixture 再出代码，写不出 fixture 就标未验证。
5. **协议事实优先**：参考实现查不到的端点 / 参数 / 取值一律标未验证。

## 3 Ticket 摘要

| 编号 | 标题与交付 | Blocked by | Wave | 验收要点 |
|---|---|---|---|---|
| A1 | 契约骨架：11 份 schema、contract 类型、错误信封、退出码、输出助手、golden harness | 无 | 1 | `contract_roundtrip`、`schema_reject`、`exit_codes`、`command_surface`、`json_purity` 通过；`whoami --json` 先走通 |
| A2 | 临时根与 asset 存储：内容寻址、物化、权限、`temp clean` GC 底座 | 无 | 1 | 固定 TempRoot、sha256 寻址、权限与配额测试；产物只落临时根 |
| A3 | 风控基础件：端点分类、六类预算、`rate_state`、端点退避、假时钟 | 无 | 2 | `gate_clock` 通过；9010 只写命中端点退避；并发读改写用 `BEGIN IMMEDIATE` |
| A4 | 读侧协议字段：options `key` 与 `label`、assets、children、正文规范化 | 无 | 1 | `parse_fixtures` 覆盖页面实证字段；不碰 endpoints |
| A5 | 写侧协议字段：`submitForm` 抽取、`uploadEnc`、`/work/validate`、提交与回查响应 | A4、A3 | 2 | `write_form` 通过；字段顺序与页面一致 |
| A6 | 引擎生命周期前置：`JobRecord` 扩列、`AnswerQuery` 扩键、quiz 暂停边 | 无 | 2 | 状态机与暂停边界测试通过 |
| B1 | `homework questions`：输出 question-set | A1、A4 | 3 | 结果过 `question-set.v1`；无写请求 |
| B2 | `homework files`：输出 asset-manifest 与部分失败退出码 7 | A1、A2、A3、A4 | 3 | 部分失败仍出 manifest，退出码 7 |
| B3 | answer-set 校验：`validate_static` / `validate_target`、artifact 检查 | A1、A4 | 2 | 坏答案 / 错 target / 缺失附件被拒 |
| B4 | 附件上传：流式、`objectid` 提取、嵌入 HTML | A2、A5 | 3 | `upload_stream` 通过；单次不重试 |
| B5 | `homework submit`：两段式、intent 先行、以回查为准 | B1、B3、B4、B6、A3 | 4 | `submit_commit` 通过；Accepted 回读才 Submitted |
| B6 | 验证码交接：challenge 与 120 秒窗口 | A1、A2、A3、A5 | 3 | `captcha_handoff` 通过；challenge 单模型 |
| B7 | 学习侧生命周期：job 状态、pending、checkpoint 续跑 | A1、A2、A3、A4、A6、B3 | 4 | `study_external_answer` 通过；暂停 / 续跑不丢进度 |
| C1 | canonical 命令面：迁移、别名退役、附录 B 收口 | B1–B7 | 5 | 命令表与架构一致，旧名全部收口 |
| C2 | 契约硬化：拒收、11 份往返、纯度、退出码矩阵（仅 homework 侧） | A1、B1–B7 | 5 | `schema_reject`、`json_purity`、`exit_codes` 全过 |
| C3 | 端到端：八步链条、写集审计、Gate-2 判决 | C1、C2、B1、B2、B4、B5、B6、B7 | 6 | `cli_e2e` 通过；写集只含允许路径 |

原始依赖中 A1→A5、A4→A5、A3→A5；A3 / A6 无前置；B4 不依赖 A3；C3 另含 C1/C2。原 ticket 状态均为 ready-for-agent / blocked，随 R3 收口与 v2 重写已失效，不再维护。

## 4 Wave 与完成定义

| Wave | 票 | 目的 |
|---|---|---|
| 1 | A1、A2、A4 | 契约、临时资产、读侧字段并行；其他票依赖其类型 / 路径函数 |
| 2 | A3、A5、A6、B3 | 风控、写侧字段、生命周期、答案校验 |
| 3 | B1、B2、B4、B6 | questions / files / 上传 / 验证码交接 |
| 4 | B5、B7 | submit 两段式与学习侧生命周期 |
| 5 | C1 ∥ C2 | canonical 命令面与契约硬化并行 |
| 6 | C3 | 端到端与写集审计 |

- **Gate-1（Wave 1–4）**：`homework questions`、`homework files`、`homework submit` 三条命令可用；六类预算与端点退避可测；11 份 schema 与退出码表定稿；4 主线判定测试全绿。
- **Gate-2（Wave 5–6）**：命令面收口为 canonical 名（别名退役）；`cli_e2e` 八步链条通过；写集审计只包含清单文件；`temp clean` 可清；`control` 表零读写未变。

## 5 与简报的偏离（9 条）

1. A1 一次落 11 份 schema，不按命令拆票。
2. A3 独占 schema 变更，一次迁到 `SCHEMA_VERSION=5`（当时目标；v2 现行版本为 2，表 9 张）。
3. A4 不碰 endpoints，A5 独占写侧端点常量。
4. 端点分类落在 `class.rs`，不给端点结构加字段。
5. Wave 5 为 C1 ∥ C2，Wave 6 为 C3。
6. quiz 暂停保持 `captcha` / `manual` / `window` 三值，不新增第四值。
7. C2 只做 homework 侧契约硬化，不扩 study。
8. `temp clean` 按 mtime 与目录白名单清理。
9. B3 拆 `validate_static` / `validate_target` 两个入口。

风险与缓解：协议证据不足的字段先 fixture 后代码；跨进程状态变更集中在 A3 与单写者；退出码切换一次完成避免双码并存；写请求失败一律回查，不重放。文件所有权按票分 lane，减少并发写同一文件。

## 6 后续里程碑与未决

- M4 余下：study 四类 runner（video/audio/document/read）、事件推送 `watch`。
- M5 契约硬化扩展、M6 daemon（后被 v2 `serve` / `__worker` 取代）、M7 exam（v2 删除考试 assist；考试听力页与音频下载并入物化取证）。
- 未决问题：学习侧端点证据、作业提交回查细节、验证码窗口与自动续跑、真账号验收节奏（详见 roadmap-prd.md §12 与 [m1-spike.md](m1-spike.md)）。
- 现行落地结果与真实账号验证 / 未验证项见 [implementation-status.md](implementation-status.md)；现行架构与 30 命令、9 表、错误码见 [architecture.md](architecture.md)。

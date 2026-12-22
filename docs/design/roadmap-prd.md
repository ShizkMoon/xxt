# xxt Roadmap PRD（历史摘要）

> **历史文档**。R3 定稿（2026-12-08）原文已压缩为摘要；现行设计见 [ai-core-architecture-proposal.md](ai-core-architecture-proposal.md)、[architecture.md](architecture.md)，实现与验证见 [implementation-status.md](implementation-status.md)。本文保留里程碑、验收方法学与历史变更记录，不再代表现行路线。

- 上游（历史）：[decisions.md](decisions.md)（R3 决策，权威）、architecture.md、`docs/input/REDESIGN-v1.md`（草案，只读输入）、scout 全量勘察。
- 冲突裁定顺序（历史）：decisions.md > 本文 > 草案。
- 施工图：[implementation-plan.md](implementation-plan.md)（ticket 拆分、wave 排期、文件所有权矩阵）。

## 0 里程碑总览（R3 计划）

| 里程碑 | 交付物 | 依赖 | 结果 |
|---|---|---|---|
| M0 | workspace 3 package 编译通过；登录与 5 条命令可用；FakeTransport 与 fixture 框架就位 | 无 | 已落地（v2 改为 2 package + 1 bin）；真账号 login / whoami / courses parity 36/36 一致 |
| M1 | 刷课协议五个未知项各有实测结论；引擎默认值与 `study probe` 定稿 | M0 | 部分：上报 200、参数集与 enc 锁定、响应契约锁定；`isdrag` 最终取值与 legacy 前缀未验证，详见 [m1-spike.md](m1-spike.md) |
| M2 | 读侧 15 条命令全量可用，`--json` 与旧 `xxt` 键集 diff 为空 | M0（与 M3 并行） | 部分：首轮 7/13 行对上，progress 撞 9010 后停跑，见 [acceptance/20261207-M2.md](acceptance/20261207-M2.md)；v2 读命令面重做 |
| M3 | 作业 Agent 契约与写侧：question-set / asset-manifest / answer-set 三份 schema，dry-run 与旧 `xxsubmit` 键集 diff 为空，低风险真提交往返 | M0（与 M2 并行） | 契约与离线实现落地；真实作业提交未验证 |
| M4 | 引擎 v1：五类任务点、8 态状态机、checkpoint；quiz 无外部答案暂停并出 question-set，`study answer` 可恢复 | M1、M2（quiz 另需 M3） | v2 以 runs 状态 + 租约 / checkpoint / 写幂等实现；五类任务点已落地 |
| M5 | 契约硬化：十一份 schema、拒收测试、asset 物化与 gc、验证码交接、退出码按 D55 收口 | M3、M4 | 已落地（v2 契约 33 个错误码；schema 由 `xxt schema` 派生） |
| M6 | `xxtd` 时间窗内消化队列，control 表可暂停，`study status --json` 可见进度 | M5 | 被 v2 `xxt serve` / `__worker` 取代，`xxtd` 删除 |
| M7 | 考试 questions / assets / answer 复用同一契约，assist 走 optional feature 并 dry 演练；提交映射标未验证 | M6（顺序依赖） | 未落地；考试、AI 实践等核心外项保持原状 |
| M8 | 平台侧 AI 实践协议结论或「不可行」，全程标注协议未发现；xxt 不产出 AI 命令 | M7（顺序依赖） | 只做取证；协议未发现，`xxt` 不排答题链 |

依赖分技术依赖与顺序依赖（D20）；M7 / M8 只是顺序依赖，考试读侧只需 cookie 注入，平台 AI 实践只需带 cookie 客户端。

## 1 排序原则（历史）

- **最难未知先行**：`isdrag` 取值与 `multimedia/log` 前缀两项生态矛盾决定引擎代码形状；spike 前置于引擎，避免前两个里程碑的注册表、默认值、pacing 常量返工（D20）。
- **判断与实现分开**：M1 五个未知项在真账号上 2–4 小时可结案，不需要代码结构。
- **平台侧 AI 实践排最后且只做取证**：「AI 实践」任务类型在全仓库与公开 15 个项目中零端点证据，允许产出「不可行」（D15、D66）；xxt 自己不排答题链里程碑，没有模型调用就没有模型联调、超时预算与密钥管理（D52）。

## 12 验收方法学（沿用）

### 12.1/12.2 parity

- 环境：`XOLD=xxt`（`xuexitong-cli 2.0.0` 的 console script，入口 `xuexitong_mcp.cli:main`），`XNEW=target/debug/xxt`，M0–M3 期间新产物不进 PATH，避免撞名；jq 用于比较。
- parity 成立 = 键集 diff 为空；值不比对（课程数、截止时间、uid 随账号变化）。命令名两侧不同（D67）：第一个参数旧名，第二个新名。新面把列表包进 `xxt.operation-result/v1` 的 `data.items`（D53），`keyset` 取元素键集，两种外形都能比。
- 归一化：时间统一 `YYYY-MM-DD HH:MM`；null 保留键；数组取所有元素键并集。
- 例外三处：`account status` 以旧 `xxt` 形状为基准并追加 `login_ok` / `name`（`--probe`）；`homework list` 与 `exam list` 用子集判定（旧键集必须是新键集子集）；`homework submit --dry-run` 不比键集，按 M3 语义映射核对（D61）。
- 新增键允许但需在 decisions.md 追加理由；删除键或改名一律失败。

### 12.3 真账号测试纪律

1. dry-run 先行：写命令先 `--dry-run --json`，人工核对 `target`、`questions[].planned`、`uploads`。
2. 低风险单课：只用可重交或已过期可重做的课，单账号，不并行两个账号。
3. 一次一个变量：spike 每次只换 `isdrag` 或 prefix 一个维度，同时换则结论不可归因。
4. 观察 24h：真提交后 24 小时内跑一次作业信息核对得分与状态未被改判。
5. 出错即停：命中 9010 当天停跑；验证码当场交接，不靠等冷却，写请求不重放；同一端点再次命中就把探测间隔翻倍（D47、D63）。
6. 留档：每次真账号验收写 `docs/design/acceptance/YYYYMMDD-Mx.md`，含命令、响应摘要、结论、是否触发风控。

### 12.4–12.6 门槛（历史）

- 退出码按 D55 收口（现行 11 个非零数值、12 个非 Ok 类别见 architecture §5.3）。
- 合并门槛：测试、格式化、静态检查通过；契约拒绝路径有测试；真账号证据与未验证项明确记录。
- 完成判据：复现命令、真实页面 fixture / 低风险真账号验证、文档回填；验证失败回退到上一里程碑。

## 11 未验证清单汇总（历史）

原表 25 项中，与现行实现相关的结论已并入 [implementation-status.md](implementation-status.md)「未验证与明确降级」；历史协议未决项保留在 [m1-spike.md](m1-spike.md)。与 v2 已无关或已被取代的项（xxtd、TUI、AI 实践命令、旧 read 命令 parity）不再跟踪。

## 变更记录

- 2026-12-08：R3 定稿（Agent-first 契约重写）。
- 2026-12-21：实现后变更，29 条命令、9 表、33 错误码、Document / Reading 上报、题型 19、`audio_mode=transcribe`、checkin 三命令、`homework.result`、antispider、`xxt mcp`、cookie 导入、D60 等陆续落地（历史状态，已被 v2 文档取代）。
- 2026-12-22：当前 30 条 Agent 命令、`homework.result`、MCP、通用 antispider、旧 quiz checkpoint 迁移 CAS、worker 租约重新观察、`[study.video]` 默认 `fast`、D60 / cookie 导入 / 纯读 challenge / Docker 实机验证等同步；测试计数改由 [implementation-status.md](implementation-status.md) 占位，待协调者全量门禁回填。

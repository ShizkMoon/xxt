# 实现进度快照

更新时间：2026-12-09。用途：把当前实现状态、分支边界和下一次接手点写死在仓库里。此文件是状态记录，不替代 ticket。

## 总状态

- `main` 已包含 Wave1 与 Wave2 的完成代码，基线提交为 `e3c891f`。
- Wave3 四路（B1/B2/B4/B6）已经实现并分别提交在独立分支，**尚未合并进 main**。
- 当前没有可执行的端到端真网验证；所有结论以离线 fixture、fake/replay transport、脚本化 HTTP mock 为准。
- B4 最后一个提交是 WIP：代码已落库，但新增边界的测试和文档还没补完。

## 已并入 main 的内容

| 范围 | 状态 | 说明 |
|---|---|---|
| A1 契约骨架 | 已并入 | JSON envelope、schema、退出码、CLI 基础形状 |
| A2 临时资产存储 | 已并入 | Temp 根、sha256 内容寻址、物化/校验/清理 |
| A3 风控基础件 | 已并入 | endpoint 分类、scope canonicalization、AccountGate、rate_state |
| A4 读侧协议字段 | 已并入 | 课程/作业/媒体/题目解析字段对齐 |
| A5 写侧协议字段 | 已并入 | 写侧表单、hidden、enc、captcha 相关字段 |
| A6 engine 生命周期 | 已并入 | answer-set 生命周期与状态边界 |
| B3 answer-set validation | 已并入 | 答案包静态校验、choice key membership |

## Wave3 分支状态

| 票 | 分支 | HEAD | 状态 |
|---|---|---|---|
| B1 homework questions | `pi-subagents/b1-homework-questions-5ce1880-8899-s0-t0` | `8e4b1319f` | 已实现并加固；初审无 P0/P1；可进整合 |
| B2 homework files | `pi-subagents/b2-homework-files-ba826ab-338d-s0-t0` | `39d31dc9a` | 已实现、加固并收口；可进整合；CLI 接线仍缺 |
| B4 artifact upload | `pi-subagents/b4-artifact-upload-7c56477-42ce-s0-t0` | `094ec4743` | 主体完成；最后提交是 WIP，文件名/objectid 边界代码已写但测试文档未补 |
| B6 captcha handoff | `pi-subagents/b6-captcha-handoff-c3bfe62-2e21-s0-t0` | `bf91c9934` | 已实现、加固并收口；可进整合 |

四个 worktree 在收尾时均为 clean，没有未提交文件。

## 已验证事实

- B1：五步链路、每请求 acquire、per-question recovery、stdout 单对象 + stderr warning + exit 7 均有测试；HEAD `8e4b1319f` 的报告记录 workspace/fmt/clippy 全绿。
- B2：staging→bytes→materialize→verify、Auth/Captcha 整批 fatal、202/429 单次重试、失败路径 cookie 持久化都有测试；HEAD `39d31dc9a` 的报告记录测试通过。
- B4：8MiB 流式上传、200MiB 边界、multipart、objectid、HTML 嵌入、Binary 闸门、单发语义有测试；HEAD `5cc2c67` 时 workspace 281 条测试通过。WIP commit `094ec4743` 只完成新增边界代码和既有回归，新增边界测试未写。
- B6：验证码图片/回答、control_kv 原子 take、profile 键空间、enc 落库、verify/code 归 Write、reason 刷新都有测试；HEAD `bf91c9934` 的报告记录 workspace 295 条测试通过。

## 下一次接手必须先做

1. 合并 Wave3 四路分支。预期冲突点：`src/app/mod.rs`、`src/cli/mod.rs`、`src/main.rs`、`src/cli/exit.rs`、`src/store/mod.rs`、`Cargo.lock`。
2. 合并后统一收口 Store 访问器：B1 里临时用 raw rusqlite 读 profiles 的缝要替换成统一 Store API；B2/B6 的 `profile_id` 实现只保留一份。
3. 把 B2 的 app 层接进 `homework files` CLI，并复用 B1 的 `PartialOutput` 出口。
4. 补完 B4 WIP：文件名/objectid 边界测试、Replay `send_stream` 测试、内存测试注释、ticket/architecture 文档同步。
5. 合并后跑 `cargo fmt --all`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`。
6. 然后才进入 B5 homework submit 与 B7 study lifecycle。

## 明确未做

- 没有对真实学习通账号做端到端验证。
- 没有实现 B5 提交链路。
- 没有实现 B7 刷课生命周期。
- 没有实现 canonical command migration、contract hardening、E2E integration 三张 C 票。
- 没有合并 Wave3 到 main；push 时保留分支边界是为了不丢失并行 worktree 的实现与审查上下文。

# C3 端到端集成与关门验收

- 编号：C3
- Wave：6
- 里程碑：M3

## What to build

一条命令链从零跑到交作业完成，全程只用采集到的真实页面，不碰真站。

可观察行为：

1. `tests/cli_e2e.rs` 用 `assert_cmd` 起真实二进制，`--replay <fixture>` 指向采集页，跑完整链条：
   - `whoami --json`：退出码 0
   - `homework questions <课程> 1 --json`：退出码 0，结果过 `question-set.v1`
   - `homework files <课程> 1 --json`：退出码 0，结果过 `asset-manifest.v1`
   - `homework submit <课程> 1 --input answers.json --dry-run --json`：退出码 0，零 POST
   - `homework submit <课程> 1 --input answers.json --yes --json`：退出码 0，`verification.state` 与 mock 回查一致
   - `study start <课程> --json` → `study pending --json` → `study answer --input answers.json --json`：最后一步断言退出码 2 且 stderr 含 `--answers`。E2E 每步是独立进程，`study start` 退出后没有存活 worker，B7 第 4 条把这条路径定成码 2 加提示；断点续跑由 `study start --answers` 覆盖，在 B7 的 `study_external_answer` 里断言，不在这条链里改语义。
   - `captcha image --json`：退出码 8，从 stdout 取 `challenge_id`，写进临时目录下的 answer 文件；`captcha answer --input <tmp>/captcha-answer.json --json`：退出码 0。`challenge_id` 是运行时 uuid（B6 第 1 条），fixture 只存 `text` 字段，不能写死。
   - `temp clean --json`：退出码 0
2. 每一步断言退出码、schema 版本、关键字段，不是只断言「能跑」。
3. 同一链跑两遍，第二遍的 `pending_writes` 行为符合「写不重放」：没有新增写请求。
4. 写集审计：整条链在 CWD 下零新增文件；`$XXT_HOME` 下只有数据库与临时根。
5. Gate-2 清单脚本化：命令面、schema 清单、退出码表、写集四项各一条命令，全绿才算关门。

第 5 条让「关门」变成可执行的判决，而不是一次人工阅读。

## Blocked by

C1（命令面定型）、C2（契约与纯度测试就位），以及 B1 至 B7

## Lane / write ownership

允许写：

- `tests/cli_e2e.rs`（新）
- `tests/fixtures/e2e/**`（新，采集页与输入答案）
- `scripts/gate2.sh`（新，或 `tests/gate2.rs`；优先 Rust 测试，避免新增脚本语言依赖）
- `docs/design/implementation-plan.md` 的「完成定义」一节（只补实测结果，不改判据）

禁止写：`src/**`、`crates/**`、`schemas/**`。E2E 发现的产品缺陷开票回对应 B/C 票，不在本票顺手改。

## Parallelism

Wave 6 单票串行，无并行对象。

## Acceptance criteria

- [ ] `cargo test -p xxt --test cli_e2e` 通过，八步链条全绿，其中 `study answer` 一步按码 2 断言、`captcha image` 一步按码 8 断言
- [ ] `cargo test -p xxt --test cli_e2e -- --nocapture` 的产物目录里，每一步 stdout 单行可解析
- [ ] 二次运行：`homework submit --yes` 的请求日志里写请求计数为 0
- [ ] 写集审计：跑前跑后 `git status --porcelain` 在仓库内为空（fixture 目录除外），CWD 无 `out/`
- [ ] Gate-2 四项检查全绿：
  - [ ] 命令面与 `architecture.md:1408-1452` 逐项相等
  - [ ] schema 文件数 = 11 且无表外 `schema_version`
  - [ ] 12 个码与 13 个 `error.type` 各有触达用例
  - [ ] 写集审计通过
- [ ] `cargo test --all` 与 `cargo clippy --all-targets -- -D warnings` 全绿
- [ ] `docs/design/implementation-plan.md` 的完成定义一节里，Gate-2 四行都标为通过并附命令

## Deliverables

1. `tests/cli_e2e.rs`：八步链条，`assert_cmd::Command` + 临时 `XXT_HOME` + replay 目录。
2. `tests/fixtures/e2e/`：`work-list.html`、`dowork.html`、`cdn-200.bin`、`answers.json`、`captcha.png`、`captcha-answer.text`（只含 `text` 字段的值，`challenge_id` 由测试从 `captcha image` 的 stdout 取到后写入临时文件）。
3. `tests/gate2.rs`：四项判决，失败时打印差异（命令表 diff、schema 数量、缺的退出码）。
4. 计划文档里 Gate-2 的实测结果回填。

## Protocol facts / unknowns

- 现有 replay 机制只在 debug 构建存在（`src/cli/mod.rs:26-33`），E2E 用 debug 构建跑，release 下该旗标不存在，测试不依赖它出现在帮助里。
- 采集页 fixture 来自参考实现 `tests/` 下已采集的真实页面。

未验证：`homework files` 的 CDN 响应能否用本地文件 replay。若 replay 层只覆盖 HTML，则在 E2E 里把 CDN 请求指向本地 `TcpListener`，本票实现该适配，不改生产代码。

## Status

blocked

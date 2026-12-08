# C1 canonical 命令面迁移

- 编号：C1
- Wave：5
- 里程碑：M3

## What to build

命令面收敛到一份 canonical 表面，旧名只留一层带提示的别名，弃用期结束就消失。

可观察行为：

1. 设计文档 `architecture.md:1408-1452` 中属于 M3 的每条命令都真实存在，且参数与表一致。多一条、少一条、参数名不同都算未完成。`exam` 组四行不注册，M7 动工时新增该组要另开票（`docs/design/implementation-plan.md §10`）。
2. `architecture.md:1383-1406` 迁移表的每一行都成立：旧名可跑，stderr 一行 `warning: <旧名> 已弃用，等价 <canonical>`，`--json` 时 stdout 仍只有一份合法对象。
3. `architecture.md:1454-1461` 列出的删除命令不存在，调用时退出码 2，`error.message` 给出 canonical 等价物。
4. 全部子命令的 `--help` 能出，且不出现「已弃用」字样混进 canonical 条目。
5. `download --out` 的缺省值不再是 `out`（CWD 写入），改为临时根下的下载目录。
6. 实例化路径不再接受旧 `hw`、`brush` 顶层命名空间作为 canonical：内部代码里的 `cli/brush.rs` 若仍有必要，只作为 `study` 的实现细节，命令面不暴露。

第 5 条是 A2 的「CWD 零写入」在最后一处的落点：命令面缺省值本身就制造了写入，只能在命令面改。

## Blocked by

B1、B2、B3、B4、B5、B6、B7（七张票的 CLI 面都在此收口）

## Lane / write ownership

允许写：

- `src/cli/mod.rs`（整体重写命令树）
- `src/cli/read.rs`（别名与删除映射、`download` 默认值）
- `src/app/read.rs`（只补 gate `acquire` 调用点，不重排读侧流程）
- `src/cli/account.rs`（只改分派入口）
- `src/cli/homework/**`、`src/cli/study/**`、`src/cli/captcha/**`（只加别名或调整可见性，不改行为）
- `src/main.rs`（分派表跟随）
- `docs/design/implementation-plan.md` 附录 B（写入实际迁移映射）
- `tests/command_surface.rs`（新）

禁止写：`src/app/**`（除 `src/app/read.rs` 的 gate `acquire` 调用点）、`crates/**`、`src/contract/**`、`src/store/**`、`docs/design/architecture.md`。架构文档与实现不一致时提 issue，不以代码为准改文档。

## Parallelism

Wave 5 与 C2 并行。写集不重叠（C2 只碰 `tests/**`、`schemas/**`、`src/contract/**`），但两者都要跑全量测试，合并顺序 C1 → C2。

## Acceptance criteria

- [ ] `cargo test -p xxt --test command_surface` 通过：
  - [ ] 对 `architecture.md:1408-1452` 的 M3 行做参数化断言，`Cli::try_parse_from` 全部成功
  - [ ] 每条删除命令返回退出码 2，message 含 canonical 名
  - [ ] 每条别名在 `--json` 下 stdout 是单个合法对象，warning 只在 stderr
- [ ] `cargo run -q -- homework questions --help` 退出码 0；`cargo run -q -- hw-ls foo --json` 退出码 0 且 stderr 有弃用提示
- [ ] `cargo run -q -- hw-ls foo 2>/dev/null | jq -e . >/dev/null` 的 stdout 合法性成立（JSON 模式）
- [ ] `cargo run -q -- download foo --id 1` 在 CWD 下不产生 `out/` 目录
- [ ] `cargo run -q -- --help` 的顶层子命令列表与文档表格逐项相等（脚本比对）
- [ ] 附录 B 行数等于 18（迁移表行数），且每行三个字段：旧名、canonical、处置（别名 / 已删除）；未注册的 `exam` 组在表下用一行说明标注 M7
- [ ] `progress` 全量扫描走同一 gate `acquire`：`tests/command_surface.rs` 或新增集成断言里，扫描发出的每个 HTTP 请求都落在某个 `Permit` 生效期内，且不另开旁路
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. 重写后的 `src/cli/mod.rs` 命令树：十个组（`account`、`course`、`notice`、`schedule`、`cloud-drive`、`homework`、`study`、`captcha`、`task`、`temp`），加顶格 `login`、`whoami`、`doctor` 三条，`exam` 留空。
2. `src/cli/read.rs` 的别名层：一张静态表驱动 warning，避免逐条复制粘贴。
3. `tests/command_surface.rs`：命令面快照测试，用 `clap` 的 `Command::debug_assert` 与参数化 `try_parse_from`。
4. `docs/design/implementation-plan.md` 附录 B：实际执行的旧名 → canonical → 处置三列小表。

## Protocol facts / unknowns

- 设计文档的命令表是权威（`architecture.md:1408-1452`），迁移表 18 行在 `:1387-1404`，删除命令 6 条在 `:1456`（`xxt ai`、`xxt ai ask`、`xxt aipractice`、`xxt ui`、`hw upload`、`hw audio`）。附录 B 只对应前一张表的 18 行；删除命令不单独占表行，在 `:1456` 一节里逐条列出。
- 现存 `hw-ls` / `hw-info` 两个弃用别名已在代码里（`src/cli/read.rs:257,263`），warning 文案与文档一致，本票沿用同一措辞。

未验证：`invalid` 参数名变更后旧脚本的兼容性不在本批承诺范围。别名只保证能跑与 stdout 合同相同，不保证 `--help` 文案一致。

## Status

blocked

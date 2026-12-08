# C2 契约硬化：拒收、纯度、退出码矩阵

- 编号：C2
- Wave：5
- 里程碑：M3

## What to build

把 Agent 契约从「实现了」推到「破了会红」。

可观察行为：

1. 每份 schema 都有 golden fixture，且由一个测试断言 Rust 类型序列化后与 golden 逐字节相等。11 份全覆盖。
2. 拒收表的 15 行（`architecture.md:338-358`）每行至少一条反例，全部退出码 2、`error.type = "InputInvalid"`、`message` 带字段路径。
3. 每个命令在 `--json` 下 stdout 是纯 JSON：不混 warning、不混进度、不混弃用提示。失败时 stdout 只有一个 `xxt.error/v1`。
4. 退出码矩阵：`architecture.md:1158-1180` 的十二个码，每个至少一条触达路径，用参数化测试锁住；12 个码全覆盖，13 个 `error.type` 每个至少一条（`Usage` 与 `InputInvalid` 同码 2）。
5. 输入侧解析的属性测试：对 `xxt.answer-set/v1` 随机变形（删字段、加字段、换类型、错编码），解析器只返回两类结果：`Ok` 或 `InputInvalid`，不 panic、不 `unwrap`。
6. `xxt.error/v1` 与 `code` 一一对应：任意错误构造后，`error.code` 等于该 `type` 的表值，测试覆盖全部 13 个 `type`。
7. `--json` 输出里不含 `pid`、`hostname`、`elapsed`、时间戳（除 `write-result.submitted_at`）。

第 5 条是这一票的实质：契约的边界在解析器，不在文档。

## Blocked by

A1（schema 与类型）、B1 至 B7（全部命令面可用后才能扫纯度）

## Lane / write ownership

允许写：

- `tests/schema_reject.rs`、`tests/json_purity.rs`、`tests/exit_matrix.rs`、`tests/contract_props.rs`（新）
- `tests/contract_roundtrip.rs`、`tests/exit_codes.rs`（改，A1 建）
- `tests/fixtures/contract/**`（补 golden）
- `schemas/*.json`（只改 schema 文件本身，不改 `src/contract` 的类型形状；若必须改类型，回到 A1 的票）
- `Cargo.toml`（dev-dependencies：`jsonschema`、`proptest`）

禁止写：`src/app/**`、`src/cli/**`、`crates/**`、`src/contract/**`（发现契约缺陷提 issue 回 A1）。

## Parallelism

Wave 5 与 C1 并行。C1 改命令面会让 `json_purity` 的用例清单变化，合并顺序 C1 → C2，`json_purity` 的用例表从 C1 的 `command_surface` 快照派生，避免两份清单。

## Acceptance criteria

- [ ] `cargo test -p xxt --test contract_roundtrip` 通过，11 份 schema 各有 golden 且逐字节相等
- [ ] `cargo test -p xxt --test schema_reject` 通过，反例数 ≥ 15，逐条断言 `type`、`code`、字段路径
- [ ] `cargo test -p xxt --test json_purity` 通过：所有命令在 replay fixture 下 `--json` 的 stdout 单次 `serde_json::from_str` 成功，且不含禁用键
- [ ] `cargo test -p xxt --test exit_matrix` 通过，12 个码与 13 个 `error.type` 全覆盖（同码 2 的 `Usage`、`InputInvalid` 各一条）
- [ ] `cargo test -p xxt --test contract_props` 通过，`proptest` 默认 256 例，无 panic
- [ ] `cargo test --all` 全绿
- [ ] `for f in schemas/*.json; do python -c "import json,sys;json.load(open(sys.argv[1]))" "$f"; done` 全部成功，且文件数等于 11
- [ ] 文档一致性脚本：`grep -o 'xxt\.[a-z-]*/v1' -r src/ | sort -u` 的结果是文档表格的子集
- [ ] `cargo clippy -p xxt --all-targets -- -D warnings` 通过

## Deliverables

1. `tests/schema_reject.rs`：15 条反例，每条对应拒收表一行，用例名带行号后缀（`reject_unknown_field_338`）。
2. `tests/json_purity.rs`：从命令快照生成用例，断言 stdout 纯度与禁用键。
3. `tests/exit_matrix.rs`：12 个码与 13 个 `error.type`，参数化。
4. `tests/contract_props.rs`：三个 `proptest` 策略（结构变形、类型错配、编码错配）。
5. `tests/fixtures/contract/` 补齐：11 份 golden，命名 `<schema>.<v1>.golden.json`。

## Protocol facts / unknowns

契约文本：schema 清单 `architecture.md:303-315`、stdout/stderr `:323-335`、拒收 15 条 `:338-358`、错误信封 `:360-375`、退出码 `:1158-1180`。

未验证：`jsonschema` crate 对 draft 2020-12 的 `$dynamicRef` 支持程度。若某份 schema 用了它而库不支持，改用 `$ref` 平铺并把该 schema 记为已知限制。

## Status

blocked

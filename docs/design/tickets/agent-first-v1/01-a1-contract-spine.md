# A1 契约骨架：11 份 schema、contract 类型、错误信封、退出码、输出助手

- 编号：A1
- Wave：1
- 里程碑：跨 M3/M4/M5 的前置

## What to build

系统第一次出现「每个 `--json` 输出都能被一份 schema 认领」这件事。四条可观察行为同时成立才算数：

1. `xxt whoami --json` 输出一个 `xxt.operation-result/v1` 对象，stdout 只有这一个对象，stderr 为空，退出码 0。
2. 未登录时同一命令 stdout 是一个 `xxt.error/v1` 对象，含 `schema_version`、`ok`、`error.type`、`error.code`、`error.message`，`error.hint` 可选。退出码 3。
3. 参数错误（未知子命令、缺必填旗标）走 `error.type = "Usage"`，退出码 2，用法在 stderr，stdout 不出现第二种形状。
4. `schemas/` 下恰好 11 个 v1 文件，每个文件的 `$id` 与 `schema_version` 同值，`additionalProperties` 为 false；契约类型在 `src/contract`；`SCHEMA_VERSION` 常量只定义一处。

第 1 到 3 条是 tracer bullet：一条最便宜的命令先把对象、信封、码表三件事走通，C1 之后照这个形状批量迁移其余 24 条命令。第 4 条是外部 Agent 的输入面，没有它，B3 与 C2 的拒收规则无处比对。

## Blocked by

None

## Lane / write ownership

允许写：

- `schemas/*.json`（11 个新文件）
- `src/contract/mod.rs`、`question_set.rs`、`asset_manifest.rs`、`answer_set.rs`、`write.rs`、`captcha.rs`、`error.rs`（新模块）
- `src/cli/exit.rs`、`src/cli/output.rs`（新）、`src/cli/account.rs`（只改 `whoami` 的输出分支）
- `src/cli/mod.rs`：只加一行 `pub mod output;`。没有这一行 `src/cli/output.rs` 不参与编译，`emit` 就不存在；`src/cli/mod.rs` 的其余部分本 wave 冻结，A2 与 A4 不动它。
- `src/lib.rs`（只加 `pub mod contract;`）
- `tests/contract_roundtrip.rs`、`tests/exit_codes.rs`（重写）、`tests/fixtures/contract/*.json`（11 份 golden）
- `Cargo.toml`（绑定 `jsonschema` 到 dev-dependencies）

禁止写：`src/main.rs`、`src/store/schema.rs`、`src/app/write.rs`、`crates/**`。`src/cli/mod.rs` 除那一行 `pub mod output;` 外不动，`src/cli/account.rs` 之外的 CLI 文件一律不动。

## Parallelism

与 A2、A4 同 wave，三者文件集合不交。与 A3 的唯一接触面是 `ProtoError` 的变体名，A3 在 Wave 2 才动它，本票按现有八变体映射，新增 `Captcha { endpoint }` 由 A3 后续改映射。

## Acceptance criteria

- [ ] `ls schemas/*.json | wc -l` 输出 `11`
- [ ] `for f in schemas/*.json; do jq -e '.additionalProperties == false and (.$id | length > 0)' "$f" > /dev/null || echo "BAD $f"; done` 无输出
- [ ] `cargo test -p xxt --test contract_roundtrip` 通过，11 份 golden 逐个读入、序列化、再读入，字节稳定
- [ ] `cargo test -p xxt --test exit_codes` 通过，覆盖十二个码与信封的五个必填字段；`Usage` 与 `InputInvalid` 各一条 `error.type` 断言，两者同为码 2
- [ ] `grep -c '^pub mod output;$' src/cli/mod.rs` 输出 `1`，且 `whoami --json` 测试实际调用了 `cli::output::emit`（模块声明真的在编译里）
- [ ] `cargo run -q -- whoami --json | jq -e '.schema_version == "xxt.operation-result/v1" and .ok == true'` 退出码 0
- [ ] `cargo run -q -- whoami --json 2>/dev/null | wc -l` 输出 `1`
- [ ] 未登录状态执行 `cargo run -q -- whoami --json > /tmp/o.json; echo $?`，退出码 3，且 `jq -e '.error.type == "Auth"' /tmp/o.json` 通过
- [ ] `cargo run -q -- whoami --json 2>/dev/null | jq -e 'has("pid") | not'` 通过（无常变字段）
- [ ] `cargo test --workspace` 与 `cargo clippy --workspace -- -D warnings` 通过

## Deliverables

1. `schemas/` 十一份：`question-set.v1.json`、`asset-manifest.v1.json`、`answer-set.v1.json`、`write-preview.v1.json`、`write-result.v1.json`、`captcha-challenge.v1.json`、`captcha-answer.v1.json`、`captcha-result.v1.json`、`job-status.v1.json`、`operation-result.v1.json`、`error.v1.json`。字段集以 `docs/design/architecture.md:303-315`、`:377-408`、`:409-526`、`:657-687`、`:765-822`、`:994-1024`、`:1108-1146`、`:1158-1180` 为准。
2. `src/contract/`：`mod.rs` 放 `schema_version` 常量、`SchemaVersion` 枚举与统一错误；其余六个文件放类型与 serde 属性（`deny_unknown_fields`）。运行期不读 `schemas/`。
3. `src/cli/output.rs`：`emit<T: Serialize>(value: &T)` 写 stdout 一行 JSON；`note(&str)` 写 stderr；`deprecated_note(&str)` 写 stderr。所有写 stdout 的地方只走 `emit`。
4. `src/cli/exit.rs` 重写：`ExitCode` 十二值（0/1/2/3/4/5/6/7/8/9/10/130），`error_type` 返回 `error.type` 字符串（十三个 type：`Ok`、`Transport`、`Usage`、`InputInvalid`、`Auth`、`ParseDrift`、`WriteUncertain`、`AmbiguousTarget`、`PartialResult`、`Captcha`、`WaitingExternalAnswer`、`RiskControl`、`Interrupted`，其中 `Usage` 与 `InputInvalid` 同码 2），`envelope(&anyhow::Error) -> ErrorEnvelope` 产出五个字段。映射只在这一处。
5. `tests/fixtures/contract/` 十一份 golden，每份都是该 schema 的一个最小合法实例。
6. `tests/contract_roundtrip.rs`：往返稳定性；`jsonschema` crate 与手写类型结论一致（同一份 golden，两者都接受；同一份反例，两者都拒）。
7. `tests/exit_codes.rs`：十二条码各一条断言，外加 `Auth`、`Captcha`、`WriteUncertain` 三个信封字段断言，以及 `Usage`/`InputInvalid` 同码 2 的两条 `error.type` 断言（十三个 type 全覆盖）。

## Protocol facts / unknowns

本票不触网，全部字段来自设计文档。两处未定：

- `job-status` 的 `events[]` 事件名没有逐条列出（`docs/design/architecture.md:395-408` 只给了外壳）。本票按最小集合定 `queued`/`running`/`paused`/`done`/`failed`/`skipped` 六个字符串，标未验证，B7 用真实事件流校正。
- `operation-result` 的 `data` 字段形状按命令不同，本票只定外壳与三条例：`data` 必填、`data.kind` 自描述、未知字段拒收。各命令的具体键由对应票在自己的 golden 里补。

## Status

completed（Wave1：a944cf9；加固：236e37d）

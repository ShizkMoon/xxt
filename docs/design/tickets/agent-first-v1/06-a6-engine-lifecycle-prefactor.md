# A6 engine 生命周期前置：JobRecord 扩列、AnswerQuery 扩键、quiz 暂停边

- 编号：A6
- Wave：2
- 里程碑：M4 前置（B7 依赖）

## What to build

引擎第一次能表达「这个任务点在等外部答案」，而不是把它当成失败或卡死。

可观察行为：

1. `JobRecord` 带 `course_id`、`course_name`、`knowledge_id`、`jobid`、`kind` 五个字段，能一对一落进 `jobs` 表的一行（列定义见 A3）。
2. `AnswerQuery` 带 `qid`、`answer_type`、`options`（每项含 `key` 与 `label`），题库或外部答案按 qid 与选项 key 都能匹配。
3. worker 认领一个 `kind = quiz` 的任务点、`AnswerSource::lookup` 返回 `None` 时，该 job 落 `paused`，`paused_reason = manual`，同账号其它在飞 job 不受影响。
4. 该 job 从 `paused` 回 `queued` 的两条边都存在：写进答案后恢复、人工解除。两条边在状态机里是两条不同的转移，不是一条带参数的边。
5. orphan 复位把 `running` 置回 `queued`，`attempts` 不增加。只有 `failed` 才加一，达 5 进 `dead`。
6. `RunOutcome` 保持三值，quiz 暂停不改账号级结论：一个 job 等答案，其它 job 继续跑。

这一票只动 engine，不落库、不碰 CLI。trait 实现留在根 package，归 B7。

## Blocked by

None

## Lane / write ownership

允许写：

- `crates/xxt-engine/src/job.rs`、`port.rs`、`pool.rs`、`state.rs`、`orphan.rs`
- `crates/xxt-engine/tests/state_machine.rs`、`tests/pool.rs`、`tests/orphan.rs`、`tests/support/mod.rs`

禁止写：`crates/xxt-engine/src/lib.rs` 的公开导出可以加一行；其余文件只读；`src/**` 一律不写。engine 的依赖表不加任何 crate（现有只有 `thiserror`）。

## Parallelism

与 A3、A5、B3 同 wave。四票文件集合不交。A3 只读 `xxt_engine::pool::Clock`，本票不改它的签名。

## Acceptance criteria

- [ ] `cargo test -p xxt-engine --test state_machine` 通过，新增三条：`running → paused`（quiz，reason manual）、`paused → queued`（答案写入）、`paused → queued`（人工解除）
- [ ] 反例一条：`paused(reason = manual) → done` 直接转移是非法边，返回 `IllegalTransition`
- [ ] `cargo test -p xxt-engine --test pool` 通过，新增两条：quiz job 暂停时同账号另一个 job 继续到 `done`；暂停不改 `RunOutcome`
- [ ] `cargo test -p xxt-engine --test orphan` 通过，新增一条：复位后 `attempts` 不变（连续复位 10 次仍是原值）
- [ ] `AnswerQuery` 的 `options` 为空与两项两种情况各有一条测试，断言 `lookup` 收到的 qid 与选项 key 与传入一致
- [ ] `JobRecord` 的 serde 往返一条测试（用于 B7 的 `CheckpointStore` 映射）
- [ ] `cargo clippy -p xxt-engine --all-targets -- -D warnings` 通过

## Deliverables

1. `job.rs`：`JobRecord { id, course_id, course_name, knowledge_id, jobid, kind, state, paused_reason, checkpoint_secs, attempts }`；`PausedReason` 保持三值 `Captcha`、`Manual`、`Window`，不新增 `Answer`（理由见本票末段与实施计划 §11 第 1 条）。
2. `port.rs`：`AnswerQuery { qid, stem, kind, answer_type, options: Vec<QueryOption> }`；`QueryOption { key, label }`；`Answer { values, source }` 不变。
3. `pool.rs`：新增 `HopOutcome::NeedsAnswer`；事件循环在该分支只把当前 job 置 `paused(manual)`，并发事件 `Paused`，随后继续认领下一个 job。
4. `state.rs`：`LEGAL_EDGES` 补 `running → paused` 已存在时只补校验；`paused → queued` 两条边用 `PausedReason` 区分，`transition` 的签名允许带原因。
5. `orphan.rs`：`recover_orphans` 只改 `state`，不碰 `attempts`；函数注释写死这条。
6. `tests/support/mod.rs`：`MemStore` 覆盖新字段；`RecordingSink` 记录 `Paused` 事件的原因。

## Protocol facts / unknowns

本票不触网。一条设计约束要写进代码注释：`paused_reason` 的三个值来自 `jobs` 表的 CHECK（`docs/design/architecture.md:1289`），加第四值要重开迁移。等待外部答案的状态由 `kind = 'quiz'` 加 `AnswerSource` 返回空共同判定，不占原因值。

未验证：`study start` 一次运行里两个 quiz 同时暂停时，stdout 只能输出一个 question-set 的行为（`docs/design/architecture.md:1076-1080` 只说输出它）。B7 按「输出第一个，其余进 pending」实现，本票不为它加接口。

## Status

completed（Wave2：2c3affb；加固：15a018a）

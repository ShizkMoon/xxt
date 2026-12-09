# A3 风控基础件：端点分类、六类预算、rate_state、端点退避、假时钟

- 编号：A3
- Wave：2
- 里程碑：跨 M3/M4 的前置

## What to build

请求第一次要排队，而不是谁先调用谁先发。

可观察行为：

1. 每次请求前先向闸门申请一个许可。许可按端点分类发放：`Auth`、`Page`、`List`、`Media`、`Binary`、`Write` 六类，每类有自己的最小间隔、burst 与抖动。
2. 相邻两次同类请求的间隔不小于「最小间隔减抖动下界」。100 次 Page 请求在假时钟上总耗时落在 83 到 95 秒之间（期望 89.1 秒，±3σ 后取整）。
3. 节奏游标与退避落在 SQLite 的 `rate_state` 表，键是 `(profile_id, scope)`。两个进程不会同时认为「可以发」。
4. 9010 命中后只给命中的那个端点写 `backoff_until`，其它端点照常工作。连续命中三次后 `probe_after` 翻到 240 秒，上限 1800 秒；24 小时无新增命中则 `strikes` 归零。
5. 写请求仍然单发。5xx、超时、非 JSON 一律判不确定，302 到登录页判确定未写入。这条现在是对的（`crates/xxt-proto/src/transport.rs:279-341`），本票只保证它不被闸门重试逻辑破坏。
6. `ProtoError::Captcha` 带端点 id，`ProtoError::Risk` 带端点 id 与到期时刻。错误分类到退出码的映射只改模式匹配，不改码值。

这一票不出命令。`account status` 里的退避行归 C1 接线。

## Blocked by

None

## Lane / write ownership

允许写：

- `crates/xxt-proto/src/class.rs`（新）、`transport.rs`、`error.rs`
- `crates/xxt-proto/tests/transport_policy.rs`
- `src/run/mod.rs`（新）、`src/run/gate.rs`（新）
- `src/store/schema.rs`（独占）、`src/store/rate.rs`（新）、`src/store/mod.rs`
- `tests/gate_clock.rs`、`tests/store_migrate.rs`（新）
- `src/cli/exit.rs` 与 `tests/exit_codes.rs`：只允许把 `ProtoError::Captcha`、`ProtoError::Risk` 的模式改成 `{ .. }` 并补构造参数，码值一个不许动
- `src/lib.rs` / `src/main.rs`：只加 `pub mod run;` 一行

禁止写：`crates/xxt-proto/src/endpoints.rs`（A5 的）、`crates/xxt-engine/**`（A6 的）、`src/app/**`、`src/cli/mod.rs`、`schemas/**`、`src/contract/**`。

`src/store/schema.rs` 在这一票之后冻结。B5 的 `pending_writes` 与 B7 的 `jobs` 读写都按本票定下的列名写，不许再改 DDL。

## Parallelism

与 A5、A6、B3 同 wave，四票文件集合两两不交。与 A5 的接触面只有 `ProtoError` 变体名，A5 只读。与 A6 的接触面是 `xxt_engine::pool::Clock`，A3 只读该 trait，不改 engine。

## Acceptance criteria

- [ ] `cargo test -p xxt --test gate_clock` 通过，四条断言全绿：
  - [ ] 100 次 Page 请求，每个相邻间隔 ≥ 540ms（900 − 360）
  - [ ] 总窗口落在 `[83, 95]` 秒闭区间
  - [ ] 注入一次 9010 后，`rate_state` 里只有 `scope = 'endpoint:visit/stucoursemiddle'` 一行有 `backoff_until`，其余为 NULL
  - [ ] 连续三次命中后该行的 `probe_after` 为 240 秒；把假时钟推进 24 小时后 `strikes = 0`
- [ ] `cargo test -p xxt --test store_migrate` 通过：v1 库升到 v5、再次打开幂等、`PRAGMA table_info(jobs)` 的 `created_at` 类型是 INTEGER、`paused_reason` 的 CHECK 恰好三值、`pending_writes.kind` 三值、七张表齐全
- [ ] `cargo test -p xxt-proto --test transport_policy` 通过，原有 7 条断言不变，新增两条：`Captcha { endpoint }` 带端点 id；写请求在 5xx 后只发一次
- [ ] `cargo test -p xxt --test exit_codes` 通过，`RiskControl` 映射到 10，`Captcha` 映射到 8
- [ ] 抖动可复现：固定 seed 42 的两次运行产生完全相同的间隔序列
- [ ] 闸门不吞请求：`acquire` 返回的许可在 drop 后立刻释放，测试断言没有超时等待
- [ ] `cargo clippy --workspace -- -D warnings` 通过

## Deliverables

1. `crates/xxt-proto/src/class.rs`：`RateClass` 六值；`class_of(endpoint_id: &str) -> Option<RateClass>`；`scope_for(endpoint_id) -> String`，返回 `endpoint:<id>`：`'class:Page'` 这类全局 scope 只用于测试，不落库。
2. `transport.rs`：`classify` 的返回值扩成 `Verdict::{Retry, Captcha { endpoint }, Risk { endpoint, until }, LoginPage, Uncertain, Fatal}`；读请求 4/15/45 秒阶梯保留；写请求单发保留。
3. `error.rs`：`Captcha { endpoint: String }`、`Risk { endpoint: String, until: Option<i64> }`。
4. `src/run/gate.rs`：
   - `AccountGate::new(store: &Store, clock: Arc<dyn Clock>, profile_id: i64)`
   - `fn acquire(&self, class: RateClass, scope: &str) -> Result<Permit>`
   - 预算常量表 `BUDGETS: [Budget; 6]`，每项 `{ min_interval, burst, jitter }`
   - 抖动用 `with_seed(42)` 的确定性源，不加真随机
   - 退避：`probe_after` 60 秒起、连续命中翻倍、上限 1800 秒
5. `src/store/rate.rs`：`load(profile_id, scope)`、`reserve(profile_id, scope, class, next_at)`（事务内 `BEGIN IMMEDIATE`）、`note_hit(profile_id, scope, now)`、`clear(profile_id, scope)`。
6. `src/store/schema.rs`：`SCHEMA_VERSION = 5`；迁移 2 到 5 逐条写（建 `cache_page`、`cache_negative`、`rate_state`；`pending_writes` 加 `intent`；删 `answer_cache`；`kind` 与 `paused_reason` 的 CHECK 换最终值；时间列改 INTEGER）；`PRAGMA temp_store = MEMORY`。
7. `tests/gate_clock.rs`、`tests/store_migrate.rs`：见验收。

## Protocol facts / unknowns

9010 的三个可观测信号（页面实证与代码注释各一）：

1. `Location` 头含 `antispider`。
2. 最终 URL 含 `antispider`。
3. `Content-Type` 是 html 且正文去标签后同时含 `9010` 与 `验证码`（`C:/Repos/xuexitong-submit/xuexitong_submit/session.py:99-110`）。

命中后的表现是 HTTP 202 加提示页，突发限流 10 到 30 秒自愈（`README.md:182-190`，未在测试里覆盖）。

六个间隔是**本地初值，不是协议事实**。没有一条来自超星文档或可复现的限流实验。票里保留这句话，删掉它的损失是读者会把 900ms 当成服务端规则。

未验证：`rate_state` 的 `BEGIN IMMEDIATE` 在两进程竞争下的真实等待时长；本票只断言不出现双发，不断言吞吐。

## Status

completed（Wave2：fe0cebd；加固：973cfe1、ef6177a）

# A2 临时根与 asset 存储：内容寻址、物化、权限、gc 底座

- 编号：A2
- Wave：1
- 里程碑：M3 前置（B2、B4、B6 都要用）

## What to build

`xxt` 第一次有一个受控的临时根，asset 字节只落在这里，且同一份字节永远只有一条路径。

可观察行为：

1. 进程内调用 `temp_root()` 返回 `<系统临时目录>/xxt/`，环境变量 `XXT_TMP` 覆盖时返回它。四个子目录 `assets/`、`captcha/`、`probe/`、`staging/` 在首次使用时建出来。
2. 同一份字节连续物化两次，第二次返回同一个路径，文件 mtime 不变（不重写）。
3. 文件名形如 `<64 位小写 hex>.<ext>`，扩展名由 mime 推断，推断不出用 `bin`。
4. Unix 上目录 0700、文件 0600；目录已存在时也复核一次权限，不复核等于让上一次的 0777 留在盘上。
5. 物化后的读取前必须能重校验：给定路径与 sha256，字节不符时返回错误而不是返回内容。
6. 清理函数按 mtime 与目录白名单删子目录，支持 dry-run。
7. 落盘走 `<final>.tmp.<pid>` 加 rename，临时文件与目标同目录。

这一票不出命令。`temp clean` 的接线归 C1，理由是一张票不应同时定存储语义与命令面。

## Blocked by

None

## Lane / write ownership

允许写：

- `src/app/temp.rs`（新模块）
- `src/lib.rs`（只加 `pub mod temp;` 一行）、`src/app/mod.rs`（只加 `pub mod temp;` 一行，末尾追加，冲突保留双方）
- `tests/asset_temp.rs`（新）
- `Cargo.toml`（`sha2`、`mime_guess` 两个依赖）

禁止写：`src/cli/**`、`src/store/**`、`src/contract/**`、`crates/**`、`tests/fixtures/**`。

## Parallelism

与 A1、A4 同 wave。三票唯一可能的接触点是 `src/lib.rs` 与 `src/app/mod.rs` 的模块声明，各加一行，冲突保留双方。与 B2、B4、B6 是前置关系，不是并行关系。

## Acceptance criteria

- [ ] `cargo test -p xxt --test asset_temp` 通过，四条基础断言：同字节两次物化同路径；文件名是 64 位小写 hex 加扩展名；Unix 上目录 0700、文件 0600（`#[cfg(unix)]` 门控）；删掉文件后 `verify` 返回失败而不是内容
- [ ] `XXT_TMP=/tmp/xxt-a2-demo cargo test -p xxt --test asset_temp` 通过，且测试结束前根目录确实在 `/tmp/xxt-a2-demo/xxt`
- [ ] 原子写测试：物化过程中 kill 不会留下半截文件，断言目标目录只出现 `*.tmp.<pid>` 或完整文件两种形态
- [ ] 同一 mime 两次物化的扩展名一致（`image/png` 到 `png`，`audio/mpeg` 到 `mp3`，`application/pdf` 到 `pdf`）
- [ ] 未知 mime 物化为 `.bin`，且 `verify` 仍按 sha256 通过
- [ ] `cargo clippy --workspace -- -D warnings` 通过

## Deliverables

1. `src/app/temp.rs`：
   - `pub fn temp_root() -> PathBuf`、`pub fn assets_dir()`、`captcha_dir()`、`probe_dir()`、`staging_dir()`
   - `pub fn materialize(&self, bytes: &[u8], mime: Option<&str>) -> Result<MaterializedAsset>`，返回 `{path, sha256, bytes, mime}`
   - `pub fn verify(&self, path: &Path, sha256: &str) -> Result<()>`
   - `pub fn clean(&self, older_than: Duration, dry_run: bool) -> Result<CleanReport>`
   - `fn ensure_dir(path: &Path) -> Result<()>`，负责 0700 与已存在时的权限复核
2. `tests/asset_temp.rs`：四条基础断言（同字节两次物化同路径、64 位 hex 加扩展名、权限门控、删后 `verify` 失败），外加 `XXT_TMP` 覆盖、原子写、扩展名一致、未知 mime 四条独立断言。
3. `Cargo.toml`：`sha2`（内容哈希）、`mime_guess`（扩展名推断）。不引入 `tempfile`，路径语义要可预测。

## Protocol facts / unknowns

不触网。三条常量来自设计而不是服务端事实：

- 单文件上限 200MiB、整目录 2GiB 报警（`docs/design/architecture.md:269-272`）。
- 扩展名映射表 `image/png→png`、`audio/mpeg→mp3`、`application/pdf→pdf`（`docs/design/architecture.md:655`）。
- 目录权限 0700/0600 只在 Unix 断言；Windows 依赖 `%TEMP%` 的 ACL，测试跳过（未验证）。

未验证：平台返回的 mime 是否总是可解析。参考实现只按 `Content-Type` 与扩展名判断（`C:/Repos/xuexitong-submit/xuexitong_submit/upload.py:45-55`），遇到 `application/octet-stream` 时本票落到 `bin`。

## Status

completed（Wave1：ee2bc14；加固：5f5602c）

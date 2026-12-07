//! multimedia/log 上报响应的两态 fixture（D26）。
//!
//! 目录里 6 个 `<prefix>__isdrag=<n>__jump=<k>__<状态码>.json` 是回放矩阵，正文全部来自
//! 2026-12-07 的那一份真实 200（`isPassed:false`，不带 playTime/duration）。`isPassed` 为真的
//! 形态当天没有采到，两份 `synthetic__*` 是照着解析契约手写的，来源写在同目录 SOURCES.md。
//! 这里锁三件事：真实正文能缺省进度、两态都能解析、矩阵文件数与状态覆盖没被删。

use std::collections::BTreeSet;
use std::path::PathBuf;

use xxt_proto::media::parse_report;

const REAL_MINIMAL: &str =
    include_str!("../../../tests/fixtures/multimedia_log/mooc-ans__isdrag=3__jump=1__200.json");
const SYNTHETIC_PASSED: &str = include_str!(
    "../../../tests/fixtures/multimedia_log/synthetic__isPassed=true__playTime=58__200.json"
);
const SYNTHETIC_PASSED_INT: &str = include_str!(
    "../../../tests/fixtures/multimedia_log/synthetic__isPassed=1__playTime=2901__200.json"
);

// `CARGO_MANIFEST_DIR` 是 crates/xxt-proto，回到仓库根要退两级。
const FIXTURE_DIR: &str = "../../tests/fixtures/multimedia_log";

#[test]
fn real_minimal_body_parses_without_progress() {
    let status = parse_report(REAL_MINIMAL, 2901).expect("真实正文必须能解析");
    assert!(!status.is_passed);
    assert_eq!(status.play_time, None, "真实正文不回显进度");
    assert_eq!(status.duration, 2901, "缺 duration 时用请求里的时长");
}

#[test]
fn passed_states_parse_as_true() {
    let bool_form = parse_report(SYNTHETIC_PASSED, 2901).unwrap();
    assert!(bool_form.is_passed);
    assert_eq!(bool_form.play_time, Some(58));
    assert_eq!(bool_form.duration, 2901);

    let int_form = parse_report(SYNTHETIC_PASSED_INT, 2901).unwrap();
    assert!(int_form.is_passed, "1 也是真（D7 的 0/1 形态）");
    assert_eq!(int_form.play_time, Some(2901));
}

#[test]
fn fixture_dir_covers_the_variant_matrix_and_both_states() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_DIR);
    let mut matrix = 0usize;
    let mut states = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).expect("fixture 目录必须存在") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let body = std::fs::read_to_string(&path).unwrap();
        let status = parse_report(&body, 2901).unwrap_or_else(|err| {
            panic!("{name} 解析失败：{err}");
        });
        states.insert(status.is_passed);
        if name.contains("__jump=") {
            matrix += 1;
        }
    }
    assert!(matrix >= 6, "回放矩阵至少要 6 份，实际 {matrix}");
    assert_eq!(
        states,
        BTreeSet::from([false, true]),
        "isPassed 两态都要有 fixture"
    );
}

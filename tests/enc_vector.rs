//! 登录与上报参数的已知答案测试。
//!
//! AES 向量的期望值由 openssl 生成（key 与 iv 同为 `u2oh6Vu^HWe4_AES` 的十六进制
//! `75326f683656755e485765345f414553`）：
//! `printf '13800000000' | openssl enc -aes-128-cbc -K <key> -iv <key> -base64 -A`
//!
//! enc 向量的期望值由 python 的 hashlib 独立算得（见 m1-spike.md 附录的复算命令），
//! 两个 id 集合取自 2026-12-07 实跳的任务点：
//! `[300000002][100000001][1700000000000001][a0b1c2d3e4f5061728394a5b6c7d8e9f][58000][d_yHJ!$pdA~5][2901000][0_2901]`
//! 与 `[300000012][100000001][1700000000000002][b1c2d3e4f5061728394a5b6c7d8e9f00][0][d_yHJ!$pdA~5][750000][0_750]`。

use xxt::proto::media::{enc, enc_source};
use xxt::proto::session::login::{aes_encrypt, form_params};

#[test]
fn aes_vector_matches_independent_implementation() {
    assert_eq!(aes_encrypt("13800000000"), "ZBjZ8C7FsVyCJ12TKWWRSQ==");
    assert_eq!(aes_encrypt("s3cret"), "uychVaVPBvJ0cYDNPIhQkA==");
    // 空串也要走 PKCS7 补一整块，产物不能是空串。
    assert_eq!(aes_encrypt("").len(), 24);
}

#[test]
fn form_params_keep_the_order_the_server_expects() {
    let params = form_params("13800000000", "s3cret");
    let keys: Vec<&str> = params.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "fid",
            "uname",
            "password",
            "refer",
            "t",
            "forbidotherlogin",
            "validate",
            "doubleFactorLogin",
            "independentId"
        ]
    );
    assert_eq!(params[1].1, aes_encrypt("13800000000"));
    assert_eq!(params[3].1, "https%3A%2F%2Fi.chaoxing.com");
    assert_eq!(params[5].1, "0");
    assert_eq!(params[6].1, "");
}

#[test]
fn enc_vector_matches_independent_implementation() {
    // 实跳任务点 A：播放 58s / 时长 2901s。
    // 向量里的 userid 是真实 uid：md5 要对得上服务端，字面量不能替换；也不要再往外复制。
    assert_eq!(
        enc(
            "300000002",
            "100000001",
            "1700000000000001",
            "a0b1c2d3e4f5061728394a5b6c7d8e9f",
            58,
            2901,
        ),
        "c8a5f508285c0b7f82853f1d8fee86fe"
    );
    // 实跳任务点 B：起点 0s / 时长 750s。同 A，userid 是真实 uid，不得再扩散。
    assert_eq!(
        enc(
            "300000012",
            "100000001",
            "1700000000000002",
            "b1c2d3e4f5061728394a5b6c7d8e9f00",
            0,
            750,
        ),
        "21c4f72bf52124bf16a360917ed3d452"
    );
    // 形态约束：32 位小写 hex。
    let digest = enc("1", "2", "3", "4", 0, 0);
    assert_eq!(digest.len(), 32);
    assert!(
        digest
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "enc 必须是小写 hex：{digest}"
    );
}

#[test]
fn enc_source_locks_the_concatenation_order() {
    // 拼接顺序是协议本体：clazzId → userid → jobid → objectId → playingTime*1000 →
    // salt → duration*1000 → 0_duration。改任何一段的位置，服务端都会判校验失败。
    assert_eq!(
        enc_source("c", "u", "j", "o", 58, 750),
        "[c][u][j][o][58000][d_yHJ!$pdA~5][750000][0_750]"
    );
    // 尾部三段固定：salt、duration*1000、`0_duration`（duration 用秒，不再乘）。
    assert!(enc_source("c", "u", "j", "o", 58, 750).ends_with("[d_yHJ!$pdA~5][750000][0_750]"));
    assert_ne!(
        enc_source("c", "u", "j", "o", 1, 2),
        enc_source("u", "c", "j", "o", 1, 2)
    );
    assert_ne!(
        enc_source("c", "u", "j", "o", 1, 2),
        enc_source("c", "u", "j", "o", 2, 1)
    );
}

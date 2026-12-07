//! 登录参数的已知答案测试：Rust 侧输出必须与独立实现的 AES-128-CBC 一致。
//!
//! 期望值由 openssl 生成（key 与 iv 同为 `u2oh6Vu^HWe4_AES` 的十六进制
//! `75326f683656755e485765345f414553`）：
//! `printf '13800000000' | openssl enc -aes-128-cbc -K <key> -iv <key> -base64 -A`

use xxt_proto::session::login::{aes_encrypt, form_params};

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

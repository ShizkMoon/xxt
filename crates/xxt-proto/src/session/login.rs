//! 登录参数构造：AES-128-CBC/PKCS7，key 与 iv 都是 `u2oh6Vu^HWe4_AES`。
//!
//! 出处 `xuexitong_mcp/client.py:41`（常量）与 `client.py:470-500`（表单字段与顺序）。

use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use base64::Engine;

const AES_KEY: &[u8; 16] = b"u2oh6Vu^HWe4_AES";
const AES_IV: &[u8; 16] = b"u2oh6Vu^HWe4_AES";

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

pub fn aes_encrypt(plain: &str) -> String {
    let cipher = Aes128CbcEnc::new(AES_KEY.into(), AES_IV.into());
    let ciphertext = cipher.encrypt_padded_vec_mut::<Pkcs7>(plain.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(ciphertext)
}

/// `POST passport2.chaoxing.com/fanyalogin` 的表单体。
/// `refer` 是 URL 编码后的 `https://i.chaoxing.com`，服务端按字面量比对，不能解码后再传。
pub fn form_params(phone: &str, password: &str) -> Vec<(String, String)> {
    [
        ("fid", "-1".to_owned()),
        ("uname", aes_encrypt(phone)),
        ("password", aes_encrypt(password)),
        ("refer", "https%3A%2F%2Fi.chaoxing.com".to_owned()),
        ("t", "true".to_owned()),
        ("forbidotherlogin", "0".to_owned()),
        ("validate", String::new()),
        ("doubleFactorLogin", "0".to_owned()),
        ("independentId", "0".to_owned()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

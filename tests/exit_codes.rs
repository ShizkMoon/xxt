//! 退出码映射（D8）：七类错误 + SIGINT，一个枚举收口。

use xxt::cli::exit::{envelope, ExitCode};
use xxt_proto::error::ProtoError;

fn wrap(error: ProtoError) -> anyhow::Error {
    anyhow::Error::new(error)
}

#[test]
fn exit_codes_cover_every_error_class() {
    let cases = [
        (ProtoError::Transport("超时".into()), "Transport", 1),
        (ProtoError::Auth, "Auth", 2),
        (ProtoError::LoginRejected("密码错误".into()), "Auth", 2),
        (ProtoError::Captcha, "Captcha", 3),
        (ProtoError::Risk("滑块".into()), "Risk", 4),
        (
            ProtoError::drift("mooc-ans/work/dowork", "缺 h2.mark_title"),
            "ParseDrift",
            1,
        ),
        (
            ProtoError::UncertainWrite("提交 502".into()),
            "UncertainWrite",
            1,
        ),
        (ProtoError::Unconfirmed, "Unconfirmed", 5),
    ];
    for (proto, expected_type, expected_code) in cases {
        let error = wrap(proto);
        assert_eq!(ExitCode::error_type(&error), expected_type);
        assert_eq!(ExitCode::of(&error).code(), expected_code);
    }

    // 未分类错误按一般失败处理，类型是 Internal。
    let internal = anyhow::anyhow!("磁盘满了");
    assert_eq!(ExitCode::error_type(&internal), "Internal");
    assert_eq!(ExitCode::of(&internal).code(), 1);

    // Ctrl+C 不是错误类，单列一个值。
    assert_eq!(ExitCode::Interrupted.code(), 130);
    assert_eq!(ExitCode::Ok.code(), 0);

    // 错误信封：字段顺序与键名固定，Auth 的 message 恰好是「未登录」。
    let auth = wrap(ProtoError::Auth);
    let json = serde_json::to_string(&envelope(&auth)).expect("信封应能序列化");
    assert_eq!(
        json,
        r#"{"ok":false,"error":{"type":"Auth","message":"未登录"}}"#
    );
}

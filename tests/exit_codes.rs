//! 退出码映射（D8）：七类错误 + SIGINT，一个枚举收口。

use xxt::app::probe::ProbeHalt;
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

#[test]
fn probe_halt_exits_with_the_captcha_code() {
    // 写侧 9010 与写侧任何非 200 都交 ProbeHalt；roadmap §3 与 D27 定为退出码 3。
    // 曾经落进 `_ => Transport(1)`，与文档相反，这条锁住那条分支。
    let error = anyhow::Error::new(ProbeHalt {
        status: 200,
        detail: "响应命中 9010 / antispider".to_owned(),
    });
    assert_eq!(ExitCode::of(&error), ExitCode::Captcha);
    assert_eq!(ExitCode::of(&error).code(), 3);

    // 非 200 同样停跑，不按 Transport 重试。
    let forbidden = anyhow::Error::new(ProbeHalt {
        status: 403,
        detail: "第 1 跳 HTTP 403".to_owned(),
    });
    assert_eq!(ExitCode::of(&forbidden).code(), 3);
}

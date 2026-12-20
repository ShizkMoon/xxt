//! 退出码与错误信封（architecture.md §11，D55）。
//!
//! 十二个码、十三个 `error.type`：`Usage` 与 `InputInvalid` 同为码 2，`Ok` 不占码表行但它
//! 是 `error.type` 的合法取值。这里的每条断言都写死数值，改映射必须先改这张表。

use xxt::app::probe::ProbeHalt;
use xxt::cli::account::whoami_result;
use xxt::cli::exit::{envelope, ExitCode};
use xxt::cli::output;
use xxt::contract::error::ErrorType;
use xxt::contract::ContractError;
use xxt::proto::error::ProtoError;
use xxt::proto::session::Profile;

fn wrap(error: ProtoError) -> anyhow::Error {
    anyhow::Error::new(error)
}

#[test]
fn thirteen_error_types_share_twelve_exit_codes() {
    let table: [(ExitCode, ErrorType, u8); 13] = [
        (ExitCode::Ok, ErrorType::Ok, 0),
        (ExitCode::Transport, ErrorType::Transport, 1),
        (ExitCode::Usage, ErrorType::Usage, 2),
        (ExitCode::InputInvalid, ErrorType::InputInvalid, 2),
        (ExitCode::Auth, ErrorType::Auth, 3),
        (ExitCode::ParseDrift, ErrorType::ParseDrift, 4),
        (ExitCode::WriteUncertain, ErrorType::WriteUncertain, 5),
        (ExitCode::AmbiguousTarget, ErrorType::AmbiguousTarget, 6),
        (ExitCode::PartialResult, ErrorType::PartialResult, 7),
        (ExitCode::Captcha, ErrorType::Captcha, 8),
        (
            ExitCode::WaitingExternalAnswer,
            ErrorType::WaitingExternalAnswer,
            9,
        ),
        (ExitCode::RiskControl, ErrorType::RiskControl, 10),
        (ExitCode::Interrupted, ErrorType::Interrupted, 130),
    ];

    assert_eq!(ExitCode::ALL.len(), table.len(), "枚举与表必须一一对应");
    for (exit, error_type, code) in table {
        assert_eq!(exit.error_type(), error_type);
        assert_eq!(exit.code(), code, "{error_type:?} 的退出码");
        assert_eq!(ExitCode::from(error_type), exit, "反向映射必须回到同一个值");
    }

    // 十二个不同的码值：Usage 与 InputInvalid 共用 2。
    let mut codes: Vec<u8> = ExitCode::ALL.iter().map(|exit| exit.code()).collect();
    codes.sort_unstable();
    codes.dedup();
    assert_eq!(codes, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 130]);

    // 十三个 error.type 全部有名字，且与 serde 的线上名字一致。
    let mut names: Vec<String> = ErrorType::ALL
        .iter()
        .map(|error_type| serde_json::to_string(error_type).expect("type 可序列化"))
        .collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 13);
    assert!(names.contains(&"\"WaitingExternalAnswer\"".to_owned()));
}

#[test]
fn proto_errors_land_on_the_documented_codes() {
    let cases = [
        (
            ProtoError::Transport("超时".into()),
            ErrorType::Transport,
            1,
        ),
        (ProtoError::Auth, ErrorType::Auth, 3),
        (
            ProtoError::LoginRejected("密码错误".into()),
            ErrorType::Auth,
            3,
        ),
        (
            ProtoError::Captcha {
                endpoint: "mooc1/visit/stucoursemiddle".into(),
            },
            ErrorType::Captcha,
            8,
        ),
        (
            ProtoError::Risk {
                endpoint: "mooc1/visit/stucoursemiddle".into(),
                until: Some(1_700_000_060_000),
            },
            ErrorType::RiskControl,
            10,
        ),
        (
            ProtoError::drift("mooc-ans/work/dowork", "缺 h2.mark_title"),
            ErrorType::ParseDrift,
            4,
        ),
        (
            ProtoError::UncertainWrite("提交 502".into()),
            ErrorType::WriteUncertain,
            5,
        ),
        // Unconfirmed 不再单独占一个码：写侧不确定按 WriteUncertain 走。
        (ProtoError::Unconfirmed, ErrorType::WriteUncertain, 5),
    ];
    for (proto, error_type, code) in cases {
        let error = wrap(proto);
        assert_eq!(ExitCode::of(&error).error_type(), error_type);
        assert_eq!(ExitCode::of(&error).code(), code);
    }

    // 认不出的错误按一般失败处理，不许悄悄成功。
    let internal = anyhow::anyhow!("磁盘满了");
    assert_eq!(ExitCode::of(&internal).error_type(), ErrorType::Transport);
    assert_eq!(ExitCode::of(&internal).code(), 1);
}

#[test]
fn usage_and_input_invalid_are_both_code_two() {
    let usage = anyhow::Error::new(ContractError::usage("未知子命令 foo"));
    assert_eq!(ExitCode::of(&usage).error_type(), ErrorType::Usage);
    assert_eq!(ExitCode::of(&usage).code(), 2);

    let invalid = anyhow::Error::new(ContractError::input_invalid(
        "answers[2].choices: 未知字段 \"letters\"",
        "xxt.answer-set/v1 的字段名是 choices",
    ));
    assert_eq!(ExitCode::of(&invalid).error_type(), ErrorType::InputInvalid);
    assert_eq!(ExitCode::of(&invalid).code(), 2);

    // 包在 context 里也认得出来：分类看最外层的已知类型。
    let wrapped = invalid.context("读 answers.json 失败");
    assert_eq!(ExitCode::of(&wrapped).error_type(), ErrorType::InputInvalid);
}

#[test]
fn the_envelope_has_five_required_fields_and_an_optional_hint() {
    let auth = wrap(ProtoError::Auth);
    let json = serde_json::to_string(&envelope(&auth)).expect("信封应能序列化");
    assert_eq!(
        json,
        r#"{"schema_version":"xxt.error/v1","ok":false,"error":{"type":"Auth","code":3,"message":"未登录"}}"#
    );

    let invalid = anyhow::Error::new(ContractError::input_invalid(
        "answers: 重复 qid 406450980",
        "同一个 qid 只能出现一次",
    ));
    let value: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&envelope(&invalid)).expect("信封"))
            .expect("信封是 JSON");
    assert_eq!(value["schema_version"], "xxt.error/v1");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["type"], "InputInvalid");
    assert_eq!(value["error"]["code"], 2);
    assert_eq!(
        value["error"]["message"],
        "InputInvalid: answers: 重复 qid 406450980"
    );
    assert_eq!(value["error"]["hint"], "同一个 qid 只能出现一次");
}

#[test]
fn captcha_and_write_uncertain_envelopes_carry_their_codes() {
    let captcha = wrap(ProtoError::Captcha {
        endpoint: "mooc1/visit/stucoursemiddle".into(),
    });
    let value: serde_json::Value = serde_json::to_value(envelope(&captcha)).expect("信封");
    assert_eq!(value["error"]["type"], "Captcha");
    assert_eq!(value["error"]["code"], 8);
    assert_eq!(
        value["error"]["message"],
        "触发 9010 人机验证（端点 mooc1/visit/stucoursemiddle）"
    );
    assert!(
        value["error"].get("hint").is_none(),
        "hint 只在有下一步时出现"
    );

    let uncertain = wrap(ProtoError::UncertainWrite("提交 502".to_owned()));
    let value: serde_json::Value = serde_json::to_value(envelope(&uncertain)).expect("信封");
    assert_eq!(value["error"]["type"], "WriteUncertain");
    assert_eq!(value["error"]["code"], 5);
    assert_eq!(value["error"]["message"], "写结果不确定：提交 502");
    assert_eq!(value["schema_version"], "xxt.error/v1");
}

#[test]
fn probe_halt_stops_with_the_captcha_code() {
    // 写侧 9010 与写侧任何非 200 都交 ProbeHalt。A3 端点化验证码之前，它与
    // ProtoError::Captcha 同归码 8；曾经落进 `_ => Transport(1)`，这条锁住那条分支。
    let captcha = anyhow::Error::new(ProbeHalt {
        status: 200,
        detail: "响应命中 9010 / antispider".to_owned(),
    });
    assert_eq!(ExitCode::of(&captcha), ExitCode::Captcha);
    assert_eq!(ExitCode::of(&captcha).code(), 8);
    assert_eq!(ExitCode::of(&captcha).error_type(), ErrorType::Captcha);

    let forbidden = anyhow::Error::new(ProbeHalt {
        status: 403,
        detail: "第 1 跳 HTTP 403".to_owned(),
    });
    assert_eq!(ExitCode::of(&forbidden).code(), 8);
}

#[test]
fn whoami_json_is_one_operation_result_line() {
    let profile = Profile {
        name: Some("示例用户".to_owned()),
        school: Some("示例大学".to_owned()),
        uid: "1000001".to_owned(),
        fid: "fid-1".to_owned(),
    };
    let result = whoami_result(&profile);
    let line = serde_json::to_string(&result).expect("序列化 whoami 结果");
    assert!(!line.contains('\n'), "stdout 只允许一行");

    let value: serde_json::Value = serde_json::from_str(&line).expect("合法 JSON");
    assert_eq!(value["schema_version"], "xxt.operation-result/v1");
    assert_eq!(value["ok"], true);
    assert_eq!(value["action"], "account.whoami");
    assert_eq!(value["data"]["kind"], "account.profile");
    assert_eq!(value["data"]["uid"], "1000001");
    assert_eq!(value["count"], serde_json::Value::Null);
    assert!(value.get("pid").is_none(), "不许有 pid 这类易变字段");

    // 真走一次 stdout 出口：模块声明与 `emit` 必须在编译里。
    output::emit(&result).expect("emit 写 stdout");
}

fn run(args: &[&str], home: &std::path::Path) -> std::process::Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_xxt"));
    command.args(args).env("XXT_HOME", home);
    // 关掉用户机器上的默认账号路径，测试只认临时根。
    command.env_remove("APPDATA");
    command.output().expect("能启动 xxt")
}

fn temp_home(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("xxt-exit-codes-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("建临时 XXT_HOME");
    path
}

#[test]
fn an_unlogged_whoami_prints_one_auth_envelope_and_exits_three() {
    let home = temp_home("auth");
    let output = run(&["whoami", "--json"], &home);
    let _ = std::fs::remove_dir_all(&home);

    assert_eq!(output.status.code(), Some(3), "未登录是 Auth，码 3");
    let stdout = String::from_utf8(output.stdout).expect("stdout 是 UTF-8");
    assert_eq!(stdout.lines().count(), 1, "stdout 恰好一行：{stdout:?}");
    let value: serde_json::Value = serde_json::from_str(stdout.trim_end()).expect("unique object");
    assert_eq!(value["schema_version"], "xxt.error/v1");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["type"], "Auth");
    assert_eq!(value["error"]["code"], 3);
    assert!(value.get("pid").is_none(), "信封里不许有易变字段");
}

#[test]
fn a_usage_error_without_json_exits_two_and_keeps_stdout_empty() {
    let home = temp_home("usage");
    for args in [vec!["not-a-subcommand"], vec!["login"]] {
        let output = run(&args, &home);
        assert_eq!(output.status.code(), Some(2), "{args:?} 必须走 Usage 码");
        assert!(
            output.stdout.is_empty(),
            "{args:?} 的 stdout 不许出现第二种形状：{:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(!output.stderr.is_empty(), "{args:?} 的用法必须打到 stderr");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_json_usage_error_prints_one_usage_envelope_and_exits_two() {
    let home = temp_home("usage-json");
    for args in [
        vec!["not-a-subcommand", "--json"],
        vec!["login", "--json"], // 缺必填的 --phone
    ] {
        let output = run(&args, &home);
        assert_eq!(output.status.code(), Some(2), "{args:?} 必须走 Usage 码");

        let stdout = String::from_utf8(output.stdout).expect("stdout 是 UTF-8");
        assert_eq!(
            stdout.lines().count(),
            1,
            "{args:?} 的 stdout 恰好一行：{stdout:?}"
        );
        let value: serde_json::Value =
            serde_json::from_str(stdout.trim_end()).expect("stdout 是一个 JSON 对象");
        assert_eq!(value["schema_version"], "xxt.error/v1", "{args:?}");
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["error"]["type"], "Usage", "{args:?}");
        assert_eq!(value["error"]["code"], 2, "{args:?}");
        assert!(
            value["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{args:?} 的 message 不能为空：{value}"
        );

        // 用法仍然给人看，走 stderr，不进 stdout。
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Usage:"),
            "{args:?} 的用法必须在 stderr：{stderr:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn help_and_version_stay_human_and_exit_zero() {
    let home = temp_home("help");
    for args in [vec!["--help"], vec!["--version"]] {
        let output = run(&args, &home);
        assert_eq!(output.status.code(), Some(0), "{args:?} 不是错误");
        assert!(!output.stdout.is_empty(), "{args:?} 的正文进 stdout");
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// `error.code` 的反序列化只认契约层的十二个码值，`cli::exit` 的码表必须与它同集。
#[test]
fn the_contract_code_table_matches_the_exit_code_table() {
    let mut codes: Vec<u8> = ExitCode::ALL.iter().map(|exit| exit.code()).collect();
    codes.sort_unstable();
    codes.dedup();
    assert_eq!(codes, xxt::contract::error::ERROR_CODES.to_vec());
}

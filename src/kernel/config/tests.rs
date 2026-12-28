use super::*;

macro_rules! asserts {
        ($($body:tt)*) => {{ $($body)* }};
    }
fn ok(text: &str) -> Config {
    Config::from_toml(text).unwrap()
}
fn err_of(text: &str) -> ConfigError {
    Config::from_toml(text).unwrap_err()
}
fn assert_contains(rendered: &str, needles: &[&str]) {
    for needle in needles {
        assert!(rendered.contains(needle), "缺少 {needle}：{rendered}");
    }
}
fn expect_invalid(text: &str, needles: &[&str]) {
    let err = err_of(text);
    assert!(
        matches!(err, ConfigError::Invalid { .. }),
        "应报 Invalid：{text} -> {err}"
    );
    assert_contains(&err.to_string(), needles);
}
fn expect_syntax(text: &str, needle: &str) {
    let err = err_of(text);
    assert!(
        matches!(err, ConfigError::Syntax { .. }),
        "应报 Syntax：{text} -> {err}"
    );
    assert_contains(&err.to_string(), &[needle]);
}
fn invalid_fields(text: &str) -> Vec<FieldError> {
    match err_of(text) {
        ConfigError::Invalid { fields } => fields,
        other => panic!("应报字段校验错误，收到 {other}"),
    }
}
const DESIGN_SAMPLE: &str = r#"
[server]
listen = "127.0.0.1:7777"
[limits]
workers = 4
api_rate_per_min = 120
[solver]
chain = ["http:vision", "agent"]
[solver.http.vision]
url = "http://127.0.0.1:9000/solve"
timeout_ms = 20000
[notify.webhooks.ops]
url = "https://hooks.example/xxx"
secret_file = "/etc/xxt/wh.secret"
events = ["run.waiting", "run.done", "run.dead", "challenge.pending", "session.expired", "question.unsupported", "study.claim_exhausted"]
[study]
listening_auto = false
[agent]
enabled = false
driver = "pi"
profile = "default"
max_attempts = 3
claim_lease_s = 600
"#;
#[test]
fn design_sample_parses_with_all_sections() {
    asserts! {
        let config = ok(DESIGN_SAMPLE);
        assert_eq!((config.server.listen.as_str(), config.limits.workers), ("127.0.0.1:7777", 4));
        assert_eq!(config.solver.chain, vec!["http:vision", "agent"]);
        let vision = &config.solver.http["vision"];
        assert_eq!((vision.url.as_str(), vision.timeout_ms, vision.secret()), ("http://127.0.0.1:9000/solve", 20_000, None));
        let ops = &config.notify.webhooks["ops"];
        assert_eq!(ops.url, "https://hooks.example/xxx");
        assert_eq!(ops.secret(), Some(SecretRef::File(PathBuf::from("/etc/xxt/wh.secret"))));
        assert_eq!(ops.events.len(), 7); assert!(ops.events.contains(&EventType::StudyClaimExhausted));
        assert!(!config.study.listening_auto);
        assert_eq!((config.agent.driver, config.agent.max_attempts, config.agent.claim_lease_s), (AgentDriver::Pi, 3, 600));
        let partial = ok("[agent]\nenabled = true\n");
        assert!(partial.agent.enabled); assert_eq!(partial.agent.driver, AgentDriver::Pi);
        assert_eq!(partial.server.listen, DEFAULT_LISTEN); assert_eq!(partial.study.video, VideoConfig::default());
    }
}
#[test]
fn study_video_rejects_out_of_range_and_inverted_values() {
    asserts! {
        for (text, field) in [
            ("[study.video]\nspeed_min = 0.5\n", "study.video.speed_min"),
            ("[study.video]\nspeed_max = 64.5\n", "study.video.speed_max"),
            ("[study.video]\nspeed_min = 20.0\n", "study.video.speed_max"),
            ("[study.video]\nhop_min_secs = 0\n", "study.video.hop_min_secs"),
            ("[study.video]\nhop_max_secs = 91\n", "study.video.hop_max_secs"),
            ("[study.video]\nhop_min_secs = 20\nhop_max_secs = 10\n", "study.video.hop_max_secs"),
            ("[study.video]\njitter_ms = 3001\n", "study.video.jitter_ms"),
        ] { expect_invalid(text, &[field]); }
        expect_syntax("[study.video]\nmode = \"turbo\"\n", "turbo");
        assert!(matches!(err_of("[study.video]\ninstant_probe = \"false\"\n"), ConfigError::Syntax { .. }));
    }
}
#[test]
fn unknown_fields_and_sections_are_rejected_with_the_field_name() {
    asserts! {
        for (text, needle) in [
            ("[server]\nlisten = \"127.0.0.1:7777\"\nbogus = 1\n", "bogus"),
            ("[unknown]\nflag = true\n", "unknown"),
            ("[agent]\nenabled = false\nmystery = 3\n", "mystery"),
            ("[notify.webhooks.ops]\nurl = \"https://example.com/h\"\nsecret_file = \"/tmp/s\"\nevents = [\"run.done\"]\nunknown_key = 1\n", "unknown_key"),
            ("[agent]\ndriver = \"gpt\"\n", "gpt"),
            ("[notify.webhooks.ops]\nurl = \"https://example.com/h\"\nsecret_file = \"/tmp/s\"\nevents = [\"run.exploded\"]\n", "run.exploded"),
        ] { expect_syntax(text, needle); }
    }
}
#[test]
fn out_of_range_values_are_reported_with_all_field_paths() {
    let text = r#"
[limits]
workers = 0
api_rate_per_min = 0
[solver]
chain = ["agent"]
[solver.http.vision]
url = "http://127.0.0.1:9000/solve"
timeout_ms = 20001
[notify]
max_attempts = 0
[agent]
max_attempts = 11
claim_lease_s = 59
driver = "command"
"#;
    asserts! {
        let fields = invalid_fields(text);
        let paths: Vec<&str> = fields.iter().map(|field| field.path.as_str()).collect();
        for path in ["limits.workers", "limits.api_rate_per_min", "solver.http.vision.timeout_ms", "notify.max_attempts", "agent.max_attempts", "agent.claim_lease_s", "agent.command.argv"] {
            assert!(paths.contains(&path), "缺少字段错误 {path}：{paths:?}");
        }
        let fields = invalid_fields("[agent]\nmax_attempts = 0\nclaim_lease_s = 3601\n");
        assert_eq!(fields.len(), 2);
        assert!(fields[0].to_string().contains("1–10") && fields[1].to_string().contains("60–3600"));
    }
}
#[test]
fn listen_must_be_ip_and_port() {
    asserts! {
        assert_eq!(ok("[server]\nlisten = \"127.0.0.1:7777\"\n").server.listen, "127.0.0.1:7777");
        assert_eq!(ok("[server]\nlisten = \"[::1]:7777\"\n").server.listen, "[::1]:7777");
        expect_invalid("[server]\nlisten = \"localhost:7777\"\n", &["server.listen"]);
    }
}
#[test]
fn solver_chain_entries_must_exist_and_builtin_is_rejected_in_v1() {
    asserts! {
        let cases: [(&str, &[&str]); 5] = [
            ("[solver]\nchain = [\"http:vision\"]\n", &["solver.chain.0", "solver.http.vision"]),
            ("[solver]\nchain = [\"command:local\"]\n", &["solver.command.local"]),
            ("[solver]\nchain = [\"builtin:ocr\"]\n", &["builtin:ocr"]),
            ("[solver]\nchain = [\"magic\"]\n", &["magic"]),
            ("[solver]\nchain = []\n", &["solver.chain"]),
        ];
        for (text, needles) in cases { expect_invalid(text, needles); }
        let parsed = ok("[solver]\nchain = [\"http:vision\", \"command:local\", \"agent\"]\n[solver.http.vision]\nurl = \"http://127.0.0.1:9000/solve\"\nsecret_env = \"VISION_SECRET\"\n[solver.command.local]\nargv = [\"/usr/local/bin/solver\"]\n");
        assert_eq!(parsed.solver.chain.len(), 3);
        assert_eq!(parsed.solver.http["vision"].secret(), Some(SecretRef::Env("VISION_SECRET".to_string())));
    }
}
#[test]
fn solver_names_and_timeouts_are_validated() {
    asserts! {
        for (text, needle) in [
            ("[solver.http.\"bad name\"]\nurl = \"http://127.0.0.1:9000/solve\"\n", "name"),
            ("[solver.http.vision]\nurl = \"http://127.0.0.1:9000/solve\"\ntimeout_ms = 0\n", "timeout_ms"),
            ("[solver.http.vision]\nurl = \"http://127.0.0.1:9000/solve\"\nsecret_file = \"/tmp/a\"\nsecret_env = \"A\"\n", "secret_file"),
            ("[solver.command.local]\nargv = []\n", "argv"),
        ] { expect_invalid(text, &[needle]); }
    }
}
#[test]
fn webhook_requires_https_off_loopback_secret_and_events() {
    asserts! {
        for (text, needle) in [
            ("[notify.webhooks.ops]\nurl = \"http://hooks.example/h\"\nsecret_file = \"/tmp/s\"\nevents = [\"run.done\"]\n", "https"),
            ("[notify.webhooks.ops]\nurl = \"https://hooks.example/h\"\nevents = [\"run.done\"]\n", "secret_file"),
            ("[notify.webhooks.ops]\nurl = \"https://hooks.example/h\"\nsecret_file = \"/tmp/s\"\nevents = []\n", "events"),
            ("[notify.webhooks.ops]\nurl = \"https://hooks.example/h\"\nsecret_file = \"/tmp/s\"\nsecret_env = \"HOOK\"\nevents = [\"run.done\"]\n", "secret_file"),
        ] { expect_invalid(text, &[needle]); }
        let parsed = ok("[notify.webhooks.ops]\nurl = \"http://127.0.0.1:9000/h\"\nsecret_env = \"HOOK_SECRET\"\nevents = [\"run.done\"]\n");
        assert_eq!(parsed.notify.webhooks["ops"].secret(), Some(SecretRef::Env("HOOK_SECRET".to_string())));
    }
}
#[test]
fn agent_pass_env_rejects_control_variables_and_bad_names() {
    asserts! {
        let fields = invalid_fields("[agent]\npass_env = [\"OPENAI_API_KEY\", \"XXT_API_KEY\", \"CHAOXING_COOKIE\", \"1BAD\", \"bad-name\"]\n");
        let paths: Vec<&str> = fields.iter().map(|field| field.path.as_str()).collect();
        assert!(!paths.contains(&"agent.pass_env.0"), "OPENAI_API_KEY 合法");
        for expected in ["agent.pass_env.1", "agent.pass_env.2", "agent.pass_env.3", "agent.pass_env.4"] {
            assert!(paths.contains(&expected), "缺少 {expected}：{paths:?}");
        }
    }
}
#[test]
fn command_driver_requires_argv() {
    asserts! {
        expect_invalid("[agent]\ndriver = \"command\"\n", &["agent.command.argv"]);
        let parsed = ok("[agent]\ndriver = \"command\"\n[agent.command]\nargv = [\"solver\", \"--json\"]\n");
        assert_eq!(parsed.agent.driver, AgentDriver::Command); assert_eq!(parsed.agent.command.argv, vec!["solver", "--json"]);
    }
}
#[test]
fn transcribe_http_and_command_configs_parse_with_defaults() {
    asserts! {
        let http = ok("[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1/audio/transcriptions\"\nmodel = \"whisper-1\"\nlanguage = \"zh\"\ntimeout_ms = 30000\nmax_output_bytes = 2048\napi_key_env = \"ASR_KEY\"\n");
        let t = &http.agent.transcribe;
        assert_eq!(t.provider, TranscribeProvider::Http); assert_eq!(t.url, "https://asr.example/v1/audio/transcriptions");
        assert_eq!((t.model.as_str(), t.language.as_deref(), t.timeout_ms, t.max_output_bytes), ("whisper-1", Some("zh"), 30_000, 2048));
        assert_eq!(t.secret(), Some(SecretRef::Env("ASR_KEY".to_string())));
        let loopback = ok("[agent.transcribe]\nprovider = \"http\"\nurl = \"http://127.0.0.1:9000/v1/audio/transcriptions\"\nmodel = \"m\"\n");
        assert_eq!(loopback.agent.transcribe.provider, TranscribeProvider::Http);
        let command = ok("[agent]\ndriver = \"command\"\ncommand.argv = [\"/usr/bin/collector\"]\n[agent.transcribe]\nprovider = \"command\"\ntimeout_ms = 5000\nargv = [\"/usr/bin/whisper-cli\", \"--file\", \"{audio}\", \"--out-dir\", \"{workspace}\"]\n");
        assert_eq!((command.agent.transcribe.provider, command.agent.transcribe.argv.len()), (TranscribeProvider::Command, 5));
        let partial = ok("[agent]\nenabled = true\n");
        assert_eq!((partial.agent.audio_mode, partial.agent.transcribe.provider), (AudioMode::Transcribe, TranscribeProvider::None));
    }
}
#[test]
fn native_audio_mode_is_rejected_for_every_driver() {
    asserts! {
        for driver in ["pi", "codex", "command"] {
            let mut text = format!("[agent]\ndriver = \"{driver}\"\naudio_mode = \"native\"\n");
            if driver == "command" { text.push_str("command.argv = [\"/usr/bin/collector\"]\n"); }
            expect_invalid(&text, &["agent.audio_mode", "native"]);
        }
        expect_invalid("[agent]\naudio_mode = \"native\"\n[agent.transcribe]\nprovider = \"command\"\nargv = [\"whisper\", \"{audio}\"]\n", &["agent.audio_mode"]);
    }
}
#[test]
fn transcribe_validation_covers_url_timeout_secret_and_argv() {
    asserts! {
        let base = "[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1\"\nmodel = \"m\"\n";
        let too_long = MAX_TRANSCRIBE_TIMEOUT_MS + 1;
        let cases: [(&str, String, &[&str]); 9] = [
            ("url", "[agent.transcribe]\nprovider = \"http\"\nurl = \"http://asr.example/v1\"\nmodel = \"m\"\n".to_string(), &["agent.transcribe.url", "https"]),
            ("model", "[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1\"\nmodel = \" \"\n".to_string(), &["agent.transcribe.model"]),
            ("timeout", format!("{base}timeout_ms = 0\n"), &["agent.transcribe.timeout_ms"]),
            ("output", format!("{base}max_output_bytes = 8388609\n"), &["agent.transcribe.max_output_bytes"]),
            ("too_long", format!("{base}timeout_ms = {too_long}\n"), &["agent.transcribe.timeout_ms"]),
            ("both_keys", format!("{base}api_key_env = \"ASR_KEY\"\napi_key_file = \"/tmp/asr.key\"\n"), &["agent.transcribe.api_key"]),
            ("bad_env", format!("{base}api_key_env = \"bad-name\"\n"), &["agent.transcribe.api_key_env"]),
            ("argv", "[agent.transcribe]\nprovider = \"command\"\nargv = []\n".to_string(), &["agent.transcribe.argv"]),
            ("audio", "[agent.transcribe]\nprovider = \"command\"\nargv = [\"whisper\", \"--out\", \"{workspace}\"]\n".to_string(), &["{audio}"]),
        ];
        for (case, text, needles) in cases {
            let err = err_of(&text);
            assert!(matches!(err, ConfigError::Invalid { .. }), "{case}: 应报 Invalid：{err}");
            let rendered = err.to_string();
            for needle in needles { assert!(rendered.contains(needle), "{case}: 缺少 {needle}：{rendered}"); }
        }
        assert_eq!(ok("[study]\nlistening_auto = true\n").agent.transcribe.provider, TranscribeProvider::None);
    }
}

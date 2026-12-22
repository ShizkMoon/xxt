//! `--detach` 拉起 `__worker` 的判定、命令构造与真实 spawn 测试。
//!
//! 只验证纯逻辑与本机进程启动，不访问网络、不指向真实数据目录。

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use xxt::packs::control::worker::{
    detached_worker_command, detached_worker_target, is_detach_command, spawn_detached_worker,
    spawn_detached_worker_with,
};

const DETACH_COMMANDS: [&str; 3] = ["study.start", "course.download", "homework.files"];

fn job_status(state: &str, run_id: &str) -> Value {
    json!({
        "schema_version": "xxt.job-status/v1",
        "run_id": run_id,
        "kind": "study",
        "state": state,
        "progress": { "bytes": 0 },
        "attempts": 0,
        "events_cursor": 0,
        "created_at": 1,
        "updated_at": 1,
    })
}

fn waiting_job_status(reason: &str, run_id: &str) -> Value {
    let mut status = job_status("waiting", run_id);
    status
        .as_object_mut()
        .unwrap()
        .insert("waiting_reason".to_string(), json!(reason));
    status
}

#[test]
fn detach_job_status_running_or_auto_waiting_targets_worker() {
    for command_id in DETACH_COMMANDS {
        assert!(is_detach_command(command_id));
        let args = json!({ "detach": true });
        let running = job_status("running", "run-7");
        assert_eq!(
            detached_worker_target(command_id, &args, &running).as_deref(),
            Some("run-7"),
            "{command_id} / running 应拉起 worker"
        );
        for reason in ["captcha", "rate", "window"] {
            let output = waiting_job_status(reason, "run-7");
            assert_eq!(
                detached_worker_target(command_id, &args, &output).as_deref(),
                Some("run-7"),
                "{command_id} / waiting({reason}) 应拉起 worker"
            );
        }
    }
}

#[test]
fn detach_manual_auth_answer_waiting_does_not_spawn_worker() {
    let args = json!({ "detach": true });
    for reason in ["answer", "manual", "auth"] {
        let output = waiting_job_status(reason, "run-7");
        assert_eq!(
            detached_worker_target("study.start", &args, &output),
            None,
            "waiting({reason}) 不应自动拉起 worker"
        );
    }
    // waiting 缺少原因也不拉起。
    let no_reason = job_status("waiting", "run-7");
    assert_eq!(
        detached_worker_target("study.start", &args, &no_reason),
        None
    );
}

#[test]
fn non_detach_or_terminal_or_malformed_output_does_not_target_worker() {
    let detach_args = json!({ "detach": true });
    let running = job_status("running", "run-7");

    // detach 缺失或为 false。
    for args in [json!({}), json!({ "detach": false })] {
        assert_eq!(detached_worker_target("study.start", &args, &running), None);
    }

    // 非 detach 命令即使带 detach 参数与 running job-status 也不拉起。
    for command_id in ["study.answer", "run.resume", "course.list"] {
        assert!(!is_detach_command(command_id));
        assert_eq!(
            detached_worker_target(command_id, &detach_args, &running),
            None
        );
    }

    // 终态不拉起。
    for state in ["done", "failed", "dead", "cancelled"] {
        let output = job_status(state, "run-7");
        assert_eq!(
            detached_worker_target("study.start", &detach_args, &output),
            None,
            "{state} 为终态不应拉起"
        );
    }

    // 非 job-status 输出、缺 run_id、非法 run_id 都不拉起。
    let question_set = json!({
        "schema_version": "xxt.question-set/v1",
        "run_id": "run-7",
        "state": "running",
    });
    assert_eq!(
        detached_worker_target("study.start", &detach_args, &question_set),
        None
    );

    let mut missing_run_id = job_status("running", "run-7");
    missing_run_id.as_object_mut().unwrap().remove("run_id");
    assert_eq!(
        detached_worker_target("study.start", &detach_args, &missing_run_id),
        None
    );

    for bad_id in ["", "-evil"] {
        let output = job_status("running", bad_id);
        assert_eq!(
            detached_worker_target("study.start", &detach_args, &output),
            None
        );
    }
}

#[test]
fn worker_spawn_rejects_invalid_run_id() {
    for bad_id in ["", "-evil"] {
        let err = spawn_detached_worker(bad_id).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err = spawn_detached_worker_with(bad_id, Some(Path::new("data")), None).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err =
            detached_worker_command("xxt", bad_id, Some(Path::new("data")), None).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[test]
fn worker_command_puts_global_options_before_worker_subcommand() {
    let cmd = detached_worker_command(
        "xxt-exe",
        "run-1",
        Some(Path::new("my-data")),
        Some(Path::new("my-config.toml")),
    )
    .unwrap();
    assert_eq!(cmd.get_program(), "xxt-exe");
    let args: Vec<String> = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "--data-dir",
            "my-data",
            "--config",
            "my-config.toml",
            "__worker",
            "run-1"
        ]
    );

    let only_dir =
        detached_worker_command("xxt-exe", "run-1", Some(Path::new("my-data")), None).unwrap();
    let args: Vec<String> = only_dir
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["--data-dir", "my-data", "__worker", "run-1"]);

    let only_config =
        detached_worker_command("xxt-exe", "run-1", None, Some(Path::new("my-config.toml")))
            .unwrap();
    let args: Vec<String> = only_config
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["--config", "my-config.toml", "__worker", "run-1"]);

    let no_options = detached_worker_command("xxt-exe", "run-1", None, None).unwrap();
    let args: Vec<String> = no_options
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["__worker", "run-1"]);
}

#[test]
fn spawn_detached_worker_starts_current_exe() {
    // 测试二进制自身作为子进程被拉起：`--data-dir` 不是 libtest 参数，子进程立即退出；
    // 只验证 spawn 真正创建了进程，不运行任何测试、不触碰数据目录或网络。
    let mut child = spawn_detached_worker_with(
        "detach-spawn-probe-no-such-run",
        Some(Path::new("detach-spawn-probe-data")),
        None,
    )
    .expect("spawn current_exe");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => break,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("spawned probe child did not exit in time");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

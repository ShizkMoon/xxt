//! 命令树到 30 条 Agent 命令 id/args 的映射与分发（本机 / 远程）。

use serde_json::{Map, Value};

use crate::cli::input::read_json_input;
use crate::cli::{Cli, CliError, Command};
use crate::kernel::error::KernelError;

pub async fn run(cli: &Cli) -> Result<(), CliError> {
    if cli.server.is_none() && cli.key_file.is_some() {
        return Err(KernelError::invalid_args("--key-file 需要配合 --server 使用").into());
    }
    match &cli.command {
        Command::Mcp => crate::mcp::run(cli).await,
        Command::Serve { metrics } => crate::cli::admin::serve(cli, *metrics).await,
        Command::Key { command } => crate::cli::admin::key(cli, command).await,
        Command::Notify { command } => crate::cli::admin::notify(cli, command).await,
        Command::Agent { command } => crate::cli::agent_run::run(cli, command).await,
        Command::Worker { run_id } => {
            let value = crate::cli::local::worker(cli, run_id)
                .await
                .map_err(CliError::from)?;
            emit(&value)
        }
        Command::Manifest => {
            let value = if cli.server.is_some() {
                crate::cli::remote::manifest(cli).await?
            } else {
                crate::cli::local::invoke(cli, "manifest", Value::Object(Map::new())).await?
            };
            emit(&value)
        }
        Command::Schema { id } => {
            let value = if cli.server.is_some() {
                crate::cli::remote::schema(cli, id).await?
            } else {
                crate::cli::local::invoke(cli, "schema", serde_json::json!({"id": id})).await?
            };
            emit(&value)
        }
        _ => {
            let (id, args) = build_args(&cli.command)?;
            let value = if cli.server.is_some() {
                crate::cli::remote::command(cli, id, args).await?
            } else {
                crate::cli::local::invoke(cli, id, args).await?
            };
            emit(&value)
        }
    }
}

fn emit(value: &Value) -> Result<(), CliError> {
    crate::cli::output::emit(value)
        .map_err(|err| CliError::Kernel(KernelError::internal(format!("写 stdout 失败：{err}"))))
}

fn put<T: Into<Value>>(map: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(value) = value {
        map.insert(key.to_string(), value.into());
    }
}

fn build_args(command: &Command) -> Result<(&'static str, Value), KernelError> {
    use crate::cli::{
        CaptchaCommand, CheckinCommand, CourseCommand, EventsCommand, HomeworkCommand, RunCommand,
        StudyCommand, TempCommand,
    };
    let mut map = Map::new();
    let id = match command {
        Command::Login { phone } => {
            let password = crate::cli::input::read_password()?;
            map.insert("phone".to_string(), Value::String(phone.clone()));
            map.insert("password".to_string(), Value::String(password));
            "account.login"
        }
        Command::Account { command } => match command {
            crate::cli::AccountCommand::Status { probe } => {
                map.insert("probe".to_string(), Value::Bool(*probe));
                "account.status"
            }
        },
        Command::Doctor { probe } => {
            map.insert("probe".to_string(), Value::Bool(*probe));
            "account.doctor"
        }
        Command::Course { command } => match command {
            CourseCommand::List {
                view,
                cursor,
                limit,
            } => {
                map.insert("view".to_string(), Value::String(view.as_str().to_string()));
                put(&mut map, "cursor", cursor.clone());
                put(&mut map, "limit", *limit);
                "course.list"
            }
            CourseCommand::Show { course, clazzid } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                put(&mut map, "clazzid", clazzid.clone());
                "course.show"
            }
            CourseCommand::Materials {
                course,
                clazzid,
                view,
                cursor,
                limit,
            } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                put(&mut map, "clazzid", clazzid.clone());
                map.insert("view".to_string(), Value::String(view.as_str().to_string()));
                put(&mut map, "cursor", cursor.clone());
                put(&mut map, "limit", *limit);
                "course.materials"
            }
            CourseCommand::Download {
                course,
                clazzid,
                material,
                material_id,
                detach,
            } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                put(&mut map, "clazzid", clazzid.clone());
                put(&mut map, "material", *material);
                put(&mut map, "material_id", *material_id);
                map.insert("detach".to_string(), Value::Bool(*detach));
                "course.download"
            }
        },
        Command::Homework { command } => match command {
            HomeworkCommand::List {
                course,
                clazzid,
                include_finished,
                view,
                cursor,
                limit,
            } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                put(&mut map, "clazzid", clazzid.clone());
                map.insert(
                    "include_finished".to_string(),
                    Value::Bool(*include_finished),
                );
                map.insert("view".to_string(), Value::String(view.as_str().to_string()));
                put(&mut map, "cursor", cursor.clone());
                put(&mut map, "limit", *limit);
                "homework.list"
            }
            HomeworkCommand::Show { course, n, clazzid } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                map.insert("n".to_string(), Value::from(*n));
                put(&mut map, "clazzid", clazzid.clone());
                "homework.show"
            }
            HomeworkCommand::Result { course, n, clazzid } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                map.insert("n".to_string(), Value::from(*n));
                put(&mut map, "clazzid", clazzid.clone());
                "homework.result"
            }
            HomeworkCommand::Questions { course, n, clazzid } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                map.insert("n".to_string(), Value::from(*n));
                put(&mut map, "clazzid", clazzid.clone());
                "homework.questions"
            }
            HomeworkCommand::Files {
                course,
                n,
                clazzid,
                detach,
            } => {
                map.insert("course".to_string(), Value::String(course.clone()));
                map.insert("n".to_string(), Value::from(*n));
                put(&mut map, "clazzid", clazzid.clone());
                map.insert("detach".to_string(), Value::Bool(*detach));
                "homework.files"
            }
            HomeworkCommand::Submit {
                course,
                n,
                input,
                dry_run,
                yes,
            } => {
                if *dry_run && *yes {
                    return Err(KernelError::invalid_args(
                        "dry_run 与 yes 互斥：只预览用 --dry-run，确认提交用 --yes",
                    ));
                }
                let answers = read_json_input(input)?;
                map.insert("course".to_string(), Value::String(course.clone()));
                map.insert("n".to_string(), Value::from(*n));
                map.insert("answers".to_string(), answers);
                map.insert("dry_run".to_string(), Value::Bool(*dry_run));
                map.insert("yes".to_string(), Value::Bool(*yes));
                "homework.submit"
            }
        },
        Command::Study { command } => match command {
            StudyCommand::Start {
                course,
                course_id,
                clazzid,
                input,
                detach,
            } => {
                if input.is_some() && *detach {
                    return Err(KernelError::invalid_args(
                        "--input 与 --detach 互斥，不能同时给出",
                    ));
                }
                put(&mut map, "course", course.clone());
                put(&mut map, "course_id", course_id.clone());
                put(&mut map, "clazzid", clazzid.clone());
                if let Some(input) = input {
                    map.insert("answers".to_string(), read_json_input(input)?);
                }
                map.insert("detach".to_string(), Value::Bool(*detach));
                "study.start"
            }
            StudyCommand::Pending => "study.pending",
            StudyCommand::Claim {
                run,
                lease,
                release,
            } => {
                put(&mut map, "run", run.clone());
                put(&mut map, "lease", *lease);
                put(&mut map, "release", release.clone());
                "study.claim"
            }
            StudyCommand::Answer {
                run,
                input,
                claim_token,
            } => {
                let answers = read_json_input(input)?;
                map.insert("run".to_string(), Value::String(run.clone()));
                map.insert("answers".to_string(), answers);
                put(&mut map, "claim_token", claim_token.clone());
                "study.answer"
            }
            StudyCommand::Files { run } => {
                map.insert("run".to_string(), Value::String(run.clone()));
                "study.files"
            }
            StudyCommand::Pause { run, reason } => {
                let reason = match reason.as_deref() {
                    Some("manual") => "manual",
                    Some(other) => {
                        return Err(KernelError::invalid_args(format!(
                            "study.pause 只接受 --reason manual，收到：{other}"
                        )))
                    }
                    None => {
                        return Err(KernelError::invalid_args(
                            "study.pause 需要 --reason manual",
                        ))
                    }
                };
                put(&mut map, "run", run.clone());
                map.insert("reason".to_string(), Value::String(reason.to_string()));
                "study.pause"
            }
        },
        Command::Run { command } => match command {
            RunCommand::Status { run, limit, cursor } => {
                put(&mut map, "run", run.clone());
                put(&mut map, "limit", *limit);
                put(&mut map, "cursor", cursor.clone());
                "run.status"
            }
            RunCommand::Resume { run } => {
                map.insert("run".to_string(), Value::String(run.clone()));
                "run.resume"
            }
        },
        Command::Events { command } => match command {
            EventsCommand::Wait {
                after,
                run,
                timeout,
            } => {
                put(&mut map, "after", *after);
                put(&mut map, "run", run.clone());
                put(&mut map, "timeout", *timeout);
                "events.wait"
            }
        },
        Command::Captcha { command } => match command {
            CaptchaCommand::Pending { run } => {
                put(&mut map, "run", run.clone());
                "captcha.pending"
            }
            CaptchaCommand::Answer { id, input } => {
                let answer = read_json_input(input)?;
                map.insert("id".to_string(), Value::String(id.clone()));
                map.insert("input".to_string(), answer);
                "captcha.answer"
            }
        },
        Command::Checkin { command } => match command {
            CheckinCommand::List {
                course_id,
                class_id,
            } => {
                map.insert("course_id".to_string(), Value::String(course_id.clone()));
                map.insert("class_id".to_string(), Value::String(class_id.clone()));
                "checkin.list"
            }
            CheckinCommand::Answer {
                course_id,
                class_id,
                active_id,
            } => {
                map.insert("course_id".to_string(), Value::String(course_id.clone()));
                map.insert("class_id".to_string(), Value::String(class_id.clone()));
                map.insert("active_id".to_string(), Value::String(active_id.clone()));
                "checkin.answer"
            }
            CheckinCommand::Location {
                latitude,
                longitude,
                address,
            } => {
                put(&mut map, "latitude", *latitude);
                put(&mut map, "longitude", *longitude);
                put(&mut map, "address", address.clone());
                "checkin.location"
            }
        },
        Command::Temp { command } => match command {
            TempCommand::Clean {
                older_than,
                dry_run,
            } => {
                put(&mut map, "older_than", older_than.clone());
                map.insert("dry_run".to_string(), Value::Bool(*dry_run));
                "temp.clean"
            }
        },
        Command::Manifest
        | Command::Schema { .. }
        | Command::Mcp
        | Command::Serve { .. }
        | Command::Key { .. }
        | Command::Notify { .. }
        | Command::Agent { .. }
        | Command::Worker { .. } => {
            return Err(KernelError::internal("内部命令不应进入 build_args"));
        }
    };
    Ok((id, Value::Object(map)))
}

#[cfg(test)]
mod tests {
    use super::build_args;
    use crate::cli::{CheckinCommand, Command, StudyCommand};
    use serde_json::json;

    #[test]
    fn study_start_maps_course_selector_flags_to_contract_args() {
        let (id, args) = build_args(&Command::Study {
            command: StudyCommand::Start {
                course: Some("重复课程".to_string()),
                course_id: Some("1002".to_string()),
                clazzid: Some("2002".to_string()),
                input: None,
                detach: true,
            },
        })
        .unwrap();
        assert_eq!(id, "study.start");
        assert_eq!(
            args,
            json!({
                "course": "重复课程",
                "course_id": "1002",
                "clazzid": "2002",
                "detach": true
            })
        );

        let (_, args) = build_args(&Command::Study {
            command: StudyCommand::Start {
                course: None,
                course_id: None,
                clazzid: Some("2001".to_string()),
                input: None,
                detach: true,
            },
        })
        .unwrap();
        assert_eq!(args, json!({"clazzid": "2001", "detach": true}));
    }

    #[test]
    fn checkin_commands_map_to_stable_ids_and_args() {
        let (id, args) = build_args(&Command::Checkin {
            command: CheckinCommand::List {
                course_id: "23456789".to_string(),
                class_id: "1122334".to_string(),
            },
        })
        .unwrap();
        assert_eq!(id, "checkin.list");
        assert_eq!(
            args,
            json!({"course_id": "23456789", "class_id": "1122334"})
        );

        let (id, args) = build_args(&Command::Checkin {
            command: CheckinCommand::Answer {
                course_id: "23456789".to_string(),
                class_id: "1122334".to_string(),
                active_id: "900100001".to_string(),
            },
        })
        .unwrap();
        assert_eq!(id, "checkin.answer");
        assert_eq!(
            args,
            json!({
                "course_id": "23456789",
                "class_id": "1122334",
                "active_id": "900100001"
            })
        );

        let (id, args) = build_args(&Command::Checkin {
            command: CheckinCommand::Location {
                latitude: None,
                longitude: None,
                address: None,
            },
        })
        .unwrap();
        assert_eq!(id, "checkin.location");
        assert_eq!(args, json!({}));

        let (id, args) = build_args(&Command::Checkin {
            command: CheckinCommand::Location {
                latitude: Some(31.25),
                longitude: Some(121.5),
                address: Some("合成地址".to_string()),
            },
        })
        .unwrap();
        assert_eq!(id, "checkin.location");
        assert_eq!(
            args,
            json!({
                "latitude": 31.25,
                "longitude": 121.5,
                "address": "合成地址"
            })
        );
    }
}

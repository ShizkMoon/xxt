//! answer-set 的读入与预览（architecture.md §7、§8.5）。
//!
//! 校验本身是库，在 `contract::answer_set`：B5 的 dry-run 与 `--yes` 两条路径都调同一份，
//! 这里只管文件、`--input` 的 canonicalize，以及 `write-preview.questions[]` 的行。

use std::path::Path;

use anyhow::Result;
use serde_json::{Map, Value};

use crate::contract::answer_set::{self, Answer, AnswerSet, ChildAnswer};

pub use crate::contract::answer_set::{missing_questions, MissingQuestion};
use crate::contract::question_set::{QuestionSet, Response};
use crate::contract::write::{AnswerType, PlannedQuestion};
use crate::contract::ContractError;

/// 读一份答案包：路径先 canonicalize，再按 schema 结构检查并反序列化。
///
/// schema 里的 `artifact.path` 仍必须是绝对路径；`--input` 自己接受相对 CWD 的路径
/// （architecture.md:1452），这一层把它变成绝对路径，错误消息里也就不会出现 `./a.json`。
pub fn load(path: &Path) -> Result<AnswerSet> {
    let absolute = std::fs::canonicalize(path)
        .map_err(|err| input_error(format!("读不到 answers 文件 {}：{err}", path.display())))?;
    let bytes = std::fs::read(&absolute)
        .map_err(|err| input_error(format!("读不到 answers 文件 {}：{err}", absolute.display())))?;
    answer_set::parse(&bytes)
        .map_err(|errors| anyhow::Error::new(answer_set::contract_error(&errors)))
}

fn input_error(message: String) -> anyhow::Error {
    anyhow::Error::new(ContractError::input_invalid(
        message,
        "确认 --input 指向一份可读的 answers.json",
    ))
}

/// `write-preview.questions[]` 的行：question-set 的题序，缺题也给一行。
///
/// `planned` 是「字段名 → 人读值」。简答题的 HTML 与组合题的线上 JSON 是 B5 的提交格式，
/// 这里不做编码：Agent 看 preview 是为了确认「哪道题写什么」，不是看转义后的载荷。
pub fn preview_rows(set: &AnswerSet, qs: &QuestionSet) -> Vec<PlannedQuestion> {
    qs.questions
        .iter()
        .map(|question| {
            match set
                .answers
                .iter()
                .find(|answer| answer.qid() == question.qid)
            {
                None => PlannedQuestion {
                    qid: question.qid.clone(),
                    number: question.number,
                    kind: question.kind.clone(),
                    r#type: answer_type_of_response(&question.response),
                    planned: Map::new(),
                    warnings: vec!["答案包里没有这道题".to_owned()],
                },
                Some(answer) => PlannedQuestion {
                    qid: question.qid.clone(),
                    number: question.number,
                    kind: question.kind.clone(),
                    r#type: answer_type_of_answer(answer),
                    planned: planned_fields(answer),
                    warnings: Vec::new(),
                },
            }
        })
        .collect()
}

/// `--allow-partial` 放过的缺题，一条一行，条数等于缺题数。
pub fn missing_warnings(missing: &[MissingQuestion]) -> Vec<String> {
    missing
        .iter()
        .map(|item| {
            format!(
                "第 {} 题（qid {}）未作答，--allow-partial 已放行",
                item.number, item.qid
            )
        })
        .collect()
}

fn planned_fields(answer: &Answer) -> Map<String, Value> {
    let mut planned = Map::new();
    match answer {
        Answer::Choice { qid, choices } => {
            planned.insert(answer_field(qid), Value::String(first_choice(choices)));
        }
        Answer::MultiChoice { qid, choices } => {
            planned.insert(answer_field(qid), Value::String(joined_choices(choices)));
        }
        Answer::Judge { qid, value } => {
            planned.insert(answer_field(qid), Value::String(value.to_string()));
        }
        Answer::FillBlank { qid, blanks } => {
            for blank in sorted_blanks(blanks) {
                planned.insert(
                    format!("answerEditor{qid}{}", blank.index),
                    Value::String(blank.text.clone()),
                );
            }
        }
        Answer::Text { qid, text, .. } => {
            planned.insert(answer_field(qid), Value::String(text.clone()));
        }
        Answer::Composite { qid, children } => {
            let mut values = Map::new();
            for child in children {
                values.insert(child.id().to_owned(), child_value(child));
            }
            planned.insert(answer_field(qid), Value::Object(values));
        }
    }
    planned
}

fn child_value(child: &ChildAnswer) -> Value {
    match child {
        ChildAnswer::Choice { choices, .. } => Value::String(first_choice(choices)),
        ChildAnswer::MultiChoice { choices, .. } => Value::String(joined_choices(choices)),
        ChildAnswer::Judge { value, .. } => Value::String(value.to_string()),
        ChildAnswer::FillBlank { blanks, .. } => {
            let mut values = Map::new();
            for blank in sorted_blanks(blanks) {
                values.insert(blank.index.to_string(), Value::String(blank.text.clone()));
            }
            Value::Object(values)
        }
        ChildAnswer::Text { text, .. } => Value::String(text.clone()),
    }
}

fn sorted_blanks(
    blanks: &[crate::contract::answer_set::Blank],
) -> Vec<&crate::contract::answer_set::Blank> {
    let mut sorted: Vec<_> = blanks.iter().collect();
    sorted.sort_by_key(|blank| blank.index);
    sorted
}

fn answer_field(qid: &str) -> String {
    format!("answer{qid}")
}

fn first_choice(choices: &[String]) -> String {
    choices.first().cloned().unwrap_or_default()
}

/// 多选按 key 升序连写，无分隔符（architecture.md:903）。排序由 xxt 做。
fn joined_choices(choices: &[String]) -> String {
    let mut keys: Vec<&str> = choices.iter().map(String::as_str).collect();
    keys.sort_unstable();
    keys.concat()
}

fn answer_type_of_answer(answer: &Answer) -> AnswerType {
    match answer {
        Answer::Choice { .. } => AnswerType::Choice,
        Answer::MultiChoice { .. } => AnswerType::MultiChoice,
        Answer::Judge { .. } => AnswerType::Judge,
        Answer::FillBlank { .. } => AnswerType::FillBlank,
        Answer::Text { .. } => AnswerType::Text,
        Answer::Composite { .. } => AnswerType::Composite,
    }
}

fn answer_type_of_response(response: &Response) -> AnswerType {
    match response {
        Response::Choice {} => AnswerType::Choice,
        Response::MultiChoice {} => AnswerType::MultiChoice,
        Response::FillBlank { .. } => AnswerType::FillBlank,
        Response::Judge {} => AnswerType::Judge,
        Response::Text {} => AnswerType::Text,
        Response::Composite {} => AnswerType::Composite,
        Response::Unsupported { .. } => AnswerType::Unsupported,
    }
}

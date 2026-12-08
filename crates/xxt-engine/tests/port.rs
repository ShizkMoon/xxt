//! 端口契约：`AnswerQuery` 的键、`JobRecord` 的 serde 形状（architecture.md §9.1）。
//!
//! 两件东西都只有一个目的：B7 在根 package 实现 `CheckpointStore` 与外部答案读取端时，
//! 引擎交出去的字段名与值与库里的列、与外部答案文件的键一一对上，不用在根 package 再翻译一遍。

use std::sync::Mutex;

use xxt_engine::{
    Answer, AnswerQuery, AnswerSource, EngineError, JobKind, JobRecord, JobState, PausedReason,
    QueryOption,
};

/// 题库替身：记下每次 `lookup` 收到的 qid 与选项 key，一律回 `None`。
#[derive(Default)]
struct RecordingAnswers {
    seen: Mutex<Vec<(String, Vec<String>)>>,
}

impl RecordingAnswers {
    fn seen(&self) -> Vec<(String, Vec<String>)> {
        self.seen.lock().unwrap().clone()
    }
}

impl AnswerSource for RecordingAnswers {
    fn lookup(&self, query: &AnswerQuery<'_>) -> Result<Option<Answer>, EngineError> {
        self.seen.lock().unwrap().push((
            query.qid.to_string(),
            query
                .options
                .iter()
                .map(|option| option.key.to_string())
                .collect(),
        ));
        Ok(None)
    }
}

#[test]
fn answer_query_without_options_keeps_the_qid() {
    let source = RecordingAnswers::default();
    let query = AnswerQuery {
        qid: "q-42",
        stem: "视频编码标准是哪一个",
        kind: "单选题",
        answer_type: 0,
        options: Vec::new(),
    };

    assert_eq!(
        source.lookup(&query).unwrap(),
        None,
        "没有预载答案时不判失败"
    );
    assert_eq!(
        source.seen(),
        vec![("q-42".to_string(), Vec::new())],
        "空选项的题型（填空、简答）也带 qid"
    );
}

#[test]
fn answer_query_with_two_options_keeps_every_key() {
    let source = RecordingAnswers::default();
    let query = AnswerQuery {
        qid: "q-7",
        stem: "下列哪些是线性变换",
        kind: "多选题",
        answer_type: 1,
        options: vec![
            QueryOption {
                key: "A",
                label: "旋转",
            },
            QueryOption {
                key: "B",
                label: "平移",
            },
        ],
    };

    assert_eq!(source.lookup(&query).unwrap(), None);
    assert_eq!(
        source.seen(),
        vec![("q-7".to_string(), vec!["A".to_string(), "B".to_string()],)],
        "外部答案按选项 key 匹配，不按选项正文"
    );
}

/// `JobRecord` 的 serde 形状＝`jobs` 表的行形状：字段名与列同名，枚举值与列字面量同字。
#[test]
fn job_record_roundtrips_through_json() {
    let record = JobRecord {
        id: 9,
        course_id: "course-1".to_string(),
        course_name: "高等数学".to_string(),
        knowledge_id: "knowledge-3".to_string(),
        jobid: "jobid-77".to_string(),
        kind: JobKind::Quiz,
        state: JobState::Paused,
        paused_reason: Some(PausedReason::Manual),
        checkpoint_secs: 120,
        attempts: 2,
    };

    let json = serde_json::to_string(&record).unwrap();

    assert_eq!(
        serde_json::from_str::<JobRecord>(&json).unwrap(),
        record,
        "serde 往返不丢字段"
    );
    for column in [
        "\"course_id\"",
        "\"course_name\"",
        "\"knowledge_id\"",
        "\"jobid\"",
        "\"kind\"",
        "\"checkpoint_secs\"",
        "\"attempts\"",
    ] {
        assert!(json.contains(column), "缺 {column}：{json}");
    }
    assert!(
        json.contains("\"state\":\"paused\""),
        "状态值与 jobs.state 的 CHECK 字面量同字：{json}"
    );
    assert!(
        json.contains("\"paused_reason\":\"manual\""),
        "等外部答案落 manual：{json}"
    );
    assert!(
        json.contains("\"kind\":\"quiz\""),
        "任务点类型值是 quiz：{json}"
    );
}

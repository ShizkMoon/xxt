//! 端口契约：`AnswerQuery` 的键与题型码、`JobRecord` 的 serde 形状（architecture.md §9.1）。
//!
//! 两件东西都只有一个目的：B7 在根 package 实现 `CheckpointStore` 与外部答案读取端时，
//! 引擎交出去的字段名与值与库里的列、与外部答案文件的键一一对上，不用在根 package 再翻译一遍。

use std::sync::Mutex;

use xxt_engine::{
    Answer, AnswerQuery, AnswerSource, EngineError, JobKind, JobRecord, JobState, PausedReason,
    QueryOption,
};

/// 一次 `lookup` 收到的键，原样记下来供断言：qid、题型码、提交 key、显示字母。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenQuery {
    qid: String,
    answer_type: i64,
    keys: Vec<String>,
    labels: Vec<String>,
}

/// 题库替身：记下每次 `lookup` 收到的键，默认回 `None`。
#[derive(Default)]
struct RecordingAnswers {
    seen: Mutex<Vec<SeenQuery>>,
    /// 给了就按值原样回一条答案（测「外部答案里的 choice 值就是提交 key」）。
    answer: Option<Answer>,
}

impl RecordingAnswers {
    fn with_answer(answer: Answer) -> Self {
        Self {
            seen: Mutex::default(),
            answer: Some(answer),
        }
    }

    fn seen(&self) -> Vec<SeenQuery> {
        self.seen.lock().unwrap().clone()
    }
}

impl AnswerSource for RecordingAnswers {
    fn lookup(&self, query: &AnswerQuery<'_>) -> Result<Option<Answer>, EngineError> {
        self.seen.lock().unwrap().push(SeenQuery {
            qid: query.qid.to_string(),
            answer_type: query.answer_type,
            keys: query.options.iter().map(|o| o.key.to_string()).collect(),
            labels: query.options.iter().map(|o| o.label.to_string()).collect(),
        });
        Ok(self.answer.clone())
    }
}

/// 取一次 `lookup` 的记录，顺带断言只查了一次。
fn only_lookup(source: &RecordingAnswers) -> SeenQuery {
    let seen = source.seen();
    assert_eq!(seen.len(), 1, "一次查询一次记录：{seen:?}");
    seen.into_iter().next().unwrap()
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
        only_lookup(&source),
        SeenQuery {
            qid: "q-42".to_string(),
            answer_type: 0,
            keys: Vec::new(),
            labels: Vec::new(),
        },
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
                label: "A",
            },
            QueryOption {
                key: "B",
                label: "B",
            },
        ],
    };

    assert_eq!(source.lookup(&query).unwrap(), None);
    assert_eq!(
        only_lookup(&source),
        SeenQuery {
            qid: "q-7".to_string(),
            answer_type: 1,
            keys: vec!["A".to_string(), "B".to_string()],
            labels: vec!["A".to_string(), "B".to_string()],
        },
        "外部答案按选项 key 匹配，不按选项正文"
    );
}

/// A6 P1-2 的证据：`key` 是提交值（`span.num_option` 的 `data`），`label` 是显示字母，
/// `randomOptions` 下两者错位。数据取 `biz-final-quiz.html:735-747` 的 qid `406606706`，
/// 与读侧解析测试 `crates/xxt-proto/tests/parse_fixtures.rs:223-251` 断言的是同一组值。
#[test]
fn final_quiz_options_carry_submit_keys_not_display_letters() {
    let source = RecordingAnswers::with_answer(Answer {
        // 外部答案文件里 choice 的值就是提交 key，不是页面上看到的字母。
        values: vec!["C".to_string()],
        source: "preloaded".to_string(),
    });
    let query = AnswerQuery {
        qid: "406606706",
        stem: "The word [asset:a1] most probably means",
        kind: "单选题",
        answer_type: 0,
        options: vec![
            QueryOption {
                key: "C",
                label: "A",
            },
            QueryOption {
                key: "D",
                label: "B",
            },
            QueryOption {
                key: "A",
                label: "C",
            },
            QueryOption {
                key: "B",
                label: "D",
            },
        ],
    };

    let answer = source.lookup(&query).unwrap().expect("预载答案应命中");
    let seen = only_lookup(&source);

    assert_eq!(
        seen.keys,
        ["C", "D", "A", "B"],
        "DOM 顺序上的 data 是 C,D,A,B"
    );
    assert_eq!(seen.labels, ["A", "B", "C", "D"], "显示字母仍是 A,B,C,D");
    for option in &query.options {
        assert_ne!(
            option.key, option.label,
            "randomOptions 下 key 与 label 必须分开"
        );
    }
    assert_eq!(
        answer.values,
        ["C"],
        "提交值落在 key 上：第一个选项的 key 是 C，显示字母是 A"
    );
    assert!(
        seen.keys.contains(&answer.values[0]),
        "每个提交值都能在 key 集合里找到"
    );
    assert_eq!(
        query.options[0].label, "A",
        "拿显示字母提交会挑中第 3 个选项（key A），答案整体错一位"
    );
}

/// A6 P2：`answer_type` 与契约同为 `i64`，组合题 19 原样传过去，不做归一也不截断。
#[test]
fn answer_type_is_the_contract_integer() {
    let source = RecordingAnswers::default();
    let query = AnswerQuery {
        qid: "q-19",
        stem: "听力材料第 1 题",
        kind: "听力题",
        answer_type: 19,
        options: Vec::new(),
    };

    let answer_type: i64 = query.answer_type;
    source.lookup(&query).unwrap();

    assert_eq!(only_lookup(&source).answer_type, answer_type);
    assert_eq!(answer_type, 19, "组合题的码原样传，不压成 text 的 4");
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

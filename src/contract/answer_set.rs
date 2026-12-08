//! `xxt.answer-set/v1`（architecture.md §7）：Agent 交给 xxt 的答案包。

use serde::{Deserialize, Serialize};

use super::question_set::Target;
use super::{nonzero_u32, required_nullable, AnswerSetVersion};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerSet {
    pub schema_version: AnswerSetVersion,
    /// 从 question-set 逐字段复制；不相等即拒收（退出码 2）。
    pub target: Target,
    pub answers: Vec<Answer>,
}

/// 六种答案类型，tagged union（architecture.md §7.2）。`type` 之外的字段由 `type` 决定。
///
/// `deny_unknown_fields` 在内部 tag 的枚举上只对结构体变体生效，这六个变体都是结构体，
/// 所以变体内部的未知键也是错误（§7.2「未知字段一律拒收」）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Choice {
        qid: String,
        /// 恰好一个元素，值是 option 的 `key`。
        choices: Vec<String>,
    },
    MultiChoice {
        qid: String,
        /// 至少一个元素，互不重复；排序由 xxt 做。
        choices: Vec<String>,
    },
    Judge {
        qid: String,
        value: bool,
    },
    FillBlank {
        qid: String,
        blanks: Vec<Blank>,
    },
    Text {
        qid: String,
        text: String,
        artifacts: Vec<Artifact>,
    },
    Composite {
        qid: String,
        children: Vec<ChildAnswer>,
    },
}

/// 组合题子答案用 `id` 而不是 `qid`，与 question-set 的 `children[].id` 一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChildAnswer {
    Choice {
        id: String,
        choices: Vec<String>,
    },
    MultiChoice {
        id: String,
        choices: Vec<String>,
    },
    Judge {
        id: String,
        value: bool,
    },
    FillBlank {
        id: String,
        blanks: Vec<Blank>,
    },
    Text {
        id: String,
        text: String,
        artifacts: Vec<Artifact>,
    },
}

/// 空位序号到文本的映射，不是从 0 起的数组下标：平台字段是 `answerEditor{qid}{n}`，n 从 1 起。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blank {
    #[serde(deserialize_with = "nonzero_u32")]
    pub index: u32,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Image,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub kind: ArtifactKind,
    /// 绝对路径，指向调用方机器上的普通文件。
    pub path: String,
    /// 键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub filename: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub mime: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub sha256: Option<String>,
}

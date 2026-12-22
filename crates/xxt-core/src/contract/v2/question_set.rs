//! `xxt.question-set/v1`（设计 §5.3、§5.5）：v2 题型归一与题目契约。
//!
//! 这里只做纯类型、纯归一与摘要，不读取页面、不下载素材。`question-set` 只带定位信息，
//! 不含 cookie、隐藏表单、token、objectid、签名 URL、手机号等会话材料；选项的 `key` 是
//! 平台提交值，`label` 只是显示字母，答案一律按 `key` 校验。

use std::collections::{BTreeMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{wire_enum, QuestionSetVersion};

/// 页面隐藏 `answertype` 键存在但值为空时调用方使用的哨兵值；保留为未知码处理。
/// 键完全缺失时：有 `reading_answer` 子题结构推断为 19，否则按 ParseDrift 失败关闭。
pub const RAW_ANSWER_TYPE_MISSING: i64 = -1;

/// 启用的原码集合：0 单选、1 多选、2/9/10 填空、3 判断、4/5/7/8/18 简答类文本、
/// 6 论述、14/15/16/19 组合（听力）。
///
/// 组合题仅在父题结构满足 [`composite_children_supported`] 时可用；启用判据在
/// [`Question::is_unsupported`] 里按整道题判断。
pub const ENABLED_RAW_ANSWER_TYPES: [i64; 16] =
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 14, 15, 16, 18, 19];

wire_enum!(plain
    /// 规范正文格式；v1 只认 `plain_text_asset_refs_v1`。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum ContentFormat {
        PlainTextAssetRefsV1 => "plain_text_asset_refs_v1",
    }
);

/// 一份 quiz / homework 的题目集；只含题目与必要的运行元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionSet {
    pub schema_version: QuestionSetVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_point_key: Option<String>,
    pub content_format: ContentFormat,
    pub questions: Vec<Question>,
}

/// 单题。`raw_answer_type` 保留平台原码，`response` 只按启用表归一。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub qid: String,
    pub number: u32,
    pub raw_answer_type: i64,
    pub type_name: String,
    pub stem: String,
    pub response: QuestionResponse,
    #[serde(default)]
    pub assets: Vec<QuestionAsset>,
    /// 复合题子的子题；v1 其余题型为空，JSON 省略空数组。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Question>,
}

impl Question {
    /// 含未启用原码、`unsupported` 响应，或结构不合法的组合题即视为不支持；整份题集因此被拦下。
    ///
    /// 组合题（14/15/16/19）必须同时满足：响应为 `composite`、至少一个子题、子题 qid
    /// 唯一非空、每个子题只带 0 单选 / 1 多选 / 2 填空 / 3 判断 / 4 文本且无嵌套；
    /// 任一子题不合格都让父题整体 fail closed。既有 19 已禁止嵌套，14/15/16 沿用该边界。
    pub fn is_unsupported(&self) -> bool {
        match &self.response {
            QuestionResponse::Unsupported { .. } => true,
            QuestionResponse::FillBlank { blanks } if !valid_blank_slots(blanks) => true,
            _ if matches!(self.raw_answer_type, 14 | 15 | 16 | 19) => {
                !matches!(self.response, QuestionResponse::Composite {})
                    || !composite_children_supported(&self.children)
            }
            _ => {
                !is_enabled_raw_answer_type(self.raw_answer_type)
                    || !response_matches_raw_answer_type(self.raw_answer_type, &self.response)
            }
        }
    }
}

/// 组合题的子题结构判据：非空、qid 唯一非空、子题只允许 0/1/2/3/4 且无嵌套。
/// raw 2 的空位槽必须非空、从 1 连续编号且不超过 [`MAX_BLANK_SLOTS`]；raw 4 必须是 `short` 文本。
pub fn composite_children_supported(children: &[Question]) -> bool {
    if children.is_empty() {
        return false;
    }
    let mut seen = HashSet::new();
    children.iter().all(|child| {
        if child.qid.trim().is_empty()
            || !seen.insert(child.qid.as_str())
            || !child.children.is_empty()
            || !(0..=4).contains(&child.raw_answer_type)
            || !response_matches_raw_answer_type(child.raw_answer_type, &child.response)
        {
            return false;
        }
        match &child.response {
            QuestionResponse::FillBlank { blanks } => valid_blank_slots(blanks),
            _ => true,
        }
    })
}

/// 选项：`key` 是平台提交值，`label` 是显示字母，二者可以不同。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    pub key: String,
    pub label: String,
    pub text: String,
}

/// 填空题空位；`index` 从 1 起，顺序就是答案 `blanks` 的顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlankSlot {
    pub index: u32,
}

/// 单题空位槽上限：解析器、题目集归一与答案契约共用同一上限，避免页面声明
/// 超大空位数导致按范围分配。
pub const MAX_BLANK_SLOTS: u32 = 128;

/// 空位槽合法性：非空、从 1 连续编号且数量不超过 [`MAX_BLANK_SLOTS`]。
pub fn valid_blank_slots(slots: &[BlankSlot]) -> bool {
    !slots.is_empty()
        && slots.len() <= MAX_BLANK_SLOTS as usize
        && slots
            .iter()
            .enumerate()
            .all(|(position, slot)| slot.index == position as u32 + 1)
}

/// 题干可见占位 `【n】` 的最大编号；没有占位返回 `Some(0)`，数字超限或溢出返回 `None`。
pub fn max_blank_marker(stem: &str) -> Option<u32> {
    let mut max = 0u32;
    let mut rest = stem;
    while let Some(start) = rest.find('【') {
        rest = &rest[start + '【'.len_utf8()..];
        let Some(end) = rest.find('】') else {
            break;
        };
        let token = rest[..end].trim();
        if !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit()) {
            let index = token.parse::<u32>().ok()?;
            if index > MAX_BLANK_SLOTS {
                return None;
            }
            max = max.max(index);
        }
        rest = &rest[end + '】'.len_utf8()..];
    }
    Some(max)
}

/// 可作答形态。v1 启用 `choice` / `multi_choice` / `fill_blank` / `judge` /
/// `text`（4/5/7/8/18 为 `short`、6 为 `long`）/ `composite`（14/15/16/19 条件启用）；
/// 其它原码一律 `unsupported`，保留原码、题型名与候选形态，不降级成文本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuestionResponse {
    Choice {
        options: Vec<QuestionOption>,
    },
    MultiChoice {
        options: Vec<QuestionOption>,
    },
    FillBlank {
        blanks: Vec<BlankSlot>,
    },
    Judge {},
    Text {
        mode: TextMode,
    },
    /// 组合题 14/15/16/19：父题为材料 / 音频，子题在 `Question.children`。
    Composite {},
    Unsupported {
        raw_answer_type: i64,
        type_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        candidate: Option<UnsupportedCandidate>,
    },
}

impl QuestionResponse {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Choice { .. } => "choice",
            Self::MultiChoice { .. } => "multi_choice",
            Self::FillBlank { .. } => "fill_blank",
            Self::Judge {} => "judge",
            Self::Text { .. } => "text",
            Self::Composite {} => "composite",
            Self::Unsupported { .. } => "unsupported",
        }
    }
}

wire_enum!(plain
    /// 文本作答模式：4/5/7/8/18 为 `short`，6 论述为 `long`。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum TextMode {
        Short => "short", Long => "long",
    }
);

wire_enum!(plain
    /// 未启用题型的候选形态，只作提示，不代表 v1 支持。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum UnsupportedCandidate {
        TextLong => "text_long", FillBlank => "fill_blank", NativeJson => "native_json", Sorting => "sorting",
        Composite => "composite", Program => "program", MultiChoice => "multi_choice", Attachment => "attachment",
        Writing => "writing",
    }
);

wire_enum!(plain
    /// 素材角色，与 asset-manifest 的 role 枚举一致。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum AssetRole {
        StemImage => "stem_image", OptionImage => "option_image", Audio => "audio", Video => "video",
        Attachment => "attachment", Instructions => "instructions", Captcha => "captcha", Other => "other",
    }
);

/// 题目集阶段的素材定位；只给编号、角色与所属题目 / 选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionAsset {
    /// 正文里的占位编号 `[asset:aN]` 对应的 `aN`。
    pub id: String,
    pub role: AssetRole,
    pub qid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_key: Option<String>,
}

/// `question.unsupported` 事件与 `QuestionUnsupported` 错误共用的摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsupportedSummary {
    pub unsupported_count: u32,
    /// 原码字符串到题数；同一原码去重计数。
    pub raw_types: BTreeMap<String, u32>,
    /// 最多 [`MAX_UNSUPPORTED_QIDS`] 个 qid，按题目顺序。
    pub qids: Vec<String>,
    pub truncated: bool,
}

/// `question.unsupported` 事件的 qids 上限（设计 §5.8）。
pub const MAX_UNSUPPORTED_QIDS: usize = 20;

/// 原码启用判据：认 0..=10、14/15/16、18/19；其余已知 / 未知码都不启用。
///
/// 组合题（14/15/16/19）的结构条件见 [`Question::is_unsupported`] 与
/// [`composite_children_supported`]。
pub const fn is_enabled_raw_answer_type(raw_answer_type: i64) -> bool {
    matches!(raw_answer_type, 0..=10 | 14 | 15 | 16 | 18 | 19)
}

/// 响应形态是否与 raw 原码配对：4/5/7/8/18 必须 `text(short)`，6 必须 `text(long)`，
/// 其余启用码按 [`response_kind_for_raw_answer_type`] 比对。
pub fn response_matches_raw_answer_type(raw_answer_type: i64, response: &QuestionResponse) -> bool {
    match (raw_answer_type, response) {
        (
            4 | 5 | 7 | 8 | 18,
            QuestionResponse::Text {
                mode: TextMode::Short,
            },
        ) => true,
        (
            6,
            QuestionResponse::Text {
                mode: TextMode::Long,
            },
        ) => true,
        (4 | 5 | 6 | 7 | 8 | 18, _) => false,
        _ => response_kind_for_raw_answer_type(raw_answer_type) == Some(response.kind()),
    }
}

/// 启用原码对应的 response kind；未启用返回 `None`。
pub const fn response_kind_for_raw_answer_type(raw_answer_type: i64) -> Option<&'static str> {
    match raw_answer_type {
        0 => Some("choice"),
        1 => Some("multi_choice"),
        2 | 9 | 10 => Some("fill_blank"),
        3 => Some("judge"),
        4 | 5 | 6 | 7 | 8 | 18 => Some("text"),
        14 | 15 | 16 | 19 => Some("composite"),
        _ => None,
    }
}

/// 未启用原码的候选形态；表外或缺少候选信息的码返回 `None`。
pub const fn candidate_for_raw_answer_type(raw_answer_type: i64) -> Option<UnsupportedCandidate> {
    match raw_answer_type {
        10 => Some(UnsupportedCandidate::FillBlank),
        11 | 20 | 24 => Some(UnsupportedCandidate::NativeJson),
        13 => Some(UnsupportedCandidate::Sorting),
        14 | 15 | 16 | 19 => Some(UnsupportedCandidate::Composite),
        17 => Some(UnsupportedCandidate::Program),
        21 => Some(UnsupportedCandidate::MultiChoice),
        22 => Some(UnsupportedCandidate::Attachment),
        26 => Some(UnsupportedCandidate::Writing),
        _ => None,
    }
}

/// 纯题型归一：输入原码、题型名、选项与空位，输出严格 response。
///
/// 启用码只产出对应的强类型变体；14/15/16/19 产出 `composite`，子题结构是否合法由
/// 题目集的 `is_unsupported` 判据决定。其它已知码与未知码一律 `unsupported`，不降级。
pub fn normalize_response(
    raw_answer_type: i64,
    type_name: &str,
    options: &[QuestionOption],
    blank_indices: &[u32],
) -> QuestionResponse {
    match raw_answer_type {
        0 => QuestionResponse::Choice {
            options: options.to_vec(),
        },
        1 => QuestionResponse::MultiChoice {
            options: options.to_vec(),
        },
        2 | 9 | 10 => QuestionResponse::FillBlank {
            blanks: blank_indices
                .iter()
                .copied()
                .map(|index| BlankSlot { index })
                .collect(),
        },
        3 => QuestionResponse::Judge {},
        4 | 5 | 7 | 8 | 18 => QuestionResponse::Text {
            mode: TextMode::Short,
        },
        6 => QuestionResponse::Text {
            mode: TextMode::Long,
        },
        14 | 15 | 16 | 19 => QuestionResponse::Composite {},
        raw => QuestionResponse::Unsupported {
            raw_answer_type: raw,
            type_name: type_name.to_owned(),
            candidate: candidate_for_raw_answer_type(raw),
        },
    }
}

/// 汇总题集里的不支持题目；全支持时返回 `None`。
pub fn unsupported_summary(question_set: &QuestionSet) -> Option<UnsupportedSummary> {
    let mut count: u32 = 0;
    let mut raw_types = BTreeMap::new();
    let mut qids = Vec::new();
    let mut truncated = false;

    for question in &question_set.questions {
        if !question.is_unsupported() {
            continue;
        }
        count = count.saturating_add(1);
        *raw_types
            .entry(question.raw_answer_type.to_string())
            .or_insert(0) += 1;
        if qids.len() < MAX_UNSUPPORTED_QIDS {
            qids.push(question.qid.clone());
        } else {
            truncated = true;
        }
    }

    if count == 0 {
        return None;
    }
    Some(UnsupportedSummary {
        unsupported_count: count,
        raw_types,
        qids,
        truncated,
    })
}

/// 对外可复用的规范 JSON：对象键按字典序递归排序、无多余空白、字符串按 JSON 规则转义。
pub fn canonical_json<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let value = serde_json::to_value(value)?;
    let mut out = String::new();
    write_canonical(&value, &mut out)?;
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut String) -> Result<(), serde_json::Error> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            let encoded = serde_json::to_string(text)?;
            out.push_str(&encoded);
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let encoded = serde_json::to_string(key)?;
                out.push_str(&encoded);
                out.push(':');
                write_canonical(&map[key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// 题目集的稳定摘要：规范 JSON 的 sha256 小写十六进制。
pub fn question_set_digest(question_set: &QuestionSet) -> String {
    let canonical = canonical_json(question_set).expect("QuestionSet must serialize to JSON");
    Sha256::digest(canonical.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

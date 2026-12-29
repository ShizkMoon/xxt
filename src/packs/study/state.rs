//! `StudyState`：study run 的 durable checkpoint 形状、题目策略与不变量。
//!
//! checkpoint 只放恢复所需的任务点状态、当前步、quiz 摘要与内部素材定位；不含 cookie、
//! 密码、答案、URL 或敏感字段。题目集（含题干、选项、答案文本）只存在 CAS，checkpoint
//! 仅保留 `question_set_sha256` 与 `question_set_digest`，恢复时从 CAS 重读并复算摘要；
//! 旧版 checkpoint 里的 `quiz.question_set` 明文只在迁移到 CAS 前于内存中兼容读取。

use serde::{Deserialize, Serialize};
use xxt_core::contract::v2::{
    ArtifactKind, AssetRole, BlockedReason, Question, QuestionSet, question_set_digest,
    unsupported_summary,
};

use crate::kernel::cas::Cas;
use crate::kernel::config::Config;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::runs::validate_checkpoint;
use crate::kernel::store::Run;
use crate::proto::model::{CardAttachment, Course};

/// `StudyState.version`：结构变更时递增。
pub const STUDY_STATE_VERSION: u32 = 1;

/// 已取证的 `isdrag` 默认值（`mooc-ans` 前缀、真账号 7 跳均为 200）。
pub const DEFAULT_ISDRAG: u8 = 3;

/// 已取证的媒体上报前缀默认值。
pub const DEFAULT_MEDIA_PREFIX: crate::proto::endpoints::MediaLogPrefix =
    crate::proto::endpoints::MediaLogPrefix::MoocAns;

/// 单任务点最多上报次数；到顶仍 `isPassed=false` 则失败，绝不冒充完成。
pub const MAX_MEDIA_REPORTS: u32 = 64;

/// 单任务点因明确 403/9010 进入 challenge 恢复的次数上限；到顶后失败关闭，避免 resume 死循环。
pub const MAX_TASK_RECOVERIES: u32 = 2;

/// 课程定位（来自已解析的课程列表，不含会话凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StudyCourse {
    pub course_id: String,
    pub clazz_id: String,
    pub cpi: String,
    pub name: String,
}

impl StudyCourse {
    pub fn from_course(course: &Course) -> Self {
        Self {
            course_id: course.courseid.clone(),
            clazz_id: course.clazzid.clone(),
            cpi: course.cpi.clone(),
            name: course.name.clone(),
        }
    }

    pub fn to_course(&self) -> Course {
        Course {
            name: self.name.clone(),
            teacher: String::new(),
            courseid: self.course_id.clone(),
            clazzid: self.clazz_id.clone(),
            cpi: self.cpi.clone(),
        }
    }
}

/// 任务点类型；未知类型不再中止整门课，按不可自动完成任务点处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Video,
    Audio,
    Document,
    Reading,
    Quiz,
    Hyperlink,
    Live,
    Unknown,
}

impl TaskKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Document => "document",
            Self::Reading => "reading",
            Self::Quiz => "quiz",
            Self::Hyperlink => "hyperlink",
            Self::Live => "live",
            Self::Unknown => "unknown",
        }
    }

    /// 是否存在已验证的自动推进路径；`hyperlink`/`live` 与未知类型仅识别不伪造完成。
    pub const fn is_auto_executable(self) -> bool {
        matches!(
            self,
            Self::Video | Self::Audio | Self::Document | Self::Reading | Self::Quiz
        )
    }

    /// `property.module` → 类型。只有 `insertvideo` 有已验证的文字证据；其余取值按
    /// 设计类型表保守映射（未独立取证），认不出的一律 `Unknown`。
    pub fn from_module(module: Option<&str>) -> Self {
        match module.map(str::trim).unwrap_or_default() {
            "insertvideo" => Self::Video,
            "insertaudio" | "audio" => Self::Audio,
            "insertdoc" | "document" | "doc" => Self::Document,
            "read" | "reading" => Self::Reading,
            "work" | "quiz" => Self::Quiz,
            "hyperlink" | "insertlink" | "link" => Self::Hyperlink,
            "insertlive" | "live" => Self::Live,
            _ => Self::Unknown,
        }
    }

    /// 先按 `property.module`，认不出时回退卡片顶层 `type`（文档/阅读卡常见）。
    pub fn from_card(card: &CardAttachment) -> Self {
        let kind = Self::from_module(card.module.as_deref());
        if kind != Self::Unknown {
            return kind;
        }
        match card.card_type.as_deref() {
            Some("document" | "doc") => Self::Document,
            Some("read" | "reading") => Self::Reading,
            Some("video") => Self::Video,
            Some("audio") => Self::Audio,
            Some("work" | "workid" | "quiz") => Self::Quiz,
            Some("hyperlink" | "insertlink" | "link") => Self::Hyperlink,
            Some("insertlive" | "live") => Self::Live,
            _ => Self::Unknown,
        }
    }
}

/// 任务点不可自动完成的原因；只描述本地可判定事实，不含敏感信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskBlockReason {
    TaskKindUnsupported,
}

impl TaskBlockReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TaskKindUnsupported => "task_kind_unsupported",
        }
    }
}

/// 任务点在本次 run 中的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[serde(alias = "blocked")]
    Pending,
    /// 服务端确认完成（视频/音频来自上报响应，文档/阅读来自完成响应，quiz 来自回查）。
    Passed,
    Failed,
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

/// 一个任务点。字段全部来自任务卡或本地进度；`key` 跨发现/续跑稳定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPoint {
    pub key: String,
    pub kind: TaskKind,
    pub knowledge_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_info: Option<String>,
    /// 文档/阅读完成上报需要的任务级 token；只留在本地 checkpoint。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jtoken: Option<String>,
    #[serde(default)]
    pub duration_secs: u32,
    pub status: TaskStatus,
    /// 非测验且无已验证完成路径时的阻断原因；旧 checkpoint 缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<TaskBlockReason>,
    #[serde(default)]
    pub playing_secs: u32,
    #[serde(default)]
    pub reports: u32,
    /// instant 模式的全时长探针是否已经尝试（每任务点最多一次）；旧 checkpoint 缺省为 false。
    #[serde(default, skip_serializing_if = "is_false")]
    pub instant_probed: bool,
    /// 因 403/9010 进入 challenge 恢复的累计次数；旧 checkpoint 缺省为 0。
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub recoveries: u32,
    /// 最近一次明确 403 拒绝时的媒体观测摘要（sha256）；恢复时必须观察到新状态才重报。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_observation: Option<String>,
    /// 卡片 `rt`（`property.rt` 或 `otherInfo -rt_d|-rt_1`）；缺省上报用 0.9。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rt: Option<String>,
    /// 卡片 `attDuration` 原始值（有值才发）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub att_duration: Option<String>,
    /// 卡片 `attDurationEnc`（有值才发）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub att_duration_enc: Option<String>,
    /// 卡片 `videoFaceCaptureEnc`；上报时空值也必须带同名参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_face_capture_enc: Option<String>,
    /// 发现该任务卡时命中的任务卡页号 `num`；旧 checkpoint 缺省为 `None`，回查走整章扫描。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_page: Option<u8>,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl TaskPoint {
    /// 从一张卡片生成任务点。非任务点附件（`job != true` 的视频/音频/文档/链接）与
    /// `property.read=true` 的阅读卡片返回 `None`；作业卡（`workid`/`property._jobid`）
    /// 可缺 `job` 字段，仍保留为任务点。卡片 `isPassed=true` 直接记为已通过。
    pub fn from_card(knowledge_id: &str, index: usize, card: &CardAttachment) -> Option<Self> {
        Self::from_card_at_page(knowledge_id, index, card, None)
    }

    /// 同 [`Self::from_card`]，并记录卡片来源页号（供后续定点回查）。
    pub fn from_card_at_page(
        knowledge_id: &str,
        index: usize,
        card: &CardAttachment,
        card_page: Option<u8>,
    ) -> Option<Self> {
        let kind = TaskKind::from_card(card);
        let non_task = match card.job {
            Some(true) => false,
            Some(false) => kind != TaskKind::Quiz,
            // 已核实参考规则：视频/音频/文档/链接/直播等只有 `job=true` 才算任务点，缺 `job` 不收；
            // 作业卡（workid/quiz）与阅读卡例外，缺 `job` 仍保留。
            None => !matches!(kind, TaskKind::Quiz | TaskKind::Reading),
        };
        if non_task {
            return None;
        }
        if kind == TaskKind::Reading && card.property_read == Some(true) {
            return None;
        }
        let identity = card
            .jobid
            .clone()
            .or_else(|| card.object_id.clone())
            .unwrap_or_else(|| format!("n{index}"));
        let key = format!("{}:{}:{}", kind.as_str(), knowledge_id, identity);
        let status = if card.is_passed == Some(true) {
            TaskStatus::Passed
        } else {
            TaskStatus::Pending
        };
        Some(Self {
            key,
            kind,
            knowledge_id: knowledge_id.to_owned(),
            object_id: card.object_id.clone(),
            jobid: card.jobid.clone(),
            other_info: card.other_info.clone(),
            jtoken: card.jtoken.clone(),
            duration_secs: card.duration_secs.unwrap_or(0),
            status,
            blocked_reason: if status == TaskStatus::Pending && !kind.is_auto_executable() {
                Some(TaskBlockReason::TaskKindUnsupported)
            } else {
                None
            },
            playing_secs: card
                .play_time_ms
                .map(|ms| u32::try_from(ms / 1000).unwrap_or(u32::MAX))
                .unwrap_or(0),
            reports: 0,
            instant_probed: false,
            recoveries: 0,
            rejected_observation: None,
            rt: card.rt.clone(),
            att_duration: card.att_duration.clone(),
            att_duration_enc: card.att_duration_enc.clone(),
            video_face_capture_enc: card.video_face_capture_enc.clone(),
            card_page,
        })
    }
}

/// 题目素材的内部来源（只在 checkpoint 里；question-set 与 asset-manifest 都不输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuizAssetSource {
    pub id: String,
    pub qid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_key: Option<String>,
    pub role: AssetRole,
    /// 题目页给出的 32 位对象 id；直链素材在准备阶段下载入 CAS 后为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objectid: Option<String>,
    /// 直链素材入 CAS 后的 sha256；objectid 素材为 `None`。checkpoint 绝不存直链 URL。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

/// 已上传附件的 checkpoint 记录：只存定位与摘要，不含本地路径、文件名或答案。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuizUploadedArtifact {
    pub owner: String,
    pub slot: u32,
    pub kind: ArtifactKind,
    pub sha256: String,
    pub objectid: String,
    pub embed_digest: String,
}

/// quiz 任务点的持久状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuizState {
    pub task_point_key: String,
    /// 题目集 JSON 在 CAS 中的 sha256；checkpoint 不存题干/选项/答案文本。
    #[serde(default)]
    pub question_set_sha256: String,
    /// 题目集的契约摘要；恢复时用它复核 CAS 内容。
    #[serde(default)]
    pub question_set_digest: String,
    /// 旧版 checkpoint 的明文题目集字段：兼容解码，永不重新写出。
    #[serde(default, rename = "question_set", skip_serializing)]
    pub legacy_question_set: Option<String>,
    #[serde(default)]
    pub assets: Vec<QuizAssetSource>,
    #[serde(default)]
    pub auto_attempts: u32,
    /// 首次认领时写死为当时的 `agent.max_attempts`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_attempts_limit: Option<u32>,
    #[serde(default)]
    pub unsupported_notified: bool,
    #[serde(default)]
    pub exhausted_notified: bool,
    /// 上传成功后逐项写入的附件复用记录；旧 checkpoint 缺省为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uploaded_artifacts: Vec<QuizUploadedArtifact>,
}

impl QuizState {
    /// 从 CAS 重读题目集；旧 checkpoint 尚未迁移时回退到内存里的明文副本。
    pub fn question_set(&self, cas: &Cas, profile_id: i64) -> Result<QuestionSet, KernelError> {
        if let Some(raw) = &self.legacy_question_set {
            return serde_json::from_str(raw).map_err(|err| {
                KernelError::internal(format!("StudyState 里的题目集不是合法 JSON：{err}"))
            });
        }
        let blob = cas.verify(Some(profile_id), &self.question_set_sha256)?;
        let bytes = std::fs::read(&blob.path)
            .map_err(|err| KernelError::internal(format!("读取题目集 CAS 文件失败：{err}")))?;
        let set: QuestionSet = serde_json::from_slice(&bytes)
            .map_err(|err| KernelError::internal(format!("CAS 里的题目集不是合法 JSON：{err}")))?;
        if !self.question_set_digest.is_empty()
            && question_set_digest(&set) != self.question_set_digest
        {
            return Err(KernelError::new(
                ErrorCode::BlobCorrupt,
                "CAS 里的题目集摘要与 checkpoint 不一致",
            ));
        }
        Ok(set)
    }

    /// 旧 checkpoint 的明文题目集迁移到 CAS；已是新形态时无操作。
    pub fn migrate_legacy_question_set(
        &mut self,
        cas: &Cas,
        profile_id: i64,
    ) -> Result<(), KernelError> {
        let Some(raw) = self.legacy_question_set.clone() else {
            return Ok(());
        };
        let set: QuestionSet = serde_json::from_str(&raw).map_err(|err| {
            KernelError::internal(format!("旧 checkpoint 里的题目集不是合法 JSON：{err}"))
        })?;
        let outcome = cas.put_bytes(Some(profile_id), raw.as_bytes(), None)?;
        self.question_set_sha256 = outcome.blob.sha256;
        self.question_set_digest = question_set_digest(&set);
        self.legacy_question_set = None;
        Ok(())
    }

    pub fn effective_limit(&self, config: &Config) -> u32 {
        self.auto_attempts_limit
            .unwrap_or(config.agent.max_attempts)
            .clamp(1, 10)
    }
}

/// 执行阶段；用于 `run resume` / `study.answer` 恢复时判断下一步。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StudyPhase {
    Discover,
    Run,
    QuizWait,
    QuizSubmit,
    QuizCaptcha,
    QuizRecheck,
    Failed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StudyStateWire {
    version: u32,
    course: StudyCourse,
    phase: StudyPhase,
    #[serde(default)]
    task_points: Vec<TaskPoint>,
    #[serde(default)]
    current: usize,
    #[serde(default)]
    quiz: Option<QuizState>,
    /// 旧 checkpoint 的顶层 `blocked` 字段，解码时丢弃，不再写出。
    #[serde(default)]
    #[allow(dead_code)]
    blocked: Option<serde_json::Value>,
}

/// study run 的 checkpoint。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StudyState {
    pub version: u32,
    pub course: StudyCourse,
    pub phase: StudyPhase,
    #[serde(default)]
    pub task_points: Vec<TaskPoint>,
    #[serde(default)]
    pub current: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiz: Option<QuizState>,
}

impl<'de> Deserialize<'de> for StudyState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire: StudyStateWire =
            serde_json::from_value(serde_json::Value::deserialize(deserializer)?)
                .map_err(serde::de::Error::custom)?;
        let mut task_points = wire.task_points;
        for point in &mut task_points {
            if point.jtoken.as_deref() == Some("") {
                point.jtoken = None;
            }
        }
        Ok(Self {
            version: wire.version,
            course: wire.course,
            phase: wire.phase,
            task_points,
            current: wire.current,
            quiz: wire.quiz,
        })
    }
}

impl StudyState {
    pub fn initial(course: &Course) -> Self {
        Self {
            version: STUDY_STATE_VERSION,
            course: StudyCourse::from_course(course),
            phase: StudyPhase::Discover,
            task_points: Vec::new(),
            current: 0,
            quiz: None,
        }
    }

    pub fn decode(raw: &str) -> Result<Self, KernelError> {
        serde_json::from_str(raw)
            .map_err(|err| KernelError::internal(format!("StudyState checkpoint 损坏：{err}")))
    }

    pub fn from_run(run: &Run) -> Result<Self, KernelError> {
        Self::decode(&run.checkpoint)
    }

    /// 序列化并过内核 checkpoint 校验（大小、JSON、禁键）。
    ///
    /// 旧版明文题目集尚未迁移到 CAS 时拒绝写出，避免静默丢失题目集或重新落库题干。
    pub fn encode(&self) -> Result<String, KernelError> {
        if self
            .quiz
            .as_ref()
            .is_some_and(|quiz| quiz.legacy_question_set.is_some())
        {
            return Err(KernelError::new(
                ErrorCode::Conflict,
                "quiz 题目集仍是旧 checkpoint 明文，先迁移到 CAS 再写回",
            ));
        }
        let text = serde_json::to_string(self)
            .map_err(|err| KernelError::internal(format!("StudyState 序列化失败：{err}")))?;
        validate_checkpoint(&text).map_err(KernelError::from)?;
        Ok(text)
    }

    pub fn course_model(&self) -> Course {
        self.course.to_course()
    }

    pub fn current_task(&self) -> Option<&TaskPoint> {
        self.task_points.get(self.current)
    }

    pub fn current_task_mut(&mut self) -> Option<&mut TaskPoint> {
        self.task_points.get_mut(self.current)
    }

    pub fn task_index(&self, key: &str) -> Option<usize> {
        self.task_points.iter().position(|point| point.key == key)
    }

    pub fn all_passed(&self) -> bool {
        !self.task_points.is_empty()
            && self
                .task_points
                .iter()
                .all(|point| point.status == TaskStatus::Passed)
    }

    pub fn passed_count(&self) -> usize {
        self.task_points
            .iter()
            .filter(|point| point.status == TaskStatus::Passed)
            .count()
    }

    pub fn blocked_count(&self) -> usize {
        self.task_points
            .iter()
            .filter(|point| point.status != TaskStatus::Passed && point_is_blocked(point))
            .count()
    }

    /// 剩余未完成项是否全部不可自动完成（旧 checkpoint 缺 `blocked_reason` 时按类型判定）。
    pub fn all_unfinished_blocked(&self) -> bool {
        let mut any = false;
        for point in &self.task_points {
            if point.status == TaskStatus::Passed {
                continue;
            }
            any = true;
            if !point_is_blocked(point) {
                return false;
            }
        }
        any
    }

    /// 完成结果的安全摘要（不含答案/URL/objectid）。
    pub fn result_value(&self) -> serde_json::Value {
        let points: Vec<serde_json::Value> = self
            .task_points
            .iter()
            .map(|point| {
                let mut entry = serde_json::json!({
                    "task_point_key": point.key,
                    "kind": point.kind.as_str(),
                    "status": point.status.as_str(),
                });
                if point.status != TaskStatus::Passed && point_is_blocked(point) {
                    let reason = point
                        .blocked_reason
                        .unwrap_or(TaskBlockReason::TaskKindUnsupported);
                    entry["blocked_reason"] = serde_json::json!(reason.as_str());
                }
                entry
            })
            .collect();
        serde_json::json!({
            "course_id": self.course.course_id,
            "clazz_id": self.course.clazz_id,
            "passed": self.passed_count(),
            "total": self.task_points.len(),
            "blocked": self.blocked_count(),
            "task_points": points,
        })
    }

    /// 旧 checkpoint 的明文题目集迁移到 CAS（幂等）；供各写路径加载后调用。
    pub fn migrate_legacy_quiz(&mut self, cas: &Cas, profile_id: i64) -> Result<(), KernelError> {
        let Some(quiz) = self.quiz.as_mut() else {
            return Ok(());
        };
        quiz.migrate_legacy_question_set(cas, profile_id)
    }

    /// quiz 任务点全部通过时必须已无 quiz 等待；返回结果里的摘要。
    pub fn quiz_question_set(
        &self,
        cas: &Cas,
        profile_id: i64,
    ) -> Result<Option<(String, QuestionSet)>, KernelError> {
        let Some(quiz) = &self.quiz else {
            return Ok(None);
        };
        Ok(Some((
            quiz.task_point_key.clone(),
            quiz.question_set(cas, profile_id)?,
        )))
    }
}

fn point_is_blocked(point: &TaskPoint) -> bool {
    point.blocked_reason.is_some() || !point.kind.is_auto_executable()
}

/// 题目策略判定；`blocked_reason=None` 表示自动认领在策略上允许。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuizPolicy {
    pub blocked_reason: Option<BlockedReason>,
    pub has_audio: bool,
}

impl QuizPolicy {
    pub fn claimable(self) -> bool {
        self.blocked_reason.is_none()
    }
}

/// 题集里是否出现音频素材（含组合题子题）。
pub fn has_audio_asset(questions: &[Question]) -> bool {
    questions.iter().any(|question| {
        question
            .assets
            .iter()
            .any(|asset| asset.role == AssetRole::Audio)
            || has_audio_asset(&question.children)
    })
}

/// `[study] listening_auto` 与自动尝试上限对认领的共同约束。
pub fn quiz_policy(quiz: &QuizState, set: &QuestionSet, config: &Config) -> QuizPolicy {
    let has_audio = has_audio_asset(&set.questions);
    let blocked_reason = if unsupported_summary(set).is_some() {
        Some(BlockedReason::Unsupported)
    } else if has_audio && !config.study.listening_auto {
        Some(BlockedReason::ListeningAutoDisabled)
    } else if quiz.auto_attempts >= quiz.effective_limit(config) {
        Some(BlockedReason::Exhausted)
    } else {
        None
    };
    QuizPolicy {
        blocked_reason,
        has_audio,
    }
}

/// 一个 profile 下 `waiting(answer)` 的 study run 是否带有效认领租约。
pub fn has_valid_claim(run: &Run, now: i64) -> bool {
    run.lease_owner
        .as_deref()
        .is_some_and(|owner| owner.starts_with("claim:"))
        && run.lease_until.is_some_and(|until| until > now)
}

/// 供 `study.answer` 校验用的题目集摘要 + 生成号：`request_digest` 不含答案字节。
pub fn request_digest(question_set_digest: &str, generation: u32) -> String {
    let source = format!("study-quiz:{question_set_digest}:{generation}");
    crate::kernel::runs::sha256_hex(source.as_bytes())
}

/// 业务键：`study:<course_id>:<task_point_key>:<gen>`（设计 §5.3）。
pub fn business_key(course_id: &str, task_point_key: &str, generation: u32) -> String {
    format!(
        "study:{}:{}:{}",
        course_id.trim(),
        task_point_key,
        generation
    )
}

/// 业务键前缀（不含 gen），用于查已有最大 gen。
pub fn business_key_prefix(course_id: &str, task_point_key: &str) -> String {
    format!("study:{}:{}:", course_id.trim(), task_point_key)
}

/// 从 `study:<course_id>:<task_point_key>:<gen>` 类键里取最后一段 gen。
pub fn parse_gen(business_key: &str) -> Option<u32> {
    business_key.rsplit(':').next()?.parse().ok()
}

/// 128 位随机令牌的小写十六进制（认领 token 与内部 call-id 共用）。
pub(crate) fn random_token_hex() -> String {
    let hi = rand::random::<u64>();
    let lo = rand::random::<u64>();
    format!("{hi:016x}{lo:016x}")
}

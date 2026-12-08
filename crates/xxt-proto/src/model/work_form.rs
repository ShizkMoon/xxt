//! 写侧协议类型：作答页 `#submitForm` 的表单形状、上传上下文、校验与提交的判定结果。
//!
//! 这里不发明字段。字段的名字与顺序来自页面 DOM（`biz-final-quiz.html:693-718`、
//! `biz-dowork.html:677-701`），值原样保留；两处页面 JS 在提交前才写进去的值
//! （`answerwqbid`、`workTimesEnc`）由 `SubmitForm` 承载，见各自字段说明。

use serde::Serialize;

/// 页面固定字段，按 DOM 顺序。`knowledgeid` 的 name 是小写，id 是 `knowledgeId`。
///
/// 不含 `#addTimes`、`#limitWorkSubmitTimes`：它们在 `<form>` 之前，不属于提交体
/// （`biz-final-quiz.html:666-667` 对 `:692`）。也不含 `uploadEnc`、`userId`、`enc`、
/// `submitStep`、`matchEnc`、`cfid` 这些有 id 无 name 的 hidden。
pub const SUBMIT_FIXED_FIELDS: [&str; 15] = [
    "courseId",
    "classId",
    "knowledgeid",
    "cpi",
    "workRelationId",
    "workAnswerId",
    "jobid",
    "standardEnc",
    "enc_work",
    "totalQuestionNum",
    "pyFlag",
    "answerwqbid",
    "mooc2",
    "randomOptions",
    "workTimesEnc",
];

/// 表单里的一个 `name` 控件。列表保序：顺序就是 `form.serialize()` 的顺序。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormField {
    pub name: String,
    pub value: String,
}

/// 一道题的提交位置。
///
/// `answer_field` 是 `Option`：页面按题型省略 `answer{qid}` 时（填空题只由
/// `answerEditor{qid}{n}` 承载，`synthetic-dowork-listening.html:10` 的 `answertype99`
/// 就是这种形态）没有这个名字，用 `None` 说「没有这个字段」，而不是拿空串冒充。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnswerSlot {
    pub qid: String,
    /// `answertype{qid}`。
    pub answer_type_field: String,
    /// `answer{qid}`；页面没有时为空。
    pub answer_field: Option<String>,
    /// `answerEditor{qid}{n}`，按 n 升序；选择题为空。
    pub editor_fields: Vec<String>,
}

/// 提交表单。`fields` 已经可以原样作为 POST 表单体发出。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubmitForm {
    /// `#submitForm` 的 action 原文，通常是相对地址（`/mooc-ans/work/addStudentWorkNewWeb?...`），
    /// 带上页面自己的 `token` 与 `totalQuestionNum`。补 host、补查询串、递增 `version`
    /// 都在 `session::write::submit_url`。
    pub action_url: String,
    pub fields: Vec<FormField>,
    /// 当前 `workTimesEnc` 字段的值，初值空串。`set_work_times_enc` 是唯一的写入点。
    pub work_times_enc: String,
    /// 有 id 无 name 的 `#enc` hidden（`biz-final-quiz.html:715`）。只有 `/work/prompt` 用它；
    /// 页面没有这个 hidden 时是空串，此时回跳页拿不到。
    pub page_enc: String,
    pub slots: Vec<AnswerSlot>,
}

impl SubmitForm {
    /// 按 name 取值。字段名在页面里唯一。
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|field| field.name == name)
            .map(|field| field.value.as_str())
    }

    /// 把验证码换来的 `enc` 写进 `workTimesEnc` 字段。
    ///
    /// 页面在 `/work/verify/code` 成功后 `$("#workTimesEnc").val(enc)` 再提交
    /// （`biz-final-quiz.html:248-250`），初值是空串（`:718`）。没走验证码就保持空串，
    /// 不许提前生成或复用上一次的值。
    ///
    /// 字段不存在时追加到末尾而不是丢弃：调用方手搭的表单也不能把值写丢，而解析出来的
    /// 表单一定有这个字段（`parse::work_form` 缺它就报漂移）。
    pub fn set_work_times_enc(&mut self, enc: &str) {
        self.work_times_enc = enc.to_owned();
        match self
            .fields
            .iter_mut()
            .find(|field| field.name == "workTimesEnc")
        {
            Some(field) => field.value = enc.to_owned(),
            None => self.fields.push(FormField {
                name: "workTimesEnc".to_owned(),
                value: enc.to_owned(),
            }),
        }
    }
}

/// 附件上传的会话凭据，来自作答页有 id 无 name 的 hidden：
/// `uploadEnc`、`uploadTimeStamp`、`userId`、`uploadtype`（`biz-final-quiz.html:707-711`）。
///
/// `uploadEnc` 与作答页绑定，换作业必须重新取，不得跨作业复用（architecture.md §8.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UploadContext {
    pub upload_enc: String,
    /// `uploadTimeStamp` 原文转整数：页面给的是毫秒时间戳（`1796009290504`）。
    pub timestamp_ms: i64,
    pub user_id: String,
    pub upload_type: String,
}

/// `/work/validate` 的判定。
///
/// 3 正常、2 要人机验证、1 账号异常、0 警告但可继续：页面 JS 只处理 1/2/3
/// （`biz-final-quiz.html:1950`、`:1957`、`:1961`），0 的语义取自参考实现
/// `xuexitong_submit/submit.py:434-461`（`0=校验未通过`）与 roadmap-prd.md:329，
/// 是 xxt 侧的选择，真站无 0 的样本（未验证）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ValidationStatus {
    /// `status=3`。
    Ok,
    /// `status=2`：先过图片验证码再继续，不是终态。
    NeedCaptcha,
    /// `status=1`：账号异常，立即失败。
    AccountAbnormal,
    /// `status=0`：校验未通过，警告后仍可提交。
    Warning,
    /// 拿不到可判读的响应（非 JSON、没有 status、网络失败）。
    Skipped,
}

/// 提交响应的四种结局。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum SubmitOutcome {
    /// `status` 真，且没有回跳要求。
    Accepted,
    /// `status` 真且 `stuStatus == 5`，服务端给了回跳地址（`biz-final-quiz.html:2310-2321`）。
    BackToTask { back_url: String },
    /// `status` 假：服务端拒收，`msg` 是它给的话。
    Rejected { msg: String },
    /// 非 JSON、5xx、超时、没有可判读的 status：不知道写没写进去，不重放。
    Uncertain { reason: String },
}

/// `/work/verify/code` 的结果。`enc` 只在验证通过时出现
/// （`biz-final-quiz.html:246-250`：`data.status` 真才读 `data.enc`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyCodeOutcome {
    pub verified: bool,
    pub enc: Option<String>,
    pub msg: Option<String>,
}

/// 交卷后的 `/mooc-ans/mooc2/work/prompt` 落地页（`biz-final-quiz.html:2335-2343` 的 `doStep`）。
///
/// 真页样本为零（未验证）：这里只保留「请求最终打到了哪个地址」与页面 `<title>`，
/// 不猜页面上还有哪些元素。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptPage {
    pub url: String,
    pub title: Option<String>,
}

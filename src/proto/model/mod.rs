//! 协议类型。M0 的解析类型 + M2 读侧新增的课表、通知、资料、云盘、章节与考试行。

pub mod asset;
pub mod card;
pub mod chapter;
pub mod checkin;
pub mod civil;
pub mod course;
pub mod exam;
pub mod homework;
pub mod material;
pub mod notice;
pub mod pan;
pub mod progress;
pub mod question;
pub mod schedule;
pub mod work_form;

pub use asset::{AssetRef, AssetRole, AssetSource};
pub use card::{CardAttachment, JobOutcome};
pub use chapter::{ChapterCompletion, ChapterEntry, ChapterNode, ChapterTree};
pub use checkin::{CheckinActivity, CheckinKind, PreSignState, SignInfoState, SignOutcome};
pub use civil::{Date, DateTime};
pub use course::{Course, CoursePageKeys};
pub use exam::{ExamLookPage, ExamRow};
pub use homework::{
    DoworkPage, HomeworkItem, HomeworkList, HomeworkMeta, HwResultPage, ResultQuestion, Section,
};
pub use material::Material;
pub use notice::{Notice, NoticePage};
pub use pan::{PanItem, PanListing};
pub use progress::Progress;
pub use question::{kind_name, Attachment, OptionItem, Question, Response};
pub use schedule::{Curriculum, Lesson, Occurrence, Schedule, SectionTime};
pub use work_form::{
    AnswerSlot, FormField, PromptPage, SubmitForm, SubmitOutcome, UploadContext, ValidationStatus,
    VerifyCodeOutcome, SUBMIT_FIXED_FIELDS,
};

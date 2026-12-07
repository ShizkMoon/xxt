//! 协议类型。M0 只有解析与命令面用得到的这几个；章节、任务点等随 M2/M4 的 parser 落地。

pub mod course;
pub mod exam;
pub mod homework;
pub mod question;

pub use course::Course;
pub use exam::ExamLookPage;
pub use homework::{DoworkPage, HwResultPage, ResultQuestion, Section};
pub use question::{Attachment, OptionItem, Question};

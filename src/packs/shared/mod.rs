//! 各能力包共享的只读定位、分页与题集构造。
//!
//! 本模块只依赖 kernel、proto、chaoxing 与契约层，不引用任何 pack。能力包通过它复用
//! 通用逻辑，避免相互 import。

macro_rules! ojson {
    ($($tt:tt)*) => { serde_json::json!({ $($tt)* }) };
}
macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}

pub mod artifact;
pub mod course;
pub mod form;
pub mod media;
pub mod pagination;
pub mod question;
pub(crate) mod read_challenge;
pub mod tx;
pub mod validation;

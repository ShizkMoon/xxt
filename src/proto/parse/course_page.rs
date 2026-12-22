//! 课程中间页（`mooc1/visit/stucoursemiddle`）：`workEnc`/`openc`/`enc` 三个隐藏域。

use std::collections::BTreeMap;

use scraper::Html;

use super::{parse_html, selector};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::CoursePageKeys;

pub fn parse_course_page(html: &str) -> Result<CoursePageKeys, ProtoError> {
    let doc = parse_html(html, endpoints::COURSE_PAGE.id)?;
    let hidden = hidden_values(&doc);
    let key = |name: &str| hidden.get(name).cloned().unwrap_or_default();
    Ok(CoursePageKeys {
        work_enc: key("workEnc"),
        openc: key("openc"),
        page_enc: key("enc"),
    })
}

fn hidden_values(doc: &Html) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for input in doc.select(selector("input")) {
        let value = input.value();
        let (Some(id), Some(text)) = (value.attr("id"), value.attr("value")) else {
            continue;
        };
        let hidden = value
            .attr("type")
            .map(|kind| kind.eq_ignore_ascii_case("hidden"))
            .unwrap_or(true);
        if hidden {
            out.insert(id.to_owned(), text.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_inputs_are_read_by_id_in_any_attribute_order() {
        let html = r#"<html><body>
            <input value="abc123" type="hidden" id="workEnc"/>
            <input id="openc" type="hidden" value="107"/>
            <input type="hidden" id="enc" value="page-enc"/>
            <input id="keyword" value="not-a-secret"/>
        </body></html>"#;
        let keys = parse_course_page(html).expect("可解析");
        assert_eq!(keys.work_enc, "abc123");
        assert_eq!(keys.openc, "107");
        assert_eq!(keys.page_enc, "page-enc");
        let empty = parse_course_page("<html><body></body></html>").expect("空页也能解析");
        assert_eq!(empty.work_enc, "");
    }
}

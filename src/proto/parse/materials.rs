//! 课程资料区（`mooc2-ans/coursedata/stu-datalist`）解析。
//!
//! 每一项是一个 `<dt onclick="toOpen('名字','类型',id,'…','enc')">`。参数按 `onclick`
//! 字符串里的顺序取，不依赖 CSS 类：页面把列表项渲染成 `dt` 还是 `li` 会影响选择器，
//! 但 `toOpen` 的签名没变过。

use scraper::Html;

use super::{parse_html, percent_decode, selector};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::Material;

pub fn parse_materials(html: &str) -> Result<Vec<Material>, ProtoError> {
    let doc = parse_html(html, endpoints::DATALIST.id)?;
    Ok(materials_in(&doc))
}

fn materials_in(doc: &Html) -> Vec<Material> {
    let mut out: Vec<Material> = Vec::new();
    for node in doc.select(&selector("[onclick*=\"toOpen(\"]")) {
        let Some(onclick) = node.value().attr("onclick") else {
            continue;
        };
        let Some(args) = to_open_args(onclick) else {
            continue;
        };
        // 10 个参数：名字 / 类型 / dataId / 四个签名片段 / 两个数字 / 保留 / enc。
        if args.len() < 10 {
            continue;
        }
        let Some(data_id) = args[2].trim().parse::<i64>().ok() else {
            continue;
        };
        // 真实页面每个资料同时挂在 `li.dataBody_file` 与内层 `dt` 上，两处 onclick
        // 都带同一 dataId；按 dataId 去重（首次出现即列表顺序）。
        if out.iter().any(|item| item.data_id == data_id) {
            continue;
        }
        out.push(Material {
            kind: args[1].trim().to_owned(),
            name: percent_decode(args[0].trim()),
            data_id,
            enc: args[9].trim().to_owned(),
            path: None,
        });
    }
    out
}

/// `toOpen('a','b',1,'c','d','e',1,2,'f','g')` → 各参数（引号剥掉，逗号分隔）。
/// 引号内的逗号不算分隔符：名字里有逗号是常事，页面编码后会原样留在引号里。
fn to_open_args(onclick: &str) -> Option<Vec<String>> {
    let start = onclick.find("toOpen(")? + "toOpen(".len();
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in onclick[start..].chars() {
        match ch {
            '\'' => quoted = !quoted,
            ',' if !quoted => {
                args.push(current.trim().to_owned());
                current.clear();
            }
            ')' if !quoted => {
                args.push(current.trim().to_owned());
                return Some(args);
            }
            _ => current.push(ch),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body><dl class="datalist">
        <dt onclick="toOpen('%E5%AE%9E%E9%AA%8C4.doc','doc',3394078,'','','',1,2,'','f4c1')">实验4.doc</dt>
        <dt onclick="toOpen('讲义, 第一讲.pdf','pdf',3394079,'','','',1,2,'','f4c2')">讲义.pdf</dt>
        <dt onclick="toOpen('实验资料','afolder',3394100,'','','',1,2,'','f4c3')">实验资料</dt>
    </dl></body></html>"#;

    #[test]
    fn folders_and_files_carry_data_id_and_enc() {
        let items = parse_materials(PAGE).expect("可解析");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].name, "实验4.doc", "名字是 URL 编码的");
        assert_eq!(items[0].kind, "doc");
        assert_eq!(items[0].data_id, 3_394_078);
        assert_eq!(items[0].enc, "f4c1");
        assert_eq!(items[1].name, "讲义, 第一讲.pdf", "引号内的逗号不是分隔符");
        assert_eq!(items[2].kind, "afolder");
    }
}

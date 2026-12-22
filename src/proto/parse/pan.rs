//! 个人云盘（`pan-yz/cldisk/opt/listres`）解析。

use serde_json::Value;

use super::json;
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{PanItem, PanListing};

pub fn parse_pan_listing(body: &str, folder_id: Option<&str>) -> Result<PanListing, ProtoError> {
    let root = json::parse(body, endpoints::PAN_LIST.id, "响应不是 JSON")?;
    let rows = root
        .get("list")
        .and_then(Value::as_array)
        .ok_or_else(|| ProtoError::drift(endpoints::PAN_LIST.id, "缺 list 数组"))?;
    let items: Vec<PanItem> = rows.iter().map(parse_item).collect();
    Ok(PanListing {
        location: match folder_id {
            None => "根目录".to_owned(),
            Some(id) => format!("文件夹 {id}"),
        },
        total: root
            .get("totalCount")
            .and_then(Value::as_u64)
            .unwrap_or(items.len() as u64),
        items,
    })
}

fn parse_item(raw: &Value) -> PanItem {
    let is_file = raw
        .get("isfile")
        .map(|value| match value {
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_u64().unwrap_or(0) != 0,
            _ => false,
        })
        .unwrap_or(false);
    PanItem {
        kind: if is_file { "file" } else { "folder" }.to_owned(),
        name: json::text(raw.get("name")),
        size: if is_file {
            raw.get("filesize")
                .or_else(|| raw.get("size"))
                .and_then(|value| {
                    value
                        .as_u64()
                        .or_else(|| json::text(raw.get("size")).parse().ok())
                })
                .map(human_size)
        } else {
            None
        },
        id: json::text(raw.get("id")),
    }
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{}KB", (bytes + 512) / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_have_no_size_and_files_are_folded() {
        let body = r#"{"list":[
            {"isfile":true,"name":"实验指导.pdf","filesize":3355443,"id":11},
            {"isfile":false,"name":"第二学期","id":12},
            {"isfile":true,"name":"小文件.txt","filesize":800,"id":13}
        ],"totalCount":3}"#;
        let listing = parse_pan_listing(body, None).expect("可解析");
        assert_eq!(listing.location, "根目录");
        assert_eq!(listing.total, 3);
        assert_eq!(listing.items[0].kind, "file");
        assert_eq!(listing.items[0].size.as_deref(), Some("3.2MB"));
        assert_eq!(listing.items[1].kind, "folder");
        assert_eq!(listing.items[1].size, None);
        assert_eq!(listing.items[2].size.as_deref(), Some("1KB"));
        assert_eq!(listing.items[0].id, "11");
    }
}

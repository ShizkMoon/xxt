//! 考试安排表（`examcode/examlist`）解析。

use super::{parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{DateTime, ExamRow};

const MIN_CELLS: usize = 8;

pub fn parse_exam_list(html: &str) -> Result<Vec<ExamRow>, ProtoError> {
    let doc = parse_html(html, endpoints::EXAM_LIST.id)?;
    if super::find(&doc, "table").is_none() {
        return Err(ProtoError::drift(endpoints::EXAM_LIST.id, "页面没有表格"));
    }
    let mut rows = Vec::new();
    for tr in doc.select(selector("tr.dataTr")) {
        let cells: Vec<String> = tr.select(selector("td")).map(text).collect();
        if cells.len() < MIN_CELLS {
            continue;
        }
        let Some((start, end)) = time_span(&cells[2]) else {
            continue;
        };
        rows.push(ExamRow {
            name: cells[1].clone(),
            start,
            end,
            duration_min: cells[3].clone(),
            status: cells[4].clone(),
            answer: cells[5].clone(),
            score: cells[6].clone(),
            mode: cells[7].clone(),
        });
    }
    Ok(rows)
}

fn time_span(text: &str) -> Option<(DateTime, DateTime)> {
    let start = first_datetime(text)?;
    let end = match text.split_once('至') {
        Some((_, rest)) => first_datetime(rest).unwrap_or(start),
        None => start,
    };
    Some((start, end))
}

fn first_datetime(text: &str) -> Option<DateTime> {
    let mut words = text.split_whitespace();
    DateTime::parse(&format!("{} {}", words.next()?, words.next()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body><table>
        <tr><th>序号</th><th>名称</th><th>时间</th></tr>
        <tr class="dataTr"><td>1</td><td>期末考试</td><td>2026-01-05 09:00 至 2026-01-05 11:00</td>
            <td>120</td><td>已发布</td><td>未作答</td><td>0</td><td>在线</td><td>-</td></tr>
        <tr class="dataTr"><td>2</td><td>随堂测验</td><td>2025-11-20 14:30</td>
            <td>30</td><td>已结束</td><td>已提交</td><td>92</td><td>在线</td><td>-</td></tr>
        <tr class="dataTr"><td colspan="9">暂无考试</td></tr>
    </table></body></html>"#;

    #[test]
    fn rows_keep_column_order_and_fall_back_to_start() {
        let rows = parse_exam_list(PAGE).expect("可解析");
        assert_eq!(rows.len(), 2, "跨列表头行不是数据行");
        assert_eq!(rows[0].name, "期末考试");
        assert_eq!(rows[0].start.iso_minute(), "2026-01-05 09:00");
        assert_eq!(rows[0].end.iso_minute(), "2026-01-05 11:00");
        assert_eq!(rows[0].duration_min, "120");
        assert_eq!(rows[0].answer, "未作答");
        assert_eq!(rows[1].start, rows[1].end, "只有开始时间时 end = start");
    }

    #[test]
    fn eight_cells_are_enough() {
        let page = r#"<html><body><table>
            <tr class="dataTr"><td>1</td><td>补考</td><td>2026-02-01 09:00</td><td>60</td>
                <td>已发布</td><td>未作答</td><td>0</td><td>在线</td></tr>
        </table></body></html>"#;
        let rows = parse_exam_list(page).expect("可解析");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].mode, "在线");
    }
}

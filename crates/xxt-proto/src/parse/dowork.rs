//! 作答页（`mooc-ans/work/dowork`）解析。作业、章节测验、实验提交页共用这一个 parser。
//!
//! 选项有三套 DOM：`div.answerBg`（当前作答页）、`ul.mark_letter > li`（老页与组合题
//! 子题）、`div.answer`（组合题子题）。三套都输出同一个形状：`key` 是提交值
//! （`span.num_option` 的 `data`），`label` 是页面显示的字母，两者可以不同。
//!
//! 题干与选项里的图片、音频、附件换成 `[asset:aN]`，出处进 `DoworkPage::assets`；
//! 填空位置写成 `【n】`。调用方拿到的正文是纯文本，不必回读 HTML。

use std::collections::HashMap;

use scraper::{ElementRef, Html};

use super::{
    clean_stem, collapse, first_text, number_after, parse_html, selector, split_option_letter, text,
};
use crate::endpoints;
use crate::error::ProtoError;
use crate::model::{
    AssetRef, AssetRole, AssetSource, Attachment, DoworkPage, OptionItem, Question, Response,
};

pub fn parse_dowork(html: &str) -> Result<DoworkPage, ProtoError> {
    let doc = parse_html(html, endpoints::DOWORK.id)?;
    let form = doc
        .select(&selector("form#submitForm"))
        .next()
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                "页面里没有 submitForm 表单（只读页或已截止）",
            )
        })?;
    let action = form
        .value()
        .attr("action")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "submitForm 没有 action"))?;
    let title = first_text(doc.root_element(), "h2.mark_title")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "没有 h2.mark_title 标题"))?;

    let answer_types = answer_type_hidden_inputs(&doc);
    let mut media = Media::default();
    let questions: Vec<Question> = doc
        .select(&selector("div.questionLi"))
        .enumerate()
        .map(|(i, node)| question(node, i as u32 + 1, &answer_types, &mut media))
        .collect::<Result<_, _>>()?;
    if questions.is_empty() {
        return Err(ProtoError::drift(
            endpoints::DOWORK.id,
            "没有 div.questionLi 题目块",
        ));
    }

    let (declared_count, full_score) = info_numbers(&doc);
    Ok(DoworkPage {
        title,
        action_url: action.to_owned(),
        declared_count,
        full_score,
        window: answer_window(&doc),
        form_fields: form.select(&selector("input[name]")).count(),
        questions,
        assets: media.assets,
    })
}

/// 题块归属：媒体要记住自己属于哪道题、哪个子题。
#[derive(Clone, Copy)]
struct Owner<'a> {
    qid: &'a str,
    child_id: Option<&'a str>,
}

/// 媒体在正文里的落点。决定 `role`：题干里的图片与选项里的图片同名不同义。
#[derive(Clone, Copy)]
enum Scope<'a> {
    Stem,
    Option(&'a str),
}

#[derive(Clone, Copy)]
enum AssetKind {
    Image,
    Audio,
    Attachment,
}

/// 整页的占位计数器。`[asset:aN]` 与 `assets[N-1].id` 一一对应。
#[derive(Default)]
struct Media {
    assets: Vec<AssetRef>,
    count: u32,
}

impl Media {
    fn push(
        &mut self,
        owner: Owner<'_>,
        scope: Scope<'_>,
        kind: AssetKind,
        source: AssetSource,
    ) -> String {
        self.count += 1;
        let id = format!("a{}", self.count);
        let role = match (kind, scope) {
            (AssetKind::Audio, _) => AssetRole::Audio,
            (AssetKind::Attachment, _) => AssetRole::Attachment,
            (AssetKind::Image, Scope::Option(_)) => AssetRole::OptionImage,
            (AssetKind::Image, Scope::Stem) => AssetRole::StemImage,
        };
        let option_key = match scope {
            Scope::Option(key) => Some(key.to_owned()),
            Scope::Stem => None,
        };
        self.assets.push(AssetRef {
            id: id.clone(),
            qid: owner.qid.to_owned(),
            child_id: owner.child_id.map(str::to_owned),
            role,
            option_key,
            source,
        });
        format!("[asset:{id}]")
    }
}

fn question(
    node: ElementRef<'_>,
    number: u32,
    answer_types: &HashMap<String, String>,
    media: &mut Media,
) -> Result<Question, ProtoError> {
    let qid = node
        .value()
        .attr("id")
        .and_then(|id| id.strip_prefix("question"))
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "题目块没有 id=questionNNN"))?
        .to_owned();
    let h3 = node
        .select(&selector("h3.mark_name"))
        .next()
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, format!("题目 {qid} 没有题干")))?;
    // 属性名在 HTML 解析后统一小写，所以查 `typename`；题干里的 span.colorShallow 作兜底。
    let kind = node
        .value()
        .attr("typename")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            first_text(node, "span.colorShallow")
                .map(|text| text.trim_matches(['(', ')', '（', '）']).trim().to_owned())
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_default();
    let answer_type = answer_types.get(&qid).cloned().unwrap_or_default();
    let composite = answer_type == "19";
    let owner = Owner {
        qid: &qid,
        child_id: None,
    };

    // 子题先切出来：它们的题干与选项不属于父题，父题的布局不能再收一遍。
    let child_nodes: Vec<ElementRef<'_>> = if composite {
        node.select(&selector("[itemid]"))
            .filter(|child| !inside_child(*child, node))
            .collect()
    } else {
        Vec::new()
    };

    let (mut stem, blanks) = normalized(h3, owner, Scope::Stem, media);
    let (options, option_rows) = options(node, composite, owner, media);
    // 题干外的媒体（朗读音频、附件入口）没有正文位置，占位接到题干末尾，
    // 保证 assets 与占位一一对应。
    let tail = block_assets(node, Some(h3), &option_rows, composite, owner, media);
    if !tail.is_empty() {
        if !stem.is_empty() && !stem.ends_with(' ') {
            stem.push(' ');
        }
        stem.push_str(&tail);
    }
    let stem = clean_stem(&stem);

    let mut children = Vec::new();
    for (index, child) in child_nodes.iter().enumerate() {
        children.push(child_question(*child, index as u32 + 1, &qid, media)?);
    }

    let mut response = Response::from_answer_type(&answer_type);
    if let Response::FillBlank { blanks: slots } = &mut response {
        *slots = (blanks > 0).then_some(blanks);
    }

    Ok(Question {
        number,
        qid,
        kind,
        answer_type,
        stem,
        options,
        response,
        children,
        attachment: attachment(node, composite),
    })
}

/// 组合题子题：`itemId` 是它的身份（uuid），`qtype` 是题型码。
fn child_question(
    node: ElementRef<'_>,
    number: u32,
    parent_qid: &str,
    media: &mut Media,
) -> Result<Question, ProtoError> {
    let item_id = node
        .value()
        .attr("itemid")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                format!("组合题 {parent_qid} 的子题没有 itemId"),
            )
        })?
        .to_owned();
    let owner = Owner {
        qid: parent_qid,
        child_id: Some(&item_id),
    };
    let answer_type = node
        .value()
        .attr("qtype")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let kind = node
        .value()
        .attr("typename")
        .unwrap_or_default()
        .trim()
        .to_owned();

    let title = node.select(&selector("div.reader_answer_tit")).next();
    let (mut stem, blanks) = match title {
        Some(title) => normalized(title, owner, Scope::Stem, media),
        None => (String::new(), 0),
    };
    let (options, option_rows) = options(node, false, owner, media);
    let tail = block_assets(node, title, &option_rows, false, owner, media);
    if !tail.is_empty() {
        if !stem.is_empty() && !stem.ends_with(' ') {
            stem.push(' ');
        }
        stem.push_str(&tail);
    }
    let stem = clean_stem(&stem);

    let mut response = Response::from_answer_type(&answer_type);
    if let Response::FillBlank { blanks: slots } = &mut response {
        *slots = (blanks > 0).then_some(blanks);
    }

    // 子题的 children 不展开：页面上没出现过嵌套组合题，遇到时宁可空数组也不猜。
    Ok(Question {
        number,
        qid: item_id,
        kind,
        answer_type,
        stem,
        options,
        response,
        children: Vec::new(),
        attachment: attachment(node, false),
    })
}

/// `input#answertype{qid}` 的 value，按 qid 建表。页面用隐藏域给题型代码，
/// 比题干里的题型名可靠（题型名有「其它, 30分」这类带分值的变体）。
fn answer_type_hidden_inputs(doc: &Html) -> HashMap<String, String> {
    doc.select(&selector("input[id^=answertype]"))
        .filter_map(|input| {
            let id = input.value().attr("id")?;
            let qid = id.strip_prefix("answertype")?;
            Some((qid.to_owned(), input.value().attr("value")?.to_owned()))
        })
        .collect()
}

/// 选项两套布局。返回选项与它们的行元素：行元素决定「哪些媒体已经被正文收下」。
fn options<'a>(
    node: ElementRef<'a>,
    composite: bool,
    owner: Owner<'_>,
    media: &mut Media,
) -> (Vec<OptionItem>, Vec<ElementRef<'a>>) {
    if let Some(ul) = node
        .select(&selector("ul.mark_letter"))
        .find(|ul| !(composite && inside_child(*ul, node)))
    {
        let rows: Vec<ElementRef<'a>> = ul.select(&selector("li")).collect();
        let items = rows
            .iter()
            .map(|li| lettered_option(*li, owner, media))
            .collect();
        return (items, rows);
    }

    let scoped = |css: &'static str| -> Vec<ElementRef<'a>> {
        node.select(&selector(css))
            .filter(|row| !(composite && inside_child(*row, node)))
            .collect()
    };
    let mut rows = scoped("div.answerBg");
    if rows.is_empty() {
        rows = scoped("div.answer");
    }
    // 只有带 `span.num_option` 的行才是选项：组合题的容器 div 也叫 answer。
    rows.retain(|row| row.select(&selector("span.num_option")).next().is_some());
    let items = rows
        .iter()
        .map(|row| row_option(*row, owner, media))
        .collect();
    (items, rows)
}

/// 当前作答页的一行：`span.num_option`（`data` 是 key，文本是 label）+
/// `div.answer_p`（正文）。
fn row_option(row: ElementRef<'_>, owner: Owner<'_>, media: &mut Media) -> OptionItem {
    let number_span = row.select(&selector("span.num_option")).next();
    let label = number_span
        .map(|span| option_letter(&text(span)))
        .unwrap_or_default();
    let key = number_span
        .and_then(|span| span.value().attr("data"))
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| label.clone());
    let body = row.select(&selector("div.answer_p")).next().unwrap_or(row);
    let (text, _) = normalized(body, owner, Scope::Option(&key), media);
    OptionItem { key, label, text }
}

/// `ul.mark_letter > li` 的一行：`A. 正文`。这一套没有 `data` 属性，key 就是字母。
fn lettered_option(li: ElementRef<'_>, owner: Owner<'_>, media: &mut Media) -> OptionItem {
    let label = split_option_letter(&text(li))
        .0
        .map(|letter| letter.to_string())
        .unwrap_or_default();
    let (body, _) = normalized(li, owner, Scope::Option(&label), media);
    let (_, text) = split_option_letter(&body);
    OptionItem {
        key: label.clone(),
        label,
        text: text.to_owned(),
    }
}

/// `A.` / `A、` / `A` → `A`。判断题这类没有字母的选项留空串。
fn option_letter(raw: &str) -> String {
    raw.trim()
        .trim_end_matches(['.', '、', '．'])
        .trim()
        .to_owned()
}

/// 题干与选项之外的媒体在题块里的位置判定：在题干里、在选项行里，都不算块级。
fn block_assets(
    node: ElementRef<'_>,
    stem: Option<ElementRef<'_>>,
    option_rows: &[ElementRef<'_>],
    composite: bool,
    owner: Owner<'_>,
    media: &mut Media,
) -> String {
    let mut tail = String::new();
    for element in node.descendent_elements() {
        let Some((kind, source)) = media_source(&element) else {
            continue;
        };
        if composite && inside_child(element, node) {
            continue;
        }
        if let Some(stem) = stem {
            if within(element, node, |ancestor| ancestor == stem) {
                continue;
            }
        }
        if option_rows
            .iter()
            .any(|row| within(element, node, |ancestor| ancestor == *row))
        {
            continue;
        }
        if !tail.is_empty() {
            tail.push(' ');
        }
        tail.push_str(&media.push(owner, Scope::Stem, kind, source));
    }
    tail
}

/// 正文规范化：文本节点原样收，块级标签补空格，空白最后折成一个；
/// `img`/`iframe` 换成 `[asset:aN]`，非隐藏 `input` 换成 `【n】`。
fn normalized(
    node: ElementRef<'_>,
    owner: Owner<'_>,
    scope: Scope<'_>,
    media: &mut Media,
) -> (String, u32) {
    let mut out = String::new();
    let mut blanks = 0;
    walk(node, owner, scope, media, &mut out, &mut blanks);
    (collapse(out), blanks)
}

fn walk(
    node: ElementRef<'_>,
    owner: Owner<'_>,
    scope: Scope<'_>,
    media: &mut Media,
    out: &mut String,
    blanks: &mut u32,
) {
    for child in node.children() {
        let Some(element) = ElementRef::wrap(child) else {
            if let Some(text) = child.value().as_text() {
                out.push_str(text);
            }
            continue;
        };
        let name = element.value().name();
        // 字母单独存在：正文里不要它，label 已经单独给了。
        if name == "span" && has_class(&element, "num_option") {
            continue;
        }
        if name == "input" {
            if element.value().attr("type") == Some("hidden") {
                continue;
            }
            *blanks += 1;
            let slot = *blanks;
            out.push_str(&format!("【{slot}】"));
            continue;
        }
        if let Some((kind, source)) = media_source(&element) {
            let placeholder = media.push(owner, scope, kind, source);
            out.push_str(&placeholder);
            continue;
        }
        let block = is_block(name);
        if block {
            out.push(' ');
        }
        walk(element, owner, scope, media, out, blanks);
        if block && !out.ends_with(' ') {
            out.push(' ');
        }
    }
}

fn media_source(element: &ElementRef<'_>) -> Option<(AssetKind, AssetSource)> {
    let attr = element.value();
    match attr.name() {
        "img" => {
            let src = attr.attr("src")?;
            Some((AssetKind::Image, source_of(src)?))
        }
        "iframe" => {
            if has_class(element, "attach-iframe") {
                let objectid = attr.attr("objectid").or_else(|| attr.attr("data"))?;
                Some((AssetKind::Attachment, source_of(objectid)?))
            } else if has_class(element, "ans-insertaudio-module") {
                Some((AssetKind::Audio, source_of(attr.attr("data")?)?))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// 属性里的出处：32 位十六进制是对象 id，`http(s)://` 或协议相对地址是直链。
/// 其余（相对路径、`javascript:`）不是题目内容，丢掉。
fn source_of(raw: &str) -> Option<AssetSource> {
    let value = raw.trim();
    if value.len() == 32 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(AssetSource::ObjectId {
            objectid: value.to_ascii_lowercase(),
        });
    }
    if value.starts_with("http://") || value.starts_with("https://") || value.starts_with("//") {
        return Some(AssetSource::DirectUrl {
            url: value.to_owned(),
        });
    }
    None
}

fn has_class(element: &ElementRef<'_>, class: &str) -> bool {
    element
        .value()
        .attr("class")
        .is_some_and(|value| value.split_whitespace().any(|token| token == class))
}

/// `element` 的某个祖先（一直走到 `boundary`，不含它自己）满足 `pred`。
fn within(
    element: ElementRef<'_>,
    boundary: ElementRef<'_>,
    pred: impl Fn(ElementRef<'_>) -> bool,
) -> bool {
    element
        .ancestors()
        .filter_map(ElementRef::wrap)
        .take_while(|ancestor| *ancestor != boundary)
        .any(pred)
}

/// 元素落在组合题子题块里（某个祖先带 `itemId`）。子题块自身的容器不算「在里面」。
fn inside_child(element: ElementRef<'_>, question: ElementRef<'_>) -> bool {
    within(element, question, |ancestor| {
        ancestor.value().attr("itemid").is_some()
    })
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "br"
            | "li"
            | "ul"
            | "ol"
            | "table"
            | "tr"
            | "td"
            | "th"
            | "section"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    )
}

fn attachment(node: ElementRef<'_>, composite: bool) -> Option<Attachment> {
    let iframe = node
        .select(&selector("iframe.attach-iframe"))
        .find(|iframe| !(composite && inside_child(*iframe, node)))?;
    let attr = iframe.value();
    let objectid = attr
        .attr("objectid")
        .or_else(|| attr.attr("data"))?
        .trim()
        .to_owned();
    if objectid.is_empty() {
        return None;
    }
    Some(Attachment {
        objectid,
        filename: attr.attr("filename").unwrap_or_default().trim().to_owned(),
    })
}

fn info_numbers(doc: &Html) -> (Option<u32>, Option<u32>) {
    let mut count = None;
    let mut score = None;
    for span in doc.select(&selector("div.infoHead span")) {
        let t = text(span);
        count = count.or_else(|| number_after(&t, "题量"));
        score = score.or_else(|| number_after(&t, "满分"));
    }
    (count, score)
}

/// 作答时间窗。页面有两种写法：`作答时间: … 至 …`（限时作业）与
/// `作答开始时间: …`（不限时）。
fn answer_window(doc: &Html) -> Option<String> {
    doc.select(&selector("div.infoHead p"))
        .map(|p| collapse(text(p)))
        .find(|t| t.contains("作答"))
}

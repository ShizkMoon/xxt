//! 作答页读取辅助。

use super::*;

pub(super) fn is_read_only_work(body: &str) -> bool {
    body.contains("mark_title") && !body.contains("submitForm")
}
pub(super) fn validate_work_task_url(task_url: &str) -> Result<(), KernelError> {
    if task_url.starts_with("http") {
        return Ok(());
    }
    Err(proto_error_to_kernel(
        ProtoError::drift(endpoints::WORK_LIST.id, "作业列表项没有 http 地址"),
        "读取作业",
        None,
        None,
    ))
}
pub(super) struct FetchedWork {
    pub(super) body: String,
    pub(super) url: String,
    pub(super) direct_status: Option<u16>,
}
pub(super) async fn fetch_work_document(
    session: &mut Session<GateTransport>,
    phone: &str,
    task_url: &str,
) -> Result<Option<FetchedWork>, KernelError> {
    let response = session
        .call_url(
            Method::Get,
            task_url.to_owned(),
            Vec::new(),
            Some(endpoints::WORK_LIST.url.to_owned()),
        )
        .await
        .map_err(|err| proto_error_to_kernel(err, "读取作业", Some(phone), None))?;
    let location = response
        .location
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let Some(location) = location else {
        if response.status >= 400 {
            fail! { proto_error_to_kernel(ProtoError::drift(endpoints::HW_RESULT.id, format! ("task 链接返回 HTTP {}，既没有跳转也没有正文", response.status),), "读取作业", Some(phone), None,) };
        }
        return Ok(Some(FetchedWork {
            body: response.body,
            url: task_url.to_owned(),
            direct_status: Some(response.status),
        }));
    };
    let target = resolve_location(task_url, &location);
    if target.contains("/work/preview") {
        return Ok(None);
    }
    let body = session
        .call_url(
            Method::Get,
            target.clone(),
            Vec::new(),
            Some(task_url.to_owned()),
        )
        .await
        .map_err(|err| proto_error_to_kernel(err, "读取作答页", Some(phone), None))?
        .body;
    Ok(Some(FetchedWork {
        body,
        url: target,
        direct_status: None,
    }))
}

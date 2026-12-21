//! 列表分页：默认 `view=brief`，每页最多 50 项，`next_cursor` 为不透明游标。
//!
//! 游标只编码偏移量，不含会话、签名或页码材料；客户端原样回传即可续页。
//! `brief` / `full` 的字段差别由各列表行类型的可选字段控制，分页口径一致。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;

use crate::kernel::error::KernelError;

/// 默认每页条数（设计 §5.6 窗口：默认上限 50）。
pub const DEFAULT_LIMIT: u32 = 50;
/// 允许的最大每页条数。
pub const MAX_LIMIT: u32 = 50;

const CURSOR_PREFIX: &str = "v1:";

/// 解出游标偏移。空游标按首页处理；格式不合法返回 `InvalidArgs`，不回显原值。
pub fn decode_cursor(cursor: Option<&str>) -> Result<usize, KernelError> {
    let Some(raw) = cursor else {
        return Ok(0);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(0);
    }
    let Some(encoded) = raw.strip_prefix(CURSOR_PREFIX) else {
        return Err(KernelError::invalid_args("cursor 不是有效的续页游标"));
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| KernelError::invalid_args("cursor 不是有效的续页游标"))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| KernelError::invalid_args("cursor 不是有效的续页游标"))?;
    text.parse::<usize>()
        .map_err(|_| KernelError::invalid_args("cursor 不是有效的续页游标"))
}

/// 校验每页条数：缺省 50，范围 1..=50。
pub fn page_limit(limit: Option<u32>) -> Result<usize, KernelError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(KernelError::invalid_args(format!(
            "limit 必须在 1..={MAX_LIMIT} 之间"
        )));
    }
    Ok(limit as usize)
}

/// 切出一页并给出续页游标；越界游标返回空页且无 `next_cursor`。
pub fn paginate<T>(
    items: Vec<T>,
    limit: Option<u32>,
    cursor: Option<&str>,
) -> Result<(Vec<T>, Option<String>), KernelError> {
    let offset = decode_cursor(cursor)?;
    let limit = page_limit(limit)?;
    let total = items.len();
    if offset >= total {
        return Ok((Vec::new(), None));
    }
    let end = offset.saturating_add(limit).min(total);
    let next = (end < total).then(|| {
        format!(
            "{CURSOR_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(end.to_string().as_bytes())
        )
    });
    let page = items.into_iter().skip(offset).take(end - offset).collect();
    Ok((page, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginate_caps_at_fifty_and_roundtrips_cursor() {
        let items: Vec<u32> = (0..120).collect();
        let (first, next) = paginate(items.clone(), None, None).unwrap();
        assert_eq!(first.len(), 50);
        assert_eq!(first[0], 0);
        let next = next.expect("还有下一页");
        let (second, next2) = paginate(items.clone(), Some(50), Some(&next)).unwrap();
        assert_eq!(second.len(), 50);
        assert_eq!(second[0], 50);
        let next2 = next2.expect("还有下一页");
        let (third, last) = paginate(items, Some(50), Some(&next2)).unwrap();
        assert_eq!(third.len(), 20);
        assert!(last.is_none());
    }

    #[test]
    fn invalid_limit_and_cursor_are_rejected() {
        let err = paginate(vec![1, 2], Some(0), None).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
        let err = paginate(vec![1, 2], Some(51), None).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
        let err = paginate(vec![1, 2], None, Some("bogus")).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
    }

    use xxt_core::contract::v2::ErrorCode;
}

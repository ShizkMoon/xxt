//! 附件校验、读取与重检。

use super::*;

pub(super) enum ArtifactReadError {
    NotFound,
    NotAccessible,
    Symlink,
    NotRegular,
    Empty,
    TooLarge,
    Changed,
    Unreadable,
}

impl ArtifactReadError {
    pub(super) const fn reason(self) -> &'static str {
        match self {
            Self::NotFound => "artifact file does not exist",
            Self::NotAccessible => "artifact file is not accessible",
            Self::Symlink => "artifact path must not be a symbolic link",
            Self::NotRegular => "artifact path must be a regular file",
            Self::Empty => "artifact file is empty",
            Self::TooLarge => "artifact exceeds 200 MiB limit",
            Self::Changed => "artifact file changed while it was read",
            Self::Unreadable => "artifact file could not be read",
        }
    }
}

pub(super) fn read_artifact_bytes(path: &str) -> Result<(u64, String), ArtifactReadError> {
    // 拒绝父目录中的符号链接，避免校验与上传经由不同解析路径落到别的文件。
    // 校验后到上传打开文件之间仍有 TOCTOU 窗口；调用方在上传前用
    // `recheck_validated_artifact` 再校验一次字节与摘要。
    for ancestor in Path::new(path).ancestors().skip(1) {
        if fs::symlink_metadata(ancestor).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(ArtifactReadError::Symlink);
        }
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(ArtifactReadError::NotFound),
        Err(_) => return Err(ArtifactReadError::NotAccessible),
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(ArtifactReadError::Symlink);
    }
    if !file_type.is_file() {
        return Err(ArtifactReadError::NotRegular);
    }
    let expected_bytes = metadata.len();
    if expected_bytes == 0 {
        return Err(ArtifactReadError::Empty);
    }
    if expected_bytes > MAX_ARTIFACT_BYTES {
        return Err(ArtifactReadError::TooLarge);
    }
    let mut file = fs::File::open(path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            ArtifactReadError::NotFound
        } else {
            ArtifactReadError::Unreadable
        }
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(ArtifactReadError::Unreadable),
        };
        total = total.saturating_add(read as u64);
        if total > MAX_ARTIFACT_BYTES {
            return Err(ArtifactReadError::TooLarge);
        }
        hasher.update(&buffer[..read]);
    }
    if total == 0 {
        return Err(ArtifactReadError::Empty);
    }
    if total != expected_bytes {
        return Err(ArtifactReadError::Changed);
    }
    Ok((total, hex_encode(&hasher.finalize())))
}

pub(super) fn is_image_extension(extension: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&extension)
}

pub(super) fn valid_mime_token(token: &str) -> bool {
    !token.is_empty()
        && token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                )
        })
}

pub(super) fn valid_mime(mime: &str) -> bool {
    let Some((major, minor)) = mime.split_once('/') else {
        return false;
    };
    valid_mime_token(major) && valid_mime_token(minor)
}

pub(super) fn is_image_mime(mime: &str) -> bool {
    mime.split_once('/')
        .is_some_and(|(major, _)| major.eq_ignore_ascii_case("image"))
}

pub(super) fn extension_of(name: &str) -> Option<String> {
    let (_, extension) = name.rsplit_once('.')?;
    if extension.is_empty() {
        return None;
    }
    Some(extension.to_ascii_lowercase())
}

pub(super) fn path_extension_of(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

pub(super) fn validate_artifact_filename(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() || name == "." || name == ".." {
        return Some("artifact filename is empty");
    }
    if name.chars().count() > 255 {
        return Some("artifact filename is too long");
    }
    if name
        .chars()
        .any(|ch| ch == '/' || ch == '\\' || ch.is_control() || ch == '\u{FEFF}')
    {
        return Some("artifact filename contains a path separator or control character");
    }
    None
}

/// 校验单个附件并返回快照；失败原因不含本地路径。校验顺序遵循 D59。
pub fn validate_artifact(qid: &str, artifact: &Artifact) -> Result<ValidatedArtifact, AnswerError> {
    validate_artifact_with(qid, artifact, &LocalArtifactResolver)
}

/// 用指定解析器校验单个附件：本地绝对路径或当前 profile 的 blob。
pub fn validate_artifact_with(
    qid: &str,
    artifact: &Artifact,
    resolver: &dyn ArtifactResolver,
) -> Result<ValidatedArtifact, AnswerError> {
    let path_err = |reason| invalid_answer(qid, "artifact.path", reason);
    let sha_err = |reason| invalid_answer(qid, "artifact.sha256", reason);
    let name_err = |reason| invalid_answer(qid, "artifact.filename", reason);
    let mime_err = |reason| invalid_answer(qid, "artifact.mime", reason);
    let source = parse_artifact_source(&artifact.path).map_err(|err| path_err(err.reason()))?;
    let mut bytes_verified = true;
    let content = match resolver.resolve(&source) {
        Ok(content) => content,
        Err(ArtifactResolveError::Missing) => match &source {
            ArtifactSource::Blob(sha256) if resolver.accepts_declared_blob(sha256.as_str()) => {
                // 预览不能确认未上传字节；仅继续校验摘要与元数据，bytes 不参与预览表单。
                bytes_verified = false;
                ArtifactContent {
                    bytes: 0,
                    sha256: sha256.clone(),
                }
            }
            _ => return Err(artifact_missing(qid, "artifact.path")),
        },
        Err(ArtifactResolveError::Invalid(reason)) => return Err(path_err(reason)),
    };
    if bytes_verified {
        if content.bytes == 0 {
            return Err(path_err("artifact file is empty"));
        }
        if content.bytes > MAX_ARTIFACT_BYTES {
            return Err(path_err("artifact exceeds 200 MiB limit"));
        }
    }
    if content.sha256.len() != 64 || !content.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(path_err("artifact content digest is invalid"));
    }
    let bytes = content.bytes;
    let sha256 = content.sha256.to_ascii_lowercase();
    if let Some(expected) = &artifact.sha256 {
        let expected_valid =
            expected.len() == 64 && expected.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !expected_valid {
            return Err(sha_err("sha256 must contain 64 hexadecimal characters"));
        }
        if !sha256.eq_ignore_ascii_case(expected) {
            return Err(sha_err("sha256 does not match file contents"));
        }
    }
    let canonical_path = match &source {
        ArtifactSource::Local(path) => path.clone(),
        ArtifactSource::Blob(sha256) => format!("blob:{sha256}"),
    };
    let filename = match &artifact.filename {
        Some(filename) => filename.clone(),
        None => match &source {
            ArtifactSource::Blob(_) => return Err(name_err("artifact filename is missing")),
            ArtifactSource::Local(path) => Path::new(path.as_str())
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .ok_or_else(|| name_err("artifact filename is missing"))?,
        },
    };
    if let Some(reason) = validate_artifact_filename(&filename) {
        return Err(name_err(reason));
    }
    if artifact.mime.len() > 255 || !valid_mime(&artifact.mime) {
        return Err(mime_err("mime must have type/subtype form"));
    }
    let name_extension = extension_of(&filename);
    let path_extension = match &source {
        ArtifactSource::Local(path) => path_extension_of(path.as_str()),
        ArtifactSource::Blob(_) => None,
    };
    match artifact.kind {
        ArtifactKind::Image => {
            if !name_extension.as_deref().is_some_and(is_image_extension) {
                return Err(path_err(
                    "image artifact requires a png/jpg/jpeg/gif/bmp/webp extension",
                ));
            }
            if path_extension
                .as_deref()
                .is_some_and(|extension| !is_image_extension(extension))
            {
                return Err(path_err(
                    "artifact path extension conflicts with image kind",
                ));
            }
            if !is_image_mime(&artifact.mime) {
                return Err(mime_err("image artifact requires image/* mime"));
            }
        }
        ArtifactKind::File => {
            if name_extension.as_deref().is_some_and(is_image_extension)
                || path_extension.as_deref().is_some_and(is_image_extension)
            {
                return Err(path_err("artifact extension conflicts with file kind"));
            }
            if is_image_mime(&artifact.mime) {
                return Err(mime_err("file artifact requires non-image mime"));
            }
        }
    }
    Ok(ValidatedArtifact {
        kind: artifact.kind,
        path: canonical_path,
        filename,
        mime: artifact.mime.clone(),
        sha256,
        bytes,
    })
}

pub(super) fn validate_artifacts(
    qid: &str,
    artifacts: Option<&[Artifact]>,
    resolver: &dyn ArtifactResolver,
) -> Result<Vec<ValidatedArtifact>, AnswerError> {
    artifacts
        .unwrap_or(&[])
        .iter()
        .map(|artifact| validate_artifact_with(qid, artifact, resolver))
        .collect()
}

/// 上传前重新校验文件快照：防止在校验与上传之间文件被替换、改大小或改内容。
pub fn recheck_validated_artifact(
    qid: &str,
    artifact: &ValidatedArtifact,
) -> Result<(), AnswerError> {
    recheck_validated_artifact_with(qid, artifact, &LocalArtifactResolver)
}

/// 用指定解析器复核快照：blob 走 CAS 校验，本地路径重新读文件。
pub fn recheck_validated_artifact_with(
    qid: &str,
    artifact: &ValidatedArtifact,
    resolver: &dyn ArtifactResolver,
) -> Result<(), AnswerError> {
    let path_err = |reason| invalid_answer(qid, "artifact.path", reason);
    let source = parse_artifact_source(&artifact.path).map_err(|err| path_err(err.reason()))?;
    let content = resolver.resolve(&source).map_err(|err| match err {
        ArtifactResolveError::Missing => artifact_missing(qid, "artifact.path"),
        ArtifactResolveError::Invalid(reason) => path_err(reason),
    })?;
    if content.bytes != artifact.bytes || content.sha256.to_ascii_lowercase() != artifact.sha256 {
        return Err(path_err("artifact file changed since validation"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 答案 JSON Schema（由契约类型派生并按题集收紧）
// ---------------------------------------------------------------------------

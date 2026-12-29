//! 本地附件运行时：读取绝对路径、流式复算 SHA-256、校验与上传前复核。
//!
//! 契约层只保留纯校验与解析器接口；本模块承接文件系统访问，供 CLI、Agent 与能力包共用。

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use sha2::{Digest, Sha256};
use xxt_core::contract::v2::{
    AnswerError, AnswerSet, Artifact, ArtifactContent, ArtifactResolveError, ArtifactResolver,
    ArtifactSource, MAX_ARTIFACT_BYTES, QuestionSet, ValidatedAnswer, ValidatedArtifact,
    recheck_validated_artifact_with, validate_answers_with, validate_artifact_with,
};

enum ArtifactReadError {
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
    const fn reason(self) -> &'static str {
        match self {
            Self::NotFound => "artifact file does not exist",
            Self::NotAccessible => "artifact file is not accessible",
            Self::Symlink => "artifact path must not contain symlinks",
            Self::NotRegular => "artifact path must be a regular file",
            Self::Empty => "artifact file is empty",
            Self::TooLarge => "artifact exceeds 200 MiB limit",
            Self::Changed => "artifact file changed while reading",
            Self::Unreadable => "artifact file could not be read",
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn read_artifact_bytes(path: &str) -> Result<(u64, String), ArtifactReadError> {
    // 拒绝父目录中的符号链接，避免校验与上传经由不同解析路径落到别的文件。
    // 校验后到上传打开文件之间仍有 TOCTOU 窗口；调用方在上传前再复核一次字节与摘要。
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

/// 默认解析器：只解析本机绝对路径；blob 需 CAS 解析器。
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalArtifactResolver;

impl ArtifactResolver for LocalArtifactResolver {
    fn resolve(&self, source: &ArtifactSource) -> Result<ArtifactContent, ArtifactResolveError> {
        match source {
            ArtifactSource::Local(path) => read_artifact_bytes(path)
                .map(|(bytes, sha256)| ArtifactContent { bytes, sha256 })
                .map_err(|err| ArtifactResolveError::Invalid(err.reason())),
            ArtifactSource::Blob(_) => Err(ArtifactResolveError::Invalid(
                "blob artifact requires a CAS resolver",
            )),
        }
    }
}

/// 校验单个本地附件并返回快照。
pub fn validate_artifact(qid: &str, artifact: &Artifact) -> Result<ValidatedArtifact, AnswerError> {
    validate_artifact_with(qid, artifact, &LocalArtifactResolver)
}

/// 校验答案包，本地附件从文件系统读取。
pub fn validate_answers(
    question_set: &QuestionSet,
    answer_set: &AnswerSet,
) -> Result<Vec<ValidatedAnswer>, AnswerError> {
    validate_answers_with(question_set, answer_set, &LocalArtifactResolver)
}

/// 上传前重新读取本地附件并核对快照。
pub fn recheck_validated_artifact(
    qid: &str,
    artifact: &ValidatedArtifact,
) -> Result<(), AnswerError> {
    recheck_validated_artifact_with(qid, artifact, &LocalArtifactResolver)
}

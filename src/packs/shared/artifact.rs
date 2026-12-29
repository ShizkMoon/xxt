//! 运行时附件访问：按调用来源解析本地路径或当前 profile CAS 中的 blob。
//!
//! `Http` / `Agent` 来源拒绝文件系统路径，不读取、不 stat 服务器路径；`Local` 保留本地
//! 绝对路径行为。blob 只从当前 profile 的 CAS 解析，错误不回显服务器路径。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use xxt_core::contract::v2::{
    AnswerError, AnswerSet, ArtifactContent, ArtifactKind, ArtifactResolveError, ArtifactResolver,
    ArtifactSource, CompositeChildAnswer, ErrorCode, MAX_ARTIFACT_BYTES, QuestionSet,
    ValidatedAnswer, ValidatedArtifact, parse_artifact_source, recheck_validated_artifact_with,
    validate_answers_with, validate_artifact_with,
};

use crate::chaoxing::Platform;
use crate::kernel::artifact::LocalArtifactResolver;
use crate::kernel::cas::{Cas, CasError};
use crate::kernel::dispatcher::{Context, InvocationSource};
use crate::kernel::error::KernelError;
use crate::kernel::runs::sha256_hex;
use crate::kernel::store::Store;
use crate::proto::model::UploadContext;

use super::form::escape_html_into;
use super::validation::answer_error;

#[derive(Clone)]
pub(crate) struct ArtifactAccess {
    source: InvocationSource,
    profile_id: i64,
    cas: Cas,
    preview_blobs: bool,
    unverified_blob: Arc<AtomicBool>,
}

impl ArtifactAccess {
    pub(crate) fn new(ctx: &Context, profile_id: i64) -> Self {
        Self::with_preview(ctx, profile_id, false)
    }

    /// 只读预览：Http 来源允许未上传的 `blob:<sha>` 声明通过元数据校验，不读取字节。
    pub(crate) fn preview(ctx: &Context, profile_id: i64) -> Self {
        let preview_blobs = ctx.source() == InvocationSource::Http;
        Self::with_preview(ctx, profile_id, preview_blobs)
    }

    fn with_preview(ctx: &Context, profile_id: i64, preview_blobs: bool) -> Self {
        Self {
            source: ctx.source(),
            profile_id,
            cas: Cas::new(ctx.temp.clone()),
            preview_blobs,
            unverified_blob: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn has_unverified_blob(&self) -> bool {
        self.unverified_blob.load(Ordering::Relaxed)
    }

    pub(crate) fn validate(
        &self,
        question_set: &QuestionSet,
        answers: &AnswerSet,
    ) -> Result<Vec<ValidatedAnswer>, AnswerError> {
        validate_answers_with(question_set, answers, self)
    }

    pub(crate) fn validate_artifact(
        &self,
        qid: &str,
        artifact: &xxt_core::contract::v2::Artifact,
    ) -> Result<ValidatedArtifact, AnswerError> {
        validate_artifact_with(qid, artifact, self)
    }

    /// 上传前复核快照并返回平台上传要读取的本地文件：blob 指向 CAS 文件，本地路径原样返回。
    pub(crate) fn recheck_for_upload(
        &self,
        qid: &str,
        artifact: &ValidatedArtifact,
    ) -> Result<PathBuf, AnswerError> {
        let source = parse_artifact_source(&artifact.path)
            .map_err(|err| artifact_error(qid, err.reason()))?;
        match source {
            ArtifactSource::Local(path) => {
                recheck_validated_artifact_with(qid, artifact, self)?;
                Ok(PathBuf::from(path))
            }
            ArtifactSource::Blob(sha256) => self.verify_blob_for_upload(qid, artifact, &sha256),
        }
    }

    fn verify_blob_for_upload(
        &self,
        qid: &str,
        artifact: &ValidatedArtifact,
        sha256: &str,
    ) -> Result<PathBuf, AnswerError> {
        if artifact.sha256 != sha256 {
            return Err(artifact_error(
                qid,
                "artifact blob reference does not match validated sha256",
            ));
        }
        let blob = self
            .cas
            .verify(Some(self.profile_id), sha256)
            .map_err(|err| cas_artifact_error(qid, err))?;
        if blob.bytes != artifact.bytes || blob.sha256 != artifact.sha256 {
            return Err(artifact_error(
                qid,
                "artifact file changed since validation",
            ));
        }
        if blob.bytes == 0 {
            return Err(artifact_error(qid, "artifact file is empty"));
        }
        if blob.bytes > MAX_ARTIFACT_BYTES {
            return Err(artifact_error(qid, "artifact exceeds 200 MiB limit"));
        }
        Ok(blob.path)
    }
}

impl ArtifactResolver for ArtifactAccess {
    fn resolve(&self, source: &ArtifactSource) -> Result<ArtifactContent, ArtifactResolveError> {
        match source {
            ArtifactSource::Local(_) if self.source != InvocationSource::Local => {
                Err(ArtifactResolveError::Invalid(
                    "filesystem artifact paths are only allowed for local invocation",
                ))
            }
            ArtifactSource::Local(_) => LocalArtifactResolver.resolve(source),
            ArtifactSource::Blob(sha256) => {
                let blob = self
                    .cas
                    .verify(Some(self.profile_id), sha256)
                    .map_err(map_cas_resolve)?;
                Ok(ArtifactContent {
                    bytes: blob.bytes,
                    sha256: blob.sha256,
                })
            }
        }
    }

    fn accepts_declared_blob(&self, _sha256: &str) -> bool {
        if !self.preview_blobs {
            return false;
        }
        self.unverified_blob.store(true, Ordering::Relaxed);
        true
    }
}

fn map_cas_resolve(err: CasError) -> ArtifactResolveError {
    match err {
        CasError::NotFound { .. } => ArtifactResolveError::Missing,
        CasError::Corrupt { .. } | CasError::DigestMismatch { .. } => {
            ArtifactResolveError::Invalid("artifact blob is corrupt")
        }
        CasError::TooLarge { .. } => {
            ArtifactResolveError::Invalid("artifact exceeds 200 MiB limit")
        }
        CasError::InvalidSha256(_) => {
            ArtifactResolveError::Invalid("artifact blob sha256 is invalid")
        }
        _ => ArtifactResolveError::Invalid("artifact blob could not be read"),
    }
}

fn cas_artifact_error(qid: &str, err: CasError) -> AnswerError {
    match err {
        CasError::NotFound { .. } => AnswerError::ArtifactMissing {
            qid: qid.to_owned(),
            field: "artifact.path",
        },
        CasError::Corrupt { .. } | CasError::DigestMismatch { .. } => {
            artifact_error(qid, "artifact blob is corrupt")
        }
        CasError::TooLarge { .. } => artifact_error(qid, "artifact exceeds 200 MiB limit"),
        CasError::InvalidSha256(_) => artifact_error(qid, "artifact blob sha256 is invalid"),
        _ => artifact_error(qid, "artifact blob could not be read"),
    }
}

fn artifact_error(qid: &str, reason: &'static str) -> AnswerError {
    AnswerError::InvalidAnswer {
        qid: qid.to_owned(),
        field: "artifact.path",
        reason,
    }
}

/// 已上传附件在 checkpoint 中的最小记录；不包含本地路径、文件名或答案内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadedArtifactRecord {
    pub owner: String,
    pub slot: u32,
    pub kind: ArtifactKind,
    pub sha256: String,
    pub objectid: String,
    pub embed_digest: String,
}

/// 待上传附件：`owner` 为顶层题 qid 或组合题 `父qid/子qid`，`slot` 为该答案内序号。
#[derive(Debug, Clone)]
pub(crate) struct PendingArtifact {
    pub qid: String,
    pub owner: String,
    pub slot: u32,
    pub artifact: ValidatedArtifact,
}

pub(crate) fn pending_artifacts(
    validated: &[ValidatedAnswer],
    access: &ArtifactAccess,
) -> Result<Vec<PendingArtifact>, KernelError> {
    let mut pending = Vec::new();
    for answer in validated {
        match answer {
            ValidatedAnswer::Text { qid, artifacts, .. } => {
                for (slot, artifact) in artifacts.iter().enumerate() {
                    pending.push(PendingArtifact {
                        qid: qid.clone(),
                        owner: qid.clone(),
                        slot: u32::try_from(slot)
                            .map_err(|_| KernelError::internal("附件数量超出上限"))?,
                        artifact: artifact.clone(),
                    });
                }
            }
            ValidatedAnswer::Composite { qid, answers } => {
                for (child_qid, child) in answers {
                    let CompositeChildAnswer::Text(text) = child else {
                        continue;
                    };
                    let Some(artifacts) = &text.artifacts else {
                        continue;
                    };
                    for (slot, artifact) in artifacts.iter().enumerate() {
                        let validated = access
                            .validate_artifact(child_qid, artifact)
                            .map_err(answer_error)?;
                        pending.push(PendingArtifact {
                            qid: child_qid.clone(),
                            owner: format!("{qid}/{child_qid}"),
                            slot: u32::try_from(slot)
                                .map_err(|_| KernelError::internal("附件数量超出上限"))?,
                            artifact: validated,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    pending.sort_by(|left, right| {
        left.owner
            .cmp(&right.owner)
            .then(left.slot.cmp(&right.slot))
    });
    Ok(pending)
}

/// 与 D60 一致的附件嵌入 HTML：图片进 `<img>`，非图片进 `<a>`（文件名转义）。
pub(crate) fn embed_html(artifact: &ValidatedArtifact, objectid: &str) -> String {
    if artifact.kind == ArtifactKind::Image {
        format!(
            r#"<img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/{objectid}/origin.png">"#
        )
    } else {
        let mut out = String::from(r#"<a href="/mooc-ans/ueditorupload/read?objectId="#);
        out.push_str(objectid);
        out.push_str("\">");
        escape_html_into(&artifact.filename, &mut out);
        out.push_str("</a>");
        out
    }
}

/// objectid 会被直接拼入嵌入 HTML/URL；只允许安全字符，避免属性或路径注入。
pub(crate) fn valid_objectid(objectid: &str) -> bool {
    !objectid.is_empty()
        && objectid.len() <= 128
        && objectid != "."
        && objectid != ".."
        && objectid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// 复用已有上传记录；没有匹配记录时先重新校验本地文件再上传一次。
///
/// 上传前复核可缩小 TOCTOU 窗口，但复核与上传打开文件之间仍有竞态；
/// 相同内容出现在不同 owner/slot 时按各自槽位独立上传（不做跨槽位去重）。
pub(crate) struct UploadTarget<'a> {
    pub platform: &'a Platform,
    pub store: &'a mut Store,
    pub profile_id: i64,
    pub upload: &'a UploadContext,
    pub referer: &'a str,
    pub access: &'a ArtifactAccess,
}

pub(crate) async fn resolve_or_upload_artifact(
    target: &mut UploadTarget<'_>,
    item: &PendingArtifact,
    records: &mut Vec<UploadedArtifactRecord>,
) -> Result<String, KernelError> {
    let UploadTarget {
        platform,
        store,
        profile_id,
        upload,
        referer,
        access,
    } = target;
    let profile_id = *profile_id;
    if let Some(record) = records.iter().rev().find(|record| {
        record.owner == item.owner
            && record.slot == item.slot
            && record.kind == item.artifact.kind
            && record.sha256 == item.artifact.sha256
            && valid_objectid(&record.objectid)
            && record.embed_digest
                == sha256_hex(embed_html(&item.artifact, &record.objectid).as_bytes())
    }) {
        return Ok(embed_html(&item.artifact, &record.objectid));
    }
    let path = access
        .recheck_for_upload(&item.qid, &item.artifact)
        .map_err(answer_error)?;
    let objectid = platform
        .homework_upload_attachment(store, profile_id, upload, referer, &item.artifact, &path)
        .await?;
    if !valid_objectid(&objectid) {
        return Err(KernelError::new(
            ErrorCode::ParseDrift,
            "附件上传返回的 objectid 非法",
        ));
    }
    let embed = embed_html(&item.artifact, &objectid);
    let embed_digest = sha256_hex(embed.as_bytes());
    records.retain(|record| !(record.owner == item.owner && record.slot == item.slot));
    records.push(UploadedArtifactRecord {
        owner: item.owner.clone(),
        slot: item.slot,
        kind: item.artifact.kind,
        sha256: item.artifact.sha256.clone(),
        objectid,
        embed_digest,
    });
    Ok(embed)
}

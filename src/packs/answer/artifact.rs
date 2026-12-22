//! 运行时附件访问：按调用来源解析本地路径或当前 profile CAS 中的 blob。
//!
//! `Http` / `Agent` 来源拒绝文件系统路径，不读取、不 stat 服务器路径；`Local` 保留本地
//! 绝对路径行为。blob 只从当前 profile 的 CAS 解析，错误不回显服务器路径。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use xxt_core::contract::v2::{
    parse_artifact_source, recheck_validated_artifact_with, validate_answers_with,
    validate_artifact_with, AnswerError, AnswerSet, ArtifactContent, ArtifactResolveError,
    ArtifactResolver, ArtifactSource, LocalArtifactResolver, QuestionSet, ValidatedAnswer,
    ValidatedArtifact, MAX_ARTIFACT_BYTES,
};

use crate::kernel::cas::{Cas, CasError};
use crate::kernel::dispatcher::{Context, InvocationSource};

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

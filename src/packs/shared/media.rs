//! 资料 / 题目资产物化与 durable materialize run。
//!
//! 下载规则全部复用 `chaoxing::assets`（Gate 管控、`/ananas/status/`、官方 CDN 白名单逐跳、
//! 文本响应拒绝）；这里负责暂存文件清理、CAS 流式落盘（sha256 / 嗅探 mime / 字节上限 /
//! 配额 / 幂等复用）以及 `xxt.asset-manifest/v1` 组装。manifest 不含 objectid、签名 URL
//! 或服务器路径；`path` 只在 `InvocationSource::Local` 时输出。

use super::course::{resolve_course, resolve_work_item};
use crate::chaoxing::{MediaFetchError, Platform};
use crate::kernel::cas::{Cas, CasError};
use crate::kernel::challenge::Challenges;
use crate::kernel::dispatcher::{Context, InvocationSource};
use crate::kernel::error::KernelError;
use crate::kernel::runs::{
    has_valid_lease, input_digest, CreateRun, RunError, Runs, WaitRequest, WORKER_LEASE_SECS,
};
use crate::kernel::store::{
    RunKind as StoreRunKind, RunState as StoreRunState, Store, WaitingReason,
};
use crate::kernel::temp::{TempError, TempRoot};
use crate::proto::model::{AssetRef, AssetRole as ProtoRole, AssetSource, Course, Material};
use crate::proto::session::download::{filename_from_disposition, sanitize_filename};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use xxt_core::contract::v2::manifest::PauseKind;
use xxt_core::contract::v2::{
    AssetManifest, AssetManifestVersion, AssetRole, AssetStats, AssetStatus, ChallengeAsset,
    ErrorCode, JobStatus, ManifestAsset, ManifestSource, RunKind,
};
const MATERIAL_DOWNLOAD_DEPTH: u32 = 4;
const RISK_WAIT_FALLBACK_SECS: i64 = 60;
static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MaterializeTask {
    CourseDownload {
        course: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clazzid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        material: Option<i64>,
    },
    HomeworkFiles {
        course: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clazzid: Option<String>,
        index: u32,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MaterializeCheckpoint {
    version: u8,
    task: MaterializeTask,
}
fn checkpoint_json(task: &MaterializeTask) -> Result<String, KernelError> {
    let checkpoint = MaterializeCheckpoint {
        version: 1,
        task: task.clone(),
    };
    serde_json::to_string(&checkpoint)
        .map_err(|err| KernelError::internal(format!("materialize checkpoint 序列化失败：{err}")))
}
fn parse_checkpoint(value: serde_json::Value) -> Result<MaterializeTask, KernelError> {
    let checkpoint: MaterializeCheckpoint = serde_json::from_value(value).map_err(|_| {
        KernelError::new(ErrorCode::ValidationFailed, "materialize checkpoint 无效")
    })?;
    if checkpoint.version != 1 {
        fail! { KernelError::new(ErrorCode::ValidationFailed, "materialize checkpoint 版本不受支持",) };
    }
    Ok(checkpoint.task)
}
fn task_input_digest(task: &MaterializeTask) -> Result<String, KernelError> {
    let value = serde_json::to_value(task)
        .map_err(|err| KernelError::internal(format!("materialize 输入序列化失败：{err}")))?;
    input_digest(&value).map_err(KernelError::from)
}
/// `--detach` 路径：幂等创建或复用活跃 materialize run，立即返回 `job-status`。
pub async fn create_materialize_run(
    ctx: &mut Context,
    profile_id: i64,
    task: MaterializeTask,
) -> Result<JobStatus, KernelError> {
    let now = ctx.now();
    let checkpoint = checkpoint_json(&task)?;
    let digest = task_input_digest(&task)?;
    let run_id = {
        let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        let outcome = runs.create_or_reuse(
            CreateRun {
                profile_id,
                kind: RunKind::Materialize,
                input_digest: digest,
                checkpoint,
            },
            now,
        )?;
        outcome.run.id
    };
    let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    Ok(runs.job_status(profile_id, &run_id)?)
}
pub async fn run_materialize(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
) -> Result<JobStatus, KernelError> {
    let now = ctx.now();
    let local = ctx.source() == InvocationSource::Local;
    let (task, checkpoint_text) = {
        let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        let run = runs
            .get_for_profile(profile_id, run_id)
            .map_err(map_run_error)?;
        if run.kind != StoreRunKind::Materialize {
            return Err(KernelError::invalid_args("run 不是 materialize 类型"));
        }
        if !run.state.is_active() {
            return Ok(runs.job_status(profile_id, run_id)?);
        }
        match run.state {
            StoreRunState::Waiting => {
                let resumable = matches!(
                    run.waiting_reason,
                    Some(WaitingReason::Rate | WaitingReason::Window)
                );
                let due = run.not_before.is_none_or(|at| at <= now);
                if !(resumable && due) {
                    return Ok(runs.job_status(profile_id, run_id)?);
                }
                match runs.resume_waiting(run_id, owner, WORKER_LEASE_SECS, now) {
                    Ok(_) => {}
                    Err(RunError::NotDue { .. }) | Err(RunError::LeaseHeld { .. }) => {
                        return Ok(runs.job_status(profile_id, run_id)?);
                    }
                    Err(err) => return Err(map_run_error(err)),
                }
            }
            StoreRunState::Running => {
                // `run resume` / `__worker` 可能已用同一 owner 预先持有租约：沿用有效租约，否则原子认领。
                if !has_valid_lease(&run, owner, now) {
                    match runs.acquire_worker_lease(run_id, owner, now) {
                        Ok(_) => {}
                        Err(err @ RunError::LeaseHeld { .. }) => return Err(map_run_error(err)),
                        Err(RunError::InvalidTransition { .. }) => {
                            return Ok(runs.job_status(profile_id, run_id)?);
                        }
                        Err(err) => return Err(map_run_error(err)),
                    }
                }
            }
            _ => return Ok(runs.job_status(profile_id, run_id)?),
        }
        let checkpoint_text = runs.get(run_id).map_err(map_run_error)?.checkpoint;
        let value = runs.read_checkpoint(run_id).map_err(map_run_error)?;
        let task = match parse_checkpoint(value) {
            Ok(task) => task,
            Err(err) => {
                let _ = runs.fail(run_id, Some(owner), err.next().cloned(), now);
                return Err(err);
            }
        };
        (task, checkpoint_text)
    };
    let result = materialize_task(ctx, profile_id, &task, local).await;
    if let Err(err) = &result {
        if err.code() == ErrorCode::Captcha {
            return pause_materialize_captcha(ctx, profile_id, run_id, owner, &checkpoint_text)
                .await;
        }
    }
    let finished_at = ctx.now();
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    match result {
        Ok(manifest) => {
            let value = match serde_json::to_value(&manifest) {
                Ok(value) => value,
                Err(err) => {
                    let _ = runs.fail(run_id, Some(owner), None, finished_at);
                    fail! { KernelError::internal(format! ("asset-manifest 序列化失败：{err}"),) };
                }
            };
            runs.complete(run_id, owner, Some(value), None, finished_at)
                .map_err(map_run_error)?;
            Ok(runs.job_status(profile_id, run_id)?)
        }
        Err(err) => match err.code() {
            ErrorCode::RiskControl | ErrorCode::RateLimited => {
                let not_before = risk_not_before(&err, finished_at);
                let req = WaitRequest::new(run_id, owner, PauseKind::Rate)
                    .with_not_before(not_before)
                    .with_checkpoint(checkpoint_text);
                runs.wait(req, finished_at).map_err(map_run_error)?;
                Ok(runs.job_status(profile_id, run_id)?)
            }
            ErrorCode::Auth => {
                let req = WaitRequest::new(run_id, owner, PauseKind::Auth)
                    .with_checkpoint(checkpoint_text);
                runs.wait(req, finished_at).map_err(map_run_error)?;
                Ok(runs.job_status(profile_id, run_id)?)
            }
            _ => {
                let _ = runs.fail(run_id, Some(owner), err.next().cloned(), finished_at);
                Err(err)
            }
        },
    }
}
async fn pause_materialize_captcha(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    checkpoint: &str,
) -> Result<JobStatus, KernelError> {
    let plan = match plan_materialize_challenge(ctx, profile_id, run_id).await {
        Ok(plan) => plan,
        Err(err) => {
            let now = ctx.now();
            let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
            match err.code() {
                ErrorCode::Auth => {
                    let req = WaitRequest::new(run_id, owner, PauseKind::Auth)
                        .with_checkpoint(checkpoint);
                    runs.wait(req, now).map_err(map_run_error)?;
                    return Ok(runs.job_status(profile_id, run_id)?);
                }
                ErrorCode::RiskControl | ErrorCode::RateLimited => {
                    let not_before = risk_not_before(&err, now);
                    let req = WaitRequest::new(run_id, owner, PauseKind::Rate)
                        .with_not_before(not_before)
                        .with_checkpoint(checkpoint);
                    runs.wait(req, now).map_err(map_run_error)?;
                    return Ok(runs.job_status(profile_id, run_id)?);
                }
                _ => {
                    let _ = runs.fail(run_id, Some(owner), err.next().cloned(), now);
                    return Err(err);
                }
            }
        }
    };
    let now = ctx.now();
    let services = crate::services::require_services(ctx)?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let spec =
        crate::packs::shared::tx::WaitRun::new(run_id, owner, checkpoint, PauseKind::Captcha, now)
            .with_challenge(&plan, true);
    crate::packs::shared::tx::wait_run(&mut ctx.store, &ctx.config.notify, &secrets, spec)?;
    let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    Ok(runs.job_status(profile_id, run_id)?)
}
async fn plan_materialize_challenge(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<crate::packs::shared::tx::AntispiderPlan, KernelError> {
    let scope = format!("materialize.antispider:{run_id}");
    let services = crate::services::require_services(ctx)?;
    let platform = std::sync::Arc::clone(&services.platform);
    let secrets = std::sync::Arc::clone(&services.secrets);
    let now = ctx.now();
    let existing = {
        let mut challenges = Challenges::new(&mut ctx.store, &secrets);
        challenges.reap(now)?;
        challenges.list_open(Some(profile_id), Some(run_id), now)?
    };
    if !existing.is_empty() {
        return Ok(crate::packs::shared::tx::AntispiderPlan { scope, asset: None });
    }
    let name = format!("antispider-{}.png", crate::kernel::random_hex(8));
    ctx.temp.staging_scope_dir(profile_id).map_err(temp_error)?;
    let path = ctx
        .temp
        .staging_path(profile_id, &name)
        .map_err(temp_error)?;
    let bytes = platform
        .antispider_captcha_image(&mut ctx.store, profile_id, &path)
        .await?;
    let outcome = Cas::new(ctx.temp.clone())
        .put_bytes(Some(profile_id), &bytes, None)
        .map_err(cas_error)?;
    if outcome.blob.mime != "image/png" {
        fail! { KernelError::new(ErrorCode::Captcha, format!("平台安全校验图片类型异常：{}", outcome.blob.mime),) .with_details(ojson! ("antispider": "captcha_image", "mime": outcome.blob.mime,)) };
    }
    Ok(crate::packs::shared::tx::AntispiderPlan {
        scope,
        asset: Some(ChallengeAsset {
            sha256: outcome.blob.sha256,
            mime: outcome.blob.mime,
            bytes: outcome.blob.bytes,
            role: Some("image".to_string()),
        }),
    })
}
pub async fn materialize_sync(
    ctx: &mut Context,
    profile_id: i64,
    task: MaterializeTask,
) -> Result<AssetManifest, KernelError> {
    let local = ctx.source() == InvocationSource::Local;
    materialize_task(ctx, profile_id, &task, local).await
}
async fn materialize_task(
    ctx: &mut Context,
    profile_id: i64,
    task: &MaterializeTask,
    local: bool,
) -> Result<AssetManifest, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let platform = &services.platform;
    match task {
        MaterializeTask::CourseDownload {
            course,
            clazzid,
            material,
        } => {
            let resolved = resolve_course(
                platform,
                &mut ctx.store,
                profile_id,
                course,
                clazzid.as_deref(),
            )
            .await?;
            let targets = match material {
                Some(id) => {
                    vec![
                        locate_material(platform, &mut ctx.store, profile_id, &resolved, *id)
                            .await?,
                    ]
                }
                None => {
                    collect_all_materials(platform, &mut ctx.store, profile_id, &resolved).await?
                }
            };
            let mut assets = Vec::with_capacity(targets.len());
            for item in &targets {
                assets.push(
                    materialize_material(ctx, platform, profile_id, &resolved, item, local).await?,
                );
            }
            Ok(manifest_from(assets))
        }
        MaterializeTask::HomeworkFiles {
            course,
            clazzid,
            index,
        } => {
            let resolved = resolve_course(
                platform,
                &mut ctx.store,
                profile_id,
                course,
                clazzid.as_deref(),
            )
            .await?;
            let item =
                resolve_work_item(platform, &mut ctx.store, profile_id, &resolved, *index).await?;
            let page = platform
                .homework_dowork(&mut ctx.store, profile_id, item.url)
                .await?;
            let Some(page) = page else {
                return Ok(manifest_from(Vec::new()));
            };
            let mut assets = Vec::with_capacity(page.assets.len());
            for asset in &page.assets {
                assets.push(materialize_asset(ctx, platform, profile_id, asset, local).await?);
            }
            Ok(manifest_from(assets))
        }
    }
}
async fn locate_material(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    course: &Course,
    target: i64,
) -> Result<Material, KernelError> {
    if target <= 0 {
        return Err(KernelError::invalid_args("material 必须是正整数"));
    }
    for item in collect_materials(platform, store, profile_id, course, Some(target)).await? {
        if item.data_id == target {
            return Ok(item);
        }
    }
    Err(material_not_found(course, target))
}
async fn collect_all_materials(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    course: &Course,
) -> Result<Vec<Material>, KernelError> {
    collect_materials(platform, store, profile_id, course, None).await
}
async fn collect_materials(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    course: &Course,
    target: Option<i64>,
) -> Result<Vec<Material>, KernelError> {
    if let Some(id) = target {
        if id <= 0 {
            return Err(KernelError::invalid_args("material 必须是正整数"));
        }
    }
    struct Frame {
        folder: Option<Material>,
        prefix: String,
        depth: u32,
    }
    let mut queue = VecDeque::new();
    queue.push_back(Frame {
        folder: None,
        prefix: String::new(),
        depth: 1,
    });
    let mut visited: HashSet<(i64, String)> = HashSet::new();
    let mut out = Vec::new();
    while let Some(frame) = queue.pop_front() {
        let key = (
            frame.folder.as_ref().map(|item| item.data_id).unwrap_or(0),
            frame
                .folder
                .as_ref()
                .map(|item| item.enc.clone())
                .unwrap_or_default(),
        );
        if !visited.insert(key) {
            continue;
        }
        let items = platform
            .materials(store, profile_id, course.clone(), frame.folder.clone())
            .await?;
        for item in items {
            let path = format!("{}{}", frame.prefix, item.name);
            if let Some(target) = target {
                if item.data_id == target {
                    if item.kind == "afolder" {
                        fail! { KernelError::invalid_args(format! ("资料 {target} 是文件夹，不能直接下载"),) };
                    }
                    let mut found = item;
                    found.path = Some(path);
                    return Ok(vec![found]);
                }
                if item.kind == "afolder" && frame.depth < MATERIAL_DOWNLOAD_DEPTH {
                    queue.push_back(Frame {
                        folder: Some(item),
                        prefix: format!("{path}/"),
                        depth: frame.depth + 1,
                    });
                }
            } else if item.kind == "afolder" {
                if frame.depth < MATERIAL_DOWNLOAD_DEPTH {
                    queue.push_back(Frame {
                        folder: Some(item),
                        prefix: format!("{path}/"),
                        depth: frame.depth + 1,
                    });
                }
            } else {
                let mut file = item;
                file.path = Some(path);
                out.push(file);
            }
        }
    }
    match target {
        Some(id) => Err(material_not_found(course, id)),
        None => Ok(out),
    }
}
fn material_not_found(course: &Course, target: i64) -> KernelError {
    KernelError::new(
        ErrorCode::NotFound,
        format!("课程「{}」没有 dataId={target} 的资料", course.name),
    )
    .with_next(xxt_core::contract::v2::NextStep::Fix {
        hint: "运行 xxt course materials 查看资料编号".to_string(),
    })
}
async fn materialize_material(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course: &Course,
    material: &Material,
    local: bool,
) -> Result<ManifestAsset, KernelError> {
    let seed = AssetSeed {
        id: material.data_id.to_string(),
        qid: None,
        child_id: None,
        material_id: Some(material.data_id),
        role: material_role(&material.kind, &material.name),
        option_key: None,
        source: ManifestSource::Material,
        filename: clean_filename(&material.name),
    };
    let staging = stage_file(&ctx.temp, profile_id, "material")?;
    let _guard = StagingGuard::new(&staging);
    let fetched = match platform
        .fetch_material_media(
            &mut ctx.store,
            profile_id,
            course.clone(),
            material.data_id,
            &staging,
        )
        .await
    {
        Ok(fetched) => fetched,
        Err(MediaFetchError::Item(message)) => return Ok(seed.failed(message)),
        Err(MediaFetchError::Fatal(err)) => return Err(err),
    };
    seed.finish(&ctx.temp, profile_id, local, &staging, fetched)
}
pub(crate) async fn materialize_asset(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    asset: &AssetRef,
    local: bool,
) -> Result<ManifestAsset, KernelError> {
    let seed = AssetSeed {
        id: asset.id.clone(),
        qid: Some(asset.qid.clone()),
        child_id: asset.child_id.clone(),
        material_id: None,
        role: role_of(asset.role),
        option_key: asset.option_key.clone(),
        source: match &asset.source {
            AssetSource::ObjectId { .. } => ManifestSource::ObjectId,
            AssetSource::DirectUrl { .. } => ManifestSource::DirectUrl,
        },
        filename: asset.filename.as_deref().and_then(clean_filename),
    };
    let staging = stage_file(&ctx.temp, profile_id, "asset")?;
    let _guard = StagingGuard::new(&staging);
    let fetched = match platform
        .fetch_asset_media(&mut ctx.store, profile_id, asset.source.clone(), &staging)
        .await
    {
        Ok(fetched) => fetched,
        Err(MediaFetchError::Item(message)) => return Ok(seed.failed(message)),
        Err(MediaFetchError::Fatal(err)) => return Err(err),
    };
    seed.finish(&ctx.temp, profile_id, local, &staging, fetched)
}
struct AssetSeed {
    id: String,
    qid: Option<String>,
    child_id: Option<String>,
    material_id: Option<i64>,
    role: AssetRole,
    option_key: Option<String>,
    source: ManifestSource,
    filename: Option<String>,
}
impl AssetSeed {
    fn base(self) -> ManifestAsset {
        ManifestAsset {
            id: self.id,
            qid: self.qid,
            child_id: self.child_id,
            material_id: self.material_id,
            role: self.role,
            option_key: self.option_key,
            source: self.source,
            status: AssetStatus::Failed,
            filename: self.filename,
            mime: None,
            bytes: None,
            sha256: None,
            path: None,
            error: None,
        }
    }
    fn failed(self, error: String) -> ManifestAsset {
        ManifestAsset {
            error: Some(error),
            ..self.base()
        }
    }
    fn finish(
        self,
        temp: &TempRoot,
        profile_id: i64,
        local: bool,
        staging: &Path,
        fetched: crate::chaoxing::FetchedMedia,
    ) -> Result<ManifestAsset, KernelError> {
        let filename = self.filename.clone().or_else(|| {
            fetched
                .content_disposition
                .as_deref()
                .and_then(filename_from_disposition)
                .and_then(|name| clean_filename(&name))
        });
        let blob = cas_put_blob(profile_id, temp, staging, local)?;
        Ok(ManifestAsset {
            status: AssetStatus::Materialized,
            filename,
            mime: Some(blob.mime),
            bytes: Some(blob.bytes),
            sha256: Some(blob.sha256),
            path: blob.path,
            error: None,
            ..self.base()
        })
    }
}
fn manifest_from(assets: Vec<ManifestAsset>) -> AssetManifest {
    let requested = u32::try_from(assets.len()).unwrap_or(u32::MAX);
    let mut materialized = 0u32;
    let mut failed = 0u32;
    let mut bytes = 0u64;
    for asset in &assets {
        match asset.status {
            AssetStatus::Materialized => {
                materialized = materialized.saturating_add(1);
                bytes = bytes.saturating_add(asset.bytes.unwrap_or(0));
            }
            AssetStatus::Failed => failed = failed.saturating_add(1),
        }
    }
    AssetManifest {
        schema_version: AssetManifestVersion,
        assets,
        stats: AssetStats {
            requested,
            materialized,
            failed,
            bytes,
        },
    }
}
struct CasBlob {
    sha256: String,
    bytes: u64,
    mime: String,
    path: Option<String>,
}
fn cas_put_blob(
    profile_id: i64,
    temp: &TempRoot,
    staging: &Path,
    local: bool,
) -> Result<CasBlob, KernelError> {
    let file = File::open(staging).map_err(|_| KernelError::internal("暂存资产无法读取"))?;
    let outcome = Cas::new(temp.clone())
        .put_reader(Some(profile_id), file, None)
        .map_err(cas_error)?;
    Ok(CasBlob {
        sha256: outcome.blob.sha256,
        bytes: outcome.blob.bytes,
        mime: outcome.blob.mime,
        path: local.then(|| outcome.blob.path.display().to_string()),
    })
}
fn cas_error(err: CasError) -> KernelError {
    match err {
        CasError::Temp(TempError::Io { .. }) | CasError::Io { .. } | CasError::Read(_) => {
            KernelError::internal("CAS 写入失败")
        }
        CasError::Temp(_) => KernelError::new(ErrorCode::InvalidArgs, "CAS 路径参数不合法"),
        other => KernelError::from(other),
    }
}
fn stage_file(temp: &TempRoot, profile_id: i64, prefix: &str) -> Result<PathBuf, KernelError> {
    temp.staging_scope_dir(profile_id).map_err(temp_error)?;
    let name = format!(
        "{prefix}-{}-{}.part",
        std::process::id(),
        STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    temp.staging_path(profile_id, &name).map_err(temp_error)
}
fn temp_error(err: TempError) -> KernelError {
    match err {
        TempError::InvalidArgument(message) => KernelError::new(ErrorCode::InvalidArgs, message),
        TempError::UnsafeComponent(_) => KernelError::internal("临时文件名校验失败"),
        TempError::Io { .. } => KernelError::internal("临时目录操作失败"),
    }
}
struct StagingGuard {
    path: PathBuf,
}
impl StagingGuard {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }
}
impl Drop for StagingGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
fn clean_filename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(sanitize_filename(trimmed))
    }
}
fn material_role(kind: &str, name: &str) -> AssetRole {
    let kind = kind.to_ascii_lowercase();
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if kind.contains("audio")
        || matches!(
            extension.as_str(),
            "mp3" | "m4a" | "aac" | "wav" | "ogg" | "flac"
        )
    {
        AssetRole::Audio
    } else {
        AssetRole::Attachment
    }
}
fn role_of(role: ProtoRole) -> AssetRole {
    match role {
        ProtoRole::StemImage => AssetRole::StemImage,
        ProtoRole::OptionImage => AssetRole::OptionImage,
        ProtoRole::Audio => AssetRole::Audio,
        ProtoRole::Attachment => AssetRole::Attachment,
    }
}
fn risk_not_before(err: &KernelError, now: i64) -> i64 {
    let until_ms = err
        .details()
        .and_then(|details| details.get("until"))
        .and_then(serde_json::Value::as_i64)
        .filter(|until| *until > 0);
    let target = match until_ms {
        Some(ms) => (ms + 999).div_euclid(1_000),
        None => match err.retry_after_s() {
            Some(after_s) => now.saturating_add(i64::from(after_s)),
            None => now.saturating_add(RISK_WAIT_FALLBACK_SECS),
        },
    };
    target.max(now.saturating_add(1))
}
fn map_run_error(err: RunError) -> KernelError {
    match err {
        RunError::LeaseHeld {
            run_id,
            lease_until,
        } => KernelError::new(ErrorCode::RunBusy, format!("run {run_id} 正在执行"))
            .with_details(ojson! ( "run_id": run_id, "lease_until": lease_until, )),
        other => other.into(),
    }
}

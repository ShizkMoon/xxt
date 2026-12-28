//! 课程、验证码等平台会话命令。

use super::*;

impl Platform {
    pub async fn courses(
        &self,
        store: &mut Store,
        profile_id: i64,
    ) -> Result<Vec<Course>, KernelError> {
        let fid = require_profile(store, profile_id)?.fid;
        sop! { self, store, profile_id, "读取课程列表", courses(&fid) }
    }
    pub async fn schedule(
        &self,
        store: &mut Store,
        profile_id: i64,
    ) -> Result<Schedule, KernelError> {
        sop! { self, store, profile_id, "读取课表", schedule(None) }
    }
    pub async fn chapters(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: Course,
    ) -> Result<ChapterTree, KernelError> {
        sop! { self, store, profile_id, "读取章节", chapters(&course) }
    }
    pub async fn materials(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: Course,
        folder: Option<Material>,
    ) -> Result<Vec<Material>, KernelError> {
        sop! { self, store, profile_id, "读取课程资料", materials(&course, folder.as_ref()) }
    }
    pub async fn homework_list(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: Course,
    ) -> Result<HomeworkList, KernelError> {
        sop! { self, store, profile_id, "读取作业列表", homework_list(&course) }
    }
    pub async fn homework_meta(
        &self,
        store: &mut Store,
        profile_id: i64,
        url: String,
    ) -> Result<HomeworkMeta, KernelError> {
        sop! { self, store, profile_id, "读取作业详情", homework_meta(&url) }
    }
    pub async fn homework_result(
        &self,
        store: &mut Store,
        profile_id: i64,
        url: String,
    ) -> Result<Option<HwResultPage>, KernelError> {
        sop! { self, store, profile_id, "读取作业结果", homework_result(&url) }
    }
    /// 表单与题目必须来自同一次响应，避免两次读取之间页面版本不一致。
    pub async fn homework_work_page(
        &self,
        store: &mut Store,
        profile_id: i64,
        task_url: String,
    ) -> Result<Option<WorkPage>, KernelError> {
        validate_work_task_url(&task_url)?;
        self.with_session(store, profile_id, "读取作业", move |session, phone| {
            Box::pin(async move {
                let Some(fetched) = fetch_work_document(session, phone, &task_url).await? else {
                    return Ok(None);
                };
                let doc = parse_html(&fetched.body, endpoints::DOWORK.id)
                    .map_err(|err| proto_error_to_kernel(err, "解析作答页", Some(phone), None))?;
                let page = match parse_dowork_doc(&doc) {
                    Ok(page) => page,
                    Err(err) => {
                        if is_read_only_work(&fetched.body) {
                            return Ok(None);
                        }
                        return Err(proto_error_to_kernel(err, "解析作答页", Some(phone), None));
                    }
                };
                let (form, upload) = parse_work_form_doc(&doc)
                    .map_err(|err| proto_error_to_kernel(err, "解析提交表单", Some(phone), None))?;
                Ok(Some(WorkPage {
                    page,
                    form,
                    upload,
                    url: fetched.url,
                }))
            })
        })
        .await
    }
    pub async fn homework_upload_attachment(
        &self,
        store: &mut Store,
        profile_id: i64,
        upload: &UploadContext,
        referer: &str,
        artifact: &ValidatedArtifact,
        path: &Path,
    ) -> Result<String, KernelError> {
        let upload = upload.clone();
        let referer = referer.to_owned();
        let path = path.to_path_buf();
        let filename = artifact.filename.clone();
        let mime = artifact.mime.clone();
        self.with_session(store, profile_id, "上传附件", move |session, phone| {
            Box::pin(async move {
                session
                    .upload_attachment(&upload, &referer, &path, &filename, &mime)
                    .await
                    .map_err(|err| proto_error_to_kernel(err, "上传附件", Some(phone), None))
            })
        })
        .await
    }
    pub async fn homework_dowork(
        &self,
        store: &mut Store,
        profile_id: i64,
        task_url: String,
    ) -> Result<Option<DoworkPage>, KernelError> {
        validate_work_task_url(&task_url)?;
        self.with_session(store, profile_id, "读取作业", move |session, phone| {
            Box::pin(async move {
                let Some(fetched) = fetch_work_document(session, phone, &task_url).await? else {
                    return Ok(None);
                };
                let parsed = parse_dowork(&fetched.body);
                let Some(status) = fetched.direct_status else {
                    return match parsed {
                        Ok(page) => Ok(Some(page)),
                        Err(err) => {
                            if is_read_only_work(&fetched.body) {
                                Ok(None)
                            } else {
                                Err(proto_error_to_kernel(err, "解析作答页", Some(phone), None))
                            }
                        }
                    };
                };
                match parsed {
                    Ok(page) => Ok(Some(page)),
                    Err(_) if is_read_only_work(&fetched.body) => Ok(None),
                    Err(_) => Err(proto_error_to_kernel(
                        ProtoError::drift(
                            endpoints::HW_RESULT.id,
                            format!(
                                "task 链接没有跳转，HTTP {status} 的正文既不是作答页也不是只读页"
                            ),
                        ),
                        "读取作业",
                        Some(phone),
                        None,
                    )),
                }
            })
        })
        .await
    }
    pub async fn homework_validate(
        &self,
        store: &mut Store,
        profile_id: i64,
        form: SubmitForm,
    ) -> Result<ValidationStatus, KernelError> {
        sop! { self, store, profile_id, "提交前校验", validate(&form) }
    }
    pub async fn homework_submit(
        &self,
        store: &mut Store,
        profile_id: i64,
        form: SubmitForm,
    ) -> Result<SubmitOutcome, KernelError> {
        sop! { self, store, profile_id, "提交作业", submit(&form) }
    }
    pub async fn homework_verify_code(
        &self,
        store: &mut Store,
        profile_id: i64,
        form: SubmitForm,
        answer: String,
    ) -> Result<VerifyCodeOutcome, KernelError> {
        sop! { self, store, profile_id, "验证码校验", verify_code(&form, &answer) }
    }
    pub async fn homework_captcha_image(
        &self,
        store: &mut Store,
        profile_id: i64,
        path: &Path,
    ) -> Result<Vec<u8>, KernelError> {
        let path = path.to_path_buf();
        self.with_session(
            store,
            profile_id,
            "获取验证码",
            move |session, phone| {
                Box::pin(async move {
                    let path_for_fetch = path.clone();
                    session
                        .captcha_image(&endpoints::WORK_CAPTCHA, &path_for_fetch)
                        .await
                        .map_err(|err| {
                            proto_error_to_kernel(err, "获取验证码", Some(phone), None)
                        })?;
                    let bytes = std::fs::read(&path).map_err(|err| {
                        KernelError::internal(format!("读取验证码图片失败：{err}"))
                    })?;
                    let _ = std::fs::remove_file(&path);
                    Ok(bytes)
                })
            },
        )
        .await
    }
}

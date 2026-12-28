//! challenge 校验与反爬校验图片。

use super::*;

impl Platform {
    /// 通过注入的验证器校验 challenge；默认验证器对登录 challenge 明确返回未验证错误。
    pub async fn verify_challenge(
        &self,
        store: &mut Store,
        request: VerifyRequest,
    ) -> Result<VerifyDecision, KernelError> {
        let verifier = Arc::clone(&self.verifier);
        verifier.verify(self, store, &request).await
    }
    pub(super) async fn verify_work_code(
        &self,
        store: &mut Store,
        request: &VerifyRequest,
    ) -> Result<VerifyDecision, KernelError> {
        if request.profile_id <= 0 || request.profile_id == LOGIN_GATE_PROFILE_ID {
            fail! { KernelError::new(ErrorCode::ValidationFailed, "平台挑战缺少有效的 profile 绑定",) };
        }
        let form = work_verify_form(request.payload.context.as_ref())?;
        let answer = verify_answer(request)?;
        let current = require_profile(store, request.profile_id)?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        reload_slot! { self, store, guard, &current };
        let revision = match &*guard {
            SessionSlot::Ready { session, .. } => session.jar().revision(),
            SessionSlot::Empty => unreachable!("验证码校验前已初始化会话槽"),
        };
        let outcome = {
            let SessionSlot::Ready { session, phone, .. } = &mut *guard else {
                unreachable!("验证码校验前已初始化会话槽");
            };
            session
                .verify_code(&form, answer)
                .await
                .map_err(|err| proto_error_to_kernel(err, "验证码校验", Some(phone.as_str()), None))
        };
        let persisted = self
            .persist_if_changed(store, &mut guard, current.id, revision)
            .map(|_| ());
        let outcome = outcome?;
        persisted?;
        if outcome.verified {
            Ok(VerifyDecision::Accepted)
        } else {
            Ok(VerifyDecision::Rejected)
        }
    }
    pub(super) async fn verify_antispider(
        &self,
        store: &mut Store,
        request: &VerifyRequest,
    ) -> Result<VerifyDecision, KernelError> {
        if request.profile_id <= 0 || request.profile_id == LOGIN_GATE_PROFILE_ID {
            fail! { KernelError::new(ErrorCode::ValidationFailed, "平台挑战缺少有效的 profile 绑定",) };
        }
        let answer = verify_answer(request)?;
        self.antispider_verify(store, request.profile_id, answer)
            .await
    }
    pub async fn antispider_verify(
        &self,
        store: &mut Store,
        profile_id: i64,
        answer: &str,
    ) -> Result<VerifyDecision, KernelError> {
        let answer = answer.to_owned();
        self.with_session(
            store,
            profile_id,
            "平台安全校验",
            move |session, phone| {
                Box::pin(async move {
                    let mut last_error: Option<KernelError> = None;
                    for endpoint in endpoints::ANTISPIDER_VERIFY_ENDPOINTS {
                        match session.antispider_verify(&endpoint, &answer).await {
                            Ok(response) => match response.status {
                                endpoints::ANTISPIDER_VERIFY_ACCEPTED_STATUS => {
                                    if is_login_location(response.location.as_deref())
                                        || is_login_page(&response.body)
                                    {
                                        fail! { proto_error_to_kernel(ProtoError::Auth, "平台安全校验", Some(phone), None,) };
                                    }
                                    if is_antispider(response.location.as_deref(), &response.body) {
                                        fail! { KernelError::new(ErrorCode::Captcha, "平台安全校验被重定向到验证码页，不视为通过",) .with_details(ojson! ("antispider": true, "endpoint": endpoint.id, "status": response.status,)) };
                                    }
                                    return Ok(VerifyDecision::Accepted);
                                }
                                endpoints::ANTISPIDER_VERIFY_REJECTED_STATUS => {
                                    return Ok(VerifyDecision::Rejected);
                                }
                                status if status == 404 || status == 405 || status >= 500 => {
                                    last_error = Some(antispider_status_error(&endpoint, status));
                                }
                                status => {
                                    return Err(antispider_status_error(&endpoint, status));
                                }
                            },
                            Err(err) => {
                                fail! { proto_error_to_kernel(err, "平台安全校验", Some(phone), None,) };
                            }
                        }
                    }
                    Err(last_error.unwrap_or_else(|| {
                        KernelError::new(
                            ErrorCode::Captcha,
                            "平台安全校验没有可用的端点，无法取得明确结论",
                        )
                    }))
                })
            },
        )
        .await
    }
    pub async fn antispider_captcha_image(
        &self,
        store: &mut Store,
        profile_id: i64,
        path: &Path,
    ) -> Result<Vec<u8>, KernelError> {
        let path = path.to_path_buf();
        self.with_session(
            store,
            profile_id,
            "获取平台安全校验图片",
            move |session, phone| {
                Box::pin(async move {
                    let mut last_error: Option<KernelError> = None;
                    for host in endpoints::ANTISPIDER_IMAGE_HOSTS {
                        let _ = std::fs::remove_file(&path);
                        let stamp_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|elapsed| elapsed.as_millis())
                            .unwrap_or_default();
                        match session
                            .antispider_captcha_image(host, &path, stamp_ms)
                            .await
                        {
                            Ok(response) if response.status == 401 => {
                                let _ = std::fs::remove_file(&path);
                                fail! { proto_error_to_kernel(ProtoError::Auth, "获取平台安全校验图片", Some(phone), None,) };
                            }
                            Ok(response) if response.status == 200 => {
                                match read_antispider_png(&path, response.bytes) {
                                    Ok(bytes) => {
                                        let _ = std::fs::remove_file(&path);
                                        return Ok(bytes);
                                    }
                                    Err(reason) => {
                                        let _ = std::fs::remove_file(&path);
                                        fail! { err_fix(ErrorCode::Captcha, format!("平台安全校验图片无效：{reason}"), "稍后重试；确认 profile 登录态有效且平台未改版",) .with_details(ojson! ("antispider": "captcha_image", "reason": reason,)) };
                                    }
                                }
                            }
                            Ok(response)
                                if matches!(response.status, 301 | 302 | 303 | 307 | 308) =>
                            {
                                let _ = std::fs::remove_file(&path);
                                fail! { err_fix(ErrorCode::Captcha, format! ("获取平台安全校验图片被重定向（HTTP {}），不跟随", response.status), "稍后重试；确认 profile 登录态与平台入口地址",) .with_details(ojson! ("antispider": "captcha_image", "status": response.status,)) };
                            }
                            Ok(response) => {
                                let status = response.status;
                                last_error = Some(
                                    err_fix(
                                        ErrorCode::Captcha,
                                        format!("获取平台安全校验图片失败（HTTP {status}）"),
                                        "稍后重试；确认 profile 登录态与平台入口地址",
                                    )
                                    .with_details(ojson! ( "antispider": "captcha_image", "status": status, )),
                                );
                                if status >= 500 {
                                    continue;
                                }
                                fail! { last_error.unwrap_or_else(|| {KernelError::internal("平台安全校验图片失败但无错误详情")}) };
                            }
                            Err(err) => match err {
                                ProtoError::Auth | ProtoError::Risk { .. } => {
                                    fail! { proto_error_to_kernel(err, "获取平台安全校验图片", Some(phone), None,) };
                                }
                                other => {
                                    if last_error.is_none() {
                                        last_error = Some(proto_error_to_kernel(
                                            other,
                                            "获取平台安全校验图片",
                                            Some(phone),
                                            None,
                                        ));
                                    }
                                }
                            },
                        }
                    }
                    let _ = std::fs::remove_file(&path);
                    Err(last_error.unwrap_or_else(|| {
                        KernelError::new(ErrorCode::Captcha, "没有可用的平台安全校验图片端点")
                    }))
                })
            },
        )
        .await
    }
}

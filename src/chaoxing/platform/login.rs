//! 登录、Cookie 导入与登录态探测。

use super::*;

impl Platform {
    pub async fn login(
        &self,
        store: &mut Store,
        input: LoginInput<'_>,
        now: i64,
    ) -> Result<PlatformLogin, KernelError> {
        let phone = input.phone.trim();
        if phone.is_empty() {
            return Err(invalid("手机号不能为空"));
        }
        if input.password.is_empty() {
            return Err(invalid("密码不能为空"));
        }
        let existing = resolve_login_target(
            store,
            phone,
            input.allow_create,
            input.requested_profile,
            "在运行 xxt 的本机终端执行 xxt login，或先为该手机号建立 profile",
        )?;
        let slot_key = existing
            .as_ref()
            .map(|profile| profile.id)
            .unwrap_or(LOGIN_GATE_PROFILE_ID);
        let slot_mutex = self.slot(slot_key);
        let mut guard = slot_mutex.lock().await;
        let existing_profile = match &existing {
            Some(profile) => {
                let current = require_profile(store, profile.id)?;
                reload_slot! { self, store, guard, &current };
                Some(current)
            }
            None => {
                let session = Session::with_jar(
                    self.gate_transport(LOGIN_GATE_PROFILE_ID),
                    CookieJar::default(),
                );
                *guard = SessionSlot::Ready {
                    phone: phone.to_string(),
                    cookie_blob: Vec::new(),
                    session,
                };
                None
            }
        };
        let login_result = {
            let SessionSlot::Ready { session, .. } = &mut *guard else {
                unreachable!("登录前已初始化会话槽");
            };
            session.login(phone, input.password).await
        };
        if let Err(err) = login_result {
            *guard = SessionSlot::Empty;
            fail! { proto_error_to_kernel(err, "登录", Some(phone), Some(input.password),) };
        }
        let probe = self
            .probe_slot(store, &mut guard, "登录", None, Some(input.password))
            .await;
        let probe = match probe {
            Ok(probe) => probe,
            Err(err) => {
                *guard = SessionSlot::Empty;
                return Err(err);
            }
        };
        let proto_profile = match probe.state {
            LoginState::LoggedIn(profile) => profile,
            LoginState::LoggedOut => {
                *guard = SessionSlot::Empty;
                fail! { err_fix(ErrorCode::Auth, "登录响应成功，但会话探测未登录", "检查网络与平台风控状态后重新执行 xxt login",) .with_details(json!({"session_expired": true})) };
            }
        };
        let blob = self.encode_session_blob(&mut guard, phone)?;
        match existing_profile {
            Some(current) => {
                let updated = match store.update_profile_login(
                    current.id,
                    &proto_profile.uid,
                    &proto_profile.fid,
                    &blob,
                    proto_profile.name.as_deref(),
                    now,
                ) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        return Err(err.into());
                    }
                };
                if let SessionSlot::Ready { cookie_blob, .. } = &mut *guard {
                    *cookie_blob = blob;
                }
                Ok(PlatformLogin {
                    profile: updated,
                    created: false,
                    cookie_updated: true,
                })
            }
            None => {
                let new = NewProfile {
                    phone: phone.to_string(),
                    name: proto_profile.name.clone().unwrap_or_default(),
                    uid: proto_profile.uid,
                    fid: proto_profile.fid,
                    cookie_blob_enc: blob,
                };
                let created = match store.create_profile_logged_in(new, now) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        return Err(err.into());
                    }
                };
                *guard = SessionSlot::Empty;
                Ok(PlatformLogin {
                    profile: created,
                    created: true,
                    cookie_updated: true,
                })
            }
        }
    }
    pub async fn import_cookies(
        &self,
        store: &mut Store,
        input: CookieImportInput<'_>,
        jar: CookieJar,
        now: i64,
    ) -> Result<CookieImportOutcome, KernelError> {
        let phone = input.phone.trim();
        if phone.is_empty() {
            return Err(invalid("手机号不能为空"));
        }
        let existing = resolve_login_target(
            store,
            phone,
            input.allow_create,
            input.requested_profile,
            "在运行 xxt 的本机终端执行 xxt login --cookie-file，或先为该手机号建立 profile",
        )?;
        let slot_key = existing
            .as_ref()
            .map(|profile| profile.id)
            .unwrap_or(LOGIN_GATE_PROFILE_ID);
        let slot_mutex = self.slot(slot_key);
        let mut guard = slot_mutex.lock().await;
        let current = match &existing {
            Some(profile) => Some(require_profile(store, profile.id)?),
            None => None,
        };
        if let Some(profile) = &current {
            if !profile.cookie_blob_enc.is_empty() && !input.replace {
                fail! { err_fix(ErrorCode::Conflict, format! ("profile {} 已有会话 cookie，覆盖需要显式 --replace", profile.id), "确认要替换该 profile 的会话后重新执行并加 --replace",) };
            }
        }
        let session = self.new_session(slot_key, jar);
        *guard = SessionSlot::Ready {
            phone: phone.to_string(),
            cookie_blob: Vec::new(),
            session,
        };
        let probe_result = {
            let SessionSlot::Ready { session, .. } = &mut *guard else {
                unreachable!("导入前已初始化会话槽");
            };
            session.probe().await
        };
        let state = match probe_result {
            Ok(state) => state,
            Err(err) => {
                *guard = SessionSlot::Empty;
                return Err(proto_error_to_kernel(err, "cookie 导入", Some(phone), None));
            }
        };
        let proto_profile = match state {
            LoginState::LoggedIn(profile) => profile,
            LoginState::LoggedOut => {
                *guard = SessionSlot::Empty;
                fail! { err_fix(ErrorCode::Auth, "导入的 cookie 未登录或已失效", "在浏览器重新登录学习通，导出 chaoxing 域 cookies.txt 后再导入",) .with_details(json!({"logged_in": false})) };
            }
        };
        if let Some(profile) = &current {
            if !profile.uid.is_empty() && profile.uid != proto_profile.uid {
                *guard = SessionSlot::Empty;
                fail! { err_fix(ErrorCode::Forbidden, "导入 cookie 的账号 uid 与目标 profile 不一致，未写入", "确认导出的是目标账号的 cookie，或用 --profile 指定正确账号",) };
            }
        }
        let blob = self.encode_session_blob(&mut guard, phone)?;
        match current {
            Some(current) => {
                let updated = match store.update_profile_imported_cookies_if_unchanged(
                    current.id,
                    &current.cookie_blob_enc,
                    &proto_profile.uid,
                    &proto_profile.fid,
                    &blob,
                    proto_profile.name.as_deref(),
                ) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        let kernel: KernelError = err.into();
                        fail! { if kernel.code() == ErrorCode::Conflict {fix(kernel, "profile 会话已被其他操作更新，请重新执行导入")} else {kernel} };
                    }
                };
                if let SessionSlot::Ready { cookie_blob, .. } = &mut *guard {
                    *cookie_blob = blob;
                }
                Ok(CookieImportOutcome {
                    profile: updated,
                    created: false,
                    cookie_updated: true,
                })
            }
            None => {
                let new = NewProfile {
                    phone: phone.to_string(),
                    name: proto_profile.name.unwrap_or_default(),
                    uid: proto_profile.uid,
                    fid: proto_profile.fid,
                    cookie_blob_enc: blob,
                };
                let created = match store.create_profile(new, now) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        return Err(err.into());
                    }
                };
                *guard = SessionSlot::Empty;
                Ok(CookieImportOutcome {
                    profile: created,
                    created: true,
                    cookie_updated: true,
                })
            }
        }
    }
    pub async fn probe(
        &self,
        store: &mut Store,
        profile: &Profile,
    ) -> Result<ProbeOutcome, KernelError> {
        let current = require_profile(store, profile.id)?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        reload_slot! { self, store, guard, &current };
        let probe = self
            .probe_slot(store, &mut guard, "会话探测", Some(current.id), None)
            .await?;
        match probe.state {
            LoginState::LoggedIn(profile) => Ok(ProbeOutcome {
                logged_in: true,
                name: profile.name,
                cookie_updated: probe.rotated,
            }),
            LoginState::LoggedOut => Ok(ProbeOutcome {
                logged_in: false,
                name: None,
                cookie_updated: probe.rotated,
            }),
        }
    }
}

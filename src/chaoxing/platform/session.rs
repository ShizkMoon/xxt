//! 会话槽、会话持久化与安全传输包装。

use super::*;

impl Platform {
    pub fn new(
        gate: Arc<Gate>,
        secrets: Arc<Secrets>,
        transport: Arc<dyn AuthorizedTransport>,
    ) -> Self {
        Self {
            gate,
            secrets,
            transport,
            sessions: Mutex::new(HashMap::new()),
            verifier: Arc::new(ProtoChallengeVerifier),
        }
    }
    pub fn http(gate: Arc<Gate>, secrets: Arc<Secrets>) -> Result<Self, KernelError> {
        let transport = crate::chaoxing::transport::HttpAuthorizedTransport::new()
            .map_err(|err| KernelError::internal(format!("初始化 HTTP 传输失败：{err}")))?;
        Ok(Self::new(gate, secrets, Arc::new(transport)))
    }
    pub fn with_verifier(mut self, verifier: Arc<dyn ChallengeVerifier>) -> Self {
        self.verifier = verifier;
        self
    }
    pub(super) fn slot(&self, key: i64) -> Arc<tokio::sync::Mutex<SessionSlot>> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            sessions
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(SessionSlot::Empty))),
        )
    }
    pub(super) fn gate_transport(&self, profile_id: i64) -> GateTransport {
        GateTransport::new(
            Arc::clone(&self.gate),
            Arc::clone(&self.transport),
            profile_id,
        )
    }
    pub(super) fn new_session(&self, profile_id: i64, jar: CookieJar) -> Session<GateTransport> {
        Session::with_jar(self.gate_transport(profile_id), jar)
    }
    pub(crate) async fn with_session<T, E, F>(
        &self,
        store: &mut Store,
        profile_id: i64,
        action: &str,
        f: F,
    ) -> Result<T, E>
    where
        E: From<KernelError>,
        F: for<'a> FnOnce(&'a mut Session<GateTransport>, &'a str) -> BoxFuture<'a, Result<T, E>>,
    {
        let current = require_profile(store, profile_id)?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        if needs_reload(&guard, &current) {
            *guard = self
                .load_ready_session(store, current.id)
                .map_err(E::from)?;
        }
        let revision = match &*guard {
            SessionSlot::Ready { session, .. } => {
                if session.jar().is_empty() {
                    return Err(E::from(not_logged_in(action)));
                }
                session.jar().revision()
            }
            SessionSlot::Empty => {
                return Err(E::from(KernelError::internal("会话槽未初始化")));
            }
        };
        let result = {
            let SessionSlot::Ready { session, phone, .. } = &mut *guard else {
                unreachable!("上方已确认会话槽已初始化");
            };
            f(session, phone.as_str()).await
        };
        let rotated = match &*guard {
            SessionSlot::Ready { session, .. } => session.jar().revision() != revision,
            SessionSlot::Empty => false,
        };
        let persisted = if rotated {
            self.persist_rotated_session(store, &mut guard, current.id)
                .map(|_| ())
        } else {
            Ok(())
        };
        let value = result?;
        persisted?;
        Ok(value)
    }
    pub(crate) fn binary_parts(&self) -> (Arc<Gate>, Arc<dyn AuthorizedTransport>) {
        (Arc::clone(&self.gate), Arc::clone(&self.transport))
    }
    pub(super) fn encode_session_blob(
        &self,
        slot: &mut SessionSlot,
        phone: &str,
    ) -> Result<Vec<u8>, KernelError> {
        let SessionSlot::Ready { session, .. } = &mut *slot else {
            return Err(KernelError::internal("会话槽未初始化"));
        };
        let encoded = encode_cookies(&self.secrets, phone, session.jar());
        if encoded.is_err() {
            *slot = SessionSlot::Empty;
        }
        encoded
    }
    pub(super) fn persist_rotated_session(
        &self,
        store: &mut Store,
        slot: &mut SessionSlot,
        profile_id: i64,
    ) -> Result<bool, KernelError> {
        let blob = match &*slot {
            SessionSlot::Ready { phone, session, .. } => {
                encode_cookies(&self.secrets, phone, session.jar())
            }
            SessionSlot::Empty => {
                return Err(KernelError::internal("会话槽未初始化，无法写回 cookie"));
            }
        };
        let blob = match blob {
            Ok(blob) => blob,
            Err(err) => {
                *slot = SessionSlot::Empty;
                return Err(err);
            }
        };
        let updated = match &*slot {
            SessionSlot::Ready { cookie_blob, .. } => {
                store.update_profile_cookies_if_unchanged(profile_id, cookie_blob, &blob)
            }
            SessionSlot::Empty => unreachable!("上方已确认会话槽已初始化"),
        };
        match updated {
            Ok(true) => {
                if let SessionSlot::Ready { cookie_blob, .. } = slot {
                    *cookie_blob = blob;
                }
                Ok(true)
            }
            Ok(false) => {
                *slot = SessionSlot::Empty;
                Ok(false)
            }
            Err(err) => {
                *slot = SessionSlot::Empty;
                Err(err.into())
            }
        }
    }
    pub(super) fn persist_if_changed(
        &self,
        store: &mut Store,
        slot: &mut SessionSlot,
        profile_id: i64,
        revision: u64,
    ) -> Result<bool, KernelError> {
        let rotated = match &*slot {
            SessionSlot::Ready { session, .. } => session.jar().revision() != revision,
            SessionSlot::Empty => false,
        };
        if !rotated {
            return Ok(false);
        }
        self.persist_rotated_session(store, slot, profile_id)
    }
    pub(super) fn load_ready_session(
        &self,
        store: &Store,
        profile_id: i64,
    ) -> Result<SessionSlot, KernelError> {
        let current = require_profile(store, profile_id)?;
        let jar = decode_cookies(&self.secrets, &current.phone, &current.cookie_blob_enc)?;
        let session = self.new_session(current.id, jar);
        Ok(SessionSlot::Ready {
            phone: current.phone,
            cookie_blob: current.cookie_blob_enc,
            session,
        })
    }
    pub(super) async fn probe_slot(
        &self,
        store: &mut Store,
        slot: &mut SessionSlot,
        action: &str,
        persist_profile: Option<i64>,
        password_for_errors: Option<&str>,
    ) -> Result<ProbeSlotOutcome, KernelError> {
        let revision = match &*slot {
            SessionSlot::Ready { session, .. } => session.jar().revision(),
            SessionSlot::Empty => {
                return Err(KernelError::internal("会话槽未初始化，无法探测"));
            }
        };
        let state = {
            let SessionSlot::Ready { session, phone, .. } = slot else {
                unreachable!("上方已确认会话槽已初始化");
            };
            session.probe().await.map_err(|err| {
                proto_error_to_kernel(err, action, Some(phone.as_str()), password_for_errors)
            })
        };
        let mut rotated = match &*slot {
            SessionSlot::Ready { session, .. } => session.jar().revision() != revision,
            SessionSlot::Empty => false,
        };
        let mut persist_error = None;
        if rotated {
            if let Some(profile_id) = persist_profile {
                match self.persist_rotated_session(store, slot, profile_id) {
                    Ok(true) => {}
                    Ok(false) => rotated = false,
                    Err(err) => persist_error = Some(err),
                }
            }
        }
        let state = state?;
        if let Some(err) = persist_error {
            return Err(err);
        }
        Ok(ProbeSlotOutcome { state, rotated })
    }
}

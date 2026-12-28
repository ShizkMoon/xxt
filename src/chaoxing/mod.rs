macro_rules! pairs {
    ($($key:literal => $value:expr),* $(,)?) => {
        vec![$( ($key.to_string(), ($value).to_string()) ),*]
    };
}

macro_rules! form_request {
    ($url:expr, $form:expr, $referer:expr) => {
        Request {
            method: Method::Post,
            url: $url.to_owned(),
            query: Vec::new(),
            form: $form,
            referer: $referer,
            cookies: Vec::new(),
        }
    };
}

pub(crate) fn require_profile(
    store: &crate::kernel::store::Store,
    profile_id: i64,
) -> Result<crate::kernel::store::Profile, crate::kernel::error::KernelError> {
    store.profile(profile_id)?.ok_or_else(|| {
        crate::kernel::error::KernelError::new(
            crate::kernel::error::ErrorCode::NotFound,
            format!("找不到 profile：{profile_id}"),
        )
    })
}

pub mod assets;
pub mod checkin;
pub mod cookies;
pub mod dowork;
pub mod platform;
pub mod study;
pub mod transport;

pub use assets::{FetchedMedia, MediaFetchError};
pub use checkin::LocationSubmission;
pub use cookies::{
    parse_netscape_cookies, CookieFileError, ParsedCookieFile, MAX_COOKIE_FILE_BYTES,
    MAX_COOKIE_LINES,
};
pub use platform::{
    decode_cookies, encode_cookies, mask_phone, ChallengeVerifier, CookieImportInput,
    CookieImportOutcome, LoginInput, Platform, PlatformLogin, ProbeOutcome, ProtoChallengeVerifier,
    VerifyDecision, VerifyRequest, WorkPage, COOKIE_AAD_PREFIX, LOGIN_GATE_PROFILE_ID,
};
pub use study::{knowledge_cards_url, MediaReportRequest};
pub use transport::{
    AuthorizedTransport, GateTransport, HttpAuthorizedTransport, RecordedCall, ReplayReply,
    ReplayTransport, MAX_INLINE_GATE_WAIT_MS,
};

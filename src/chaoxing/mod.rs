//! Chaoxing 平台适配层（v2）：Gate 授权出网、加密会话池、挑战校验。

pub mod assets;
pub mod checkin;
pub mod dowork;
pub mod platform;
pub mod study;
pub mod transport;

pub use assets::{FetchedMedia, MediaFetchError};
pub use platform::{
    decode_cookies, encode_cookies, mask_phone, ChallengeVerifier, LoginInput, Platform,
    PlatformLogin, ProbeOutcome, ProtoChallengeVerifier, VerifyDecision, VerifyRequest, WorkPage,
    COOKIE_AAD_PREFIX, LOGIN_GATE_PROFILE_ID,
};
pub use study::{knowledge_cards_url, MediaReportRequest};
pub use transport::{
    AuthorizedTransport, GateTransport, HttpAuthorizedTransport, RecordedCall, ReplayReply,
    ReplayTransport, MAX_INLINE_GATE_WAIT_MS,
};

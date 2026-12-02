//! Session configuration.

use std::time::Duration;

use r9842_wire::{DEFAULT_MAX_FRAME, Feature};

/// Configuration for one tunnel session.
///
/// [`Default`] advertises no optional features, no auth token and the v3
/// default limits (`docs/wire-v3.md` §9): a 32 MiB frame limit and a 120 s
/// response-head timeout.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Auth token sent in `HELLO`; `None` sends an empty token.
    pub auth_token: Option<Vec<u8>>,
    /// Feature bits this client supports; the effective set is the
    /// intersection with the server's `HELLO_ACK` (see
    /// [`Session::features`](crate::Session::features)).
    pub features: Feature,
    /// Largest frame payload this client accepts.
    /// [`DEFAULT_MAX_FRAME`] when built with [`Default`].
    pub max_frame: u32,
    /// Client identifier, for example `r9842-client/0.1.0`.
    pub client_name: String,
    /// How long to wait for a `RESPONSE_HEAD` (or `RESUME_INFO`) before
    /// reporting [`SessionError::Timeouts`](crate::SessionError::Timeouts).
    pub head_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            features: Feature::NONE,
            max_frame: DEFAULT_MAX_FRAME,
            client_name: format!("r9842-session/{}", env!("CARGO_PKG_VERSION")),
            head_timeout: Duration::from_secs(120),
        }
    }
}

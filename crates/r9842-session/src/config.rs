//! Session configuration.

use std::time::Duration;

use r9842_wire::{DEFAULT_MAX_FRAME, Feature};

/// Configuration for one tunnel session.
///
/// [`Default`] advertises no optional features, no auth token and the v3
/// default limits (`docs/wire-v3.md` §9): a 32 MiB frame limit, a 120 s
/// response-head timeout and a 120 s idle deadline with a 30 s heartbeat.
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
    /// Longest silence tolerated while a response is streaming.
    ///
    /// `docs/wire-v3.md` §9 names 120 s as the idle limit and requires a 30 s
    /// heartbeat. A silent upstream is pinged every
    /// [`SessionConfig::heartbeat_interval`]; if it still produces nothing for
    /// this long, the session reports [`SessionError::Timeouts`] with phase
    /// `idle` and becomes unusable, so a dead connection cannot hang an SSE
    /// response forever (I4).
    pub idle_timeout: Duration,
    /// Interval between heartbeat `PING`s during a quiet response.
    pub heartbeat_interval: Duration,
    /// Longest time one outbound frame may take (`write_all` + `flush`).
    ///
    /// A peer that stops reading (TCP zero window, QUIC flow control, a wedged
    /// proxy) would otherwise park a write forever. That matters most for the
    /// heartbeat `PING`/`PONG` writes, which run inside the response read loop:
    /// an unbounded write there prevents `idle_timeout` from ever firing.
    ///
    /// 30 s matches the heartbeat interval: a frame that cannot be flushed
    /// within one heartbeat period means the connection is already unusable
    /// under the v3 timer model (§9), and a maximal 32 MiB frame still has a
    /// realistic chance to drain on a slow but live link.
    pub write_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            features: Feature::NONE,
            max_frame: DEFAULT_MAX_FRAME,
            client_name: format!("r9842-session/{}", env!("CARGO_PKG_VERSION")),
            head_timeout: Duration::from_secs(120),
            idle_timeout: Duration::from_secs(120),
            heartbeat_interval: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
        }
    }
}

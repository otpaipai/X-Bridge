//! Reconnect backoff policy, epoch-takeover predicate, and typed error
//! classification shared by the Win32 viewer and launcher.
use xb_protocol::control::Denial;

/// Bounded exponential reconnect schedule in milliseconds.
pub const BACKOFF_MS: [u64; 8] = [500, 1000, 2000, 4000, 6000, 8000, 10000, 12000];

/// Return the retry delay for zero-based attempt index, or `None` once exhausted.
pub fn backoff_ms(attempt_index: usize) -> Option<u64> {
    BACKOFF_MS.get(attempt_index).copied()
}

/// Return `true` when another primary viewer has taken over the session while
/// this client was disconnected, so we must yield instead of fighting it.
pub fn should_yield_to_takeover(
    is_primary: bool,
    details_busy: bool,
    details_epoch: u64,
    last_epoch: u64,
) -> bool {
    is_primary && details_busy && details_epoch > last_epoch
}

/// Outcome class for a failed reconnect attempt.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ErrorClass {
    /// The remote desktop session no longer exists.
    SessionEnded,
    /// Permanent auth, role policy, or protocol/version incompatibility error.
    Terminal,
    /// Transient transport/timeout/contention failure eligible for retry.
    Retry,
}

/// Classify a reconnect error using typed `xb_transport` error variants instead
/// of fragile English substring matching.
pub fn classify_error(err: &anyhow::Error) -> ErrorClass {
    if xb_transport::is_incompatible(err) {
        return ErrorClass::Terminal;
    }
    match xb_transport::as_denial(err) {
        Some(Denial::Unavailable) => ErrorClass::SessionEnded,
        Some(Denial::Unauthorized | Denial::Forbidden | Denial::Protocol) => ErrorClass::Terminal,
        Some(
            Denial::Busy
            | Denial::Stale
            | Denial::Capacity
            | Denial::Geometry
            | Denial::RateLimited,
        )
        | None => ErrorClass::Retry,
    }
}

/// Return `true` when the server rejected a request due to a stale session epoch.
pub fn is_stale_epoch(err: &anyhow::Error) -> bool {
    xb_transport::as_denial(err) == Some(Denial::Stale)
}

/// Return `true` when the error represents an incompatible X-Bridge version/protocol.
pub fn is_version_mismatch(err: &anyhow::Error) -> bool {
    xb_transport::is_incompatible(err)
}

/// Return `true` when the error wraps a `tokio::time::error::Elapsed` timeout.
pub fn is_timeout(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<tokio::time::error::Elapsed>()
            .is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_protocol::control::Requirements;
    use xb_transport::ProtocolFailure;

    #[test]
    fn backoff_schedule_is_strictly_increasing_and_bounded() {
        assert_eq!(BACKOFF_MS.len(), 8);
        assert_eq!(backoff_ms(0), Some(500));
        assert_eq!(backoff_ms(7), Some(12000));
        assert_eq!(backoff_ms(8), None);
        for pair in BACKOFF_MS.windows(2) {
            assert!(pair[0] < pair[1], "backoff must increase: {pair:?}");
        }
    }

    #[test]
    fn takeover_yield_predicate_covers_primary_and_shadow() {
        // Primary yields only when busy and epoch strictly advanced.
        assert!(should_yield_to_takeover(true, true, 5, 4));
        assert!(!should_yield_to_takeover(true, true, 4, 4));
        assert!(!should_yield_to_takeover(true, true, 3, 4));
        assert!(!should_yield_to_takeover(true, false, 5, 4));
        // Shadows never yield to another viewer's primary takeover.
        assert!(!should_yield_to_takeover(false, true, 5, 4));
    }

    #[test]
    fn classify_error_uses_typed_protocol_failures_even_when_wrapped() {
        let wrap = |failure: ProtocolFailure| {
            anyhow::Error::new(failure).context("during reconnect attempt")
        };

        assert_eq!(
            classify_error(&wrap(ProtocolFailure::Denied(Denial::Unavailable))),
            ErrorClass::SessionEnded
        );
        for denial in [Denial::Unauthorized, Denial::Forbidden, Denial::Protocol] {
            assert_eq!(
                classify_error(&wrap(ProtocolFailure::Denied(denial))),
                ErrorClass::Terminal
            );
        }
        let incompat = ProtocolFailure::Incompatible {
            local: Requirements::local(),
            peer: Requirements {
                features: 0,
                max_body: 0,
                version: "0.1.0".into(),
            },
        };
        let incompat_err = wrap(incompat);
        assert_eq!(classify_error(&incompat_err), ErrorClass::Terminal);
        assert!(is_version_mismatch(&incompat_err));

        for denial in [
            Denial::Busy,
            Denial::Stale,
            Denial::Capacity,
            Denial::Geometry,
            Denial::RateLimited,
        ] {
            assert_eq!(
                classify_error(&wrap(ProtocolFailure::Denied(denial))),
                ErrorClass::Retry
            );
        }

        // Plain strings with matching English text must NOT trigger typed branches.
        let fake_unavail = anyhow::anyhow!("session unavailable");
        let fake_auth = anyhow::anyhow!("authentication required or invalid credentials");
        let fake_stale = anyhow::anyhow!("session epoch changed");
        let fake_mismatch = anyhow::anyhow!("X-Bridge version mismatch");
        assert_eq!(classify_error(&fake_unavail), ErrorClass::Retry);
        assert_eq!(classify_error(&fake_auth), ErrorClass::Retry);
        assert!(!is_stale_epoch(&fake_stale));
        assert!(!is_version_mismatch(&fake_mismatch));

        let real_stale = wrap(ProtocolFailure::Denied(Denial::Stale));
        assert!(is_stale_epoch(&real_stale));
    }

    #[tokio::test]
    async fn is_timeout_detects_wrapped_elapsed() {
        let err = tokio::time::timeout(
            std::time::Duration::from_millis(1),
            std::future::pending::<()>(),
        )
        .await
        .unwrap_err();
        let wrapped = anyhow::Error::new(err).context("connecting to host");
        assert!(is_timeout(&wrapped));
        assert!(!is_timeout(&anyhow::anyhow!("deadline has elapsed")));
    }
}

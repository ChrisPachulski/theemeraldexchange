//! Time budgets shared by the services on a native player's start path. The
//! transcoder and the gateway both read them, so one cannot be retuned without
//! the other: a gateway cut shorter than the transcoder's own wait turns an
//! asset that is about to arrive into a 504.

use std::time::Duration;

/// Media-core's whole request to the transcoder, through reading the grant.
pub const TRANSCODE_GRANT: Duration = Duration::from_secs(5);

/// Share one deadline across optional probes. Reserve half a second of
/// the two-second first-play target for admission and child startup.
/// The service-to-service deadline also covers queueing and transport.
pub const GRANT_PROBES: Duration = Duration::from_millis(1500);

/// Longest the transcoder holds a native player's request for an asset that is
/// still being produced (a frontier segment, `init.mp4`, the sidecar
/// subtitle) before answering 404.
pub const NATIVE_ASSET_WAIT: Duration = Duration::from_secs(20);

/// The gateway's time-to-first-byte for requests proxied to the transcoder:
/// the asset wait plus headroom for the poll interval and the LAN hop.
/// It used to be the generic 15 s media budget, below the 20 s wait, so the
/// gateway answered 504 for a segment or subtitle the transcoder would still
/// have delivered (found replaying The Polar Express, 2026-11-22).
pub const TRANSCODE_TTFB: Duration = Duration::from_secs(NATIVE_ASSET_WAIT.as_secs() + 5);

/// Longest a room-correction call (a recording's upload and analysis, encoding
/// the test programme, a solve) may take in media-core. The work itself goes on
/// after a cut, and asking again picks up its result.
pub const ROOM_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// The gateway's time-to-first-byte for those calls.
pub const ROOM_TTFB: Duration = Duration::from_secs(ROOM_REQUEST_TIMEOUT.as_secs() + 5);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_outwaits_the_transcoder() {
        assert!(TRANSCODE_TTFB > NATIVE_ASSET_WAIT);
        assert_eq!(TRANSCODE_TTFB, Duration::from_secs(25));
    }
}

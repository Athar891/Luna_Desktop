//! Shared correlation primitives for `[LIVE_V2_DIAG]` diagnostics across the protocol layer
//! (`events`/`session`: which event type went which direction) and the transport layer
//! (`transport`: close frames, IO errors, other transport errors) — one process-wide monotonic
//! sequence counter and a wall-clock timestamp, both stamped on every diagnostic line from either
//! layer so they interleave into a single total order. That lets a reader start from a transport
//! failure line (e.g. `websocket_io_error kind=ConnectionReset`) and walk backward by `seq` to
//! find the last inbound and outbound protocol events that preceded it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

/// The next value in the shared `[LIVE_V2_DIAG]` sequence — monotonically increasing for the
/// life of the process, shared by every protocol- and transport-level diagnostic line so their
/// relative order is always recoverable from logs alone.
pub(crate) fn next_seq() -> u64 {
    NEXT_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Milliseconds since the Unix epoch, for `ts_ms=` diagnostic fields. Wall-clock (not
/// `Instant`) so it's comparable across process runs and against other timestamped logs.
pub(crate) fn now_ts_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_is_strictly_increasing_and_shared_across_calls() {
        let a = next_seq();
        let b = next_seq();
        let c = next_seq();
        assert!(a < b, "{a} should precede {b}");
        assert!(b < c, "{b} should precede {c}");
    }

    #[test]
    fn timestamp_is_a_plausible_unix_millis_value() {
        // Sanity bound only, not a pinned value: proves this reads the real clock rather than
        // returning a fixed constant, without making the test rot as time passes.
        let ts = now_ts_ms();
        assert!(ts > 1_700_000_000_000, "expected a post-2023 timestamp, got {ts}");
    }
}

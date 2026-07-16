//! Process-wide rustls `CryptoProvider` installation — the fix for a real runtime panic
//! (`rustls-0.23.41/src/crypto/mod.rs:249`) observed during a signed Live Share session.
//!
//! # Root cause
//!
//! `tokio-tungstenite`'s `rustls-tls-native-roots` feature (used by
//! `openai_realtime::transport::TungsteniteConnector` for the OpenAI Realtime WebSocket) pulls
//! in `rustls` 0.23 with `default-features = false`, and neither its own feature chain nor
//! `tungstenite`'s enables a crypto-provider backend. Confirmed by dependency-graph inspection:
//! `cargo tree -p ring` and `cargo tree -p aws-lc-rs` both return nothing for this project even
//! though `rustls-webpki` *lists* `ring` as a dependency in `Cargo.lock` — that listing is an
//! inactive optional dependency (`rustls-webpki`'s own `ring` feature, gated behind `dep:ring`,
//! was never turned on). So the resolved graph compiled in **zero** crypto-provider crates.
//! rustls 0.23 requires exactly one process-level `CryptoProvider` to exist before any TLS
//! config is built; with none installed and no unambiguous single provider selected at compile
//! time, the first real handshake attempt panics via `CryptoProvider::get_default()` rather than
//! returning a typed error.
//!
//! # Fix
//!
//! `Cargo.toml` now depends on `rustls` directly with `features = ["ring"]` (Cargo feature
//! unification applies this to `tokio-tungstenite`'s copy of the same rustls version too), and
//! this module installs `rustls::crypto::ring::default_provider()` as the process default
//! **once**, before any Tokio worker exists to race a TLS client construction against it — see
//! `ensure_installed`'s caller in `lib.rs::run()`, the first statement of the real process entry
//! point (`main.rs` → `luna_lib::run()`), strictly before `tauri::Builder` spins up its async
//! runtime.
//!
//! `ring` was chosen over `aws-lc-rs` (rustls's own default) because neither was already present
//! in the graph, so this is a genuinely new dependency either way — `ring` is the smaller,
//! self-contained option (Rust + assembly, no cmake/NASM/native build-toolchain requirement),
//! versus `aws-lc-rs`'s BoringSSL-derived C build, which would add real risk to a signed release
//! pipeline for no behavioral benefit here (Luna does not need FIPS or aws-lc-rs-specific
//! features).
//!
//! # Invariant
//!
//! Exactly one call site (`ensure_installed`, called once from `lib.rs::run()`). No connection
//! attempt, session start, or per-request code path may call `install_default`/
//! `default_provider` again — `RealtimeSession::connect`/`TungsteniteConnector::connect` assume
//! a provider is already installed process-wide.

use std::sync::Once;

static INIT: Once = Once::new();

/// Installs the `ring`-backed rustls `CryptoProvider` as the process default, exactly once.
/// Safe to call more than once (from tests, or defensively) — every call after the first is a
/// no-op; `rustls::crypto::CryptoProvider::install_default` itself would return `Err` on a
/// second real install attempt (it does not panic), and this wrapper avoids even attempting
/// that by construction, via `std::sync::Once`.
pub fn ensure_installed() {
    INIT.call_once(|| {
        // `install_default` returns `Err(Arc<CryptoProvider>)` only if a provider was already
        // installed (e.g. by another crate in the process) — not a failure of *this* call's
        // intent ("a provider is now installed"), so it is intentionally not treated as an
        // error here.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_the_provider_succeeds() {
        ensure_installed();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some(), "a process-wide CryptoProvider must be installed after ensure_installed()");
    }

    #[test]
    fn repeated_calls_are_idempotent_and_never_panic() {
        // Simulates every realistic repeat-call scenario: defensive re-invocation from another
        // module, a test harness calling it more than once, concurrent callers racing at
        // startup. None of these may panic or leave the process without a provider.
        for _ in 0..5 {
            ensure_installed();
        }
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    #[test]
    fn concurrent_callers_never_panic_and_converge_on_one_provider() {
        let handles: Vec<_> = (0..8).map(|_| std::thread::spawn(ensure_installed)).collect();
        for h in handles {
            h.join().expect("ensure_installed must never panic, including under concurrent first-call contention");
        }
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}

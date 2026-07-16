//! On-demand vision analysis boundary: given an exact `screen_state::StableScreenState`,
//! prepares a bounded JPEG and hands it to a provider-independent `VisionProvider`. This module
//! creates the *capability*; nothing here decides *when* to use it — no automatic subscription
//! to `capture::CaptureManager` or `screen_state::ScreenStateDetector` exists anywhere in this
//! module (a future orchestrator, not built here, owns that decision). See the Phase 4 report
//! for the full architecture rationale.
//!
//! Dependency direction (never violated): `capture` ← `screen_state` ← `vision`. Neither
//! `capture` nor `screen_state` knows this module exists.
//!
//! `dead_code`/`unused_imports` are allowed crate-wide, for the same reason `capture` and
//! `screen_state` carry the same allow: no Tauri command or app-state wiring constructs a
//! `VisionPipeline` yet (deliberately — see report §34), so every public item here is exercised
//! only by this module's own `#[cfg(test)]` tests.
#![allow(dead_code, unused_imports)]

mod image;
mod ollama_provider;
mod openai_provider;
mod pipeline;
mod provider;

pub use image::{prepare_image, PreparedVisionImage, VisionImageConfig, VisionImageMimeType};
pub use ollama_provider::{OllamaVisionProvider, OllamaVisionTransport, OllamaVisionTransportError, OllamaVisionTransportRequest, ReqwestOllamaVisionTransport};
pub use openai_provider::{
    OpenAIVisionProvider, OpenAIVisionTransport, OpenAIVisionTransportError, OpenAIVisionTransportRequest, ReqwestOpenAIVisionTransport, DEFAULT_MODEL as OPENAI_DEFAULT_MODEL,
};
pub use pipeline::VisionPipeline;
pub use provider::{VisionAnalysis, VisionObservation, VisionProvider, VisionProviderRequest};

/// Distinguishes the failure classes a future consumer needs to react to differently — a bad
/// configuration is not the same problem as a provider outage, which is not the same problem as
/// a stale result. Only variants with real call sites in this module exist (see the Phase 4
/// report §18 for the two conceptual variants — `InvalidFrame`-vs-provider-network-errors —
/// that were considered and either merged or omitted because nothing in this phase's actual
/// code produces them separately).
#[derive(Debug, thiserror::Error)]
pub enum VisionError {
    #[error("invalid vision configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid vision request: {0}")]
    InvalidRequest(String),
    #[error("invalid frame: {0}")]
    InvalidFrame(String),
    #[error("image preparation failed: {0}")]
    ImagePreparation(String),
    #[error("image encoding failed: {0}")]
    ImageEncoding(String),
    #[error("vision provider error: {0}")]
    Provider(String),
    #[error("invalid provider response: {0}")]
    InvalidProviderResponse(String),
    #[error("vision analysis request {request_id} was superseded by a newer request")]
    Superseded { request_id: u64 },
}

//! Real-time speaker-attributed translation prototype foundation.
//!
//! This crate follows a ports-and-adapters layout:
//! - [`domain`] holds pure, typed value objects and utterance rules.
//! - [`ports`] defines narrow traits for audio, diarization, STT, embeddings,
//!   translation, and the model catalog.
//! - [`pipeline`] composes the verified Sortformer, transcribe.cpp STT, and
//!   voice-detect.cpp embedding adapters with bounded PCM history, resource
//!   admission, exact-family identity resolution, and cancellation.
//! - [`settings`] owns resilient schema-v1 settings and redacted plaintext
//!   secrets under the portable `var/` directory.
//! - [`app`] owns the testable application model: typed intents, immutable
//!   snapshots, and join-by-utterance-ID transcript state.
//! - [`gui`] is a thin `eframe`/`egui` frontend over [`app::AppCore`].

pub mod adapters;
pub mod app;
pub mod checks;
pub mod domain;
pub mod durable;
pub mod gui;
pub mod locale;
pub mod mcp;
pub mod paths;
pub mod pipeline;
pub mod ports;
pub mod settings;
pub mod speaker_identity;

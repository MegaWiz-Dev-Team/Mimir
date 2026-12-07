//! Oum Oum (อุ้มอุ้ม) — Mega Care's nurse agent for the NeckCheck kiosk.
//!
//! The kiosk screens with STOP-BANG on its own; Mimir owns what the
//! kiosk calls over HTTP (see `mimir-skills/oumoum-*`):
//!
//! - **recommend** (screen O6): which sleep-test packages to show, chosen by
//!   fixed rules in [`recommend`]. No LLM ever picks a package.
//! - **ask** (screen O7): questions about OSA answered only from checked
//!   knowledge cards ([`cards`]). The LLM may only *pick* a card
//!   ([`matcher`]); every word the kiosk speaks was written and checked
//!   before. Emergencies and requests for a diagnosis or a drug are caught by
//!   fixed rules first ([`safety`]).
//! - **speech**: since every spoken line is fixed, each can be a ready-made
//!   clip of the 3D Oum Oum saying it, found by a hash of its text
//!   ([`speech`]).
//!
//! This crate is pure logic: no network, no database, no clock. The HTTP
//! routes, the Heimdall call and the package fetch live in ro-ai-bridge.

pub mod ask;
pub mod cards;
pub mod envelope;
pub mod handoff;
pub mod matcher;
pub mod recommend;
pub mod safety;
pub mod screening;
pub mod snapshot;
pub mod speech;

/// Display name; the kiosk shows it.
pub const AGENT_NAME: &str = "Oum Oum";
/// Thai spelling for text-to-speech (the Thai voice misreads "Oum Oum").
pub const AGENT_NAME_TH: &str = "อุ้มอุ้ม";
/// The Thai voice on the kiosk is female, so every sentence ends with ค่ะ.
pub const PARTICLE: &str = "ค่ะ";
/// Tenant that owns Oum Oum and the OSA guideline chunks in Mimir.
pub const TENANT: &str = "megacare";

/// A request the caller got wrong. Becomes `status: "error"` with HTTP 400.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputError(pub String);

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InputError {}

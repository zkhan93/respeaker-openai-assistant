//! Where a sound came from — for shells whose microphone is an array.
//!
//! ```text
//! N-channel PCM16 ─▶ GccPhat (per pair delay) ─▶ solve (plane wave) ─▶ Estimate
//!     + Geometry (the shell's JSON)                                  azimuth, confidence
//! ```
//!
//! **The decision** (docs/DIRECTION-SPEC.md §2–3, protocol/README.md
//! "Spatial audio"): the shell captures every channel and *declares* the
//! array's geometry as data; the core does the arithmetic; consumers react
//! to a `direction` event. Not the shell, because there is no OS library
//! for GCC-PHAT and it would be written once per shell; not a ZMQ consumer,
//! because direction is most useful *at the wake word*, which is a core
//! fact. The mono path never changes — this is an extra observation.
//!
//! - [`geometry`] — parse and check the shell's mic-array file.
//! - [`gcc_phat`] — time difference of arrival per mic pair, band-limited
//!   to speech because the measured board noise is not.
//! - [`doa`] — fit a plane wave to those delays; the streaming
//!   [`doa::DirectionEstimator`] the consumer drives.
//! - [`consumer`] — the thread on the spatial bus: VAD-gated `voice`
//!   bearings, and one `hotword` bearing per wake word.
//!
//! The first three are pure computation: no sockets, no threads, no events.

pub mod consumer;
pub mod doa;
pub mod gcc_phat;
pub mod geometry;

#[cfg(test)]
pub(crate) mod tests {
    /// The file the Pi ships. Tests parse the real thing so the core and
    /// the shell's data cannot drift apart.
    pub(crate) const RESPEAKER: &str =
        include_str!("../../../../packages/voice-assistant/config/mic-arrays/respeaker-4mic.json");
}

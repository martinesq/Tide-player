//! Ogg Vorbis decoding and audio playback for the Rust Spotify engine.

pub mod eq;
pub mod flac;
pub mod growing;
pub mod local;
mod loudness;
mod mix;
pub mod ogg;
pub mod playback;
#[cfg(target_os = "linux")]
mod pulse;
mod spectrum;
pub mod text;
pub use spectrum::Spectrum;

pub use eq::{EqShared, EQ_BANDS, EQ_FREQUENCIES, EQ_MAX_DB};
pub use flac::decode_flac;
pub use growing::GrowingAudio;
pub use local::{decode_file, decode_file_bytes, probe_info, AudioInfo, StreamDecoder};
pub use loudness::Loudness;
pub use mix::{Blend, Curve, CurvePoint, EqBlend, FilterBlend, VolumeBlend};
pub use ogg::{decode_ogg_vorbis, vorbis_info, DecodedAudio};
pub use playback::Player;

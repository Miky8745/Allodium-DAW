//! The audio engine: `cpal` device I/O, a sample-accurate scheduler, and
//! voice mixing. See `docs/stage-03-audio-engine.md` and
//! `docs/stage-04-channel-rack.md` for the design decisions (single-clock
//! scheduling inside the callback, the message-passing hot-swap path that
//! replaced Stage 3's immutable-snapshot simplification once Channel Rack
//! actually needed live edits mid-playback).
//!
//! Split into submodules along the signal path: `snapshot` (UI-thread
//! project -> audio-thread-ready data), `filter`/`voice` (the actual
//! sound generation), `meter` (cross-thread playback state + metering),
//! and `engine` (`AudioEngine` itself: device I/O + the real-time
//! scheduler/mixer).

mod effects;
mod engine;
mod envelope;
mod filter;
mod meter;
mod pitch;
mod sample;
mod snapshot;
mod system_capture;
mod voice;

pub use engine::AudioEngine;
pub use envelope::Envelope;
pub use pitch::{pitch_to_playback_rate, step_duration_secs};
pub use sample::{SampleBuffer, decode_sample};
pub use snapshot::{
    ChannelVoiceData, ClipVoiceData, InstrumentVoiceData, MixerBusVoiceData, PlaybackSnapshot, SongPlacementVoiceData, SongSnapshot,
    build_mixer_buses, build_snapshot, build_song_snapshot,
};
pub(crate) use snapshot::build_instrument_voice_data;

pub(crate) use meter::{FFT_LEN, SPECTRUM_BARS, bin_edge, spectrum_magnitude};

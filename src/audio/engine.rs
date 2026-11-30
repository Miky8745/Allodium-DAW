//! `AudioEngine`: owns the persistent `cpal` output stream, the real-time
//! scheduler/mixer running inside its callback, and the cross-thread
//! handles (`PlaybackState`, `MeterState`, `mpsc::Sender<EngineMessage>`)
//! the UI thread uses to drive it without ever blocking that callback.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::instrument::EffectsSettings;

use super::effects::ChannelFx;
use super::envelope::Envelope;
use super::meter::{MeterState, PlaybackState, spawn_spectrum_worker};
use super::sample::SampleBuffer;
use super::snapshot::{ChannelVoiceData, ClipVoiceData, InstrumentVoiceData, MixerBusVoiceData, PlaybackSnapshot, SongPlacementVoiceData, SongSnapshot};
use super::system_capture::SystemCapture;
use super::voice::{Voice, bus_index, synth_click, trigger_channel_step, trigger_live_note};

/// Sent from the UI thread into the running audio callback. Applied at
/// the top of each buffer (not per-frame — up to one buffer's worth of
/// latency, a few milliseconds, which is imperceptible for a UI edit).
enum EngineMessage {
    /// Replaces the content the scheduler plays from — pushed on every
    /// step/volume/pan/mute/solo/channel-list edit so changes take effect
    /// immediately without interrupting playback position.
    UpdateContent { channels: Vec<ChannelVoiceData>, pattern_length_steps: u32, steps_per_bar: u32 },
    /// A one-shot outside the scheduler, for click-to-audition. Plays
    /// regardless of transport state.
    Preview { sample: Arc<SampleBuffer>, volume: f32, pan: f32 },
    /// A live-held note (QWERTY "typing keyboard to piano" key-down):
    /// starts one or more voices (`trigger_live_note`) that sustain until
    /// the matching `LiveNoteOff` arrives. `instrument` is `Some` when the
    /// channel has Bloom on with a preset/shape to apply (resolved on the
    /// UI thread, same `build_instrument_voice_data` a pattern/song
    /// snapshot already uses); `sample` alone (no `instrument`) is the
    /// pre-Bloom plain-sample path. Also releases any existing voice
    /// already holding `pitch` first — only a defensive retrigger guard
    /// (the UI side already ignores a key that's already down), not a
    /// path this is expected to normally hit.
    LiveNoteOn { pitch: i32, sample: Option<Arc<SampleBuffer>>, instrument: Option<InstrumentVoiceData>, volume: f32, pan: f32 },
    /// Key-up for a note started by `LiveNoteOn` — starts that voice's
    /// release stage rather than cutting it instantly.
    LiveNoteOff { pitch: i32 },
    /// Replaces the Playlist's song-mode schedule. Pushed on every project
    /// edit alongside `UpdateContent` (patterns, placements, channel
    /// content can all affect it), same reasoning as that variant.
    UpdateSongContent { placements: Vec<SongPlacementVoiceData>, clips: Vec<ClipVoiceData>, song_length_steps: u32 },
    /// Replaces the mixer-bus list + Master volume. Applies to both
    /// pattern and song mode identically, so it's pushed independently of
    /// either rather than duplicated into both snapshot kinds.
    UpdateMixer { buses: Vec<MixerBusVoiceData>, master_volume: f32 },
}

/// Owns a *persistent* `cpal` output stream (built once, alive for the
/// engine's whole life) plus the cross-thread playback state the UI
/// thread can read/write without ever taking a lock the audio thread
/// (real-time, must never block) could also be holding. Kept alive even
/// while stopped so click-to-audition previews work regardless of
/// transport state, and so play/stop never pays a device-reopen cost —
/// cheaper than Stage 3's original rebuild-per-play design, which this
/// replaced once Channel Rack needed previews to work while stopped too.
pub struct AudioEngine {
    _stream: cpal::Stream,
    sender: mpsc::Sender<EngineMessage>,
    state: Arc<PlaybackState>,
    meter: Arc<MeterState>,
    /// "System audio" monitor source — see `system_capture.rs`. A
    /// separate `MeterState` from `meter` (which only ever reflects this
    /// engine's own mix), started/stopped by `{start,stop}_
    /// system_capture` in response to the toolbar's monitor-source
    /// toggle, not running by default.
    system_meter: Arc<MeterState>,
    system_capture: Mutex<Option<SystemCapture>>,
    system_error: Mutex<Option<String>>,
}

/// Picks the `(StreamConfig, SampleFormat)` to open the device with, by
/// actually probing: build (and immediately drop) a throwaway output
/// stream for each candidate until one succeeds. We can't rely on
/// `supported_output_configs()` to tell us up front — on some Windows
/// WASAPI drivers, its own internal check of the device's default mix
/// format fails outright ("Could not determine support for default
/// `WAVEFORMATEX`"), even though `build_output_stream` happily accepts
/// a plain config for the very same device. `default_output_config()`
/// itself doesn't do that check, so its config/format are always tried
/// first — on Linux this succeeds immediately and the probe is a
/// single cheap open+drop. If the device's own default format isn't
/// accepted either (observed on some Windows drivers), we also try
/// common sample formats besides F32, since a handful of drivers only
/// accept shared-mode streams in an integer format.
fn select_output_config(device: &cpal::Device) -> Result<(cpal::StreamConfig, cpal::SampleFormat), String> {
    let default_config = device.default_output_config().map_err(|e| e.to_string())?;
    eprintln!(
        "[audio] device {:?}, default config: {:?}ch @ {}Hz, {:?}",
        device.name().unwrap_or_else(|_| "<unknown>".to_string()),
        default_config.channels(),
        default_config.sample_rate().0,
        default_config.sample_format(),
    );
    let default_format = default_config.sample_format();
    let default_stream_config: cpal::StreamConfig = default_config.into();

    let mut configs = vec![default_stream_config.clone()];
    for &channels in &[default_stream_config.channels, 2, 1] {
        for &rate in &[default_stream_config.sample_rate.0, 48_000, 44_100] {
            let candidate = cpal::StreamConfig { channels, sample_rate: cpal::SampleRate(rate), buffer_size: cpal::BufferSize::Default };
            if !configs.contains(&candidate) {
                configs.push(candidate);
            }
        }
    }

    let mut formats = vec![default_format];
    for &fmt in &[cpal::SampleFormat::F32, cpal::SampleFormat::I16, cpal::SampleFormat::U16, cpal::SampleFormat::I32] {
        if !formats.contains(&fmt) {
            formats.push(fmt);
        }
    }

    let mut last_err = String::new();
    for format in &formats {
        for config in &configs {
            match probe_output_stream(device, config, *format) {
                Ok(_) => return Ok((config.clone(), *format)),
                Err(e) => {
                    last_err = format!("{format:?} {}ch@{}Hz: {e}", config.channels, config.sample_rate.0);
                    eprintln!("[audio] probe failed: {last_err}");
                }
            }
        }
    }

    Err(format!("no output stream configuration the device would accept (last attempt: {last_err})"))
}

fn probe_output_stream(device: &cpal::Device, config: &cpal::StreamConfig, format: cpal::SampleFormat) -> Result<cpal::Stream, cpal::BuildStreamError> {
    match format {
        cpal::SampleFormat::F32 => device.build_output_stream(config, |_: &mut [f32], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        cpal::SampleFormat::I16 => device.build_output_stream(config, |_: &mut [i16], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        cpal::SampleFormat::U16 => device.build_output_stream(config, |_: &mut [u16], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        cpal::SampleFormat::I32 => device.build_output_stream(config, |_: &mut [i32], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    }
}

/// Builds the real output stream for whichever `(config, format)`
/// `select_output_config` settled on. `render` fills one callback's
/// worth of interleaved f32 samples; for any format besides F32 those
/// get converted into a same-length scratch-to-output pass so the
/// mixing/scheduling logic in `render` only ever has to deal with f32.
fn build_output_stream_for(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: cpal::SampleFormat,
    mut render: impl FnMut(&mut [f32]) + Send + 'static,
    error_callback: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    fn converting<T: cpal::SizedSample + cpal::FromSample<f32>>(
        device: &cpal::Device,
        config: &cpal::StreamConfig,
        mut render: impl FnMut(&mut [f32]) + Send + 'static,
        error_callback: impl FnMut(cpal::StreamError) + Send + 'static,
    ) -> Result<cpal::Stream, cpal::BuildStreamError> {
        let mut scratch: Vec<f32> = Vec::new();
        device.build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                scratch.resize(data.len(), 0.0);
                render(&mut scratch);
                for (out, &sample) in data.iter_mut().zip(scratch.iter()) {
                    *out = T::from_sample(sample);
                }
            },
            error_callback,
            None,
        )
    }

    match format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| render(data),
            error_callback,
            None,
        ),
        cpal::SampleFormat::I16 => converting::<i16>(device, config, render, error_callback),
        cpal::SampleFormat::U16 => converting::<u16>(device, config, render, error_callback),
        cpal::SampleFormat::I32 => converting::<i32>(device, config, render, error_callback),
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    }
}

impl AudioEngine {
    pub fn new() -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| "no default audio output device".to_string())?;
        let (config, sample_format) = select_output_config(&device)?;
        let out_sample_rate = config.sample_rate.0;
        let out_channels = config.channels as usize;

        let state = Arc::new(PlaybackState {
            playing: AtomicBool::new(false),
            bpm_centibeats: AtomicU32::new(12000),
            samples_played: AtomicU64::new(0),
            sample_rate: AtomicU32::new(out_sample_rate),
            pattern_length_steps: AtomicU32::new(16),
            song_mode: AtomicBool::new(false),
            song_length_steps: AtomicU32::new(16),
            metronome: AtomicBool::new(false),
        });

        let meter = Arc::new(MeterState::new());

        // One quiet regular click and one louder, higher-pitched accent —
        // distinguished by pitch/volume rather than a second recorded
        // sample, since both are synthesized (see `synth_click`).
        let click_sample = synth_click(out_sample_rate, 1500.0);
        let accent_sample = synth_click(out_sample_rate, 2200.0);

        let (sender, receiver) = mpsc::channel::<EngineMessage>();
        let callback_state = state.clone();
        let callback_meter = meter.clone();
        let mut channels: Vec<ChannelVoiceData> = Vec::new();
        let mut pattern_length_steps: i64 = 16;
        let mut steps_per_bar: i64 = 16;
        let mut song_placements: Vec<SongPlacementVoiceData> = Vec::new();
        let mut song_clips: Vec<ClipVoiceData> = Vec::new();
        let mut song_length_steps: i64 = 16;
        let mut voices: Vec<Voice> = Vec::new();
        let mut last_triggered_step: i64 = -1;
        // `instrument::xorshift_rand01`'s running seed — Bloom's
        // `lorand`/`hirand` random-layer draw, one advance per instrument
        // note triggered. Never 0 (xorshift64 stalls at a 0 seed).
        let mut rand_state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut buses: Vec<MixerBusVoiceData> = Vec::new();
        let mut master_volume: f32 = 1.0;
        // Per-bus accumulators for one output sample-frame; index
        // `buses.len()` is reserved for Master. Resized only when `buses`
        // changes (on an `UpdateMixer` message), zeroed every frame —
        // no per-sample allocation.
        let mut bus_l: Vec<f32> = vec![0.0];
        let mut bus_r: Vec<f32> = vec![0.0];
        // One `ChannelFx` per Bloom channel id that's ever had an insert
        // effect enabled — inserted lazily, kept alive for the engine's
        // whole life afterwards (even once every effect on that channel
        // gets switched back off) so a delay/reverb tail already ringing
        // out never gets silently reset by an unrelated settings edit.
        let mut channel_fx: HashMap<u32, ChannelFx> = HashMap::new();
        // This frame's per-channel accumulator for any voice whose
        // channel has effects enabled (`Voice::effects`) — cleared every
        // frame, reused across frames (no per-frame allocation once
        // warmed up). Tiny by construction: only as many entries as
        // distinct fx-enabled channels have a voice ringing *this* frame,
        // so a linear scan to find/insert a channel's entry is cheaper
        // than hashing for the common case of zero or one.
        let mut fx_accum: Vec<(u32, u32, f32, f32, Arc<EffectsSettings>)> = Vec::new();

        let stream = build_output_stream_for(
            &device,
            &config,
            sample_format,
            move |data: &mut [f32]| {
                    for msg in receiver.try_iter() {
                        match msg {
                            EngineMessage::UpdateContent {
                                channels: new_channels,
                                pattern_length_steps: new_len,
                                steps_per_bar: new_bar,
                            } => {
                                channels = new_channels;
                                pattern_length_steps = new_len.max(1) as i64;
                                steps_per_bar = new_bar.max(1) as i64;
                            }
                            EngineMessage::Preview { sample, volume, pan } => {
                                voices.push(Voice::new_plain(sample, 1.0, volume, pan, Envelope::ring(out_sample_rate), out_sample_rate, 0));
                            }
                            EngineMessage::LiveNoteOn { pitch, sample, instrument, volume, pan } => {
                                for v in voices.iter_mut() {
                                    if v.live_pitch == Some(pitch) {
                                        v.envelope.release(v.frames_played);
                                    }
                                }
                                trigger_live_note(pitch, sample, instrument, volume, pan, out_sample_rate, &mut voices, &mut rand_state);
                            }
                            EngineMessage::LiveNoteOff { pitch } => {
                                for v in voices.iter_mut() {
                                    if v.live_pitch == Some(pitch) {
                                        v.envelope.release(v.frames_played);
                                    }
                                }
                            }
                            EngineMessage::UpdateSongContent { placements, clips, song_length_steps: new_len } => {
                                song_placements = placements;
                                song_clips = clips;
                                song_length_steps = new_len.max(1) as i64;
                            }
                            EngineMessage::UpdateMixer { buses: new_buses, master_volume: new_master } => {
                                buses = new_buses;
                                master_volume = new_master;
                                bus_l = vec![0.0; buses.len() + 1];
                                bus_r = vec![0.0; buses.len() + 1];
                            }
                        }
                    }

                    for frame in data.chunks_mut(out_channels) {
                        if callback_state.playing.load(Ordering::Relaxed) {
                            let samples_played = callback_state.samples_played.fetch_add(1, Ordering::Relaxed);
                            let t = samples_played as f64 / out_sample_rate as f64;
                            let bpm = callback_state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
                            let steps_per_sec = bpm / 60.0 * 4.0;
                            let whole_step = (t * steps_per_sec).floor() as i64;
                            let is_new_step = whole_step != last_triggered_step;

                            // One click per quarter note (every 4 sixteenth
                            // steps, the fixed step convention everywhere
                            // else in this engine), accented on beat 1 of
                            // every bar — ticks on the absolute step clock
                            // so it stays steady across a pattern loop or a
                            // song-mode arrangement alike, independent of
                            // the mode-specific triggering below. Read
                            // before either branch below updates
                            // `last_triggered_step`, so it never
                            // double-fires on the same step.
                            if is_new_step && callback_state.metronome.load(Ordering::Relaxed) && whole_step >= 0 {
                                if whole_step % steps_per_bar == 0 {
                                    voices.push(Voice::new_plain(
                                        accent_sample.clone(),
                                        1.0,
                                        0.9,
                                        0.5,
                                        Envelope::ring(out_sample_rate),
                                        out_sample_rate,
                                        0,
                                    ));
                                } else if whole_step % 4 == 0 {
                                    voices.push(Voice::new_plain(
                                        click_sample.clone(),
                                        1.0,
                                        0.7,
                                        0.5,
                                        Envelope::ring(out_sample_rate),
                                        out_sample_rate,
                                        0,
                                    ));
                                }
                            }

                            if callback_state.song_mode.load(Ordering::Relaxed) {
                                // Song mode: play the arrangement once,
                                // stopping cleanly at the end rather than
                                // looping (matches the original's
                                // documented "stop-at-end" behavior).
                                if whole_step >= song_length_steps {
                                    callback_state.playing.store(false, Ordering::Relaxed);
                                } else if whole_step != last_triggered_step {
                                    last_triggered_step = whole_step;
                                    for placement in &song_placements {
                                        let start = placement.start_step as i64;
                                        let end = start + placement.length_steps as i64;
                                        if whole_step < start || whole_step >= end {
                                            continue;
                                        }
                                        let local_step = whole_step - start;
                                        for ch in &placement.channels {
                                            trigger_channel_step(ch, local_step, bpm, out_sample_rate, &mut voices, &mut rand_state);
                                        }
                                    }
                                    // Dragged-into-the-Playlist clips: a
                                    // plain one-shot the instant their
                                    // start step arrives, center-panned
                                    // straight to Master (no channel/
                                    // mixer-track identity of their own),
                                    // ringing out to its own natural
                                    // length rather than being cut at
                                    // `length_beats` — that field only
                                    // controls how much timeline space the
                                    // Playlist block reserves.
                                    for clip in &song_clips {
                                        if clip.start_step as i64 == whole_step {
                                            voices.push(Voice::new_plain(
                                                clip.sample.clone(),
                                                1.0,
                                                1.0,
                                                0.5,
                                                Envelope::ring(out_sample_rate),
                                                out_sample_rate,
                                                0,
                                            ));
                                        }
                                    }
                                }
                            } else if whole_step != last_triggered_step {
                                last_triggered_step = whole_step;
                                let pattern_step = whole_step.rem_euclid(pattern_length_steps);
                                for ch in &channels {
                                    trigger_channel_step(ch, pattern_step, bpm, out_sample_rate, &mut voices, &mut rand_state);
                                }
                            }
                        }

                        // Voices (scheduled or previewed) keep rendering
                        // regardless of transport state, so a preview
                        // click plays out even while stopped.
                        let master_idx = buses.len();
                        for x in bus_l.iter_mut() {
                            *x = 0.0;
                        }
                        for x in bus_r.iter_mut() {
                            *x = 0.0;
                        }
                        fx_accum.clear();
                        voices.retain_mut(|v| {
                            let mut l = 0.0f32;
                            let mut r = 0.0f32;
                            let alive = v.render(&mut l, &mut r);
                            match &v.effects {
                                // Bloom's own insert-effects chain is on
                                // for this voice's channel — route into
                                // this frame's per-channel accumulator
                                // instead of straight to its bus, so the
                                // whole channel's voices get summed
                                // *before* the effects chain runs once on
                                // the result (not once per voice).
                                Some(effects) => match fx_accum.iter_mut().find(|e| e.0 == v.channel_id) {
                                    Some(entry) => {
                                        entry.2 += l;
                                        entry.3 += r;
                                    }
                                    None => fx_accum.push((v.channel_id, v.bus, l, r, effects.clone())),
                                },
                                None => {
                                    let idx = bus_index(&buses, v.bus, master_idx);
                                    bus_l[idx] += l;
                                    bus_r[idx] += r;
                                }
                            }
                            alive
                        });
                        for (channel_id, bus, l, r, effects) in fx_accum.drain(..) {
                            let fx = channel_fx.entry(channel_id).or_insert_with(|| ChannelFx::new(out_sample_rate));
                            let (l, r) = fx.process(l, r, &effects, out_sample_rate);
                            let idx = bus_index(&buses, bus, master_idx);
                            bus_l[idx] += l;
                            bus_r[idx] += r;
                        }

                        // Mix every non-Master bus's own volume/pan/mute
                        // down into Master — a channel routed straight to
                        // Master (`bus == 0`, the default) already landed
                        // in `master_idx` above and skips this entirely,
                        // so only an explicitly-routed channel's sound is
                        // affected by its bus's controls, independent of
                        // the channel's own volume/pan/mute.
                        for (i, bus) in buses.iter().enumerate() {
                            if bus.muted {
                                continue;
                            }
                            let bl = bus_l[i] * bus.volume;
                            let br = bus_r[i] * bus.volume;
                            // A balance control, not the channel-level
                            // equal-power pan above — the source here is
                            // already a stereo sub-mix, not a mono
                            // sample being positioned in the field.
                            let pan = bus.pan.clamp(0.0, 1.0);
                            let left_gain = 1.0 - (pan - 0.5).max(0.0) * 2.0;
                            let right_gain = 1.0 - (0.5 - pan).max(0.0) * 2.0;
                            bus_l[master_idx] += bl * left_gain;
                            bus_r[master_idx] += br * right_gain;
                        }

                        // Soft clip rather than a hard clamp, so a loud
                        // mix compresses gracefully instead of crackling.
                        let mix_l = (bus_l[master_idx] * master_volume).tanh();
                        let mix_r = (bus_r[master_idx] * master_volume).tanh();
                        callback_meter.push_frame(mix_l, mix_r);

                        match frame.len() {
                            1 => frame[0] = (mix_l + mix_r) * 0.5,
                            _ => {
                                for (i, s) in frame.iter_mut().enumerate() {
                                    *s = if i % 2 == 0 { mix_l } else { mix_r };
                                }
                            }
                        }
                    }
            },
            |err| eprintln!("[audio] stream error: {err}"),
        )
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;

        let system_meter = Arc::new(MeterState::new());
        spawn_spectrum_worker(meter.clone());
        spawn_spectrum_worker(system_meter.clone());

        Ok(Self {
            _stream: stream,
            sender,
            state,
            meter,
            system_meter,
            system_capture: Mutex::new(None),
            system_error: Mutex::new(None),
        })
    }

    pub fn is_playing(&self) -> bool {
        self.state.playing.load(Ordering::Relaxed)
    }

    pub fn set_bpm(&self, bpm: f64) {
        self.state.bpm_centibeats.store((bpm * 100.0).round() as u32, Ordering::Relaxed);
    }

    /// (L, R) max `|sample|` since the last call — see
    /// `MeterState::take_frame_peak`. Call once per UI frame; the caller
    /// (`toolbar::ToolbarState`) applies its own attack/release envelope
    /// on top, at render cadence.
    pub fn peak_levels(&self) -> (f32, f32) {
        self.meter.take_frame_peak()
    }

    /// The toolbar oscilloscope's most recent window of the master mix,
    /// oldest sample first — the same raw, non-decimated buffer the
    /// spectrum analyzer reads, so the oscilloscope renders at full
    /// sample-rate resolution.
    pub fn scope_snapshot(&self) -> Vec<f32> {
        self.meter.fft_snapshot()
    }

    /// The toolbar XY oscilloscope's most recent `(l, r)` sample pairs,
    /// oldest first, index-aligned with `scope_snapshot`.
    pub fn xy_snapshot(&self) -> (Vec<f32>, Vec<f32>) {
        self.meter.xy_snapshot()
    }

    /// The toolbar spectrum analyzer's most recent already-binned
    /// magnitudes (`SPECTRUM_BARS` long), produced by a background thread
    /// — see `spawn_spectrum_worker`. Cheap to call every render.
    pub fn spectrum_bins(&self) -> Vec<f32> {
        self.meter.spectrum_bins_snapshot()
    }

    /// Starts "System audio" capture (see `system_capture.rs`) if it
    /// isn't already running. Replaces any previous failure recorded in
    /// `system_capture_error` with the result of this attempt.
    pub fn start_system_capture(&self) {
        let mut capture = self.system_capture.lock().unwrap();
        if capture.is_some() {
            return;
        }
        match SystemCapture::start(self.system_meter.clone()) {
            Ok(c) => {
                *capture = Some(c);
                *self.system_error.lock().unwrap() = None;
            }
            Err(e) => *self.system_error.lock().unwrap() = Some(e),
        }
    }

    /// Stops "System audio" capture (dropping it kills the `pw-record`
    /// child process) and clears any recorded error.
    pub fn stop_system_capture(&self) {
        *self.system_capture.lock().unwrap() = None;
        *self.system_error.lock().unwrap() = None;
    }

    pub fn system_peak_levels(&self) -> (f32, f32) {
        self.system_meter.take_frame_peak()
    }

    pub fn system_scope_snapshot(&self) -> Vec<f32> {
        self.system_meter.fft_snapshot()
    }

    pub fn system_xy_snapshot(&self) -> (Vec<f32>, Vec<f32>) {
        self.system_meter.xy_snapshot()
    }

    pub fn system_spectrum_bins(&self) -> Vec<f32> {
        self.system_meter.spectrum_bins_snapshot()
    }

    /// Why `start_system_capture` last failed, if it did — e.g. PipeWire's
    /// CLI tools aren't on `PATH`. `None` once capture is running (or
    /// before it's ever been attempted).
    pub fn system_capture_error(&self) -> Option<String> {
        self.system_error.lock().unwrap().clone()
    }

    /// Continuous (non-floored) step position within the loop, suitable
    /// for driving a smooth playhead (Channel Rack's step highlight).
    pub fn current_step(&self) -> f64 {
        let sr = self.state.sample_rate.load(Ordering::Relaxed).max(1) as f64;
        let bpm = self.state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
        let samples = self.state.samples_played.load(Ordering::Relaxed) as f64;
        let len = self.state.pattern_length_steps.load(Ordering::Relaxed).max(1) as f64;
        let steps_per_sec = bpm / 60.0 * 4.0;
        (samples / sr * steps_per_sec).rem_euclid(len)
    }

    /// Pushes new content for the scheduler to play from — call on every
    /// edit (step toggle, volume/pan, mute/solo, add/remove channel).
    /// Does not touch transport state, so playback position continues
    /// uninterrupted while content changes under it.
    pub fn set_content(&self, snapshot: PlaybackSnapshot) {
        self.state.pattern_length_steps.store(snapshot.pattern_length_steps.max(1), Ordering::Relaxed);
        let _ = self.sender.send(EngineMessage::UpdateContent {
            channels: snapshot.channels,
            pattern_length_steps: snapshot.pattern_length_steps,
            steps_per_bar: snapshot.steps_per_bar,
        });
    }

    /// Toolbar's metronome toggle. Takes effect on the very next scheduled
    /// step, no restart needed — same live-flag convention as `set_bpm`.
    pub fn set_metronome(&self, enabled: bool) {
        self.state.metronome.store(enabled, Ordering::Relaxed);
    }

    pub fn play(&self, bpm: f64) {
        self.state.bpm_centibeats.store((bpm * 100.0).round() as u32, Ordering::Relaxed);
        self.state.samples_played.store(0, Ordering::Relaxed);
        self.state.playing.store(true, Ordering::Relaxed);
    }

    /// Cheap by design: no device stream is torn down, just an atomic
    /// flip — the stream itself lives for the engine's whole lifetime.
    pub fn stop(&self) {
        self.state.playing.store(false, Ordering::Relaxed);
    }

    /// A one-shot outside the scheduler, for click-to-audition. Plays
    /// regardless of whether the transport is running.
    pub fn preview(&self, sample: Arc<SampleBuffer>, volume: f32, pan: f32) {
        let _ = self.sender.send(EngineMessage::Preview { sample, volume, pan });
    }

    /// QWERTY "typing keyboard to piano" (or future MIDI) key-down:
    /// starts a note at `pitch` that sustains until `note_off` with the
    /// same `pitch` arrives. `instrument` carries a Bloom channel's
    /// resolved preset/settings (`build_instrument_voice_data`, called by
    /// the caller on the UI thread) so a live-held note gets the same
    /// preset regions/envelope/filter shaping a Piano-Roll note already
    /// does — `None` falls back to the plain-sample path.
    pub fn note_on(&self, pitch: i32, sample: Option<Arc<SampleBuffer>>, instrument: Option<InstrumentVoiceData>, volume: f32, pan: f32) {
        let _ = self.sender.send(EngineMessage::LiveNoteOn { pitch, sample, instrument, volume, pan });
    }

    /// Key-up for a note started by `note_on`.
    pub fn note_off(&self, pitch: i32) {
        let _ = self.sender.send(EngineMessage::LiveNoteOff { pitch });
    }

    /// Pushes a fresh song-mode schedule — call on every edit that could
    /// affect it (placements, patterns, or any channel content), same
    /// "always push, let the callback hold the latest" convention as
    /// `set_content`.
    pub fn set_song_content(&self, snapshot: SongSnapshot) {
        self.state.song_length_steps.store(snapshot.song_length_steps.max(1), Ordering::Relaxed);
        let _ = self.sender.send(EngineMessage::UpdateSongContent {
            placements: snapshot.placements,
            clips: snapshot.clips,
            song_length_steps: snapshot.song_length_steps,
        });
    }

    /// Pushes a fresh mixer-bus list + Master volume — call on every edit
    /// that could affect it (a bus's own volume/pan/mute/solo, adding/
    /// removing a bus, or a channel's routing).
    pub fn set_mixer(&self, buses: Vec<MixerBusVoiceData>, master_volume: f32) {
        let _ = self.sender.send(EngineMessage::UpdateMixer { buses, master_volume });
    }

    /// Selects which mode `play()` starts in. Independent of `playing` —
    /// can be toggled whether the transport is running or stopped; if it's
    /// running, the caller is responsible for restarting it (stop + play)
    /// so the switch takes effect immediately rather than on the next
    /// manual play, mirroring the original's "flipping the toggle while
    /// playing restarts in the new mode" behavior.
    pub fn set_song_mode(&self, enabled: bool) {
        self.state.song_mode.store(enabled, Ordering::Relaxed);
    }

    pub fn is_song_mode(&self) -> bool {
        self.state.song_mode.load(Ordering::Relaxed)
    }

    /// Continuous, unwrapped step position since the transport started —
    /// the Song-mode equivalent of `current_step()`'s wrapped pattern
    /// position, for the Playlist's playhead.
    pub fn song_step(&self) -> f64 {
        let sr = self.state.sample_rate.load(Ordering::Relaxed).max(1) as f64;
        let bpm = self.state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
        let samples = self.state.samples_played.load(Ordering::Relaxed) as f64;
        let steps_per_sec = bpm / 60.0 * 4.0;
        samples / sr * steps_per_sec
    }

    /// Jumps the transport clock to `step` — the Playlist ruler's
    /// click-to-seek. Works whether playing or stopped (the scheduler
    /// picks up the new position on its very next frame either way, since
    /// it only ever reads `samples_played` fresh); has no lasting effect
    /// if stopped, though, since `play()` always resets to step 0.
    pub fn seek_to_step(&self, step: f64) {
        let sr = self.state.sample_rate.load(Ordering::Relaxed).max(1) as f64;
        let bpm = self.state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
        let steps_per_sec = bpm / 60.0 * 4.0;
        let samples = (step.max(0.0) / steps_per_sec * sr).round() as u64;
        self.state.samples_played.store(samples, Ordering::Relaxed);
    }
}

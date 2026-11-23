use anyhow::{Result, anyhow};
use cpal::{
    Device, FromSample, Sample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::dsp::cab::ExternalIrCab;
use crate::dsp::effects::db_to_lin;
use crate::dsp::limiter::Limiter;
use crate::dsp::metronome::{Metronome, MetronomeVoice};
use crate::dsp::oversample::Oversampler4;
use crate::dsp::player::{InstallError, PlayerTrack, PlayerVoice, TrackKind};
use crate::dsp::tuner::{Tuner, TunerDetector};
use crate::dsp::{DcBlocker, DspChain, Levels, Params, StereoInsert};
use crate::looper::{Looper, LooperControl};
use crate::practice::Practice;
use crate::recording::{CaptureState, capture_ring};

pub mod calibration;

use calibration::{CAL_RING_CAPACITY, CAL_WINDOW_MS, InputIdentity, TrimState, condition_block};
pub use calibration::{InputCalibration, WindowStat};

/// A swappable plugin insert handed to the audio thread (`Some` to install, `None`
/// to clear). Boxed so the audio thread only ever moves a pointer.
type InsertCommand = Option<Box<dyn StereoInsert>>;

/// A swappable external-IR cab handed to the audio thread (`Some` to install, `None`
/// to clear). Boxed for the same reason as [`InsertCommand`].
type ExtCabCommand = Option<Box<ExternalIrCab>>;

/// A swappable external amp (a hosted plugin) handed to the audio thread (`Some` to
/// install, `None` to clear). Boxed like [`InsertCommand`].
type ExtAmpCommand = Option<Box<dyn StereoInsert>>;

/// How many pending insert swaps / disposals the lock-free rings can hold. Swaps
/// are rare (a user loading/clearing a plugin), so a small buffer is plenty.
const INSERT_QUEUE_CAP: usize = 8;

/// Capacity of the UI → audio track command ring. Generous: gain/mute edits go
/// through here too, at UI frame rate.
const TRACK_QUEUE_CAP: usize = 64;

/// A timeline-track change sent from the control thread to the audio callback.
/// Applied at the top of `on_input`, so a block never sees a half-updated
/// track set.
pub enum TrackCommand {
    Install {
        id: u64,
        generation: u64,
        kind: TrackKind,
        track: PlayerTrack,
        gain: f32,
        muted: bool,
    },
    Remove {
        id: u64,
    },
    SetGain {
        id: u64,
        gain: f32,
    },
    SetMute {
        id: u64,
        muted: bool,
    },
    SetStart {
        id: u64,
        start: usize,
    },
}

/// Audio → control acknowledgement that an install actually landed (or why it
/// did not). Lets the UI reconcile a failed install instead of showing a row
/// that is not playing.
pub struct TrackAck {
    pub id: u64,
    pub generation: u64,
    pub installed: bool,
    /// The install failure, if any. Stored as the plain error so the audio
    /// thread does not format/allocate a message; the UI renders it.
    pub error: Option<InstallError>,
}

/// Largest block (in frames) the audio thread will ever process at once. Scratch
/// buffers are pre-sized to this, and plugin inserts are activated with it as
/// their maximum block size.
pub const MAX_BLOCK: usize = 4096;

/// Inter-stream ring start-up prefill. Gives the output callback a small cushion
/// so it cannot underrun before the first input callback delivers audio.
const RING_PREFILL_MS: f32 = 20.0;

/// Maximum inter-stream queue depth before the output callback drops the oldest
/// samples. Caps clock-drift latency at 100 ms instead of the ring's 400 ms.
const RING_HIGH_WATER_MS: f32 = 100.0;

/// Peak ceiling of the final mix (live guitar + re-amped takes/looper +
/// backing + click) at the output stage. It matches the chain's own −1 dBFS
/// ceiling, so the limiter is a safety: it catches a stacked take or a hot
/// backing, not the ordinary guitar.
const MIX_CEILING: f32 = crate::dsp::limiter::CEILING;

/// Headroom the internal mix runs at before the output limiter. Both the
/// program and monitor buses are scaled by this, so the limiter sees a mix
/// that already has room to breathe and never has to move. Loudness is made
/// up after the converter (interface/headphone volume), not by pushing the
/// limiter. −5 dB puts a full-scale guitar (0.891) plus a −6 dBFS true-peak
/// import (0.5012) at 0.783, with 0.86 dB of clean margin below the limiter's
/// 0.864 knee: zero gain reduction, so a backing track's kick cannot duck the
/// guitar and a pick attack cannot duck the backing.
const MIX_HEADROOM: f32 = 0.562_341_3; // −5 dB

/// Split `frames` interleaved frames into half-open `(start, end)` ranges of at
/// most `max` frames each, in order. An oversized device callback is processed
/// one range at a time so every buffer stays within its preallocated capacity
/// (the callback never resizes or allocates).
fn block_ranges(frames: usize, max: usize) -> impl Iterator<Item = (usize, usize)> {
    let step = max.max(1);
    (0..frames)
        .step_by(step)
        .map(move |start| (start, (start + step).min(frames)))
}
/// Frames per audio callback we request from the OS. 256 ≈ 5.3 ms at 48 kHz:
/// tight enough that playing feels connected (stock DAWs run 64–256), loose
/// enough that a release build never underruns on Apple Silicon. Without an
/// explicit request CoreAudio may hand us 1024+ frames, which feels spongy and
/// makes even a clean DI sound dull and distant. Always test audio on
/// `cargo run --release` — debug builds can underrun at this size.
const LIVE_BUFFER_FRAMES: u32 = 256;

/// ALSA-specific period size. Unlike CoreAudio, cpal's `BufferSize::Fixed` on
/// ALSA sets the transfer *period* (the per-callback chunk), not a total buffer,
/// and cpal's ALSA thread runs without realtime priority — so a 256-frame period
/// (~5.3 ms) is easily missed under load and the capture stream overruns
/// continuously ("A buffer underrun or overrun occurred"). A larger period is
/// far more forgiving and still feels live.
#[cfg(target_os = "linux")]
const ALSA_PERIOD_FRAMES: u32 = 1024;

/// The fixed period to request for this host's streams.
fn requested_frames(host: &cpal::Host) -> u32 {
    #[cfg(target_os = "linux")]
    if host.id() == cpal::HostId::Alsa {
        return ALSA_PERIOD_FRAMES;
    }
    let _ = host;
    LIVE_BUFFER_FRAMES
}

/// Appends one timestamped line to `~/.config/headroom/audio.log`.
///
/// Diagnostics must go here, not stderr: the TUI runs in the terminal's
/// alternate screen, so anything printed while it is active scrolls into a
/// hidden buffer that is discarded on quit and the user never sees it.
/// Logging is best-effort — it must never fail audio startup.
pub fn log_line(msg: &str) {
    let path = dirs::home_dir().map(|h| h.join(".config/headroom/audio.log"));
    if let Some(path) = path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            use std::io::Write as _;
            let _ = writeln!(f, "[{secs}] {msg}");
        }
    }
}

pub struct AudioEngine {
    _input_stream: Stream,
    _output_stream: Stream,
    /// Negotiated sample rate of the running streams (Hz).
    sample_rate: f32,
    /// Sends insert swaps to the audio thread (consumed at the top of its callback).
    insert_tx: Producer<InsertCommand>,
    /// Receives inserts the audio thread displaced, so they are dropped here on a
    /// non-audio thread rather than freed in the realtime callback.
    dropped_rx: Consumer<Box<dyn StereoInsert>>,
    /// Sends external-IR cab swaps to the audio thread.
    ext_cab_tx: Producer<ExtCabCommand>,
    /// Receives external-IR cabs the audio thread displaced, for off-thread disposal.
    ext_dropped_rx: Consumer<Box<ExternalIrCab>>,
    /// Sends external-amp swaps to the audio thread.
    ext_amp_tx: Producer<ExtAmpCommand>,
    /// Receives external amps the audio thread displaced, for off-thread disposal.
    ext_amp_dropped_rx: Consumer<Box<dyn StereoInsert>>,
    /// Take-bus mirror of the plugin insert (a second plugin instance).
    take_insert_tx: Producer<InsertCommand>,
    take_insert_dropped_rx: Consumer<Box<dyn StereoInsert>>,
    /// Take-bus mirror of the external-IR cab.
    take_ext_cab_tx: Producer<ExtCabCommand>,
    take_ext_cab_dropped_rx: Consumer<Box<ExternalIrCab>>,
    /// Take-bus mirror of the external amp.
    take_ext_amp_tx: Producer<ExtAmpCommand>,
    take_ext_amp_dropped_rx: Consumer<Box<dyn StereoInsert>>,
    /// Sends timeline track commands to the audio thread.
    track_tx: Producer<TrackCommand>,
    /// Receives tracks the audio thread displaced, for off-thread disposal.
    track_dropped_rx: Consumer<PlayerTrack>,
    /// Receives install acknowledgements from the audio thread.
    track_ack_rx: Consumer<TrackAck>,
    /// The capture ring's consumer, handed to the writer worker by the UI.
    capture_rx: Option<Consumer<f32>>,
    /// Receives raw calibration windows from the audio thread (control thread).
    cal_stats_rx: Consumer<WindowStat>,
    /// Identity of the running input, for calibration persistence.
    identity: InputIdentity,
    /// Stream-error counters. The device error callbacks only bump these; the UI
    /// logs them from the control thread instead of doing file I/O on a stream
    /// thread.
    input_errors: Arc<AtomicU64>,
    output_errors: Arc<AtomicU64>,
    /// Stops the off-thread tuner analyser when the engine is dropped.
    tuner_stop: Arc<AtomicBool>,
    tuner_thread: Option<JoinHandle<()>>,
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.tuner_stop.store(true, Relaxed);
        if let Some(thread) = self.tuner_thread.take() {
            let _ = thread.join();
        }
    }
}

impl AudioEngine {
    /// The sample rate (Hz) the engine negotiated and is running at.
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// Drain the stream-error counters for logging on the control thread.
    pub fn take_stream_errors(&self) -> (u64, u64) {
        (
            self.input_errors.swap(0, Relaxed),
            self.output_errors.swap(0, Relaxed),
        )
    }

    /// Identity of the input the engine is running with (device, channels,
    /// guitar channel), used to look up and save input calibration.
    pub fn input_identity(&self) -> InputIdentity {
        self.identity.clone()
    }

    /// Drain any captured calibration windows into `out` (control thread only).
    /// The UI calls this each tick while the calibration wizard is measuring.
    pub fn drain_cal_stats(&mut self, out: &mut Vec<WindowStat>) {
        while let Ok(stat) = self.cal_stats_rx.pop() {
            out.push(stat);
        }
    }

    /// Install (`Some`) or clear (`None`) the third-party plugin insert.
    ///
    /// Call this from the UI/control thread, never the audio thread. The actual
    /// swap happens lock-free inside the audio callback; any previously installed
    /// insert is disposed of here, on the caller's thread.
    pub fn set_plugin_insert(&mut self, insert: InsertCommand) -> Result<()> {
        // Dispose of anything the audio thread has handed back since last time.
        while let Ok(old) = self.dropped_rx.pop() {
            drop(old);
        }
        self.insert_tx
            .push(insert)
            .map_err(|_| anyhow!("plugin-insert command queue is full"))
    }

    /// Install (`Some`) or clear (`None`) the external-IR cab.
    ///
    /// Call from the UI/control thread. The swap happens lock-free in the audio
    /// callback; any displaced cab is disposed of here, on the caller's thread, so
    /// its IR/FFT buffers are never freed in the realtime path. Build the
    /// [`ExternalIrCab`] (decode + resample) before calling — that work is offline.
    pub fn set_external_cab(&mut self, cab: ExtCabCommand) -> Result<()> {
        while let Ok(old) = self.ext_dropped_rx.pop() {
            drop(old);
        }
        self.ext_cab_tx
            .push(cab)
            .map_err(|_| anyhow!("external-cab command queue is full"))
    }

    /// Install (`Some`) or clear (`None`) the external amp override (a hosted plugin).
    ///
    /// Call from the UI/control thread. The swap happens lock-free in the audio
    /// callback; any displaced amp is disposed of here, on the caller's thread, so a
    /// plugin is never freed in the realtime path. Build the plugin (via the `host`
    /// module) before calling.
    pub fn set_external_amp(&mut self, amp: ExtAmpCommand) -> Result<()> {
        while let Ok(old) = self.ext_amp_dropped_rx.pop() {
            drop(old);
        }
        self.ext_amp_tx
            .push(amp)
            .map_err(|_| anyhow!("external-amp command queue is full"))
    }

    /// Take-bus counterparts of the three external-rig installers. The UI builds a
    /// **second** plugin/cab instance (never sharing one processor across two
    /// chains) and installs it here so finished raw takes are re-amped through the
    /// same external rig as the live guitar.
    pub fn set_plugin_insert_take(&mut self, insert: InsertCommand) -> Result<()> {
        while let Ok(old) = self.take_insert_dropped_rx.pop() {
            drop(old);
        }
        self.take_insert_tx
            .push(insert)
            .map_err(|_| anyhow!("take plugin-insert command queue is full"))
    }

    pub fn set_external_cab_take(&mut self, cab: ExtCabCommand) -> Result<()> {
        while let Ok(old) = self.take_ext_cab_dropped_rx.pop() {
            drop(old);
        }
        self.take_ext_cab_tx
            .push(cab)
            .map_err(|_| anyhow!("take external-cab command queue is full"))
    }

    pub fn set_external_amp_take(&mut self, amp: ExtAmpCommand) -> Result<()> {
        while let Ok(old) = self.take_ext_amp_dropped_rx.pop() {
            drop(old);
        }
        self.take_ext_amp_tx
            .push(amp)
            .map_err(|_| anyhow!("take external-amp command queue is full"))
    }

    /// Install (or replace) a timeline track.
    ///
    /// Decode and rate-match the file first (see [`crate::practice::decode_track`]) —
    /// that work is offline; this call only hands the finished buffers to the audio
    /// thread lock-free. The displaced track is disposed of here, on the caller's
    /// thread, so its sample buffer is never freed in the realtime callback. An
    /// install acknowledgement is delivered later via [`Self::poll_track_acks`].
    pub fn install_track(
        &mut self,
        id: u64,
        generation: u64,
        kind: TrackKind,
        track: PlayerTrack,
        gain: f32,
        muted: bool,
    ) -> Result<()> {
        while let Ok(old) = self.track_dropped_rx.pop() {
            drop(old);
        }
        self.track_tx
            .push(TrackCommand::Install {
                id,
                generation,
                kind,
                track,
                gain,
                muted,
            })
            .map_err(|_| anyhow!("timeline command queue is full"))
    }

    /// Remove a timeline track.
    pub fn remove_track(&mut self, id: u64) -> Result<()> {
        while let Ok(old) = self.track_dropped_rx.pop() {
            drop(old);
        }
        self.track_tx
            .push(TrackCommand::Remove { id })
            .map_err(|_| anyhow!("timeline command queue is full"))
    }

    /// Set a track's level (monitor volume for imports, pre-rig gain for takes).
    pub fn set_track_gain(&mut self, id: u64, gain: f32) -> Result<()> {
        self.track_tx
            .push(TrackCommand::SetGain { id, gain })
            .map_err(|_| anyhow!("timeline command queue is full"))
    }

    /// Mute/unmute a track.
    pub fn set_track_mute(&mut self, id: u64, muted: bool) -> Result<()> {
        self.track_tx
            .push(TrackCommand::SetMute { id, muted })
            .map_err(|_| anyhow!("timeline command queue is full"))
    }

    /// Move a track's timeline start, in output frames.
    pub fn set_track_start(&mut self, id: u64, start: usize) -> Result<()> {
        self.track_tx
            .push(TrackCommand::SetStart { id, start })
            .map_err(|_| anyhow!("timeline command queue is full"))
    }

    /// Drain any pending install acknowledgements. Allocates a small `Vec` on the
    /// control thread, never the audio thread.
    pub fn poll_track_acks(&mut self) -> Vec<TrackAck> {
        let mut out = Vec::new();
        while let Ok(ack) = self.track_ack_rx.pop() {
            out.push(ack);
        }
        out
    }

    /// Take the capture ring's consumer so the UI can spawn the writer worker.
    /// Only available once.
    pub fn take_capture_consumer(&mut self) -> Option<Consumer<f32>> {
        self.capture_rx.take()
    }
}

pub struct InputInfo {
    pub name: String,
    pub channels: usize,
}

pub struct DeviceInfo {
    pub inputs: Vec<InputInfo>,
    pub outputs: Vec<String>,
}

/// True for the ALSA `null` sink/source, which cpal lists as
/// "Discard all samples (playback) or generate zero samples (capture)".
fn is_null_device(name: &str) -> bool {
    name.contains("Discard all samples") || name.eq_ignore_ascii_case("null")
}

/// Enumerates input devices, dropping the `null` pseudo-device and collapsing
/// entries that share a `(name, channels)` pair. The raw ALSA surface exposes
/// every PCM (`sysdefault`, `front`, `surround*`, …) under the same human name;
/// showing them all is noise, and after filtering the indices stay stable
/// between this list and [`start`].
fn collect_inputs(host: &cpal::Host) -> Result<Vec<(Device, InputInfo)>> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (i, d) in host.input_devices()?.enumerate() {
        let name = d
            .description()
            .map(|desc| desc.name().to_owned())
            .unwrap_or_else(|_| format!("device-{i}"));
        if is_null_device(&name) {
            continue;
        }
        let channels = d
            .default_input_config()
            .map(|c| c.channels() as usize)
            .unwrap_or(1);
        if seen.insert((name.clone(), channels)) {
            out.push((d, InputInfo { name, channels }));
        }
    }
    Ok(out)
}

/// Output counterpart to [`collect_inputs`]: drops `null` and de-duplicates by
/// device name.
fn collect_outputs(host: &cpal::Host) -> Result<Vec<(Device, String)>> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (i, d) in host.output_devices()?.enumerate() {
        let name = d
            .description()
            .map(|desc| desc.name().to_owned())
            .unwrap_or_else(|_| format!("device-{i}"));
        if is_null_device(&name) {
            continue;
        }
        if seen.insert(name.clone()) {
            out.push((d, name));
        }
    }
    Ok(out)
}

pub fn list_devices() -> Result<DeviceInfo> {
    let host = cpal::default_host();
    let inputs = collect_inputs(&host)?
        .into_iter()
        .map(|(_, info)| info)
        .collect();
    let outputs = collect_outputs(&host)?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    Ok(DeviceInfo { inputs, outputs })
}

/// Where the last good device selection is remembered.
fn selection_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|h| h.join(".config/headroom/audio.conf"))
}

/// Persist the chosen devices by *name* rather than index, so the selection
/// survives a USB interface re-enumerating at a different position. Best-effort:
/// a failed write must never block startup.
pub fn save_selection(devices: &DeviceInfo, input_idx: usize, guitar_ch: usize, output_idx: usize) {
    let Some(path) = selection_path() else { return };
    let Some(input) = devices.inputs.get(input_idx) else {
        return;
    };
    let Some(output) = devices.outputs.get(output_idx) else {
        return;
    };
    let body = format!(
        "# headroom device selection — delete this file (or launch with \
         HEADROOM_DEVICE_PROMPT=1) to be prompted again\n\
         input_name = {}\n\
         input_channels = {}\n\
         guitar_channel = {}\n\
         output_name = {}\n",
        input.name, input.channels, guitar_ch, output,
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, body);
}

/// Resolve a saved selection against the current device list. Returns `None`
/// when nothing is saved, the file is malformed, the devices are gone, or the
/// saved channel no longer exists — the caller then shows the interactive
/// picker instead.
pub fn load_selection(devices: &DeviceInfo) -> Option<(usize, usize, usize)> {
    let text = std::fs::read_to_string(selection_path()?).ok()?;

    let mut input_name: Option<String> = None;
    let mut input_channels: Option<usize> = None;
    let mut guitar_channel: Option<usize> = None;
    let mut output_name: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "input_name" => input_name = Some(value.to_owned()),
            "input_channels" => input_channels = value.parse::<usize>().ok(),
            "guitar_channel" => guitar_channel = value.parse::<usize>().ok(),
            "output_name" => output_name = Some(value.to_owned()),
            _ => {}
        }
    }

    let input_idx = devices.inputs.iter().position(|d| {
        Some(d.name.as_str()) == input_name.as_deref() && Some(d.channels) == input_channels
    })?;
    let output_idx = devices
        .outputs
        .iter()
        .position(|n| Some(n.as_str()) == output_name.as_deref())?;
    let guitar_channel = guitar_channel?;
    if guitar_channel >= devices.inputs[input_idx].channels {
        return None;
    }
    Some((input_idx, guitar_channel, output_idx))
}

#[allow(clippy::too_many_arguments)]
pub fn start(
    input_idx: usize,
    guitar_ch: usize,
    output_idx: usize,
    params: Arc<Params>,
    levels: Arc<Levels>,
    capture: Arc<CaptureState>,
    tuner: Arc<Tuner>,
    metronome: Arc<Metronome>,
    practice: Arc<Practice>,
    calibration: Arc<InputCalibration>,
    looper: Arc<LooperControl>,
) -> Result<AudioEngine> {
    let host = cpal::default_host();

    let input_device = collect_inputs(&host)?
        .into_iter()
        .nth(input_idx)
        .map(|(d, _)| d)
        .ok_or_else(|| anyhow!("Input device index {input_idx} not found"))?;

    let output_device = collect_outputs(&host)?
        .into_iter()
        .nth(output_idx)
        .map(|(d, _)| d)
        .ok_or_else(|| anyhow!("Output device index {output_idx} not found"))?;

    let (input_cfg, output_cfg, sr, in_fmt, out_fmt) =
        negotiate_configs(&input_device, &output_device)?;

    let in_channels = input_cfg.channels as usize;
    let out_channels = output_cfg.channels as usize;

    let input_name = input_device
        .description()
        .map(|desc| desc.name().to_owned())
        .unwrap_or_else(|_| format!("input-{input_idx}"));
    let output_name = output_device
        .description()
        .map(|desc| desc.name().to_owned())
        .unwrap_or_else(|_| format!("output-{output_idx}"));
    let shown_ch = guitar_ch + 1;
    let shown_sr = sr as u32;
    let frames = requested_frames(&host);
    // Calibration identity: the device name plus the channels actually opened.
    let identity = InputIdentity {
        device: input_name.clone(),
        channels: in_channels as u16,
        channel: guitar_ch as u16,
    };
    let msg = format!(
        "Audio: in '{input_name}' ch {shown_ch}/{in_channels} ({in_fmt}) -> out '{output_name}' ch {out_channels} ({out_fmt}), {shown_sr} Hz, requesting buffer {frames} frames",
    );
    // Log file only: `start` runs while the TUI owns the terminal's alternate
    // screen, so anything written to stderr would be painted over the UI and
    // persist (ratatui only redraws cells it believes changed).
    log_line(&msg);

    // Ask both directions for a small callback first; a device that rejects the
    // fixed size (common with PipeWire's ALSA plugin) gets a second chance with
    // the backend default rather than failing startup outright.
    let fixed = cpal::BufferSize::Fixed(frames);
    match build_engine(
        &input_device,
        with_buffer(&input_cfg, fixed),
        in_channels,
        guitar_ch,
        in_fmt,
        &output_device,
        with_buffer(&output_cfg, fixed),
        out_channels,
        out_fmt,
        sr,
        Arc::clone(&params),
        Arc::clone(&levels),
        Arc::clone(&capture),
        Arc::clone(&tuner),
        Arc::clone(&metronome),
        Arc::clone(&practice),
        Arc::clone(&calibration),
        Arc::clone(&looper),
        identity.clone(),
    ) {
        Ok(engine) => Ok(engine),
        Err(err) => {
            let msg = format!(
                "Audio: stream build with a {frames}-frame request failed ({err}); retrying with backend default buffer",
            );
            log_line(&msg);
            build_engine(
                &input_device,
                with_buffer(&input_cfg, cpal::BufferSize::Default),
                in_channels,
                guitar_ch,
                in_fmt,
                &output_device,
                with_buffer(&output_cfg, cpal::BufferSize::Default),
                out_channels,
                out_fmt,
                sr,
                params,
                levels,
                capture,
                tuner,
                metronome,
                practice,
                calibration,
                looper,
                identity,
            )
        }
    }
}

fn negotiate_configs(
    input: &Device,
    output: &Device,
) -> Result<(
    StreamConfig,
    StreamConfig,
    f32,
    cpal::SampleFormat,
    cpal::SampleFormat,
)> {
    let in_sup = input.default_input_config()?;
    let in_sr = in_sup.sample_rate();
    let in_fmt = in_sup.sample_format();

    // Prefer the output's *default* config when it runs at the input's rate: it is
    // the format the device (or its host) actually wants — e.g. f32 through
    // PipeWire, or native i32 on a raw ALSA `hw` PCM. Falling through to the
    // supported-range list and picking by channel count alone can otherwise land
    // on an exotic format like f64, forcing an expensive plug-layer conversion.
    let out_default = output.default_output_config().ok();
    let preferred_channels = out_default.as_ref().map(|c| c.channels());
    let out_sup = match out_default {
        Some(d) if d.sample_rate() == in_sr => d,
        _ => {
            // ALSA advertises a config range per channel count and the first match
            // is often mono, which would silently collapse the rig's stereo image.
            // Prefer the default channel count at the input's rate, then a
            // widely-supported sample format, then the widest config.
            let chosen = output
                .supported_output_configs()?
                .filter(|r| r.min_sample_rate() <= in_sr && r.max_sample_rate() >= in_sr)
                .max_by_key(|r| {
                    (
                        Some(r.channels()) == preferred_channels,
                        format_rank(r.sample_format()),
                        r.channels(),
                    )
                });
            match chosen {
                Some(range) => range.with_sample_rate(in_sr),
                None => {
                    let default = output.default_output_config().map_err(|e| {
                        anyhow!(
                            "output has no supported config for {in_sr} Hz and its default config is unavailable: {e}"
                        )
                    })?;
                    let fallback_sr = default.sample_rate();
                    // Running the input and output streams at different rates
                    // shifts pitch and never drains at the same speed, so refuse
                    // rather than silently playing wrong audio.
                    return Err(anyhow!(
                        "output does not support {in_sr} Hz (its default is {fallback_sr} Hz); \
                         set the interface and output to a shared rate or pick another output device"
                    ));
                }
            }
        }
    };
    let out_fmt = out_sup.sample_format();

    // Buffer size is chosen by the caller: `start` first requests the small
    // [`LIVE_BUFFER_FRAMES`] size and falls back to the backend default if the
    // device rejects it.
    let in_cfg: StreamConfig = in_sup.into();
    let out_cfg: StreamConfig = out_sup.into();

    Ok((in_cfg, out_cfg, in_sr as f32, in_fmt, out_fmt))
}

/// Rank sample formats by how cheaply and universally they convert: prefer native
/// integer and f32 formats over f64 (which forces an ALSA plug-layer conversion).
fn format_rank(f: cpal::SampleFormat) -> u8 {
    match f {
        cpal::SampleFormat::F32 => 5,
        cpal::SampleFormat::I32 => 4,
        cpal::SampleFormat::I16 => 3,
        cpal::SampleFormat::U16 => 2,
        cpal::SampleFormat::I24 => 1,
        cpal::SampleFormat::U24 => 1,
        _ => 0,
    }
}

/// Returns a copy of `cfg` with its requested buffer size replaced.
fn with_buffer(cfg: &StreamConfig, buffer_size: cpal::BufferSize) -> StreamConfig {
    StreamConfig {
        buffer_size,
        ..*cfg
    }
}

/// Split one frame's monitor sources between the take and monitor buses.
///
/// The live bus is the processed guitar and is left untouched. The looper
/// records the post-trim dry DI, so its playback is *take* audio: it belongs on
/// the take bus, where `take_chain` re-amps it with the current rig. The click
/// and the import bus are finished signals and go to the monitor bus, which is
/// summed with the program and protected by the final mix limiter.
#[inline]
fn monitor_frame(
    import_l: f32,
    import_r: f32,
    click: f32,
    take: f32,
    loop_sample: f32,
) -> (f32, f32, f32) {
    (take + loop_sample, import_l + click, import_r + click)
}

/// Peak-follow one frame of the final output for the `OUT` meter.
///
/// Tracks the louder channel, not the mono sum: out-of-phase stereo cancels in a
/// sum, so a mono meter reads silence on a signal the converter is driving.
#[inline]
fn follow_stereo(env: f32, l: f32, r: f32, attack: f32, release: f32) -> f32 {
    let a = l.abs().max(r.abs());
    env + if a > env { attack } else { release } * (a - env)
}

/// Final output stage: sum the **program** bus (live rig + re-amped
/// takes/looper) and the **monitor** bus (backing import + click), then run the
/// whole mix through one stereo-linked lookahead limiter.
///
/// Both buses get the same [`MIX_HEADROOM`] trim before the sum. That is the
/// headroom the old monitor duck was trying to buy: at −5 dB a full-scale
/// guitar plus a −6 dBFS true-peak backing lands at 0.783, 0.86 dB under the
/// limiter knee, so the limiter applies zero gain reduction and neither bus
/// modulates the other. The backing is never pulled down under the guitar
/// because one gain is applied to both buses. The limiter is the only thing
/// that touches the mix after the sum, and it applies one gain to both buses,
/// so the guitar/backing balance is preserved.
///
/// The trim costs 5 dB of output level; raise the interface/headphone volume to
/// make it up. It is deliberately *before* the limiter: turning the mix up only
/// spends the headroom the trim bought.
#[inline]
fn output_stage(
    live_l: f32,
    live_r: f32,
    take_l: f32,
    take_r: f32,
    monitor_l: f32,
    monitor_r: f32,
    limiter: &mut Limiter,
) -> (f32, f32) {
    let program_l = (live_l + take_l) * MIX_HEADROOM;
    let program_r = (live_r + take_r) * MIX_HEADROOM;
    let monitor_l = monitor_l * MIX_HEADROOM;
    let monitor_r = monitor_r * MIX_HEADROOM;
    limiter.process(program_l + monitor_l, program_r + monitor_r)
}

/// Total gain reduction to report to the UI, in dB.
///
/// The guitar can be turned down by its own chain master limiter, by the
/// re-amped take bus limiter, and finally by the mix limiter. The program
/// limiters are in series per bus (whichever bit harder is what that bus
/// gets — the two buses are summed, so the smaller of the two is pessimistic
/// but never under-reports the guitar), and the mix limiter then applies its
/// own gain on top of the sum. A solo guitar at the chain ceiling usually
/// shows `mix_gr == 0.0` while the chain limiter is working, so reading only
/// the mix limiter reported a false `0.0 dB`.
#[inline]
fn combined_gr_db(chain_gr: f32, take_gr: f32, mix_gr: f32) -> f32 {
    chain_gr.min(take_gr) + mix_gr
}

/// Read every limiter's gain reduction, combine it, publish it to the UI, and
/// return it.
///
/// It takes the limiters rather than pre-read numbers so a caller cannot
/// silently drop a tap: the chain limiter and the take-bus limiter are in series
/// per bus and the mix limiter sits after the sum. Reading only the mix limiter
/// was the original bug (a solo guitar showed `0.0 dB` while the chain limiter
/// was working). Each `take_gr_db` resets its latch, so this is once per
/// callback.
#[inline]
fn publish_gr_db(
    levels: &crate::dsp::Levels,
    chain: &mut crate::dsp::DspChain,
    take: Option<&mut crate::dsp::DspChain>,
    mix: &mut Limiter,
) -> f32 {
    let chain_gr = chain.take_gr_db();
    let take_gr = take.map_or(0.0, |t| t.take_gr_db());
    let mix_gr = mix.take_gr_db();
    let total = combined_gr_db(chain_gr, take_gr, mix_gr);
    levels.gr_db.store(total, Relaxed);
    total
}

/// True-peak hold for the OUT meter: 4× upsample-only measurement over the
/// final summed output (before the converter clamp), block max into a
/// slow-decay hold. The old code held the *sample* peak here, which is
/// structurally blind to inter-sample overs (a hot transient can clip the
/// converter while every sample reads safe).
/// A helper struct (rather than inline oversamplers on the audio state) so
/// the hold is unit-testable without standing up an audio engine.
struct TruePeak {
    os_l: Oversampler4,
    os_r: Oversampler4,
    hold: f32,
    decay: f32,
}

impl TruePeak {
    fn new(sr: f32) -> Self {
        Self {
            os_l: Oversampler4::new(sr),
            os_r: Oversampler4::new(sr),
            hold: 0.0,
            // ~1.5 s hold: instant attack, so a single transient is still
            // visible long after it has gone — what makes a peak meter hold.
            decay: (-1.0 / (1.5 * sr)).exp(),
        }
    }

    /// Fold one stereo sample into the hold: max over the 4× phases of both
    /// channels, kept against the decaying hold.
    #[inline]
    fn push(&mut self, l: f32, r: f32) {
        let mut peak = 0.0f32;
        for &u in self
            .os_l
            .upsample(l)
            .iter()
            .chain(self.os_r.upsample(r).iter())
        {
            peak = peak.max(u.abs());
        }
        self.hold = peak.max(self.hold * self.decay);
    }

    fn peak(&self) -> f32 {
        self.hold
    }
}

/// All state owned by the audio *input* callback.
///
/// Bundling it in one struct lets the same block-processing code be compiled for
/// whichever sample format the device requires — some interfaces (e.g. a Focusrite
/// Scarlett Solo) expose `S32_LE` capture rather than `f32`, so hard-coding an f32
/// stream fails to open at all. `on_input` converts the device's samples into the
/// engine's `f32` domain on the way in.
struct InputState {
    /// The live guitar rig.
    chain: DspChain,
    /// A second rig instance for the summed raw-take bus. It shares the same
    /// [`Params`] (so knob changes apply to both), but owns independent DSP
    /// state, so its reverb/delay/sag cannot leak into the live signal.
    take_chain: DspChain,
    /// Dry samples handed to the off-thread tuner analyser.
    tuner_tx: Producer<f32>,
    metro_voice: MetronomeVoice,
    player: PlayerVoice,
    attack: f32,
    release: f32,
    in_env: f32,
    out_env: f32,
    /// True peak of the final output, held with a slow decay (see `Levels`).
    out_peak: TruePeak,
    /// Fades to 0 when the output ceiling stops engaging.
    limit_indicator: f32,
    /// Per-callback decay for `limit_indicator` (~0.4 s to fade out).
    limit_decay: f32,
    in_channels: usize,
    out_channels: usize,
    guitar_ch: usize,
    in_buf: Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    /// Mono sum of unmuted raw takes for this block (input to `take_chain`).
    take_in: Vec<f32>,
    /// Take-bus rig output for this block.
    take_l: Vec<f32>,
    take_r: Vec<f32>,
    /// Remaining frames of effect tail after the last take/loop input. Until it
    /// reaches zero the take rig still runs; then it is skipped and its state is
    /// cleared so an idle session does not pay for a second full rig.
    take_tail_frames: usize,
    take_bus_idle: bool,
    /// Monitor bus (backing import + metronome click) for this block, kept
    /// separate from the program so a backing cannot drive the guitar's gain.
    monitor_l: Vec<f32>,
    monitor_r: Vec<f32>,
    /// DC blockers for the tuner bypass, which writes straight to the output
    /// without passing through the chain's master bus.
    tuner_dc_l: DcBlocker,
    tuner_dc_r: DcBlocker,
    /// Final lookahead limiter on the whole mix (program + monitor). At −1 dBFS
    /// it is transparent for a normal guitar + backing and only catches a
    /// stacked take or a hot backing.
    mix_limiter: Limiter,
    insert_rx: Consumer<InsertCommand>,
    dropped_tx: Producer<Box<dyn StereoInsert>>,
    ext_cab_rx: Consumer<ExtCabCommand>,
    ext_dropped_tx: Producer<Box<ExternalIrCab>>,
    ext_amp_rx: Consumer<ExtAmpCommand>,
    ext_amp_dropped_tx: Producer<Box<dyn StereoInsert>>,
    take_insert_rx: Consumer<InsertCommand>,
    take_insert_dropped_tx: Producer<Box<dyn StereoInsert>>,
    take_ext_cab_rx: Consumer<ExtCabCommand>,
    take_ext_cab_dropped_tx: Producer<Box<ExternalIrCab>>,
    take_ext_amp_rx: Consumer<ExtAmpCommand>,
    take_ext_amp_dropped_tx: Producer<Box<dyn StereoInsert>>,
    track_rx: Consumer<TrackCommand>,
    track_dropped_tx: Producer<PlayerTrack>,
    track_ack_tx: Producer<TrackAck>,
    capture_tx: Producer<f32>,
    /// Audio-local latch: set once the first dry sample of the active take has
    /// been pushed, so `start_frame` is captured exactly once.
    capture_started: bool,
    /// Last seen [`CaptureState::generation`], so a re-arm is detected even if
    /// the callback never observed an intermediate disarmed block.
    capture_generation: u64,
    producer: Producer<f32>,
    levels: Arc<Levels>,
    capture: Arc<CaptureState>,
    tuner: Arc<Tuner>,
    metronome: Arc<Metronome>,
    practice: Arc<Practice>,
    /// The looper voice and the shared transport it drains each block.
    looper: Looper,
    looper_ctl: Arc<LooperControl>,
    /// Shared input-calibration state (trim dB + measuring/clip flags).
    cal: Arc<InputCalibration>,
    /// Pushes raw measurement windows to the control thread while calibrating.
    cal_tx: Producer<WindowStat>,
    /// Trim smoother state for the guitar input.
    trim: TrimState,
    /// Window currently being accumulated (raw, pre-trim).
    win: WindowStat,
    /// Frames per calibration window at the engine rate.
    win_len: u32,
}

/// Drain a command ring while its disposal ring still has room.
///
/// A full disposal ring leaves the command queued for the next callback instead
/// of dropping the displaced value in the realtime path — which for a practice
/// track is a large `Vec<f32>` and for an `AuInsert` runs a blocking teardown.
/// The control thread drains each disposal ring on its next `set_*`/`install_*`
/// call, so a deferred command is picked up on the following block.
fn drain_with_disposal<C, P>(
    cmds: &mut Consumer<C>,
    disposal: &mut Producer<P>,
    mut apply: impl FnMut(C) -> Option<P>,
) {
    while !disposal.is_full() {
        let Ok(cmd) = cmds.pop() else {
            break;
        };
        if let Some(old) = apply(cmd) {
            // `is_full()` was false and this is the only producer, so the push
            // cannot fail: the value now belongs to the control thread.
            let _ = disposal.push(old);
        }
    }
}

impl InputState {
    /// Deinterleave, process and fan the input block back out to the ring buffer
    /// the output callback drains. Samples arrive as the device's `T` and are
    /// converted to `f32` on the way in.
    fn on_input<T>(&mut self, data: &[T])
    where
        T: Sample,
        f32: FromSample<T>,
    {
        // Apply pending swaps only while the matching disposal ring has room.
        // A full ring defers the command to the next block instead of freeing a
        // large buffer or running a blocking plugin teardown in the callback.
        let chain = &mut self.chain;
        drain_with_disposal(&mut self.insert_rx, &mut self.dropped_tx, |cmd| {
            chain.replace_insert(cmd)
        });
        drain_with_disposal(&mut self.ext_cab_rx, &mut self.ext_dropped_tx, |cmd| {
            chain.replace_external_cab(cmd)
        });
        drain_with_disposal(&mut self.ext_amp_rx, &mut self.ext_amp_dropped_tx, |cmd| {
            chain.replace_ext_amp(cmd)
        });
        // The take bus mirrors the same external rig with its own instances.
        let take_chain = &mut self.take_chain;
        drain_with_disposal(
            &mut self.take_insert_rx,
            &mut self.take_insert_dropped_tx,
            |cmd| take_chain.replace_insert(cmd),
        );
        drain_with_disposal(
            &mut self.take_ext_cab_rx,
            &mut self.take_ext_cab_dropped_tx,
            |cmd| take_chain.replace_external_cab(cmd),
        );
        drain_with_disposal(
            &mut self.take_ext_amp_rx,
            &mut self.take_ext_amp_dropped_tx,
            |cmd| take_chain.replace_ext_amp(cmd),
        );
        // Timeline track commands: apply every pending add/remove/gain/mute at
        // once so this block sees a coherent track set. Displaced buffers go
        // back to the control thread; a full return queue defers the swap.
        let player = &mut self.player;
        let ack_tx = &mut self.track_ack_tx;
        drain_with_disposal(
            &mut self.track_rx,
            &mut self.track_dropped_tx,
            |cmd| match cmd {
                TrackCommand::Install {
                    id,
                    generation,
                    kind,
                    track,
                    gain,
                    muted,
                } => match player.install(id, kind, track, gain, muted) {
                    Ok(displaced) => {
                        let _ = ack_tx.push(TrackAck {
                            id,
                            generation,
                            installed: true,
                            error: None,
                        });
                        displaced
                    }
                    Err(e) => {
                        let _ = ack_tx.push(TrackAck {
                            id,
                            generation,
                            installed: false,
                            error: Some(e),
                        });
                        None
                    }
                },
                TrackCommand::Remove { id } => player.remove(id).map(|slot| slot.track),
                TrackCommand::SetGain { id, gain } => {
                    player.set_gain(id, gain);
                    None
                }
                TrackCommand::SetMute { id, muted } => {
                    player.set_muted(id, muted);
                    None
                }
                TrackCommand::SetStart { id, start } => {
                    player.set_start(id, start);
                    None
                }
            },
        );

        // Process in chunks of at most MAX_BLOCK frames. A device callback can ask
        // for more than our preallocated block (large ALSA periods); splitting
        // keeps every buffer within its preallocated capacity so the callback
        // never allocates. Per-chunk transport/metronome/route snapshots are
        // intentional — each chunk is a self-contained block.
        debug_assert!(self.in_channels > 0);
        let frames = data.len() / self.in_channels;
        for (start, end) in block_ranges(frames, MAX_BLOCK) {
            let chunk = &data[start * self.in_channels..end * self.in_channels];
            self.on_input_chunk(chunk);
        }

        // Publish the timeline cursor and meters once per callback (a chunk's
        // worth of playback shows as one position).
        self.practice.store_position(self.player.cursor());
        self.levels.input.store(self.in_env, Relaxed);
        self.levels.output.store(self.out_env, Relaxed);
        self.levels.output_peak.store(self.out_peak.peak(), Relaxed);
        // Final gain reduction since the last callback (each take resets its
        // latch, so this covers exactly this callback's chunks). The chain and
        // take-bus master limiters usually eat the guitar's peaks before the
        // mix limiter sees them, so all three are combined: reading only the
        // mix limiter reported 0.0 dB on a solo guitar in continuous gain
        // reduction.
        let take = if self.take_bus_idle {
            None
        } else {
            Some(&mut self.take_chain)
        };
        let total_gr = publish_gr_db(&self.levels, &mut self.chain, take, &mut self.mix_limiter);
        // Fade rather than latch, so the indicator releases on its own.
        if total_gr < 0.0 {
            self.limit_indicator = 1.0;
        }
        // The decay is a per-sample coefficient; apply it once per callback.
        self.limit_indicator *= self.limit_decay.powi(frames as i32);
        self.levels.limiting.store(self.limit_indicator, Relaxed);
    }

    /// Process one chunk of at most [`MAX_BLOCK`] interleaved frames. Split out of
    /// [`on_input`](Self::on_input) so an oversized device callback is handled in
    /// preallocated pieces instead of resizing buffers on the audio thread.
    fn on_input_chunk<T>(&mut self, data: &[T])
    where
        T: Sample,
        f32: FromSample<T>,
    {
        let frames = data.len() / self.in_channels;
        debug_assert!(frames <= MAX_BLOCK, "chunk exceeds the preallocated block");

        // Drain the looper's transport commands once per block; the per-frame loop
        // below feeds it the post-trim dry sample and mixes its output into the
        // take bus (post-record), where the take rig re-amps it.
        self.looper.poll_controls(&self.looper_ctl);

        // Deinterleave the guitar channel into the mono input block, converting
        // from the device's sample type to the engine's f32 domain. `in_buf` is
        // preallocated to MAX_BLOCK, so this never reallocates.
        self.in_buf.clear();
        self.in_buf
            .extend(data.chunks(self.in_channels).map(|frame| {
                f32::from_sample(frame.get(self.guitar_ch).copied().unwrap_or(T::EQUILIBRIUM))
            }));

        // Input conditioning: apply the calibration trim to the dry guitar before
        // anything else, and (while the wizard measures) push raw window stats to
        // the control thread. At 0 dB settled this is bit-identical to no trim.
        let target = db_to_lin(self.cal.trim_db.load(Relaxed));
        let measuring = self.cal.measuring.load(Relaxed);
        let flags = condition_block(
            &mut self.in_buf,
            &mut self.trim,
            &mut self.win,
            self.win_len,
            target,
            measuring,
            |stat| self.cal_tx.push(stat).is_ok(),
        );
        if flags.clipped {
            self.cal.raw_clip.store(true, Relaxed);
        }
        if flags.overflow {
            self.cal.stats_overflow.store(true, Relaxed);
        }

        if self.tuner.active.load(Relaxed) {
            // Bypass the whole rig: clean dry guitar to both channels, and hand
            // the same signal to the off-thread analyser. The DC blocker matches
            // what the master bus would have done, since this path never reaches
            // it. A full tuner ring drops samples (display lag), never blocks.
            for &x in &self.in_buf {
                let _ = self.tuner_tx.push(x);
            }
            for ((dst_l, dst_r), &x) in self
                .out_l
                .iter_mut()
                .zip(self.out_r.iter_mut())
                .zip(self.in_buf.iter())
            {
                *dst_l = self.tuner_dc_l.process(x);
                *dst_r = self.tuner_dc_r.process(x);
            }
        } else {
            self.chain
                .process_block(&self.in_buf, &mut self.out_l, &mut self.out_r);
        }

        let metro_active = self.metronome.active.load(Relaxed);
        let metro_bpm = self.metronome.bpm.load(Relaxed);

        // One transport snapshot per block (and any pending seek applied here).
        let transport = self.practice.snapshot();
        self.player.begin(&transport);

        // Capture only while the transport is actually advancing, so the captured
        // frames stay aligned one-to-one with project frames. A disarmed take — or
        // a freshly armed one — clears the start latch.
        let generation = self.capture.generation.load(Relaxed);
        if generation != self.capture_generation {
            self.capture_generation = generation;
            self.capture_started = false;
        }
        let capture_active = self.capture.active.load(Relaxed);
        if !capture_active {
            self.capture_started = false;
        }
        let mut capturing =
            capture_active && !self.capture.auto_stop.load(Relaxed) && transport.playing;
        let mut capture_overflowed = false;

        for (i, &sample) in self.in_buf.iter().enumerate() {
            let cursor = self.player.cursor();

            // Stop capture *before* a valid loop wraps: one loop pass yields one
            // contiguous take with no duplicated or overwritten frames.
            if capturing
                && transport.loop_enabled
                && transport.loop_end > transport.loop_start
                && cursor >= transport.loop_end
            {
                self.capture.auto_stop.store(true, Relaxed);
                capturing = false;
            }

            if capturing {
                if !self.capture_started {
                    self.capture.start_frame.store(cursor as u64, Relaxed);
                    self.capture_started = true;
                }
                // Dry selected-channel sample, before gate/pedals/amp/cab. A full
                // ring is reported (never silently shortened), not blocked on.
                if self.capture_tx.push(sample).is_err() {
                    capture_overflowed = true;
                }
            }

            let a = sample.abs();
            self.in_env += if a > self.in_env {
                self.attack
            } else {
                self.release
            } * (a - self.in_env);

            // The metronome click and the import bus are monitor-only (post-
            // capture), so neither ever lands in a take. The looper captures the
            // post-trim dry `sample`, so its playback is raw take audio and rides
            // the take bus with the other re-amped takes (see `monitor_frame`).
            // The live bus (`out_l`/`out_r`) is already the processed guitar and
            // is left untouched.
            let click = self.metro_voice.next_sample(metro_active, metro_bpm);
            let frame = self.player.next_frame(&transport);
            let loop_sample = self.looper.process(sample);
            let (take_in, monitor_l, monitor_r) = monitor_frame(
                frame.import_l,
                frame.import_r,
                click,
                frame.take,
                loop_sample,
            );
            self.take_in[i] = take_in;
            self.monitor_l[i] = monitor_l;
            self.monitor_r[i] = monitor_r;
        }

        // Reflect any mid-block transport change (recording grew, or auto-stopped
        // at max length) to the UI without another atomic per frame.
        self.looper.publish(&self.looper_ctl);

        if capture_active && self.capture_started && capture_overflowed {
            self.capture.overflowed.store(true, Relaxed);
        }
        // Tell the writer whether this callback is still pushing. The block that
        // observes a disarm stops pushing immediately, so a worker can wait for
        // this flag before draining an aborted/finished take.
        self.capture.producer_idle.store(!capturing, Relaxed);

        // The summed raw-take bus is processed by its own rig instance, then
        // added to the live program bus. It is intentionally not part of the
        // live chain. With no take/loop installed the rig is skipped once its
        // tails have decayed, so an idle session does not run a second chain.
        let take_source = self.player.track_count() > 0
            || !self.looper_ctl.is_empty()
            || self.take_chain.has_external_processing();
        if take_source {
            self.take_tail_frames = (self.capture.sample_rate.load(Relaxed) as f32 * 3.0) as usize;
        } else {
            self.take_tail_frames = self.take_tail_frames.saturating_sub(frames);
        }
        if take_source || self.take_tail_frames > 0 {
            self.take_bus_idle = false;
            self.take_chain.process_block(
                &self.take_in[..frames],
                &mut self.take_l[..frames],
                &mut self.take_r[..frames],
            );
        } else {
            if !self.take_bus_idle {
                self.take_chain.clear_feedback_tails();
                self.take_bus_idle = true;
            }
            self.take_l[..frames].fill(0.0);
            self.take_r[..frames].fill(0.0);
        }

        for i in 0..frames {
            // Trim both buses for headroom, sum them, and protect the whole mix
            // with one limiter. The limiter is a safety: ordinary guitar +
            // backing sits below its knee, so the backing is not ducked, and
            // what gain reduction it does apply is shared by both buses.
            let (out_left, out_right) = output_stage(
                self.out_l[i],
                self.out_r[i],
                self.take_l[i],
                self.take_r[i],
                self.monitor_l[i],
                self.monitor_r[i],
                &mut self.mix_limiter,
            );

            // The `OUT` follower and peak hold read the final output.
            self.out_env =
                follow_stereo(self.out_env, out_left, out_right, self.attack, self.release);
            self.out_peak.push(out_left, out_right);

            // Belt-and-braces: the mix limiter holds the sum at MIX_CEILING.
            let out_left = out_left.clamp(-1.0, 1.0);
            let out_right = out_right.clamp(-1.0, 1.0);
            let out_mono = 0.5 * (out_left + out_right);

            // Fan the stereo pair out to the device channels: L→0, R→1, any extra
            // channels get the mono sum; a mono device gets the sum. A full ring
            // drops the whole frame: pushing channel 0 and failing on channel 1
            // would swap L/R for every sample that follows.
            if self.producer.slots() >= self.out_channels {
                for ch in 0..self.out_channels {
                    let s = if self.out_channels == 1 {
                        out_mono
                    } else {
                        match ch {
                            0 => out_left,
                            1 => out_right,
                            _ => out_mono,
                        }
                    };
                    let _ = self.producer.push(s);
                }
            }
        }
    }
}

/// Build the input stream for a concrete device sample type.
/// Loop that drains the audio thread's dry tuner samples and runs the heavy
/// pitch/spectrum analysis off the callback.
fn spawn_tuner_worker(
    mut consumer: Consumer<f32>,
    tuner: Arc<Tuner>,
    sr: f32,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut detector = TunerDetector::new(sr);
        let mut scratch = vec![0.0f32; 1024];
        while !stop.load(Relaxed) {
            let n = consumer.slots().min(scratch.len());
            if n == 0 {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            for sample in &mut scratch[..n] {
                *sample = consumer.pop().unwrap_or(0.0);
            }
            detector.process(&scratch[..n], &tuner);
        }
    })
}

fn build_input_stream<T>(
    device: &Device,
    cfg: StreamConfig,
    mut state: InputState,
    errors: Arc<AtomicU64>,
) -> Result<Stream>
where
    T: cpal::SizedSample,
    f32: FromSample<T>,
{
    device
        .build_input_stream(
            cfg,
            move |data: &[T], _| state.on_input(data),
            move |_e| {
                // An XRUN is transient and cpal recovers. Count it here; the UI
                // logs the count from the control thread, so the stream callback
                // never touches the filesystem.
                errors.fetch_add(1, Relaxed);
            },
            None,
        )
        .map_err(|e| anyhow!("input stream: {e}"))
}

/// Build the output stream for a concrete device sample type.
fn build_output_stream<T>(
    device: &Device,
    cfg: StreamConfig,
    mut consumer: Consumer<f32>,
    errors: Arc<AtomicU64>,
) -> Result<Stream>
where
    T: cpal::SizedSample + FromSample<f32>,
{
    let channels = cfg.channels as usize;
    let high_water =
        (cfg.sample_rate as f32 * RING_HIGH_WATER_MS / 1000.0).round() as usize * channels;
    device
        .build_output_stream(
            cfg,
            move |data: &mut [T], _| {
                // Bound the standing latency if the two devices' crystals drift
                // (or an output callback is delayed once). Drop whole frames from
                // the oldest end; the ring otherwise allows a 400 ms queue.
                let slots = consumer.slots();
                if slots > high_water {
                    let excess = slots - high_water;
                    let drop = excess - excess % channels.max(1);
                    for _ in 0..drop {
                        let _ = consumer.pop();
                    }
                }
                for s in data.iter_mut() {
                    *s = T::from_sample(consumer.pop().unwrap_or(0.0));
                }
            },
            move |_e| {
                errors.fetch_add(1, Relaxed);
            },
            None,
        )
        .map_err(|e| anyhow!("output stream: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn build_engine(
    input_device: &Device,
    input_cfg: StreamConfig,
    in_channels: usize,
    guitar_ch: usize,
    in_fmt: cpal::SampleFormat,
    output_device: &Device,
    output_cfg: StreamConfig,
    out_channels: usize,
    out_fmt: cpal::SampleFormat,
    sr: f32,
    params: Arc<Params>,
    levels: Arc<Levels>,
    capture: Arc<CaptureState>,
    tuner: Arc<Tuner>,
    metronome: Arc<Metronome>,
    practice: Arc<Practice>,
    calibration: Arc<InputCalibration>,
    looper: Arc<LooperControl>,
    identity: InputIdentity,
) -> Result<AudioEngine> {
    capture.sample_rate.store(sr as u32, Relaxed);

    let buf_samples = (sr as usize) / 5 * out_channels * 2;
    let (mut producer, consumer) = RingBuffer::<f32>::new(buf_samples);
    // Prefill silence so the first output callbacks have data even if they fire
    // before the input stream's first block.
    let prefill = (sr * RING_PREFILL_MS / 1000.0).round() as usize * out_channels;
    for _ in 0..prefill {
        let _ = producer.push(0.0);
    }

    // The live rig, and a second instance for the raw-take bus. They share the
    // same `Params` so every knob/tone change applies to both, but their DSP
    // state is independent.
    let chain = DspChain::new(sr, Arc::clone(&params));
    let take_chain = DspChain::new(sr, Arc::clone(&params));

    // Tuner: when engaged, the rig is bypassed and the dry guitar feeds both the
    // output (a clean signal to tune against) and an off-thread analyser. The
    // analysis is heavy (NSDF + 64 Goertzel filters), so it must not run in the
    // audio callback.
    let (tuner_tx, tuner_rx) = RingBuffer::<f32>::new(8192);
    let tuner_stop = Arc::new(AtomicBool::new(false));

    // Metronome: when engaged, a click is mixed into the monitor output only —
    // added *after* the recording tap so it is never captured in the WAV.
    let metro_voice = MetronomeVoice::new(sr);

    // Practice player: imports ride the monitor bus; recorded takes ride the take
    // bus. Both are summed after the recording tap.
    let player = PlayerVoice::new();

    // Phrase looper: buffers are allocated here (before the streams start), and
    // the loop rides the take bus, post-record like the click is post-tap.
    let looper_voice = Looper::new(sr, &looper);

    // Lock-free handoff for swapping the plugin insert in/out without touching the
    // running stream: commands flow UI → audio, displaced inserts flow back to be
    // dropped off the audio thread.
    let (insert_tx, insert_rx) = RingBuffer::<InsertCommand>::new(INSERT_QUEUE_CAP);
    let (dropped_tx, dropped_rx) = RingBuffer::<Box<dyn StereoInsert>>::new(INSERT_QUEUE_CAP);
    let (ext_cab_tx, ext_cab_rx) = RingBuffer::<ExtCabCommand>::new(INSERT_QUEUE_CAP);
    let (ext_dropped_tx, ext_dropped_rx) = RingBuffer::<Box<ExternalIrCab>>::new(INSERT_QUEUE_CAP);
    let (ext_amp_tx, ext_amp_rx) = RingBuffer::<ExtAmpCommand>::new(INSERT_QUEUE_CAP);
    let (ext_amp_dropped_tx, ext_amp_dropped_rx) =
        RingBuffer::<Box<dyn StereoInsert>>::new(INSERT_QUEUE_CAP);
    // Take-bus mirror rings (a second plugin/IR instance per external rig slot).
    let (take_insert_tx, take_insert_rx) = RingBuffer::<InsertCommand>::new(INSERT_QUEUE_CAP);
    let (take_insert_dropped_tx, take_insert_dropped_rx) =
        RingBuffer::<Box<dyn StereoInsert>>::new(INSERT_QUEUE_CAP);
    let (take_ext_cab_tx, take_ext_cab_rx) = RingBuffer::<ExtCabCommand>::new(INSERT_QUEUE_CAP);
    let (take_ext_cab_dropped_tx, take_ext_cab_dropped_rx) =
        RingBuffer::<Box<ExternalIrCab>>::new(INSERT_QUEUE_CAP);
    let (take_ext_amp_tx, take_ext_amp_rx) = RingBuffer::<ExtAmpCommand>::new(INSERT_QUEUE_CAP);
    let (take_ext_amp_dropped_tx, take_ext_amp_dropped_rx) =
        RingBuffer::<Box<dyn StereoInsert>>::new(INSERT_QUEUE_CAP);
    // Timeline-track handoff: commands flow UI → audio, displaced tracks flow back
    // to the control thread so their buffers are never freed in the callback, and
    // install acknowledgements flow audio → UI.
    let (track_tx, track_rx) = RingBuffer::<TrackCommand>::new(TRACK_QUEUE_CAP);
    let (track_dropped_tx, track_dropped_rx) = RingBuffer::<PlayerTrack>::new(TRACK_QUEUE_CAP);
    let (track_ack_tx, track_ack_rx) = RingBuffer::<TrackAck>::new(TRACK_QUEUE_CAP);
    // Dry capture: the callback pushes samples, the writer worker owns the consumer.
    let (capture_tx, capture_rx) = capture_ring(sr);

    // Calibration windows: the audio thread pushes raw window stats, the UI
    // drains them each tick while the wizard is measuring.
    let (cal_tx, cal_rx) = RingBuffer::<WindowStat>::new(CAL_RING_CAPACITY);
    let win_len = (sr * CAL_WINDOW_MS / 1000.0).round().max(1.0) as u32;

    let attack = 1.0 - (-1.0 / (0.001 * sr)).exp();
    let release = 1.0 - (-1.0 / (0.300 * sr)).exp();

    // Reusable scratch buffers for block processing. Pre-sized generously so the
    // audio thread never reallocates for normal device buffer sizes; the `resize`
    // below only grows them on the rare callback that asks for a larger block.
    let in_buf: Vec<f32> = Vec::with_capacity(MAX_BLOCK);
    let out_l: Vec<f32> = vec![0.0; MAX_BLOCK];
    let out_r: Vec<f32> = vec![0.0; MAX_BLOCK];
    let take_in: Vec<f32> = vec![0.0; MAX_BLOCK];
    let take_l: Vec<f32> = vec![0.0; MAX_BLOCK];
    let take_r: Vec<f32> = vec![0.0; MAX_BLOCK];
    let monitor_l: Vec<f32> = vec![0.0; MAX_BLOCK];
    let monitor_r: Vec<f32> = vec![0.0; MAX_BLOCK];

    // One lookahead limiter protects the final mix; the internal headroom trim
    // keeps ordinary guitar + backing below its knee.
    let mix_limiter = Limiter::output_stage_at(sr, MIX_CEILING);

    let state = InputState {
        chain,
        take_chain,
        tuner_tx,
        metro_voice,
        player,
        attack,
        release,
        in_env: 0.0,
        out_env: 0.0,
        out_peak: TruePeak::new(sr),
        limit_indicator: 0.0,
        limit_decay: (-1.0 / (0.4 * sr)).exp(),
        in_channels,
        out_channels,
        guitar_ch,
        in_buf,
        out_l,
        out_r,
        take_in,
        take_l,
        take_r,
        take_tail_frames: 0,
        take_bus_idle: true,
        monitor_l,
        monitor_r,
        tuner_dc_l: DcBlocker::new(sr),
        tuner_dc_r: DcBlocker::new(sr),
        mix_limiter,
        insert_rx,
        dropped_tx,
        ext_cab_rx,
        ext_dropped_tx,
        ext_amp_rx,
        ext_amp_dropped_tx,
        take_insert_rx,
        take_insert_dropped_tx,
        take_ext_cab_rx,
        take_ext_cab_dropped_tx,
        take_ext_amp_rx,
        take_ext_amp_dropped_tx,
        track_rx,
        track_dropped_tx,
        track_ack_tx,
        capture_tx,
        capture_started: false,
        capture_generation: 0,
        producer,
        levels,
        capture,
        tuner: Arc::clone(&tuner),
        metronome,
        practice,
        looper: looper_voice,
        looper_ctl: looper,
        cal: Arc::clone(&calibration),
        cal_tx,
        trim: TrimState::new(sr, calibration.trim_db.load(Relaxed)),
        win: WindowStat::default(),
        win_len,
    };

    let input_errors = Arc::new(AtomicU64::new(0));
    let output_errors = Arc::new(AtomicU64::new(0));

    // Build each stream in the sample format the device actually supports. ALSA
    // exposes the Scarlett's capture as S32_LE, so an f32 stream would fail to
    // open; `on_input`/`build_output_stream` convert to and from the engine's f32
    // domain. Unsupported formats are reported clearly rather than silently
    // mis-configured.
    macro_rules! build_in {
        ($t:ty) => {
            build_input_stream::<$t>(input_device, input_cfg, state, Arc::clone(&input_errors))?
        };
    }
    let input_stream = match in_fmt {
        cpal::SampleFormat::F32 => build_in!(f32),
        cpal::SampleFormat::F64 => build_in!(f64),
        cpal::SampleFormat::I8 => build_in!(i8),
        cpal::SampleFormat::I16 => build_in!(i16),
        cpal::SampleFormat::I24 => build_in!(cpal::I24),
        cpal::SampleFormat::I32 => build_in!(i32),
        cpal::SampleFormat::U8 => build_in!(u8),
        cpal::SampleFormat::U16 => build_in!(u16),
        cpal::SampleFormat::U24 => build_in!(cpal::U24),
        cpal::SampleFormat::U32 => build_in!(u32),
        other => return Err(anyhow!("input sample format {other} is not supported")),
    };

    macro_rules! build_out {
        ($t:ty) => {
            build_output_stream::<$t>(
                output_device,
                output_cfg,
                consumer,
                Arc::clone(&output_errors),
            )?
        };
    }
    let output_stream = match out_fmt {
        cpal::SampleFormat::F32 => build_out!(f32),
        cpal::SampleFormat::F64 => build_out!(f64),
        cpal::SampleFormat::I8 => build_out!(i8),
        cpal::SampleFormat::I16 => build_out!(i16),
        cpal::SampleFormat::I24 => build_out!(cpal::I24),
        cpal::SampleFormat::I32 => build_out!(i32),
        cpal::SampleFormat::U8 => build_out!(u8),
        cpal::SampleFormat::U16 => build_out!(u16),
        cpal::SampleFormat::U24 => build_out!(cpal::U24),
        cpal::SampleFormat::U32 => build_out!(u32),
        other => return Err(anyhow!("output sample format {other} is not supported")),
    };

    input_stream.play()?;
    output_stream.play()?;

    // Start the analyser only after both streams opened, so a failed build does
    // not leave a worker with no producer to stop it.
    let tuner_thread =
        spawn_tuner_worker(tuner_rx, Arc::clone(&tuner), sr, Arc::clone(&tuner_stop));

    Ok(AudioEngine {
        _input_stream: input_stream,
        _output_stream: output_stream,
        input_errors,
        output_errors,
        tuner_stop,
        tuner_thread: Some(tuner_thread),
        sample_rate: sr,
        insert_tx,
        dropped_rx,
        ext_cab_tx,
        ext_dropped_rx,
        ext_amp_tx,
        ext_amp_dropped_rx,
        take_insert_tx,
        take_insert_dropped_rx,
        take_ext_cab_tx,
        take_ext_cab_dropped_rx,
        take_ext_amp_tx,
        take_ext_amp_dropped_rx,
        track_tx,
        track_dropped_rx,
        track_ack_rx,
        capture_rx: Some(capture_rx),
        cal_stats_rx: cal_rx,
        identity,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        Limiter, MIX_CEILING, MIX_HEADROOM, block_ranges, follow_stereo, monitor_frame,
        output_stage,
    };

    /// A full disposal ring must leave the command queued for the next block
    /// rather than freeing a large buffer (or running a blocking AU teardown)
    /// inside the realtime callback.
    #[test]
    fn a_full_disposal_ring_defers_the_command() {
        let (mut cmd_tx, mut cmd_rx) = rtrb::RingBuffer::<u32>::new(4);
        let (mut drop_tx, mut drop_rx) = rtrb::RingBuffer::<Box<Vec<f32>>>::new(1);

        // The control thread has not drained the last displaced buffer yet.
        drop_tx.push(Box::new(vec![0.0; 4])).expect("prime");
        cmd_tx.push(7).expect("queue command");

        super::drain_with_disposal(&mut cmd_rx, &mut drop_tx, |_| Some(Box::new(vec![1.0; 4])));
        assert!(
            matches!(cmd_rx.pop(), Ok(7)),
            "a full disposal ring must defer the command"
        );
        assert!(drop_rx.pop().is_ok(), "the earlier item survives");
        assert!(drop_rx.pop().is_err(), "nothing was freed on the callback");

        // Once drained, the deferred command applies and its displaced value is
        // handed back to the control thread.
        cmd_tx.push(7).expect("requeue");
        super::drain_with_disposal(&mut cmd_rx, &mut drop_tx, |_| Some(Box::new(vec![2.0; 4])));
        let displaced = drop_rx.pop().expect("displaced buffer handed back");
        assert_eq!(displaced[0], 2.0);
    }

    const SR: f32 = 48_000.0;

    /// The `OUT` meter must read the final sum, and it must not cancel
    /// out-of-phase stereo content the way the old mono-sum follower did.
    #[test]
    fn the_out_meter_follows_the_louder_channel() {
        let mut env = 0.0;
        for _ in 0..480 {
            env = follow_stereo(env, 1.0, -1.0, 0.5, 0.01);
        }
        assert!(
            env > 0.9,
            "out-of-phase stereo must not read as silence: {env}"
        );
        for _ in 0..4_800 {
            env = follow_stereo(env, 0.0, 0.0, 0.5, 0.01);
        }
        assert!(env < 1e-3, "the meter must release to zero: {env}");
    }

    /// The looper records the post-trim dry DI, so its playback is raw take
    /// audio: it rides the take bus with the other re-amped takes. The click and
    /// the import bus are monitor-only and go to the separate monitor bus.
    #[test]
    fn looper_plays_on_the_take_bus_and_imports_on_the_monitor_bus() {
        let (take, monitor_l, monitor_r) = monitor_frame(0.10, 0.20, 0.03, 0.40, 0.25);
        assert!(
            (take - 0.65).abs() < 1e-6,
            "loop must ride the take bus: {take}"
        );
        assert!(
            (monitor_l - 0.13).abs() < 1e-6,
            "import + click must go to the monitor bus: {monitor_l}"
        );
        assert!(
            (monitor_r - 0.23).abs() < 1e-6,
            "import + click must go to the monitor bus: {monitor_r}"
        );
    }

    /// An idle/empty loop and no monitor sources contribute silence to both buses.
    #[test]
    fn idle_looper_adds_nothing_to_either_bus() {
        let (take, monitor_l, monitor_r) = monitor_frame(0.0, 0.0, 0.0, 0.0, 0.0);
        assert_eq!((take, monitor_l, monitor_r), (0.0, 0.0, 0.0));
    }

    fn stage() -> Limiter {
        Limiter::output_stage_at(SR, MIX_CEILING)
    }

    /// Run the output limiter past its lookahead so a settled output can be read.
    fn settle(lim: &mut Limiter, l: f32, r: f32) {
        for _ in 0..(lim.latency() + 8) {
            lim.process(l, r);
        }
    }

    /// A single bus below the knee passes at unity: the output limiter is a
    /// safety for stacked sources, not a permanent colouration.
    #[test]
    fn the_sum_limiter_is_transparent_below_the_knee() {
        // Stay below the knee (0.891 * 0.97 ≈ 0.864): a larger step also rings
        // the true-peak detector's interpolator over the knee.
        for v in [0.0f32, 0.1, 0.5, 0.7] {
            let mut lim = stage();
            settle(&mut lim, v, -v);
            let (l, r) = lim.process(v, -v);
            assert!((l - v).abs() < 1e-3, "L changed a quiet sample: {v} -> {l}");
            assert!((r + v).abs() < 1e-3, "R changed a quiet sample: {v} -> {r}");
        }
    }

    /// The internal mix trim gives the limiter room, so a quiet guitar + backing
    /// sum passes at exactly the trim with no gain reduction.
    #[test]
    fn a_quiet_mix_passes_at_the_headroom_trim() {
        for (guitar, backing) in [(0.0f32, 0.2f32), (0.1, 0.2), (0.3, 0.2)] {
            let mut lim = stage();
            let want = (guitar + backing) * MIX_HEADROOM;
            for _ in 0..(lim.latency() + 64) {
                output_stage(guitar, guitar, 0.0, 0.0, backing, backing, &mut lim);
            }
            let (l, r) = output_stage(guitar, guitar, 0.0, 0.0, backing, backing, &mut lim);
            assert!(
                (l - want).abs() < 1e-3 && (r - want).abs() < 1e-3,
                "quiet mix {guitar} + {backing} -> ({l}, {r}), wanted {want}"
            );
            assert_eq!(lim.take_gr_db(), 0.0, "the limiter moved on a quiet mix");
        }
    }

    /// A hot guitar plus a full-level backing is not ducked at all: the mix trim
    /// leaves the sum strictly below the limiter knee, so it applies zero gain
    /// reduction and neither bus modulates the other.
    #[test]
    fn a_hot_backing_is_not_ducked_under_the_guitar() {
        // The program limiter's steady output at the ceiling, plus a backing at
        // its −6 dBFS import peak.
        const GUITAR: f32 = MIX_CEILING;
        const BACKING: f32 = 0.5;
        let mut lim = stage();
        // Settle past the lookahead and past the 4× detector FIR's start-up ring
        // on the 0→full step at sample 0 (that onset asks for ~0.01 dB for a few
        // ms; it is limiter start-up, not guitar/backing intermodulation), then
        // let the 25 ms gain release finish recovering before measuring. The
        // take resets the GR latch, so the assertion covers the steady state.
        for _ in 0..(lim.latency() + 19_200) {
            output_stage(GUITAR, GUITAR, 0.0, 0.0, BACKING, BACKING, &mut lim);
        }
        let _ = lim.take_gr_db();
        let mut worst = 0.0f32;
        for _ in 0..4_800 {
            let (l, _) = output_stage(GUITAR, GUITAR, 0.0, 0.0, BACKING, BACKING, &mut lim);
            worst = worst.max(l.abs());
        }
        let gr = lim.take_gr_db();
        assert!(
            worst <= MIX_CEILING + 1e-3,
            "the mix limiter let {worst} through (ceiling {MIX_CEILING})"
        );
        assert_eq!(
            gr, 0.0,
            "full-scale guitar + -6 dBFS backing must sit below the mix limiter knee (got {gr:.3} dB GR)"
        );
    }

    /// The metronome rides the monitor bus, so its peak is part of the same
    /// headroom budget: a click over a hot guitar and a −6 dBFS backing must not
    /// engage the mix limiter on every beat (that is the backing-duck pumping
    /// from the other direction).
    #[test]
    fn a_metronome_click_does_not_engage_the_mix_limiter() {
        const GUITAR: f32 = MIX_CEILING;
        // The import target itself (−6 dBFS), not a rounded 0.5.
        let backing = crate::dsp::effects::db_to_lin(-6.0);
        let monitor = backing + crate::dsp::metronome::CLICK_GAIN;
        let mut lim = stage();
        // Settle as in the case above (detector start-up + gain release).
        for _ in 0..(lim.latency() + 19_200) {
            output_stage(GUITAR, GUITAR, 0.0, 0.0, monitor, monitor, &mut lim);
        }
        let _ = lim.take_gr_db();
        let mut worst = 0.0f32;
        for _ in 0..4_800 {
            let (l, _) = output_stage(GUITAR, GUITAR, 0.0, 0.0, monitor, monitor, &mut lim);
            worst = worst.max(l.abs());
        }
        let gr = lim.take_gr_db();
        assert_eq!(
            gr, 0.0,
            "the metronome click engages the mix limiter (got {gr:.3} dB GR) — it must fit CLICK_GAIN into the headroom budget"
        );
        assert!(
            worst <= MIX_CEILING + 1e-3,
            "the mix limiter let {worst} through (ceiling {MIX_CEILING})"
        );
    }

    /// Stacked live + take + monitor is still caught by the sum limiter at
    /// −1 dBFS.
    #[test]
    fn a_hot_sum_is_held_at_the_mix_ceiling() {
        let mut lim = stage();
        let mut worst = 0.0f32;
        for _ in 0..(lim.latency() + 4_000) {
            let (l, _) = output_stage(1.0e6, 1.0e6, 1.0e6, 1.0e6, 1.0e6, 1.0e6, &mut lim);
            worst = worst.max(l.abs());
        }
        assert!(
            worst <= MIX_CEILING + 1e-3 && worst.is_finite(),
            "the mix limiter let {worst} through"
        );
    }

    /// An oversized callback is split into preallocated pieces: contiguous,
    /// in-order, each at most `max` frames, covering every frame exactly once.
    #[test]
    fn block_ranges_splits_into_bounded_pieces() {
        assert_eq!(block_ranges(0, 4096).collect::<Vec<_>>(), vec![]);
        assert_eq!(block_ranges(100, 4096).collect::<Vec<_>>(), vec![(0, 100)]);
        assert_eq!(
            block_ranges(4096, 4096).collect::<Vec<_>>(),
            vec![(0, 4096)]
        );
        assert_eq!(
            block_ranges(10_000, 4096).collect::<Vec<_>>(),
            vec![(0, 4096), (4096, 8192), (8192, 10_000)]
        );
        // Every range is bounded and the union is contiguous.
        let mut covered = 0;
        for (start, end) in block_ranges(10_000, 4096) {
            assert_eq!(start, covered, "ranges must be contiguous");
            assert!(end > start && end - start <= 4096, "range must be bounded");
            covered = end;
        }
        assert_eq!(covered, 10_000, "every frame is covered exactly once");
    }

    /// A zero `max` must not panic or loop forever.
    #[test]
    fn block_ranges_handles_zero_max() {
        assert_eq!(
            block_ranges(3, 0).collect::<Vec<_>>(),
            vec![(0, 1), (1, 2), (2, 3)]
        );
    }

    /// The OUT peak hold must catch an inter-sample over: a 12 kHz tone at
    /// 0.9 started at 45° samples at ±0.636 (a sample peak that reads safe),
    /// while its true peak is 0.9. After enough pushes for the hold to see a
    /// full cycle, it must report the true peak, not the sample peak.
    #[test]
    fn true_peak_hold_catches_an_intersample_over() {
        let mut tp = super::TruePeak::new(SR);
        for i in 0..1000 {
            let x = (2.0 * std::f32::consts::PI * 12_000.0 * i as f32 / SR
                + std::f32::consts::FRAC_PI_4)
                .sin()
                * 0.9;
            tp.push(x, -x);
        }
        let held = tp.peak();
        assert!(
            held > 0.85,
            "true peak missed the inter-sample over: {held}"
        );
        assert!(held < 1.0, "true peak overshoots absurdly: {held}");
    }

    /// Silence holds at exactly zero — never NaN, never creeping.
    #[test]
    fn true_peak_hold_stays_at_zero_on_silence() {
        let mut tp = super::TruePeak::new(SR);
        for _ in 0..1000 {
            tp.push(0.0, 0.0);
        }
        assert_eq!(tp.peak(), 0.0, "silent peak is not zero");
    }

    #[test]
    fn combined_gr_reports_program_limiting_even_when_mix_limiter_is_open() {
        // Drive the real chain limiter, then publish through the same function
        // `on_input` uses: the readout must carry the program limiter's GR even
        // though the mix limiter is wide open, and must reset its latch.
        let levels = crate::dsp::Levels::new();
        let mut chain =
            crate::dsp::DspChain::new(SR, std::sync::Arc::new(crate::dsp::Params::new()));
        for i in 0..4_800 {
            let x = (2.0 * std::f32::consts::PI * 110.0 * i as f32 / SR).sin() * 0.8;
            let _ = chain.process(x);
        }
        let mut mix = Limiter::output_stage_at(SR, MIX_CEILING);
        let total = super::publish_gr_db(&levels, &mut chain, None, &mut mix);
        assert!(
            total < -0.5,
            "program limiting was hidden: published {total}"
        );
        assert_eq!(
            levels.gr_db.load(super::Relaxed),
            total,
            "publish_gr_db did not store the readout"
        );
        let idle = super::publish_gr_db(&levels, &mut chain, None, &mut mix);
        assert_eq!(idle, 0.0, "the GR latch must reset after a read");
        let stacked = super::combined_gr_db(-2.0, -3.5, -1.0);
        assert!(
            (stacked - -4.5).abs() < 1e-6,
            "expected worst program + mix GR: {stacked}"
        );
    }
}

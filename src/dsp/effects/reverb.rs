//! Stereo Freeverb (Jezar at Dreampoint, public domain algorithm).
//!
//! Architecture per channel: input × gain → 8 parallel comb filters (summed)
//! → 4 series allpass filters. Comb filters provide the dense reflections; allpass
//! filters diffuse them. The right channel's delay lines are offset by
//! `STEREO_SPREAD` samples so the two channels decorrelate into a wide, deep tail.
use crate::dsp::biquad::Biquad;
use super::{SmoothedGain, param_changed};

const FIXED_GAIN: f32 = 0.015;
const SCALE_WET: f32 = 3.0;
const SCALE_ROOM: f32 = 0.28;
const OFFSET_ROOM: f32 = 0.7;
const SCALE_DAMP: f32 = 0.4;
const ALLPASS_FEEDBACK: f32 = 0.5;

// Right-channel delay offset (samples at 44100 Hz) that decorrelates the stereo field.
const STEREO_SPREAD: usize = 23;

// Delay lengths tuned at 44100 Hz; scaled proportionally for other rates.
const COMB_DELAYS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALLPASS_DELAYS: [usize; 4] = [556, 441, 341, 225];

// ── Comb filter ──────────────────────────────────────────────────────────────

struct CombFilter {
    buf: Vec<f32>,
    pos: usize,
    feedback: f32,
    damp1: f32, // high-frequency damping coefficient
    damp2: f32, // complement of damp1
    filterstore: f32,
}

impl CombFilter {
    fn new(size: usize) -> Self {
        Self {
            buf: vec![0.0; size],
            pos: 0,
            feedback: 0.84,
            damp1: 0.2,
            damp2: 0.8,
            filterstore: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let out = self.buf[self.pos];
        // One-pole low-pass on the feedback path (simulates air absorption)
        self.filterstore = out * self.damp2 + self.filterstore * self.damp1;
        self.buf[self.pos] = input + self.filterstore * self.feedback;
        self.pos = (self.pos + 1) % self.buf.len();
        out
    }

    fn set_params(&mut self, room: f32, damp: f32) {
        self.feedback = room;
        self.damp1 = damp;
        self.damp2 = 1.0 - damp;
    }

    /// Zero the recirculating audio (delay line + damping filter memory),
    /// keeping the tuning (feedback/damping coefficients).
    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
        self.filterstore = 0.0;
    }
}

// ── Allpass filter ───────────────────────────────────────────────────────────

struct AllpassFilter {
    buf: Vec<f32>,
    pos: usize,
}

impl AllpassFilter {
    fn new(size: usize) -> Self {
        Self {
            buf: vec![0.0; size],
            pos: 0,
        }
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let bufout = self.buf[self.pos];
        let output = -input + bufout;
        self.buf[self.pos] = input + bufout * ALLPASS_FEEDBACK;
        self.pos = (self.pos + 1) % self.buf.len();
        output
    }

    /// Zero the recirculating audio, keeping nothing but the size.
    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
    }
}

// ── One reverb channel ───────────────────────────────────────────────────────

struct Channel {
    combs: [CombFilter; 8],
    allpasses: [AllpassFilter; 4],
}

impl Channel {
    fn new(sr: f32, spread: usize) -> Self {
        let scale = sr / 44100.0;
        let combs =
            COMB_DELAYS.map(|d| CombFilter::new((((d + spread) as f32 * scale) as usize).max(1)));
        let allpasses = ALLPASS_DELAYS
            .map(|d| AllpassFilter::new((((d + spread) as f32 * scale) as usize).max(1)));
        Self { combs, allpasses }
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let mut wet = 0.0f32;
        for c in &mut self.combs {
            wet += c.process(input);
        }
        for ap in &mut self.allpasses {
            wet = ap.process(wet);
        }
        wet
    }

    fn set_params(&mut self, room: f32, damp: f32) {
        for c in &mut self.combs {
            c.set_params(room, damp);
        }
    }

    /// Zero every recirculating delay line in the tank.
    fn clear(&mut self) {
        for c in &mut self.combs {
            c.clear();
        }
        for ap in &mut self.allpasses {
            ap.clear();
        }
    }
}

// ── Public stereo reverb ─────────────────────────────────────────────────────

pub struct Reverb {
    left: Channel,
    right: Channel,
    last_room: f32,
    last_damp: f32,
    /// Fixed 15 ms predelay keeps pick attack dry before the wash (guitar-plate
    /// convention); modulation slowly breathes the wet width so long tails don't
    /// sit metallic-static.
    pre_buf: Vec<f32>,
    pre_pos: usize,
    lfo_phase: f32,
    /// Wet/dry, smoothed. `reverb_mix` is a MIDI CC target.
    mix: SmoothedGain,
    /// Sub-bass cut on the tank feed: palm-mute thumps must not pile up muddy
    /// low-end in the comb network.
    tank_hp: Biquad,
    sr: f32,
}

impl Reverb {
    pub fn new(sr: f32) -> Self {
        let pre_len = ((sr * 0.015) as usize).max(1);
        let mut r = Self {
            left: Channel::new(sr, 0),
            right: Channel::new(sr, STEREO_SPREAD),
            last_room: -1.0,
            last_damp: -1.0,
            pre_buf: vec![0.0; pre_len],
            pre_pos: 0,
            lfo_phase: 0.0,
            // `DEFAULT_REV_MIX`.
            mix: SmoothedGain::new(0.25, sr),
            tank_hp: Biquad::highpass(sr, 90.0, 0.707),
            sr,
        };
        r.update_params(0.5, 0.4);
        r
    }

    fn update_params(&mut self, room: f32, damp: f32) {
        let room_size = room * SCALE_ROOM + OFFSET_ROOM;
        // The comb's one-pole coefficient is a *per-sample* damping constant;
        // left raw, the damping cutoff doubles with the sample rate. Raise it to
        // 48k/sr so the cutoff in Hz is unchanged.
        let damp_scaled = (damp * SCALE_DAMP).powf(48_000.0 / self.sr);
        self.left.set_params(room_size, damp_scaled);
        self.right.set_params(room_size, damp_scaled);
        self.last_room = room;
        self.last_damp = damp;
    }

    /// Cut the tail: zero the tanks and the predelay line. Keeps the tuning
    /// (`last_room`/`last_damp`), the LFO phase (the sweep continues smoothly),
    /// and the mix smoother — only recirculating audio is cleared. Called when
    /// the chain order changes (a re-patch cuts tails; see `DspChain`).
    pub(crate) fn clear_buffers(&mut self) {
        self.left.clear();
        self.right.clear();
        self.pre_buf.fill(0.0);
        self.pre_pos = 0;
        self.tank_hp.clear();
    }

    /// `room` 0–1, `damp` 0–1, `mix` 0–1 (dry/wet). Stereo in, stereo out.
    #[inline]
    pub fn process(
        &mut self,
        dry_l: f32,
        dry_r: f32,
        room: f32,
        damp: f32,
        mix: f32,
    ) -> (f32, f32) {
        if param_changed(room, self.last_room) || param_changed(damp, self.last_damp) {
            self.update_params(room, damp);
        }

        // Mono-sum through a 15 ms predelay ring so pick attack stays dry.
        let delayed = self.pre_buf[self.pre_pos];
        let mono_in = self.tank_hp.process((dry_l + dry_r) * 0.5) * FIXED_GAIN;
        self.pre_buf[self.pre_pos] = mono_in;
        self.pre_pos += 1;
        if self.pre_pos >= self.pre_buf.len() {
            self.pre_pos = 0;
        }

        let wet_l = self.left.process(delayed);
        let wet_r = self.right.process(delayed);

        // 0.5 Hz opposite-phase breathing on the wet, kept subtle (±2%) so a long
        // tail gains some width movement without an audible wobble. (Was ±6%,
        // which read as too much on already-good presets.)
        self.lfo_phase += 2.0 * std::f32::consts::PI * 0.5 / self.sr;
        if self.lfo_phase > 2.0 * std::f32::consts::PI {
            self.lfo_phase -= 2.0 * std::f32::consts::PI;
        }
        let s = self.lfo_phase.sin();
        let mod_l = 1.0 + 0.02 * s;
        let mod_r = 1.0 - 0.02 * s;

        // `reverb_mix` is a MIDI CC target, so an expression pedal sweeping it
        // rewrites this every few samples; unsmoothed that is a staircase.
        self.mix.set(mix.clamp(0.0, 1.0));
        // Constant-power crossfade: the tail is decorrelated from the dry, so a
        // linear fader would scoop ~3 dB out of the middle of the knob. This keeps
        // the linear wet/dry ratio, so the tuned balance is unchanged.
        let (dg, wg) = super::constant_power_mix(self.mix.step());
        let out_l = dry_l * dg + wet_l * SCALE_WET * wg * mod_l;
        let out_r = dry_r * dg + wet_r * SCALE_WET * wg * mod_r;
        (out_l, out_r)
    }
}

#[cfg(test)]
mod tests {
    /// The comb damping coefficient is per-sample; it must be re-derived for the
    /// rate or the damping cutoff doubles at 96 kHz.
    #[test]
    fn damping_follows_the_sample_rate() {
        let mut a = Reverb::new(48_000.0);
        a.update_params(0.5, 0.7);
        let mut b = Reverb::new(96_000.0);
        b.update_params(0.5, 0.7);
        let d48 = a.left.combs[0].damp1;
        let d96 = b.left.combs[0].damp1;
        assert!(d48 > 0.0 && d48 < 1.0, "bad 48k damping {d48}");
        assert!((d96 - d48.sqrt()).abs() < 1e-6, "{d48} vs {d96}");
    }

    use super::*;

    /// The reverb tank feed high-passes sub-bass (< 90 Hz) so palm-muted low
    /// thumps do not bloat the wet tail relative to midrange notes.
    #[test]
    fn reverb_wet_tank_attenuates_sub_bass_mud() {
        let sr = 48_000.0;
        let wet_rms = |freq: f32| {
            let mut rv = Reverb::new(sr);
            let mut sum = 0.0f64;
            for n in 0..(sr as usize) {
                let x = (2.0 * std::f32::consts::PI * freq * n as f32 / sr).sin() * 0.5;
                let (l, r) = rv.process(x, x, 0.6, 0.3, 1.0);
                if n >= sr as usize / 2 {
                    sum += ((l * l + r * r) * 0.5) as f64;
                }
            }
            (sum / (sr as usize / 2) as f64).sqrt()
        };
        let sub = wet_rms(40.0);
        let mid = wet_rms(400.0);
        assert!(
            sub < mid * 0.65,
            "reverb tank did not attenuate 40 Hz sub-bass mud: sub {sub:.4} vs mid {mid:.4}"
        );
    }

    /// `mix = 0` must return the dry signal untouched (pure bypass).
    #[test]
    fn fully_dry_is_passthrough() {
        let mut rv = Reverb::new(48_000.0);
        for n in 0..1000 {
            let x = (n as f32 * 0.01).sin();
            let (l, r) = rv.process(x, x, 0.5, 0.4, 0.0);
            assert!(
                (l - x).abs() < 1e-6 && (r - x).abs() < 1e-6,
                "dry path altered"
            );
        }
    }

    /// An impulse must produce a decaying stereo tail: output keeps ringing after
    /// the input stops, the two channels decorrelate, and everything stays finite.
    #[test]
    fn produces_decaying_stereo_tail() {
        let sr = 48_000.0;
        let mut rv = Reverb::new(sr);
        rv.process(1.0, 1.0, 0.7, 0.3, 1.0); // impulse
        let mut tail_energy = 0.0f64;
        let mut channel_diff = 0.0f32;
        for _ in 0..(sr as usize / 2) {
            let (l, r) = rv.process(0.0, 0.0, 0.7, 0.3, 1.0);
            assert!(l.is_finite() && r.is_finite(), "reverb non-finite");
            tail_energy += (l * l + r * r) as f64;
            channel_diff += (l - r).abs();
        }
        assert!(tail_energy > 1e-4, "reverb produced no tail");
        assert!(channel_diff > 0.01, "reverb tail is mono");
    }
}

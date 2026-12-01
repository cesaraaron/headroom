use super::{SmoothedGain, param_changed};
use crate::dsp::biquad::Biquad;
use std::f32::consts::PI;

/// Auto-wah — a resonant bandpass whose peak is swept by an envelope follower, so
/// the filter "opens" as you dig in and closes as the note decays. With SENS at 0
/// it's a static "cocked wah" parked at the FREQ position; turn SENS up and it
/// becomes a dynamic, vocal auto-wah that tracks your picking.
///
/// A real wah is a treadle-swept bandpass, but a terminal has no expression pedal,
/// so the envelope follower stands in for the foot: the louder the input, the higher
/// the peak sweeps. It sits early in the chain — after the whammy, *before* the
/// compressor and the drives — so it responds to raw pick dynamics (a compressor
/// ahead of it would flatten the very envelope it rides) and the vocal quack is what
/// the distortion then saturates, the classic wah-into-fuzz voice.
///
/// The swept peak is a TPT (topology-preserving transform) state-variable filter:
/// unlike a biquad, its centre frequency can be modulated every sample from a single
/// `tan`, with no coefficient-rebuild cost — exactly what a continuously swept filter
/// needs.
///
/// Knob ranges (all normalised 0–1):
///   FREQ → base peak position / heel-down point (~300 Hz–1.5 kHz, exponential).
///   SENS → how far the envelope sweeps the peak up (0 = fixed cocked wah).
///   Q    → resonance/sharpness of the peak — the "quack".
///   MIX  → dry/wet blend; a real wah is fully wet, but a blend keeps body.
pub struct Wah {
    sr: f32,
    // Envelope follower state and its attack/release smoothing coefficients.
    env: f32,
    att: f32,
    rel: f32,
    // TPT state-variable filter integrator states.
    ic1: f32,
    ic2: f32,
    /// Wet/dry, smoothed. `wah_position` is the primary MIDI CC target in this
    /// app, so a pedal sweep lands here continuously.
    mix: SmoothedGain,
    /// Peak frequency, smoothed. `wah_position` arrives in 1/128 MIDI steps and
    /// the SVF can be running at Q 6.5, so an unsmoothed cutoff zippers/rings.
    fc: SmoothedGain,
    /// Cached knob-rate mappings: the `powf`s are not per-sample work.
    last_freq: f32,
    base_hz: f32,
    last_pos: f32,
    manual_hz: f32,
    /// The cutoff actually handed to the SVF this sample (test diagnostic).
    #[cfg(test)]
    last_fc: f32,
    /// Sidechain high-pass (45 Hz) on the envelope detector only, so raw DC
    /// offset and subsonic thump do not park the auto-wah open. Audio path
    /// untouched.
    sc_hp: Biquad,
}

/// Lowest base peak frequency (FREQ at 0) — the heel-down position.
const F_MIN: f32 = 300.0;
/// Highest base peak frequency (FREQ at 1).
const F_MAX: f32 = 1500.0;
/// How many octaves the envelope can sweep the peak above the base at full SENS.
const SWEEP_OCT: f32 = 3.5;
/// Manual (treadle) mode sweeps the peak across this range as POSITION goes 0→1 —
/// a wider throw than the auto base, like a real wah's heel-to-toe.
const MAN_F_MIN: f32 = 250.0;
const MAN_F_MAX: f32 = 2500.0;
/// A little resonant boost at the peak so the wah quacks rather than just filters.
const WAH_BOOST: f32 = 1.6;
/// Calibrated DI reference peak (~-20 dBFS). The envelope is normalized against
/// this so the auto-wah sweeps at realistic pickup levels; assuming ~0 dBFS made
/// it barely move on a calibrated guitar.
const DI_REF: f32 = 0.1;

impl Wah {
    pub fn new(sr: f32) -> Self {
        Self {
            sr,
            env: 0.0,
            // Fast attack (~3 ms) so the wah opens on the pick transient; slower
            // release (~80 ms) so it closes smoothly as the note decays.
            att: 1.0 - (-1.0 / (0.003 * sr)).exp(),
            rel: 1.0 - (-1.0 / (0.080 * sr)).exp(),
            ic1: 0.0,
            ic2: 0.0,
            // `DEFAULT_WAH_MIX`.
            mix: SmoothedGain::new(0.90, sr),
            // ~6 ms: long enough to break the MIDI staircase, short enough to
            // still feel like a treadle.
            fc: SmoothedGain::with_ms(F_MIN, 6.0, sr),
            last_freq: -1.0,
            base_hz: F_MIN,
            last_pos: -1.0,
            manual_hz: MAN_F_MIN,
            #[cfg(test)]
            last_fc: F_MIN,
            sc_hp: Biquad::highpass(sr, 45.0, 0.707),
        }
    }

    /// The cutoff the SVF actually used, for tests.
    #[cfg(test)]
    fn cutoff_hz(&self) -> f32 {
        self.last_fc
    }

    /// Mono wah. `freq` 0–1 (auto base position), `sens` 0–1 (auto sweep), `q`,
    /// `mix`, `mode` (< 0.5 = auto envelope, ≥ 0.5 = **manual treadle**) and
    /// `position` 0–1 (the treadle position in manual mode — driven by an
    /// expression pedal / MIDI CC, or the knob).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn process(
        &mut self,
        x: f32,
        freq: f32,
        sens: f32,
        q: f32,
        mix: f32,
        mode: f32,
        position: f32,
    ) -> f32 {
        // Envelope follower: rectify the subsonic-filtered input, then smooth
        // with fast-attack / slow-release so the peak tracks the pick transient
        // and eases back down on the decay. The high-pass keeps a DC offset from
        // holding the wah open during silence.
        let rect = self.sc_hp.process(x).abs();
        let coeff = if rect > self.env { self.att } else { self.rel };
        self.env += coeff * (rect - self.env);

        // Peak centre: a manual treadle across the full wah range, or the auto
        // base position swept up by the envelope.
        let manual = mode >= 0.5;
        let target = if manual {
            let pos = position.clamp(0.0, 1.0);
            if param_changed(position, self.last_pos) {
                self.manual_hz = MAN_F_MIN * (MAN_F_MAX / MAN_F_MIN).powf(pos);
                self.last_pos = position;
            }
            self.manual_hz
        } else {
            if param_changed(freq, self.last_freq) {
                self.base_hz = F_MIN * (F_MAX / F_MIN).powf(freq.clamp(0.0, 1.0));
                self.last_freq = freq;
            }
            let sweep = ((self.env / DI_REF) * sens.clamp(0.0, 1.0) * SWEEP_OCT).exp2();
            self.base_hz * sweep
        }
        .clamp(120.0, self.sr * 0.45);
        self.fc.set(target);
        let fc = self.fc.step();
        #[cfg(test)]
        {
            self.last_fc = fc;
        }

        // Resonance: Q 1.5–6.5. Higher = a narrower, sharper quack.
        let q_val = 1.5 + q.clamp(0.0, 1.0) * 5.0;
        let k = 1.0 / q_val;

        // TPT state-variable filter (Zavalishin/Cytomic). `g = tan(π·fc/sr)` is the
        // only trig per sample; the bandpass tap is `v1`.
        let g = (PI * fc / self.sr).tan();
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        let v3 = x - self.ic2;
        let v1 = a1 * self.ic1 + a2 * v3;
        let v2 = self.ic2 + a2 * self.ic1 + a3 * v3;
        self.ic1 = 2.0 * v1 - self.ic1;
        self.ic2 = 2.0 * v2 - self.ic2;

        // The raw bandpass (`v1`) peaks at gain Q; `* k` normalises the peak to unity,
        // then a small fixed boost gives the resonant quack.
        let wet = v1 * k * WAH_BOOST;

        self.mix.set(mix.clamp(0.0, 1.0));
        let mix = self.mix.step();
        x * (1.0 - mix) + wet * mix
    }
}

#[cfg(test)]
mod tests {
    /// A calibrated DI (~-20 dBFS peak) must actually sweep the auto-wah. The
    /// old envelope assumed near-0 dBFS and moved the peak only a few percent.
    #[test]
    fn auto_wah_sweeps_on_a_calibrated_di() {
        let mut w = Wah::new(48_000.0);
        let (mut lo, mut hi) = (f32::MAX, 0.0f32);
        for i in 0..9_600 {
            let t = i as f32 / 48_000.0;
            let env = (-t * 8.0).exp();
            let x = 0.1 * env * (2.0 * PI * 220.0 * t).sin();
            w.process(x, 0.5, 0.55, 0.5, 1.0, 0.0, 0.5);
            if i > 240 {
                lo = lo.min(w.cutoff_hz());
                hi = hi.max(w.cutoff_hz());
            }
        }
        assert!(
            hi > lo * 1.5,
            "auto-wah barely swept: {lo:.0} -> {hi:.0} Hz"
        );
    }

    /// A DC offset on the raw input must not hold the auto-wah filter open.
    #[test]
    fn auto_wah_detector_ignores_dc_offset() {
        let mut w = Wah::new(48_000.0);
        for _ in 0..24_000 {
            w.process(0.15, 0.0, 1.0, 0.5, 1.0, 0.0, 0.5);
        }
        assert!(
            w.cutoff_hz() < F_MIN * 1.15,
            "DC offset parked auto-wah open at {} Hz (expected near {F_MIN} Hz)",
            w.cutoff_hz()
        );
    }

    /// A treadle jump (a MIDI CC step, or the knob) must not step the SVF's
    /// cutoff: at high Q a one-sample coefficient jump rings.
    #[test]
    fn a_treadle_jump_is_smoothed() {
        let mut w = Wah::new(48_000.0);
        for _ in 0..960 {
            w.process(0.05, 0.5, 0.0, 0.5, 1.0, 1.0, 0.0);
        }
        let heel = w.cutoff_hz();
        w.process(0.05, 0.5, 0.0, 0.5, 1.0, 1.0, 1.0);
        let after_one = w.cutoff_hz();
        for _ in 0..9_600 {
            w.process(0.05, 0.5, 0.0, 0.5, 1.0, 1.0, 1.0);
        }
        let settled = w.cutoff_hz();
        assert!(
            settled > heel * 5.0,
            "the treadle did not move: {heel} -> {settled}"
        );
        assert!(
            (after_one - heel).abs() < 0.2 * (settled - heel),
            "the cutoff jumped in one sample: {heel} -> {after_one} -> {settled}"
        );
    }

    use super::*;
    use std::f32::consts::PI;

    const SR: f32 = 48_000.0;

    fn rms(v: &[f32]) -> f64 {
        (v.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>() / v.len() as f64).sqrt()
    }

    /// Render a steady sine through the wah and return the settled tail, asserting
    /// finiteness along the way.
    fn render(f0: f32, amp: f32, freq: f32, sens: f32, q: f32, mix: f32) -> Vec<f32> {
        let mut w = Wah::new(SR);
        let n = SR as usize;
        let warmup = n / 4;
        let mut out = Vec::with_capacity(n - warmup);
        for i in 0..n {
            let x = (2.0 * PI * f0 * i as f32 / SR).sin() * amp;
            let y = w.process(x, freq, sens, q, mix, 0.0, 0.5);
            assert!(y.is_finite(), "wah non-finite at {i}");
            if i >= warmup {
                out.push(y);
            }
        }
        out
    }

    /// `mix = 0` must pass the dry signal through untouched.
    #[test]
    fn fully_dry_is_passthrough() {
        let mut w = Wah::new(SR);
        for n in 0..4000 {
            let x = (n as f32 * 0.021).sin() * 0.6;
            let y = w.process(x, 0.5, 0.5, 0.5, 0.0, 0.0, 0.5);
            assert!((y - x).abs() < 1e-6, "dry mix altered the signal at {n}");
        }
    }

    /// Extreme settings must stay finite and bounded — the resonant filter must not
    /// blow up even at max Q and a hot input.
    #[test]
    fn finite_and_bounded_under_extremes() {
        let mut w = Wah::new(SR);
        let mut max_abs = 0.0f32;
        for n in 0..(SR as usize) {
            let x = (2.0 * PI * 500.0 * n as f32 / SR).sin() * 0.9;
            let y = w.process(x, 0.8, 1.0, 1.0, 1.0, 0.0, 0.5);
            assert!(y.is_finite(), "non-finite at {n}");
            max_abs = max_abs.max(y.abs());
        }
        assert!(max_abs < 4.0, "wah output out of bounds: {max_abs}");
    }

    /// The FREQ knob must move the passband: as a static cocked wah (SENS 0), a high
    /// setting passes a high note far better than a low setting does, and vice versa
    /// for a low note — proving the resonant peak actually tracks the knob.
    #[test]
    fn freq_knob_moves_the_passband() {
        // A 1.6 kHz note: the peak is up near it at FREQ high, far below at FREQ low.
        let hi_note_lo = rms(&render(1600.0, 0.5, 0.05, 0.0, 0.5, 1.0));
        let hi_note_hi = rms(&render(1600.0, 0.5, 0.95, 0.0, 0.5, 1.0));
        assert!(
            hi_note_hi > hi_note_lo * 1.5,
            "FREQ up did not pass the high note more ({hi_note_hi:.4} vs {hi_note_lo:.4})"
        );
        // A 300 Hz note: the opposite — the low FREQ peak passes it far better.
        let lo_note_lo = rms(&render(300.0, 0.5, 0.05, 0.0, 0.5, 1.0));
        let lo_note_hi = rms(&render(300.0, 0.5, 0.95, 0.0, 0.5, 1.0));
        assert!(
            lo_note_lo > lo_note_hi * 1.5,
            "FREQ down did not pass the low note more ({lo_note_lo:.4} vs {lo_note_hi:.4})"
        );
    }

    /// The Q knob must sharpen the peak: a note an octave above the parked peak is
    /// attenuated more at high Q (narrower band) than at low Q.
    #[test]
    fn q_knob_sharpens_the_peak() {
        // Park the peak (SENS 0) low and probe an off-centre note above it.
        let off_centre_low_q = rms(&render(1400.0, 0.5, 0.2, 0.0, 0.1, 1.0));
        let off_centre_high_q = rms(&render(1400.0, 0.5, 0.2, 0.0, 0.95, 1.0));
        assert!(
            off_centre_low_q > off_centre_high_q * 1.3,
            "Q up did not narrow the band ({off_centre_high_q:.4} vs {off_centre_low_q:.4})"
        );
    }

    /// SENS turns it into an auto-wah: with sensitivity up, a calibrated-level
    /// attack must open the filter much further than a quiet one. Measured on the
    /// cutoff itself: the old output-ratio proxy inverted once the sweep range was
    /// corrected (the loud case opened *past* the probe note).
    #[test]
    fn sens_sweeps_the_peak_with_the_envelope() {
        let peak = |amp: f32| {
            let mut w = Wah::new(SR);
            let n = SR as usize;
            let mut hi = 0.0f32;
            for i in 0..n {
                let x = (2.0 * PI * 1200.0 * i as f32 / SR).sin() * amp;
                w.process(x, 0.1, 1.0, 0.5, 0.5, 0.0, 0.5);
                if i >= n / 4 {
                    hi = hi.max(w.cutoff_hz());
                }
            }
            hi
        };
        let loud = peak(0.1);
        let quiet = peak(0.01);
        assert!(
            loud > quiet * 1.5,
            "SENS did not sweep the peak with the envelope (loud {loud:.0} Hz vs quiet {quiet:.0} Hz)"
        );
    }

    /// Manual (treadle) mode parks the peak at POSITION and ignores the envelope.
    #[test]
    fn manual_mode_parks_the_peak_at_the_position() {
        let render_manual = |f0: f32, amp: f32, position: f32| {
            let mut w = Wah::new(SR);
            let n = SR as usize;
            let warmup = n / 4;
            let mut out = Vec::with_capacity(n - warmup);
            for i in 0..n {
                let x = (2.0 * PI * f0 * i as f32 / SR).sin() * amp;
                let y = w.process(x, 0.5, 0.0, 0.5, 1.0, 1.0, position);
                assert!(y.is_finite(), "wah non-finite at {i}");
                if i >= warmup {
                    out.push(y);
                }
            }
            out
        };
        // High note: passed better with the treadle up than down.
        let hi = |pos| rms(&render_manual(1800.0, 0.5, pos));
        assert!(
            hi(0.95) > hi(0.1) * 1.5,
            "manual high position did not open the wah for a high note"
        );
        // Low note: the reverse — the peak is parked down at the low position.
        let lo = |pos| rms(&render_manual(300.0, 0.5, pos));
        assert!(
            lo(0.1) > lo(0.95) * 1.5,
            "manual low position did not pass a low note"
        );
        // Manual mode is level-independent (no envelope tracking): output/input
        // ratio is the same loud vs quiet.
        let ratio = |amp: f32| rms(&render_manual(1000.0, amp, 0.6)) / amp as f64;
        assert!(
            (ratio(0.9) - ratio(0.05)).abs() < ratio(0.9) * 0.15,
            "manual mode still tracks the envelope"
        );
    }
}

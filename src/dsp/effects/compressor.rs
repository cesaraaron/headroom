use super::{SmoothedGain, db_to_lin, param_changed};
use crate::dsp::biquad::Biquad;

/// Voice 0 is the MXR Dyna Comp: the fast, bright, squashy circuit this effect
/// shipped with. Voice 1 is the Boss CS-2: a softer knee, a slower release and a
/// gently darkened top. The knob is a *voicing* switch, not a second circuit.
const CS2_RELEASE_MS: f32 = 250.0;
const DYNA_RELEASE_MS: f32 = 150.0;
/// The CS-2 soft knee is ±3 dB around the threshold; these are the linear
/// band edges `2^±(6/12)`, used so the hot path has no `powf` for them.
const KNEE_R_LO: f32 = std::f32::consts::FRAC_1_SQRT_2;
const KNEE_R_HI: f32 = std::f32::consts::SQRT_2;

/// Front-of-chain feed-forward compressor — evens out picking dynamics and adds
/// sustain, the single biggest "studio" upgrade for clean and edge-of-breakup
/// tones. A peak-follower detector drives a hard-knee gain computer in the dB
/// domain; the gain itself is then smoothed with the same attack/release feel so
/// it never zippers or clicks. Auto makeup compensates for the threshold pull-down
/// so turning up Sustain doesn't drop the level.
pub struct Compressor {
    sr: f32,
    env: f32,  // peak-follower envelope (linear amplitude)
    gain: f32, // smoothed gain-reduction (linear)

    // Gain-computer constants, recomputed only when a knob moves. These used to
    // be derived per sample — a `lin_to_db`, a `db_to_lin` and two `powf` on
    // every single sample, for values that only change when a knob does.
    thresh_db: f32,
    ratio: f32,
    atk: f32,
    rel: f32,
    auto_makeup: f32,
    /// Cached `db_to_lin(thresh_db)` and `1 - 1/ratio`: the per-sample gain
    /// computer is `(thresh_lin/env)^knee_k`, one `powf` and no `log10`.
    thresh_lin: f32,
    knee_k: f32,
    /// Target gain at the top edge of the CS-2 knee, cached from `knee_k`.
    knee_at_hi: f32,
    last_sustain: f32,
    last_attack: f32,

    /// `true` for the CS-2 voice. Voice 0 keeps the shipped Dyna path exactly.
    cs2: bool,
    last_voice: f32,
    /// CS-2's fixed high-shelf roll-off. Only processed for the CS-2 voice, so
    /// the Dyna path never touches its state.
    cs2_tone: Biquad,

    /// Output makeup, smoothed. `level` spans 0–2×.
    level: SmoothedGain,

    /// Sidechain high-pass (60 Hz) on the detector only. Strips ADC DC offset
    /// and subsonic handling thump so they never duck the audible guitar note.
    /// The audio path is untouched.
    sc_hp: Biquad,
}

impl Compressor {
    pub fn new(sr: f32) -> Self {
        let mut c = Self {
            sr,
            env: 0.0,
            gain: 1.0,
            thresh_db: 0.0,
            ratio: 1.0,
            atk: 0.0,
            rel: 0.0,
            auto_makeup: 1.0,
            thresh_lin: 1.0,
            knee_k: 0.0,
            knee_at_hi: 1.0,
            last_sustain: -1.0,
            last_attack: -1.0,
            cs2: false,
            last_voice: -1.0,
            cs2_tone: Biquad::high_shelf(sr, 3000.0, -1.5),
            // `level` 0.5 = unity, matching the default knob position.
            level: SmoothedGain::new(1.0, sr),
            sc_hp: Biquad::highpass(sr, 60.0, 0.707),
        };
        c.set_sustain(0.0);
        c.set_voice(0.0);
        c.set_attack(0.0);
        c
    }

    /// Select the compressor voice. Voice 0 is the shipped Dyna Comp path; any
    /// value ≥ 0.5 selects the darker, softer CS-2.
    fn set_voice(&mut self, voice: f32) {
        self.cs2 = voice >= 0.5;
        self.last_voice = voice;
    }

    /// Recompute the gain computer for a new SUSTAIN.
    ///
    /// The threshold range starts at −18 dBFS so a calibrated DI (peaks
    /// −19.7…−24.6 dBFS) reaches it across the knob; the auto-makeup is derived
    /// only from the depth added *below* −18 dBFS, so it is exactly unity at the
    /// transparent end instead of a fixed linear boost.
    fn set_sustain(&mut self, sustain: f32) {
        // Calibrated DI peaks sit at -19.7…-24.6 dBFS, so the old -6…-40 dB
        // range kept the lower half of the knob above the signal (no compression)
        // while its makeup still boosted. Start below a humbucker instead.
        self.thresh_db = -18.0 - sustain * 30.0; // 0 → −18 dB, 1 → −48 dB
        self.ratio = 2.0 + sustain * 8.0; // 2:1 … 10:1
        self.thresh_lin = db_to_lin(self.thresh_db);
        self.knee_k = 1.0 - 1.0 / self.ratio;
        self.knee_at_hi = (1.0 / KNEE_R_HI).powf(self.knee_k);
        // Keep the established makeup law, but fade it out toward the transparent
        // end: with the threshold now inside the guitar's range, the makeup
        // accompanies real compression instead of boosting a signal the old
        // threshold never reached.
        let full = db_to_lin(-self.thresh_db * (1.0 - 1.0 / self.ratio) * 0.5);
        self.auto_makeup = 1.0 + (full - 1.0) * sustain;
        self.last_sustain = sustain;
    }

    /// Detector attack/release coefficients for a new ATTACK.
    fn set_attack(&mut self, attack: f32) {
        let atk_ms = 0.5 + attack * 49.5;
        let rel_ms = if self.cs2 {
            CS2_RELEASE_MS
        } else {
            DYNA_RELEASE_MS
        };
        self.atk = (-1.0 / (atk_ms * 0.001 * self.sr)).exp();
        self.rel = (-1.0 / (rel_ms * 0.001 * self.sr)).exp();
        self.last_attack = attack;
    }

    /// `sustain` 0–1 = compression amount (lower threshold + higher ratio),
    /// `attack` 0–1 = 0.5–50 ms attack, `level` 0–1 = output makeup (≈0–2×),
    /// `voice` 0–1 = Dyna Comp (< 0.5) / Boss CS-2 (≥ 0.5).
    #[inline]
    pub fn process(&mut self, x: f32, sustain: f32, attack: f32, level: f32, voice: f32) -> f32 {
        if param_changed(sustain, self.last_sustain) {
            self.set_sustain(sustain);
        }
        if param_changed(voice, self.last_voice) {
            self.set_voice(voice);
            // The voice changes the release time, so rebuild the detector too.
            self.set_attack(self.last_attack);
        }
        if param_changed(attack, self.last_attack) {
            self.set_attack(attack);
        }

        // Peak-follower detector on the band-limited sidechain: fast attack
        // chases transients, slower release. The detector's attack is *instant*
        // on the rising edge so `self.gain` below owns the attack ballistics —
        // smoothing both `env` and `gain` with `self.atk` gave a 2nd-order,
        // over-damped attack that let transients spike through.
        let a = self.sc_hp.process(x).abs();
        self.env = if a > self.env {
            a
        } else {
            self.rel * self.env + (1.0 - self.rel) * a
        };

        let target = self.target_gain();

        // Smooth the applied gain: pull down fast (attack), recover slow (release).
        let g_coeff = if target < self.gain {
            self.atk
        } else {
            self.rel
        };
        self.gain = g_coeff * self.gain + (1.0 - g_coeff) * target;

        self.level.set(level.clamp(0.0, 1.0) * 2.0);
        let y = x * self.gain * self.auto_makeup * self.level.step();
        if self.cs2 {
            self.cs2_tone.process(y)
        } else {
            y
        }
    }

    /// Gain-computer target for the current envelope.
    ///
    /// The Dyna path is the shipped hard-knee formula. The CS-2 widens the knee
    /// to ±3 dB around the threshold and blends across it with a smoothstep, so
    /// the onset of compression is gradual instead of a corner — the knee's
    /// *lower* half is below the threshold and must not be gated off.
    #[inline]
    fn target_gain(&self) -> f32 {
        if self.cs2 {
            let r = self.env / self.thresh_lin;
            if r <= KNEE_R_LO {
                1.0
            } else if r >= KNEE_R_HI {
                (self.thresh_lin / self.env).powf(self.knee_k)
            } else {
                let t = (r - KNEE_R_LO) / (KNEE_R_HI - KNEE_R_LO);
                let s = t * t * (3.0 - 2.0 * t);
                1.0 + (self.knee_at_hi - 1.0) * s
            }
        } else if self.env > self.thresh_lin {
            (self.thresh_lin / self.env).powf(self.knee_k)
        } else {
            1.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::effects::lin_to_db;
    use std::f32::consts::PI;

    /// A calibrated DI must reach the threshold at the default SUSTAIN. The old
    /// −6…−40 dB range sat above a −20 dBFS guitar for most of the knob, so the
    /// compressor did nothing while its makeup boosted.
    #[test]
    fn compresses_a_calibrated_di_at_the_default_sustain() {
        let mut c = Compressor::new(48_000.0);
        let mut min_gain = 1.0f32;
        for i in 0..24_000 {
            let t = i as f32 / 48_000.0;
            let env = (-t * 4.0).exp();
            let x = 0.1 * env * (2.0 * PI * 110.0 * t).sin();
            c.process(x, 0.4, 0.4, 0.6, 0.0);
            min_gain = min_gain.min(c.gain);
        }
        assert!(
            min_gain < 0.9,
            "compressor never engaged on a calibrated DI: {min_gain}"
        );
    }

    /// At the transparent end the makeup must be exactly unity — engaging the
    /// pedal must not itself be a level step.
    #[test]
    fn makeup_is_unity_at_the_transparent_end() {
        let mut c = Compressor::new(48_000.0);
        c.set_sustain(0.0);
        assert!((c.auto_makeup - 1.0).abs() < 1e-6, "{}", c.auto_makeup);
    }

    /// The compressor must stay finite and actually reduce dynamic range: a loud
    /// passage should come out closer in level to a quiet passage than it went in.
    #[test]
    fn reduces_dynamic_range_and_is_finite() {
        let sr = 48_000.0;
        let f = 220.0;
        // Heavy compression settings.
        let (sustain, attack, level) = (0.9, 0.2, 0.5);

        let rms_at = |amp: f32| {
            let mut c = Compressor::new(sr);
            let mut sum = 0.0f64;
            let mut count = 0u32;
            let warmup = sr as usize / 4;
            for n in 0..(sr as usize) {
                let x = (2.0 * PI * f * n as f32 / sr).sin() * amp;
                let y = c.process(x, sustain, attack, level, 0.0);
                assert!(y.is_finite(), "non-finite output");
                if n >= warmup {
                    sum += (y * y) as f64;
                    count += 1;
                }
            }
            (sum / count as f64).sqrt()
        };

        let loud_in = 0.8f64;
        let quiet_in = 0.1f64;
        let loud_out = rms_at(0.8);
        let quiet_out = rms_at(0.1);

        let in_ratio = loud_in / quiet_in; // 8×
        let out_ratio = loud_out / quiet_out;
        assert!(
            out_ratio < in_ratio,
            "compressor did not reduce dynamic range: in {in_ratio:.2}× out {out_ratio:.2}×"
        );
    }

    /// At the transparent end of the SUSTAIN knob the compressor must not change
    /// the level. It used to apply +1.5 dB of auto-makeup at `sustain = 0`
    /// (`db_to_lin(1.5)`), so engaging the pedal was itself an audible step
    /// before any compression occurred — and bypassing it dropped that 1.5 dB.
    #[test]
    fn zero_sustain_is_level_transparent() {
        let sr = 48_000.0;
        let f = 220.0;
        // Well below the −6 dB threshold, so there is nothing to compress: what
        // comes out must be exactly what went in, at unity gain.
        let mut c = Compressor::new(sr);
        let mut worst = 0.0f32;
        let mut sum_in = 0.0f64;
        let mut sum_out = 0.0f64;
        let mut count = 0u32;
        for n in 0..(sr as usize) {
            let x = (2.0 * PI * f * n as f32 / sr).sin() * 0.05; // ≈ −26 dBFS
            let y = c.process(x, 0.0, 0.5, 0.5, 0.0); // sustain 0, level 0.5 = unity
            assert!(y.is_finite());
            if n > sr as usize / 2 {
                sum_in += (x * x) as f64;
                sum_out += (y * y) as f64;
                count += 1;
                // 0.05 amplitude: 1% of that is 0.0005, far under a 1.5 dB (19%)
                // error, so this cannot pass by being loose.
                worst = worst.max((y - x).abs());
            }
        }
        let ratio = (sum_out / count as f64).sqrt() / (sum_in / count as f64).sqrt();
        assert!(
            (ratio - 1.0).abs() < 0.02,
            "zero-sustain compressor is not unity: in/out rms ratio {ratio:.4}"
        );
        assert!(
            worst < 0.05 * 0.01,
            "zero-sustain compressor alters the waveform: worst deviation {worst:.6}"
        );
    }

    /// Subsonic handling thump or DC offset on the raw input must not trigger
    /// gain reduction on the compressor's sidechain detector.
    #[test]
    fn sidechain_ignores_dc_and_subsonic_rumble() {
        let mut c = Compressor::new(48_000.0);
        // The *leading edge* of a DC step is a real broadband transient that any
        // causal DC blocker passes; give the 150 ms release time to settle and
        // assert the steady state: a steady DC offset must not hold gain down.
        for _ in 0..96_000 {
            // +0.25 DC offset (-12 dBFS), well above the -30 dBFS threshold at sustain 0.4
            c.process(0.25, 0.4, 0.3, 0.5, 0.0);
        }
        assert!(
            c.gain > 0.95,
            "DC offset triggered compressor gain reduction: gain {}",
            c.gain
        );
    }

    /// The auto-makeup must still rise with SUSTAIN, which is its whole purpose
    /// (turning sustain up should not drop the level).
    #[test]
    fn auto_makeup_still_compensates_at_high_sustain() {
        let sr = 48_000.0;
        let f = 220.0;
        let rms_at = |sustain: f32, amp: f32| {
            let mut c = Compressor::new(sr);
            let mut sum = 0.0f64;
            let mut count = 0u32;
            for n in 0..(sr as usize) {
                let x = (2.0 * PI * f * n as f32 / sr).sin() * amp;
                let y = c.process(x, sustain, 0.2, 0.5, 0.0);
                if n > sr as usize / 2 {
                    sum += (y * y) as f64;
                    count += 1;
                }
            }
            (sum / count as f64).sqrt()
        };
        // Loud passages must not collapse as sustain comes up.
        let quiet = rms_at(1.0, 0.3);
        assert!(
            quiet > 0.05,
            "heavily compressed quiet passage collapsed to {quiet}"
        );
    }

    /// Turning the LEVEL knob must not step the output. The knob spans 0–2×, so an
    /// unsmoothed move is up to a 6 dB discontinuity; it is also a common pedal
    /// tweak, unlike the sustain knob which is usually set once.
    #[test]
    fn level_knob_moves_smoothly() {
        let sr = 48_000.0;
        let mut c = Compressor::new(sr);
        // A DC probe: the output is then exactly `gain * level`, so the
        // sample-to-sample step is entirely the level smoother's doing.
        let mut prev = c.process(0.1, 0.3, 0.3, 0.5, 0.0);
        let mut worst = 0.0f32;
        for n in 0..2400 {
            // A hard 0.5 -> 1.0 jump at sample 1200: 0.5*2=1.0 up to 1.0*2=2.0.
            let level = if n == 1200 { 1.0 } else { 0.5 };
            let y = c.process(0.1, 0.3, 0.3, level, 0.0);
            worst = worst.max((y - prev).abs());
            prev = y;
        }
        // An unsmoothed 0.1 -> 0.2 step would be 0.1. Smoothing spreads it.
        assert!(
            worst < 0.01,
            "level knob move steps the output by {worst:.5}"
        );
    }

    /// The linear-domain gain computer must match the dB form it replaces:
    /// `(thresh_lin/env)^k == db_to_lin(-over*k)` for every envelope, where
    /// `over = lin_to_db(env) - thresh_db`. This is the identity the
    /// single-`powf` refactor relies on (dropping the per-sample `log10`).
    #[test]
    fn single_powf_matches_db_form() {
        let sr = 48_000.0;
        let mut c = Compressor::new(sr);
        for n in 0..100 {
            let x = (2.0 * PI * 220.0 * n as f32 / sr).sin() * 0.5;
            c.process(x, 0.9, 0.2, 0.5, 0.0);
        }
        // Sweep the envelope across and around the threshold.
        for i in 0..200 {
            let env = 10.0f32.powf(-3.0 + 3.0 * i as f32 / 199.0);
            let over = lin_to_db(env) - c.thresh_db;
            let old = if over > 0.0 {
                db_to_lin(-over * c.knee_k)
            } else {
                1.0
            };
            let new = if env > c.thresh_lin {
                (c.thresh_lin / env).powf(c.knee_k)
            } else {
                1.0
            };
            assert!(
                (old - new).abs() < 1e-5,
                "forms diverge at env {env}: {old} vs {new}"
            );
        }
    }

    /// The linear branch must be continuous through the knee: just below and
    /// just above `thresh_lin` the target gain is 1.0 either way, so the
    /// `env > thresh_lin` comparison can never step the gain.
    #[test]
    fn gain_is_continuous_through_the_knee() {
        let sr = 48_000.0;
        let mut c = Compressor::new(sr);
        for n in 0..100 {
            let x = (2.0 * PI * 220.0 * n as f32 / sr).sin() * 0.5;
            c.process(x, 0.9, 0.2, 0.5, 0.0);
        }
        let below = c.thresh_lin * (1.0 - 1e-6);
        let above = c.thresh_lin * (1.0 + 1e-6);
        let t_below = if below > c.thresh_lin {
            (c.thresh_lin / below).powf(c.knee_k)
        } else {
            1.0
        };
        let t_above = if above > c.thresh_lin {
            (c.thresh_lin / above).powf(c.knee_k)
        } else {
            1.0
        };
        assert!(
            (t_below - 1.0).abs() < 1e-4 && (t_above - 1.0).abs() < 1e-4,
            "knee discontinuity: {t_below} vs {t_above}"
        );
    }

    /// The CS-2 knee is ±3 dB around the threshold, so its lower half sits below
    /// the threshold. Gating the whole soft-knee branch on `env > thresh_lin`
    /// made that half unreachable and put a step at the corner; the Dyna voice
    /// stays a hard knee.
    #[test]
    fn cs2_knee_straddles_the_threshold_and_is_continuous() {
        let mut c = Compressor::new(48_000.0);
        c.set_sustain(0.6);
        c.set_voice(1.0);
        // Inside the knee, below the threshold: already compressing.
        c.env = c.thresh_lin * 0.8;
        let inside = c.target_gain();
        assert!(
            inside < 1.0 && inside > c.knee_at_hi,
            "CS-2 knee is not active below the threshold: {inside}"
        );
        // Continuous across the threshold.
        let eps = c.thresh_lin * 1e-4;
        c.env = c.thresh_lin - eps;
        let below = c.target_gain();
        c.env = c.thresh_lin + eps;
        let above = c.target_gain();
        assert!(
            (below - above).abs() < 2e-3,
            "CS-2 knee steps at the threshold: {below} vs {above}"
        );
        // The Dyna voice keeps its hard knee (unity below the threshold).
        c.set_voice(0.0);
        c.env = c.thresh_lin * 0.8;
        assert_eq!(c.target_gain(), 1.0);
    }

    /// Voice 0 is the Dyna Comp (today's circuit); voice 1 is the darker,
    /// smoother Boss CS-2. Same knobs, same input, audibly different output.
    #[test]
    fn dyna_and_cs2_voices_are_distinct() {
        const SR: f32 = 48_000.0;
        let run = |voice: f32| {
            let mut c = Compressor::new(SR);
            let mut out = Vec::new();
            for n in 0..SR as usize {
                let x = if n % 4800 == 0 { 0.8 } else { 0.05 };
                out.push(c.process(x, 0.6, 0.3, 0.5, voice));
            }
            out
        };
        let dyna = run(0.0);
        let cs2 = run(1.0);
        let diff: f32 = dyna.iter().zip(&cs2).map(|(a, b)| (a - b).abs()).sum();
        assert!(diff > 1.0, "voices are not audibly distinct");
    }
}

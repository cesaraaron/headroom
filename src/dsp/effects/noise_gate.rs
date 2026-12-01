use super::{db_to_lin, param_changed};
use crate::dsp::biquad::Biquad;

/// Downward gate that mutes the signal once it drops below the threshold —
/// silences amp hiss and hum between notes without chopping sustain.
///
/// A peak envelope follower drives a smoothed open/closed gain, and the
/// RELEASE knob sets a **hold** time: how long the gate stays open after the
/// signal falls below the threshold before it starts to close. Without the
/// hold, a gate on a picked note closes in the gap before the reverb tail has
/// even started, which is the "chompy" complaint every gate has.
pub struct NoiseGate {
    envelope: f32,
    gain: f32,
    /// Samples of hold left before the gate may begin closing. Reset whenever
    /// the signal is above the threshold.
    hold_left: f32,
    /// Sample rate, to convert the knob's milliseconds into samples.
    sr: f32,
    attack_coeff: f32,
    release_coeff: f32,
    /// Gain-ramp coefficient for the gate *opening*.
    open_coeff: f32,
    /// Gain-ramp coefficient for the gate *closing*, once the hold has expired.
    close_coeff: f32,
    /// Last threshold knob position; the linear threshold below is recomputed
    /// only when this moves (per-sample `powf` for a knob-rate value).
    last_threshold: f32,
    /// Last RELEASE position; the close-ramp coefficient follows it.
    last_release: f32,
    /// Cached `db_to_lin((threshold - 1.0) * 80.0)`.
    threshold_lin: f32,
    /// Whether the gate is currently in the open state (with the 6 dB lower
    /// close threshold), so a note decaying through the band stays open.
    is_open: bool,
    /// Sidechain band-pass on the *detector* only — 120 Hz high-pass rejects
    /// 50/60 Hz mains hum and subsonic handling thump, the 4.5 kHz low-pass
    /// rejects ultrasonic interface noise. The audio path is untouched, so the
    /// guitar's low E fundamental is never cut.
    sc_hp: Biquad,
    sc_lp: Biquad,
}

/// Release knob travel → hold time. The 10 ms floor keeps a low setting from
/// chopping; 500 ms covers a long ring-out.
const HOLD_MIN_MS: f32 = 10.0;
const HOLD_RANGE_MS: f32 = 490.0;

/// Gain ramps, as time constants. Both are long enough that a gate transition
/// is not a hard cut on a non-zero waveform — the old opening coefficient was
/// 0.9, a **0.21 ms** time constant, which gated a pick transient as hard as a
/// switch and clicked on every note. A real gate opens in roughly 0.5–2 ms.
const OPEN_MS: f32 = 1.0;
/// Close ramp bounds. The old fixed 5 ms chopped a decaying low note inside a
/// single cycle of the low E (12 ms); it now scales with RELEASE.
const CLOSE_MIN_MS: f32 = 15.0;
const CLOSE_RANGE_MS: f32 = 135.0;

/// One-pole coefficient for a one-pole smoother with time constant `ms`.
#[inline]
fn smoother(ms: f32, sr: f32) -> f32 {
    (-1.0 / (ms * 0.001 * sr)).exp()
}

/// Close threshold relative to the open threshold, once the gate is open:
/// 0.5 is −6 dB. Without it, the detector's 2·f0 ripple on a low E made the
/// gate chatter and close ~6 dB early on a decaying note.
const HYSTERESIS_RATIO: f32 = 0.5;

impl NoiseGate {
    pub fn new(sr: f32) -> Self {
        Self {
            envelope: 0.0,
            // Start closed: opening on the first sample leaked ~20 ms of noise.
            gain: 0.0,
            hold_left: 0.0,
            sr,
            // Detector: ~1 ms attack so a pick transient is caught immediately,
            // and a *fast* release so the level estimate tracks the note rather
            // than ringing on. 25 ms is slow enough to hold across the 6.07 ms
            // half-period of an 82.4 Hz low E (a 10 ms release drooped ~5 dB and
            // rippled at 2·f0) and still fast enough that the gate's response is
            // set by the HOLD below, which the RELEASE knob drives — with a much
            // slower detector release the hold is dead, because the envelope
            // takes hundreds of ms to fall and the hold timer is already expired
            // before the gate is even allowed to start closing.
            attack_coeff: smoother(1.0, sr),
            release_coeff: smoother(25.0, sr),
            open_coeff: smoother(OPEN_MS, sr),
            close_coeff: smoother(CLOSE_MIN_MS, sr),
            last_threshold: -1.0,
            last_release: -1.0,
            threshold_lin: 1.0,
            is_open: false,
            sc_hp: Biquad::highpass(sr, 120.0, 0.707),
            sc_lp: Biquad::lowpass(sr, 4_500.0, 0.707),
        }
    }

    #[inline]
    pub fn process(&mut self, sample: f32, threshold: f32, release: f32) -> f32 {
        // Detector feed is band-limited: hum, DC and ultrasonic hash never reach
        // the envelope follower, so they cannot hold the gate open or bias it.
        let sc = self.sc_lp.process(self.sc_hp.process(sample));
        let abs = sc.abs();
        let coeff = if abs > self.envelope {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.envelope = coeff * self.envelope + (1.0 - coeff) * abs;

        // threshold 0.0–1.0 maps to -80 dB–0 dB. Cached: the knob moves at
        // control rate, so recompute the `powf` only when it does.
        if param_changed(threshold, self.last_threshold) {
            self.threshold_lin = db_to_lin((threshold - 1.0) * 80.0);
            self.last_threshold = threshold;
        }
        let threshold_lin = self.threshold_lin;
        if param_changed(release, self.last_release) {
            // The close ramp scales with RELEASE: 15 ms at the bottom, 150 ms at
            // the top, so a decaying note is not chopped inside one cycle.
            let close_ms = CLOSE_MIN_MS + release.clamp(0.0, 1.0) * CLOSE_RANGE_MS;
            self.close_coeff = smoother(close_ms, self.sr);
            self.last_release = release;
        }

        // Hold: while the signal is above the threshold the timer is reloaded
        // and the gate is open. Below it, the timer counts down; the gate only
        // starts closing once it expires.
        let max_hold = (HOLD_MIN_MS + release.clamp(0.0, 1.0) * HOLD_RANGE_MS) * 0.001 * self.sr;
        // Hysteresis: opening needs the threshold, closing needs 6 dB less, so
        // the detector's ripple near the threshold cannot chatter the gate and a
        // decaying note rides its tail all the way down instead of being cut at
        // the open threshold.
        let open = if self.is_open {
            self.envelope >= threshold_lin * HYSTERESIS_RATIO
        } else {
            self.envelope >= threshold_lin
        };
        self.is_open = open;
        if open {
            // `hold_left` counts samples, so convert the knob's milliseconds.
            self.hold_left = max_hold;
        } else if self.hold_left > 0.0 {
            self.hold_left -= 1.0;
        }
        // A RELEASE turned down while the gate is closed must shorten the hold
        // immediately instead of leaving a stale long countdown.
        self.hold_left = self.hold_left.min(max_hold);
        let target = if self.hold_left > 0.0 { 1.0 } else { 0.0 };

        // Smooth the gain so a transition is a ramp, not a step.
        let gain_coeff = if target > self.gain {
            self.open_coeff
        } else {
            self.close_coeff
        };
        self.gain = gain_coeff * self.gain + (1.0 - gain_coeff) * target;

        sample * self.gain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    const SR: f32 = 48_000.0;

    /// A freshly constructed gate must be closed. Starting open leaked the first
    /// ~20 ms of amp hiss before the envelope had a chance to close it.
    #[test]
    fn a_fresh_gate_starts_closed() {
        let mut g = NoiseGate::new(SR);
        let y = g.process(0.001, 0.6, 0.5);
        assert!(y.abs() < 1e-4, "gate leaked its first sample: {y}");
    }

    /// The close ramp follows RELEASE. The old fixed 5 ms ramp chopped a decaying
    /// low note within one cycle; at RELEASE 0 the new ramp is 15 ms.
    #[test]
    fn the_close_ramp_follows_release() {
        let mut g = NoiseGate::new(SR);
        for _ in 0..4_800 {
            g.process(0.5, 0.5, 0.0);
        }
        let mut n = 0;
        while g.gain > 0.1 && n < 48_000 {
            g.process(0.0, 0.5, 0.0);
            n += 1;
        }
        assert!(n > 1_500, "gate closed in {n} samples: too abrupt");
    }

    /// A loud tone above the threshold must pass; a quiet tone below it must be
    /// gated down to near silence. Output stays finite throughout.
    #[test]
    fn passes_loud_and_gates_quiet() {
        let rms_at = |amp: f32| {
            let mut ng = NoiseGate::new(SR);
            let mut sum = 0.0f64;
            let warmup = SR as usize / 4;
            let mut count = 0u32;
            for n in 0..(SR as usize) {
                let x = (2.0 * PI * 220.0 * n as f32 / SR).sin() * amp;
                let y = ng.process(x, 0.4, 0.3);
                assert!(y.is_finite());
                if n >= warmup {
                    sum += (y * y) as f64;
                    count += 1;
                }
            }
            (sum / count as f64).sqrt()
        };

        let loud = rms_at(0.5);
        let quiet = rms_at(0.0005);
        assert!(loud > 0.1, "gate closed on a loud signal: {loud}");
        assert!(
            quiet < loud * 0.1,
            "gate failed to attenuate quiet signal: {quiet}"
        );
    }

    /// Opening the gate must be a ramp, not a hard cut. A gate that opens
    /// instantly multiplies a non-zero pick transient by a step and clicks.
    ///
    /// **The probe is a constant, not a tone**, and that is load-bearing. A
    /// 220 Hz tone's own slew is 0.023 of its amplitude per sample, the same
    /// order as the step under test, so the measurement ends up dominated by
    /// the probe and the two cases look identical — measured 0.0230 for both a
    /// 0.21 ms and a 1 ms opening ramp. A constant has zero slew, so the only
    /// sample-to-sample step is the gate's own.
    #[test]
    fn opening_the_gate_does_not_click() {
        let mut ng = NoiseGate::new(SR);
        // Sit closed on silence so the gain has decayed to zero.
        for _ in 0..(SR as usize / 2) {
            ng.process(0.0, 0.4, 0.3);
        }
        let amp = 0.8f32;
        let mut prev = 0.0f32;
        let mut worst = 0.0f32;
        for _ in 0..2400 {
            let y = ng.process(amp, 0.4, 0.3);
            assert!(y.is_finite());
            worst = worst.max((y - prev).abs());
            prev = y;
        }
        // A hard gate jumps the full `amp` in one sample. Measured on this rig:
        // the old 0.21 ms opening ramp peaks at 0.0800 of the signal amplitude
        // (exactly `amp * (1 - 0.9)`, as a one-pole should), a 1 ms ramp at
        // ~0.0168. The bound sits between the two.
        assert!(
            worst < amp * 0.03,
            "gate opening clicks: worst sample step {worst:.4} on a {amp} signal"
        );
    }

    /// The RELEASE knob is a hold time: the gate must stay open for a while
    /// after the signal drops below the threshold, and longer when the knob is
    /// higher. This is the behaviour the old code computed into `release_ms`
    /// and then discarded with `let _ =`.
    #[test]
    fn release_knob_is_a_hold_time() {
        // The gate's output is `input * gain`, so the hold has to be observed
        // with a small *sub-threshold* probe rather than silence — with a zero
        // input the output is zero whatever the gain is doing. The probe is
        // below the threshold, so it does not itself re-open the gate.
        let threshold = 0.4f32;
        let probe = 0.0005f32;
        assert!(
            db_to_lin((threshold - 1.0) * 80.0) > probe * 4.0,
            "probe too loud"
        );

        let hold_ms = |release: f32| {
            let mut ng = NoiseGate::new(SR);
            // Present a loud note so the hold timer is fully loaded.
            for n in 0..(SR as usize / 4) {
                let x = (2.0 * PI * 220.0 * n as f32 / SR).sin() * 0.5;
                ng.process(x, threshold, release);
            }
            // Go quiet. The probe reveals the gain while staying under the
            // threshold, so the hold is free to run down.
            let mut last_open = 0usize;
            for n in 0..(SR as usize) {
                let y = ng.process(probe, threshold, release);
                if y > probe * 0.05 {
                    last_open = n;
                }
            }
            last_open as f32 / (SR / 1000.0)
        };

        let fast = hold_ms(0.0);
        let slow = hold_ms(1.0);
        assert!(
            slow > fast * 2.0,
            "RELEASE knob does not change the hold time: {fast:.1} ms vs {slow:.1} ms"
        );
        // The knob's documented hold range is 10–500 ms, and the close ramp now
        // follows the knob too (15–150 ms, to 5% of the probe), so the measured
        // value is the hold plus most of that ramp. Allow headroom on both sides.
        assert!(
            fast > 5.0 && slow < 1_200.0,
            "hold time out of the intended range: {fast:.1}..{slow:.1} ms"
        );
    }

    /// The cached linear threshold must track the knob: computed on first use
    /// and recomputed if and only if the knob moved. A stale cache gates the
    /// wrong signal, so the invalidation contract is pinned directly.
    #[test]
    fn threshold_change_takes_effect_without_stale_cache() {
        let mut ng = NoiseGate::new(SR);
        assert_eq!(
            ng.last_threshold, -1.0,
            "cache must start invalid so first use computes it"
        );
        let loud = |n: usize| (2.0 * PI * 220.0 * n as f32 / SR).sin() * 0.5;

        // Threshold 0.0 = −80 dB: populates the cache and passes a loud tone.
        for n in 0..1000 {
            ng.process(loud(n), 0.0, 0.3);
        }
        assert_eq!(ng.last_threshold, 0.0, "first process must populate cache");
        assert!(
            (ng.threshold_lin - db_to_lin(-80.0)).abs() < 1e-9,
            "cached threshold wrong: {}",
            ng.threshold_lin
        );
        let mut sum = 0.0f64;
        for n in 1000..13000 {
            let y = ng.process(loud(n), 0.0, 0.3);
            assert!(y.is_finite());
            sum += (y * y) as f64;
        }
        let pass_rms = (sum / 12000.0).sqrt();
        assert!(pass_rms > 0.1, "gate closed on loud signal: {pass_rms}");

        // Threshold 1.0 = 0 dB: the cache must follow and gate the same tone.
        // Hold (~157 ms at release 0.3) plus the 5 ms close ramp must expire
        // before measuring.
        for n in 13000..61000 {
            let y = ng.process(loud(n), 1.0, 0.3);
            assert!(y.is_finite());
        }
        assert_eq!(ng.last_threshold, 1.0, "cache must follow the knob");
        let mut sum = 0.0f64;
        for n in 61000..73000 {
            let y = ng.process(loud(n), 1.0, 0.3);
            sum += (y * y) as f64;
        }
        let gated_rms = (sum / 12000.0).sqrt();
        assert!(
            gated_rms < pass_rms * 0.1,
            "stale threshold: gated {gated_rms:.4} vs pass {pass_rms:.4}"
        );
    }

    /// Sidechain band-pass filtering: a 50 Hz mains hum and a 440 Hz guitar note
    /// at the exact same amplitude must not drive the detector equally. The
    /// 120 Hz–4.5 kHz sidechain filter attenuates 50 Hz hum so the gate can
    /// stay closed on hum while opening on a guitar note of the same level.
    #[test]
    fn sidechain_rejects_mains_hum_and_dc_relative_to_guitar_band() {
        let threshold = 0.50f32; // -40 dB => 0.01 linear
        let amp = 0.012f32; // just above 0.01: opens on 440 Hz, rejected at 50 Hz / DC

        let mut on_hum = NoiseGate::new(SR);
        for n in 0..(SR as usize / 2) {
            // 50 Hz hum + 0.05 DC offset
            let x = 0.05 + (2.0 * PI * 50.0 * n as f32 / SR).sin() * amp;
            on_hum.process(x, threshold, 0.2);
        }
        assert!(
            on_hum.gain < 0.1,
            "gate false-triggered on 50 Hz hum + DC: gain {}",
            on_hum.gain
        );

        let mut on_note = NoiseGate::new(SR);
        for n in 0..(SR as usize / 2) {
            let x = (2.0 * PI * 440.0 * n as f32 / SR).sin() * amp;
            on_note.process(x, threshold, 0.2);
        }
        assert!(
            on_note.gain > 0.9,
            "gate failed to open on 440 Hz note at same amplitude: gain {}",
            on_note.gain
        );
    }

    /// Once a picked note opens the gate, 6 dB of hysteresis keeps it open
    /// while the note decays between `threshold_lin` and `0.5 * threshold_lin`,
    /// whereas a signal that never crossed the open threshold stays closed.
    /// A gate on the low E must not chatter on the detector's 2·f0 ripple.
    ///
    /// The detector sidechain is band-limited (120 Hz–4.5 kHz), so the probe is a
    /// **real guitar low E**: the 82.4 Hz fundamental plus its 2nd/3rd harmonics,
    /// which is what a band-limited detector actually sees. A pure 82.4 Hz sine
    /// (no harmonics) is attenuated 7.4 dB by the 120 Hz corner and cannot stand
    /// in for a plucked note here.
    ///
    /// Note the **source** amplitude here is ~1.4× the open threshold; the
    /// 120 Hz sidechain high-pass attenuates the fundamental, so what the
    /// *detector* sees is ~0.75× the open threshold (just above the −6 dB close
    /// threshold). This pins the hurdle that keeps a decaying low E open.
    #[test]
    fn hysteresis_keeps_decaying_harmonic_low_e_open() {
        const F0: f32 = 82.41;
        let threshold = 0.5f32; // -40 dB => threshold_lin = 0.01
        let thresh_lin = db_to_lin((threshold - 1.0) * 80.0);
        let low_e = |n: usize| {
            let w = |k: f32| (2.0 * PI * F0 * k * n as f32 / SR).sin();
            w(1.0) * 0.45 + w(2.0) * 0.35 + w(3.0) * 0.20
        };
        // Signal at ~0.75 * thresh_lin as seen by the band-limited detector
        // (-2.5 dB below the open threshold, above the -6 dB close threshold).
        let sustain_amp = thresh_lin * 1.4;

        // 1. From silence, a signal at `sustain_amp` must NOT open the gate.
        let mut from_closed = NoiseGate::new(SR);
        for n in 0..(SR as usize / 2) {
            from_closed.process(low_e(n) * sustain_amp, threshold, 0.0);
        }
        assert!(
            from_closed.gain < 0.05,
            "gate opened below threshold from silence: gain {}",
            from_closed.gain
        );

        // 2. After a picked note opens the gate, decaying to `sustain_amp` on low E
        //    must keep the gate fully open long past the hold time.
        let mut from_open = NoiseGate::new(SR);
        for n in 0..(SR as usize / 10) {
            from_open.process(low_e(n) * (thresh_lin * 4.0), threshold, 0.0);
        }
        for n in 0..(SR as usize / 2) {
            from_open.process(low_e(n) * sustain_amp, threshold, 0.0);
        }
        assert!(
            from_open.gain > 0.95,
            "gate choked decaying low-E sustain inside hysteresis band: gain {}",
            from_open.gain
        );
    }
}

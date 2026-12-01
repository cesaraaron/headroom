use super::{
    AMP_MAX, AmpKnob, Amplifier, Bloom, Cached, FrontEnd, GlobalNfb, MASTER_DRIVE_REF, PowerOs,
    SpeakerLoad, SupplyRipple, ToneCache, VoiceBalance, split_gain,
};
use crate::dsp::biquad::Biquad;
use crate::dsp::oversample::Oversampler8;

/// Warhead front-panel controls, in the order `process` decodes them.
/// `6.0 / pregain_max` puts the top of the gain knob well past the stage's clipping
/// rail, so the knob spans clean to slammed on every model.
/// Global negative feedback around the power stage -- a Warhead is the most
/// "modern" amp in the bank, with the least loop and the widest LF corner.
const NFB_BETA: f32 = 0.3;
const NFB_LF_CORNER: f32 = 300.0;

const PREAMP_GAIN_COEFF: f32 = 6.0 / 238.0;

/// The final op-amp limiter's share of the preamp gain. Fixed, as before: this
/// stage is a safety rail, not a gain stage, and its job is to catch the peaks
/// the two gain stages ahead of it produced.
const RAIL_LIMITER_GAIN: f32 = 2.2;

pub const KNOBS: &[AmpKnob] = &[
    AmpKnob {
        label: "GAIN",
        slug: "gain",
        default: 0.75,
    },
    AmpKnob {
        label: "BASS",
        slug: "bass",
        default: 1.0,
    },
    AmpKnob {
        label: "MID",
        slug: "mid",
        default: 0.0,
    },
    AmpKnob {
        label: "TREBLE",
        slug: "treble",
        default: 0.65,
    },
    AmpKnob {
        label: "PRESENCE",
        slug: "presence",
        default: 0.40,
    },
    AmpKnob {
        label: "MASTER",
        slug: "master",
        default: 0.55,
    },
];

/// Randall Warhead solid-state amp simulation.
///
/// Signal path:
///   DC block → input HP → [8× OS: FET + HP + BJT + HP + rail clip] → active tone stack → presence → stiff power section
///
/// Character:
///   • 8× oversampling through all three gain stages keeps aliasing inaudible
///   • Asymmetric FET waveshaper adds subtle even harmonics
///   • A touch of dynamic bloom keeps the otherwise stiff solid-state feel responsive
///   • Two inter-stage HPs (195 Hz and 285 Hz) tighten the solid-state response
///   • Presence knob (user-adjustable shelf at 5 kHz)
pub struct Randall {
    sr: f32,
    front: FrontEnd,
    os: Oversampler8,
    os_power: PowerOs,
    /// Global NFB around the power stage, with a fixed divider (the master is a
    /// pre-phase-inverter volume, not part of the loop).
    nfb: GlobalNfb,
    /// The power stage's previous output — the divider reads this.
    pf_out: f32,
    // Pre-clip HP at 8× rate — the Warhead's tight solid-state input coupling
    pre_clip_hp: Biquad,
    // Inter-stage HPs at 8× rate
    stage_hp_1: Biquad,
    stage_hp_2: Biquad,
    // Power section subsonic cut (base rate, 4th-order = two cascaded biquads).
    // Prevents the output tanh distorting sub-bass and strips the inaudible
    // difference-tone "fart" a low power chord generates, while the 70 Hz corner
    // leaves the 82 Hz low-E fundamental essentially intact.
    power_hp: Biquad,
    power_hp2: Biquad,
    bloom: Bloom,
    // Load-only envelope follower for the supply ripple (silicon ballistics:
    // 0.5 ms attack, 80 ms release, like the Mesa). The rails stay stiff —
    // this feeds NOTHING but the ripple below, never a gain computer.
    envelope: f32,
    // 120 Hz mains ripple on the rail scale (ghost-note sidebands), shallowest
    // of the set: a solid-state supply barely breathes.
    ripple: SupplyRipple,
    // Active tone stack (base rate)
    bass_shelf: Biquad,
    mid_peak: Biquad,
    treble_shelf: Biquad,
    tone_cache: ToneCache,
    // Presence (base rate)
    presence_shelf: Biquad,
    presence_cache: Cached,
    // Structural voicing balance (base rate): restore low-mid body (the tight
    // solid-state input + power high-passes gut the low E) and tame the upper-mid
    // tilt, so notes stay even in level across the neck.
    voice: VoiceBalance,
    // Speaker impedance interaction (static — stiff rails, high damping factor).
    speaker: SpeakerLoad,
}

impl Randall {
    /// Retune the speaker load for the selected cabinet (see
    /// [`SpeakerLoad::set_load`]).
    pub fn set_load(&mut self, load: (f32, f32)) {
        self.speaker.set_load(load.0, load.1);
    }

    pub fn new(sr: f32) -> Self {
        let sr8 = sr * 8.0;
        let mut r = Self {
            sr,
            // 75 Hz input HP: tighter than tube amps (60 Hz) but doesn't cut 82 Hz low-E
            front: FrontEnd::new(sr, 75.0),
            os: Oversampler8::new(sr),
            os_power: PowerOs::new(sr),
            nfb: GlobalNfb::new(sr, NFB_BETA, NFB_LF_CORNER),
            pf_out: 0.0,
            // Warhead pre-clip HP: 55 Hz — tighter than Marshall/Mesa but below 82 Hz
            pre_clip_hp: Biquad::highpass(sr8, 55.0, 0.707),
            // After FET stage: 195 Hz. The old 500 Hz corner sat above the
            // fundamental of most fretted notes and buried the note under high
            // harmonics. This keeps the note's body while cutting enough low-mid in
            // the cascade for tight, percussive palm mutes (the post-stack `body`
            // shelf restores the steady low-mid level for sustained notes).
            stage_hp_1: Biquad::highpass(sr8, 195.0, 0.707),
            // After BJT stage: 285 Hz (driver-stage coupling) — the chug-tightening
            // cut, matched by the body shelf corner so sustained notes stay even.
            stage_hp_2: Biquad::highpass(sr8, 285.0, 0.707),
            // Output stage HP at 70 Hz, cascaded → 24 dB/oct. Lets the 82 Hz
            // fundamental through while hard-killing the sub-bass fart below it.
            power_hp: Biquad::highpass(sr, 55.0, 0.707),
            power_hp2: Biquad::highpass(sr, 55.0, 0.707),
            bloom: Bloom::new(sr, 8.0, 50.0),
            envelope: 0.0,
            ripple: SupplyRipple::new(sr, 120.0, 0.02),
            bass_shelf: Biquad::low_shelf(sr, 80.0, 0.0),
            mid_peak: Biquad::peak_eq(sr, 500.0, 0.4, 0.0),
            treble_shelf: Biquad::high_shelf(sr, 4500.0, 0.0),
            tone_cache: ToneCache::new(),
            presence_shelf: Biquad::high_shelf(sr, 5000.0, 3.0),
            presence_cache: Cached::new(),
            voice: VoiceBalance::new(sr, 260.0, 8.5, 800.0, -4.0),
            // Tight 8×12 resonance ~90 Hz, modest and static (no rectifier sag).
            speaker: SpeakerLoad::new(sr, 90.0, 1.0, 0.05, 0.0, 0.8, 0.35),
        };
        r.update_tone_stack(0.5, 0.3, 0.75);
        r.update_presence(0.5);
        r
    }

    fn update_tone_stack(&mut self, bass: f32, mid: f32, treble: f32) {
        self.bass_shelf
            .set_low_shelf(self.sr, 80.0, (bass - 0.5) * 30.0);
        self.mid_peak
            .set_peak_eq(self.sr, 500.0, 0.4, (mid - 0.5) * 24.0);
        self.treble_shelf
            .set_high_shelf(self.sr, 4500.0, (treble - 0.5) * 30.0);
    }

    fn update_presence(&mut self, presence: f32) {
        // Randall presence at 5 kHz (glassy solid-state top end), +3 dB at noon → ±6 dB range
        let gain_db = 3.0 + (presence - 0.5) * 12.0;
        self.presence_shelf.set_high_shelf(self.sr, 5000.0, gain_db);
    }
}

impl Amplifier for Randall {
    fn set_load(&mut self, load: (f32, f32)) {
        self.speaker.set_load(load.0, load.1);
    }

    /// Drop state that must not survive a model switch: the preamp and power
    /// stage oversampler histories, and the NFB's last sample. The rectifier-sag
    /// envelope is deliberately *not* reset (see AGENTS.md).
    fn reset_switch_state(&mut self) {
        self.os.reset();
        self.os_power.reset();
        self.pf_out = 0.0;
    }

    #[inline]
    fn process(&mut self, sample: f32, knobs: &[f32; AMP_MAX]) -> f32 {
        let gain = knobs[0];
        let bass = knobs[1];
        let mid = knobs[2];
        let treble = knobs[3];
        let presence = knobs[4];
        let master = knobs[5];

        if self.tone_cache.changed(bass, mid, treble) {
            self.update_tone_stack(bass, mid, treble);
        }
        if self.presence_cache.changed(presence) {
            self.update_presence(presence);
        }

        let x = self.front.process(sample);

        let pregain = 1.0 + gain * 238.0;
        // The bloom is kept light and fast so the Randall does not carry the
        // previous note's attack into the next hit, keeping each note's attack
        // consistent.
        let bias = self.bloom.follow(x) * 0.022;

        // ── 8× oversampled nonlinear section ──────────────────────────────────
        // The BJT and rail stages are kept a little milder so the 3rd–7th
        // harmonics do not overpower the fundamental. The gain split is still
        // more aggressive than the tube amps, which preserves the Randall's
        // buzzy, solid-state edge without over-squaring the waveform.
        // The gain split depends only on the knob, so compute it once per sample
        // rather than 8x inside the oversampled loop.
        let (k1, k2) = split_gain(PREAMP_GAIN_COEFF * pregain, pregain, 0.2568, 0.7);
        let up = self.os.upsample(x);
        let mut down = [0.0f32; 8];
        for (o, &u) in down.iter_mut().zip(up.iter()) {
            let u = self.pre_clip_hp.process(u); // cut sub-bass before FET stage
            // Explicit gain staging, same discipline as `TubeClip::stage`: a
            // designed small-signal voltage gain per stage and a ceiling set by
            // each clipper rather than by the drive. All three Warhead curves have
            // unit small-signal slope, so unlike the tube stages there is no
            // insertion loss to divide out here.
            let s = fet_clip_asym((u + bias) * k1);
            let s = self.stage_hp_1.process(s);
            let s = bjt_clip(s * k2);
            let s = self.stage_hp_2.process(s);
            // The rail stage stays at a moderate drive so it adds grit rather than
            // turning the third clipper into a second brickwall over the BJT.
            *o = rail_clip(s * RAIL_LIMITER_GAIN);
        }
        let x = self.os.downsample(down);
        // ── end oversampled section ───────────────────────────────────────────

        let x = self.bass_shelf.process(x);
        let x = self.mid_peak.process(x);
        let x = self.treble_shelf.process(x);
        let x = self.presence_shelf.process(x);
        // Structural voicing balance: restore low-mid body, tame the upper-mid tilt.
        let x = self.voice.process(x);

        // Load follower for the supply ripple only (silicon ballistics). The
        // rails stay stiff — this envelope feeds the ripple below and no gain
        // computer anywhere, so there is no sag compression by construction.
        let abs_x = x.abs();
        let coeff = if abs_x > self.envelope {
            1.0 - (-1.0 / (0.0005 * self.sr)).exp()
        } else {
            1.0 - (-1.0 / (0.080 * self.sr)).exp()
        };
        self.envelope += coeff * (abs_x - self.envelope);
        // 120 Hz mains ripple scales the rail (ghost-note sidebands), fading
        // out as the load unloads at idle. Rails stiff: base scale is 1.0.
        let supply = self.ripple.gain(1.0, self.envelope);

        // The solid-state power section uses stiff rails and no sag. The drive is
        // kept slightly below the raw rail-clip level so the stage stays punchy
        // without flattening every pick transient. The HP before the clipper also
        // keeps the output stage from distorting sub-bass. The rail tanh runs at
        // 8× like the tube power stages — base-rate clipping here folded
        // harmonics back as harshness.
        let x = self.power_hp.process(x);
        // The master drives the power stage's input (real master-volume behaviour)
        // before the rail clip, so backing it off lightens the drive.
        let drive = (master / MASTER_DRIVE_REF).clamp(0.0, 2.0);
        // The divider runs per oversampled sample inside the loop, so its only
        // delay is one high-rate sample rather than the FIR's ~11 base samples.
        // The Warhead has a dedicated PRESENCE pot; it must drive the divider,
        // not TREBLE.
        let out = self.os_power.shape_closed_loop(
            x * drive,
            &mut self.nfb,
            presence,
            &mut self.pf_out,
            None,
            |u| (u * 1.85).tanh() * 0.5997 * supply,
        );
        let x = out;
        let x = self.speaker.process(x, 0.0);
        // Second subsonic stage after the tanh: the clipper regenerates a low
        // difference-tone "fart" from the chord's intervals; strip it here.
        let x = self.power_hp2.process(x);

        // Output trim: 1.10 holds the Randall ~+4 dB above the tube family on
        // the amp-only probe — the known exception. Do NOT "fix" it by lowering:
        // the trim also sets the cab drive operating point (SpeakerDrive
        // breakup + mic saturation), and starving it buries E2's fundamental
        // under overtones (`fundamental_is_not_buried_under_overtones`) and
        // breaks the DS-chain level match. Re-tuning it means re-tuning the cab.
        // The master's level is in the power-amp input scale above.
        x * MASTER_DRIVE_REF * 0.9068
    }
}

/// Asymmetric FET saturation.
///
/// f(x) = x / sqrt(1 + x²) — smooth approach to ±1, softer than tanh.
/// Negative half uses a 1.08× input scale and a matching 1/1.08 output scale to
/// simulate FET pinch-off asymmetry (lower negative rail) while keeping unity
/// small-signal slope on both sides of zero.
#[inline]
fn fet_clip_asym(x: f32) -> f32 {
    if x >= 0.0 {
        x / (1.0 + x * x).sqrt()
    } else {
        const SCALE: f32 = 1.08;
        const RAIL: f32 = 1.0 / SCALE;
        let x2 = x * SCALE;
        RAIL * x2 / (1.0 + x2 * x2).sqrt()
    }
}

/// BJT transistor clip — standard tanh, harder knee than FET.
#[inline]
fn bjt_clip(x: f32) -> f32 {
    x.tanh()
}

/// Op-amp rail limiter — hard clip with a soft knee above 0.85.
///
/// The knee is deliberately not instant so the limiter adds a rounded
/// transition instead of snapping every pick transient straight to the rail.
/// That keeps the attack crest from collapsing into a choked, palm-muted
/// sound and preserves the solid-state bite.
#[inline]
fn rail_clip(x: f32) -> f32 {
    let lim = 0.85_f32;
    let abs_x = x.abs();
    if abs_x <= lim {
        x
    } else {
        let excess = abs_x - lim;
        let knee = excess / (1.0 + excess * 5.0);
        x.signum() * (lim + knee * (1.0 - lim))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The FET curve must keep unity small-signal slope on both sides of zero;
    /// the old 1.08× input scale without an output scale rectified quiet signals.
    #[test]
    fn fet_clip_slopes_match_at_the_origin() {
        let h = 1e-4;
        let slope = |x: f32| (fet_clip_asym(x + h) - fet_clip_asym(x - h)) / (2.0 * h);
        let (positive, negative) = (slope(1e-3), slope(-1e-3));
        assert!(
            (positive - negative).abs() < 1e-3,
            "slope kink at the origin: {positive} vs {negative}"
        );
    }
}

# Output Chain & Sustain Remediation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate hidden cycle-rate limiter modulation, backing-track intermodulation/ducking, recorded-take start-offset misalignment, blind `LIM`/`GR` metering, and premature sustain cutoff in `NoiseGate` and `Mesa`.

**Architecture:** We add a 15 ms peak-hold window and inner-corner gain application to `Limiter` so sustained low notes (down to 73–82 Hz) never sawtooth-modulate or overshoot into the 4× hard clamp; expose `DspChain::take_gr_db()` and combine program + mix gain reduction for truthful UI `LIM`/`GR` metering; normalize backing-track imports by 4× true peak and set `MIX_HEADROOM` to −5.0 dB so full-scale guitar + backing track sits strictly below the mix limiter knee (`0.0 dB` GR); stamp `player_track.start = start_frame` on newly captured takes; and add 6 dB hysteresis to `NoiseGate` while relaxing `Mesa`'s inter-stage high-passes so low notes sustain naturally.

**Tech Stack:** Rust 1.96+, cargo test, fidelity harness (`examples/fidelity_render.rs`).

**Spec:** `docs/superpowers/specs/2026-11-22-output-sustain-audit-design.md`

## Global Constraints

- Minimum Rust 1.96+; `cargo fmt --all -- --check` and `cargo clippy --all-targets --all-features -- -D warnings` must pass with zero warnings.
- **No heap allocations or blocking on the audio thread.** All limiter, gate, and audio-callback changes must use fixed scalar fields or preallocated buffers.
- `process_block_matches_per_sample` in `src/dsp/mod.rs` and `amps_are_loudness_matched` (`0.0650 ± 0.0010` mid-band RMS) in `src/dsp/amp/mod.rs` must continue to pass.
- After DSP changes that alter preset renders (`Limiter` peak-hold/corner gain and `NoiseGate` hysteresis), regenerate `docs/fidelity/baseline-synth-48k.toml` and verify `--check` passes.

## Review Focus

1. **Asymmetric 82.4 Hz low-E sustained note into `Limiter`:** Positive peak `+1.8`, negative peak `-0.9` (once per 12.13 ms period) must produce `clamp_hits == 0` and `< 0.005` peak-to-peak gain ripple across a period once settled (pinned in Task 1).
2. **Solo guitar limiting visibility when `mix_limiter` is below knee:** When `chain.master_limiter` reduces gain (`chain_gr < 0.0`) while `mix_gr == 0.0`, `combined_gr_db` must report the negative dB reduction so `LIM` and `gr_db` reflect program limiting (pinned in Task 1).
3. **Full-scale guitar (`0.891`) + `-6 dBFS` true-peak backing track (`0.5012`) in `output_stage`:** Must pass through `mix_limiter` with `take_gr_db() == 0.0` (zero gain reduction, zero intermodulation) and output peak `<= MIX_CEILING` (pinned in Task 2).
4. **Mastered backing track with inter-sample overs (e.g., 12 kHz tone at 45° phase):** `PracticeUi::normalize_import` must bound the 4× true peak to `≤ db_to_lin(-6.0) + 1e-3`, not merely the base-rate sample peak (pinned in Task 2).
5. **Raw take recorded at non-zero timeline playhead (`start_frame > 0`):** `PracticeUi::poll_capture` must install the `PlayerTrack` into the engine with `player_track.start == start_frame`, not `0` (pinned in Task 3).

---

### Task 1: `Limiter` Sustain Peak-Hold, Inner-Corner Gain & `DspChain::take_gr_db` Telemetry

**Files:**
- Modify: `src/dsp/limiter.rs:25-195, 197-269`
- Modify: `src/dsp/mod.rs:1980-1995`
- Modify: `src/audio/mod.rs:800-840, 1115-1135`

**Interfaces:**
- Produces:
  - `DspChain::take_gr_db(&mut self) -> f32` in `src/dsp/mod.rs`
  - `combined_gr_db(chain_gr: f32, take_gr: f32, mix_gr: f32) -> f32` in `src/audio/mod.rs`

- [ ] **Step 1: Write the failing tests in `src/dsp/limiter.rs` and `src/audio/mod.rs`**

In `src/dsp/limiter.rs` (inside `mod tests`), add:
```rust
    /// An asymmetric 82.41 Hz low-E note (positive peak +1.8, negative half
    /// scaled by 0.5, period 12.13 ms) must not droop its detector envelope
    /// between positive peaks, must not modulate `gain` at 82 Hz once settled,
    /// and must never fire the 4x safety clamp.
    #[test]
    fn asymmetric_low_e_sustain_has_no_cycle_ripple_or_clamp_hits() {
        let sr = 48_000.0;
        let mut lim = Limiter::new(sr);
        let mut settled_min = 1.0f32;
        let mut settled_max = 0.0f32;
        for i in 0..48_000 {
            let t = i as f32 / sr;
            let s = (2.0 * std::f32::consts::PI * 82.41 * t).sin();
            let x = if s >= 0.0 { s * 1.8 } else { s * 0.9 };
            lim.process(x, x);
            if i >= 24_000 {
                settled_min = settled_min.min(lim.gain);
                settled_max = settled_max.max(lim.gain);
            }
        }
        assert_eq!(
            lim.clamp_hits, 0,
            "asymmetric low-E triggered {} hard-clamp hits",
            lim.clamp_hits
        );
        assert!(
            settled_max - settled_min < 0.005,
            "limiter gain modulated across 82.4 Hz cycle: min {settled_min:.4}, max {settled_max:.4}"
        );
    }
```

In `src/audio/mod.rs` (inside `mod tests`), add:
```rust
    #[test]
    fn combined_gr_reports_program_limiting_even_when_mix_limiter_is_open() {
        let mut chain = crate::dsp::DspChain::new(SR, std::sync::Arc::new(crate::dsp::Params::new()));
        for i in 0..4_800 {
            let x = (2.0 * std::f32::consts::PI * 110.0 * i as f32 / SR).sin() * 0.8;
            let _ = chain.process(x);
        }
        let chain_gr = chain.take_gr_db();
        assert!(chain_gr < -0.5, "hot guitar did not engage chain master_limiter: {chain_gr}");
        let total = super::combined_gr_db(chain_gr, 0.0, 0.0);
        assert!(
            (total - chain_gr).abs() < 1e-6,
            "combined_gr_db hid program limiting: {total} vs {chain_gr}"
        );
        let stacked = super::combined_gr_db(-2.0, -3.5, -1.0);
        assert!((stacked - -4.5).abs() < 1e-6, "expected worst program + mix GR: {stacked}");
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib asymmetric_low_e_sustain_has_no_cycle_ripple_or_clamp_hits combined_gr_reports_program_limiting`
Expected: FAIL (`DspChain::take_gr_db` and `combined_gr_db` not defined; `asymmetric_low_e_sustain_has_no_cycle_ripple_or_clamp_hits` fails with `settled_max - settled_min > 0.05` and `clamp_hits > 0`).

- [ ] **Step 3: Implement `HOLD_MS` and inner-corner gain in `src/dsp/limiter.rs`, `DspChain::take_gr_db` in `src/dsp/mod.rs`, and `combined_gr_db` in `src/audio/mod.rs`**

1. In `src/dsp/limiter.rs`:
   - Add `const HOLD_MS: f32 = 15.0;` (holds peaks across a full 12.13 ms low-E / 13.6 ms drop-D period before exponential release begins).
   - Add `hold_samples: usize` and `hold_left: usize` to `struct Limiter`, initialized in `with_ceiling` to `hold_samples: (sr * HOLD_MS / 1000.0).round() as usize, hold_left: 0`, and reset `self.hold_left = 0;` in `Limiter::reset()`.
   - In `Limiter::process`:
     ```rust
     if peak >= self.env {
         self.env = peak;
         self.hold_left = self.hold_samples;
     } else if self.hold_left > 0 {
         self.hold_left -= 1;
     } else {
         self.env *= self.env_release;
     }
     ```
   - In `Limiter::process`, apply `self.gain` inside `corner_l` and `corner_r` closures rather than on the input argument to `corner_l.process`:
     ```rust
     let ceil = self.ceiling;
     let g = self.gain;
     let mut hit = false;
     let yl = self.corner_l.process(self.delay_l[self.pos], |u| {
         let ug = u * g;
         let c = ug.clamp(-ceil, ceil);
         hit = hit || c < ug || c > ug;
         c
     });
     let yr = self.corner_r.process(self.delay_r[self.pos], |u| {
         let ug = u * g;
         let c = ug.clamp(-ceil, ceil);
         hit = hit || c < ug || c > ug;
         c
     });
     ```
2. In `src/dsp/mod.rs`:
   - Add to `impl DspChain`:
     ```rust
     /// Gain reduction applied by this chain's master-bus limiter since the
     /// last read, in dB (≤ 0.0; 0.0 when open).
     pub fn take_gr_db(&mut self) -> f32 {
         self.master_limiter.take_gr_db()
     }
     ```
3. In `src/audio/mod.rs`:
   - Add pure helper:
     ```rust
     #[inline]
     fn combined_gr_db(chain_gr: f32, take_gr: f32, mix_gr: f32) -> f32 {
         chain_gr.min(take_gr) + mix_gr
     }
     ```
   - In `InputState::on_input` (`src/audio/mod.rs:1120`), replace `let mix_gr = self.mix_limiter.take_gr_db();` with:
     ```rust
     let chain_gr = self.chain.take_gr_db();
     let take_gr = if self.take_bus_idle {
         0.0
     } else {
         self.take_chain.take_gr_db()
     };
     let mix_gr = self.mix_limiter.take_gr_db();
     let total_gr = combined_gr_db(chain_gr, take_gr, mix_gr);
     self.levels.gr_db.store(total_gr, Relaxed);
     if total_gr < 0.0 {
         self.limit_indicator = 1.0;
     }
     ```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --lib dsp::limiter::tests audio::tests`
Expected: PASS (all limiter and audio unit tests pass).

- [ ] **Step 5: Commit**

```bash
git add src/dsp/limiter.rs src/dsp/mod.rs src/audio/mod.rs
git commit -m "fix(limiter): add 15ms low-frequency peak hold, inner-corner gain, and program GR telemetry"
```

---

### Task 2: Non-Ducking `MIX_HEADROOM` (−5 dB), Frame-Atomic Ring Push & 4× True-Peak Import Normalization

**Files:**
- Modify: `src/audio/mod.rs:109-116, 806-836, 1344-1358, 1841-1865`
- Modify: `src/ui/practice.rs:532-558`

**Interfaces:**
- Consumes: `Oversampler4` from `crate::dsp::oversample::Oversampler4`
- Produces: `MIX_HEADROOM = 0.562_341_3` (`-5.0 dB`) in `src/audio/mod.rs`; 4× true-peak `PracticeUi::normalize_import` in `src/ui/practice.rs`

- [ ] **Step 1: Write the failing tests in `src/audio/mod.rs` and `src/ui/practice.rs`**

In `src/audio/mod.rs` (`mod tests`), update `a_hot_backing_is_not_ducked_under_the_guitar` to assert **zero** gain reduction (`gr == 0.0`) on full-scale guitar (`MIX_CEILING`) + `-6 dBFS` backing (`0.5`):
```rust
    #[test]
    fn a_hot_backing_is_not_ducked_under_the_guitar() {
        const GUITAR: f32 = MIX_CEILING;
        const BACKING: f32 = 0.5;
        let mut lim = stage();
        let mut worst = 0.0f32;
        for _ in 0..(lim.latency() + 4_800) {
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
```

In `src/ui/practice.rs` (`mod tests`), add a test verifying that `normalize_import` bounds 4× inter-sample true peaks (a 12 kHz sine sampled at 45° phase whose sample peaks are `0.707 * A` while its true peak is `A`):
```rust
    #[test]
    fn normalize_import_bounds_intersample_true_peak() {
        let sr = 48_000.0;
        let samples: Vec<f32> = (0..2_000)
            .map(|i| {
                (2.0 * std::f32::consts::PI * 12_000.0 * i as f32 / sr
                    + std::f32::consts::FRAC_PI_4)
                    .sin()
                    * 0.9
            })
            .collect();
        let mut track = PlayerTrack {
            l: samples.clone(),
            r: samples,
            start: 0,
        };
        PracticeUi::normalize_import(&mut track);
        let target = crate::dsp::effects::db_to_lin(IMPORT_PEAK_DBFS);
        let mut os = crate::dsp::oversample::Oversampler4::new(sr);
        let mut true_peak = 0.0f32;
        for &x in &track.l {
            for &u in &os.upsample(x) {
                true_peak = true_peak.max(u.abs());
            }
        }
        assert!(
            true_peak <= target + 1e-3,
            "import true peak {true_peak:.4} exceeded target {target:.4} (-6 dBFS)"
        );
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib a_hot_backing_is_not_ducked_under_the_guitar normalize_import_bounds_intersample_true_peak`
Expected: FAIL (`a_hot_backing_is_not_ducked_under_the_guitar` fails because `(0.891 + 0.5) * 0.631 = 0.878 > 0.864` produces `gr ≈ -0.14 dB`; `normalize_import_bounds_intersample_true_peak` fails because sample-peak normalization leaves true peak at `0.501 * sqrt(2) ≈ 0.708`).

- [ ] **Step 3: Implement `-5.0 dB` `MIX_HEADROOM`, frame-atomic ring push in `src/audio/mod.rs`, and 4× true-peak `normalize_import` in `src/ui/practice.rs`**

1. In `src/audio/mod.rs`:
   - Update `MIX_HEADROOM` (`src/audio/mod.rs:115`) and its doc comments (and `AGENTS.md:56` / `docs/guide.md` if `-4 dB` is cited):
     ```rust
     const MIX_HEADROOM: f32 = 0.562_341_3; // −5 dB
     ```
     (`(0.891 + 0.5012) * 0.5623413 = 0.783 < 0.86427`, leaving `0.86 dB` of clean margin below the limiter knee so `mix_limiter` stays at `0.0 dB` GR when playing full-scale guitar over a backing track).
   - In `InputState::on_input_chunk` (`src/audio/mod.rs:1344-1358`), guard the multi-channel push so a full ring drops a whole stereo frame rather than a single channel sample:
     ```rust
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
     ```
2. In `src/ui/practice.rs:537-557`:
   - Update `PracticeUi::normalize_import` to measure the max over both raw samples and 4× oversampled phases (`Oversampler4::new(48_000.0)`):
     ```rust
     fn normalize_import(track: &mut PlayerTrack) {
         let mut os_l = crate::dsp::oversample::Oversampler4::new(48_000.0);
         let mut os_r = crate::dsp::oversample::Oversampler4::new(48_000.0);
         let mut peak = 0.0f32;
         for &x in &track.l {
             peak = peak.max(x.abs());
             for &u in &os_l.upsample(x) {
                 peak = peak.max(u.abs());
             }
         }
         for &x in &track.r {
             peak = peak.max(x.abs());
             for &u in &os_r.upsample(x) {
                 peak = peak.max(u.abs());
             }
         }
         if peak <= 1e-6 {
             return;
         }
         let target = crate::dsp::effects::db_to_lin(IMPORT_PEAK_DBFS);
         let gain = (target / peak).clamp(0.25, 4.0);
         if (gain - 1.0).abs() < 1e-6 {
             return;
         }
         for x in &mut track.l {
             *x *= gain;
         }
         for x in &mut track.r {
             *x *= gain;
         }
     }
     ```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --lib audio::tests ui::practice::tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/audio/mod.rs src/ui/practice.rs AGENTS.md docs/guide.md
git commit -m "fix(audio): set -5dB mix headroom for zero backing ducking and 4x true-peak import normalization"
```

---

### Task 3: Recorded Take Start-Offset Alignment in `PracticeUi::poll_capture`

**Files:**
- Modify: `src/ui/practice.rs:649-706`

**Interfaces:**
- Consumes: `CaptureState::start_frame` (`AtomicU64`), `PlayerTrack::start` (`usize`)
- Produces: `player_track.start = start_frame` on captured takes before `engine.install_track`

- [ ] **Step 1: Write the failing test in `src/ui/practice.rs`**

In `src/ui/practice.rs` (`mod tests`), add a helper or test verifying that a captured `PlayerTrack` receives `start_frame` from `CaptureState`:
```rust
    #[test]
    fn stamp_captured_track_sets_player_track_start_frame() {
        let mut track = PlayerTrack {
            l: vec![0.25; 480],
            r: vec![0.25; 480],
            start: 0,
        };
        stamp_captured_track(&mut track, 24_000);
        assert_eq!(
            track.start, 24_000,
            "captured PlayerTrack must play back at its captured start_frame, not 0"
        );
    }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --lib stamp_captured_track_sets_player_track_start_frame`
Expected: FAIL (`stamp_captured_track` not defined).

- [ ] **Step 3: Implement `stamp_captured_track` and wire it in `PracticeUi::poll_capture` (`src/ui/practice.rs:649-705`)**

In `src/ui/practice.rs`:
1. Define:
   ```rust
   #[inline]
   fn stamp_captured_track(track: &mut PlayerTrack, start_frame: usize) {
       track.start = start_frame;
   }
   ```
2. In `PracticeUi::poll_capture` (`src/ui/practice.rs:649-665`), change `let Some(player_track) = result.track` to `let Some(mut player_track) = result.track` and call `stamp_captured_track(&mut player_track, start_frame);` immediately after `let start_frame = capture.start_frame.load(Relaxed) as usize;`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --lib ui::practice::tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/ui/practice.rs
git commit -m "fix(practice): set player_track.start to captured start_frame on take finalize"
```

---

### Task 4: Maximize Sustain in `NoiseGate` (6 dB Hysteresis & 25 ms Detector Release) and `Mesa` Low-String Inter-Stage HPs

**Files:**
- Modify: `src/dsp/effects/noise_gate.rs:11-32, 55-131`
- Modify: `src/dsp/amp/mesa.rs:140-146, 315`
- Modify: `docs/fidelity/baseline-synth-48k.toml`

**Interfaces:**
- Produces:
  - `NoiseGate` with `HYSTERESIS_RATIO = 0.5` (−6 dB close threshold once open) and `25.0 ms` detector release
  - `Mesa` with `stage_hp_1 = 160.0 Hz`, `stage_hp_2 = 240.0 Hz`, and re-matched output trim so `amps_are_loudness_matched` holds at `0.0650 ± 0.0010` and E2 300 ms pluck sustain beats the dry DI

- [ ] **Step 1: Write the failing tests in `src/dsp/effects/noise_gate.rs` and `src/dsp/amp/mod.rs`**

In `src/dsp/effects/noise_gate.rs` (`mod tests`), add:
```rust
    /// Once a picked note opens the gate, 6 dB hysteresis keeps the gate open
    /// while the note decays between `threshold_lin` and `0.5 * threshold_lin`,
    /// whereas a sub-threshold noise floor starting from silence stays closed.
    #[test]
    fn hysteresis_keeps_decaying_sustain_open_6db_below_open_threshold() {
        let threshold = 0.5f32; // -40 dB => threshold_lin = 0.01
        let thresh_lin = db_to_lin((threshold - 1.0) * 80.0);
        // Signal at 0.75 * thresh_lin (-2.5 dB below open threshold, above -6 dB close threshold).
        let sustain_amp = thresh_lin * 0.75;

        // 1. From silence, a signal at `sustain_amp` must NOT open the gate.
        let mut from_closed = NoiseGate::new(SR);
        for n in 0..(SR as usize / 2) {
            let x = (2.0 * PI * 82.41 * n as f32 / SR).sin() * sustain_amp;
            from_closed.process(x, threshold, 0.0);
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
            let x = (2.0 * PI * 82.41 * n as f32 / SR).sin() * (thresh_lin * 4.0);
            from_open.process(x, threshold, 0.0);
        }
        for n in 0..(SR as usize / 2) {
            let x = (2.0 * PI * 82.41 * n as f32 / SR).sin() * sustain_amp;
            from_open.process(x, threshold, 0.0);
        }
        assert!(
            from_open.gain > 0.95,
            "gate choked decaying low-E sustain inside hysteresis band: gain {}",
            from_open.gain
        );
    }
```

In `src/dsp/amp/mod.rs` (`mod tests`), add:
```rust
    /// On a plucked low E2 (82.41 Hz), every driven amp model (including Mesa)
    /// must sustain at least as well as the dry DI at 300 ms (compression adds
    /// sustain rather than acting as an expander).
    #[test]
    fn mesa_e2_pluck_sustains_at_least_as_long_as_dry_di() {
        let mut amp = Mesa::new(SR);
        amp.set_load(CabModel::Mesa.speaker_load());
        let knobs = standard_knobs(AmpModel::Mesa, 0.65, 0.50, 0.45, 0.65, 0.50, 0.50);
        // Settle
        for _ in 0..(SR as usize / 4) {
            amp.process(0.0, &knobs);
        }
        let n = (SR * 0.5) as usize;
        let mut di = vec![0.0f32; n];
        let mut out = vec![0.0f32; n];
        for i in 0..n {
            let t = i as f32 / SR;
            // Pluck with decaying upper harmonics, matching amp_analysis.
            let attack = (t / 0.003).min(1.0);
            let mut s = 0.0f32;
            for k in 1..=6 {
                let tau = 0.18 / (k as f32).powf(0.85);
                s += (1.0 / k as f32)
                    * (-t / tau).exp()
                    * (2.0 * PI * 82.41 * k as f32 * t).sin();
            }
            let x = 0.25 * attack * s;
            di[i] = x;
            out[i] = amp.process(x, &knobs);
        }
        let win = (SR * 0.020) as usize;
        let i_20ms = (SR * 0.020) as usize;
        let i_300ms = (SR * 0.300) as usize;
        let di_drop_db = 20.0 * (rms(&di[i_300ms..i_300ms + win]) / rms(&di[i_20ms..i_20ms + win])).log10();
        let out_drop_db = 20.0 * (rms(&out[i_300ms..i_300ms + win]) / rms(&out[i_20ms..i_20ms + win])).log10();
        assert!(
            out_drop_db >= di_drop_db,
            "Mesa E2 sustain collapsed faster than dry DI: {out_drop_db:.2} dB vs DI {di_drop_db:.2} dB"
        );
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib hysteresis_keeps_decaying_sustain_open_6db_below_open_threshold mesa_e2_pluck_sustains_at_least_as_long_as_dry_di`
Expected: FAIL (`hysteresis_keeps_decaying_sustain_open_6db_below_open_threshold` fails with `from_open.gain < 0.05`; `mesa_e2_pluck_sustains_at_least_as_long_as_dry_di` fails because `Mesa` drops faster than the dry DI).

- [ ] **Step 3: Implement `NoiseGate` hysteresis (`src/dsp/effects/noise_gate.rs`) and `Mesa` inter-stage HP & trim adjustment (`src/dsp/amp/mesa.rs`)**

1. In `src/dsp/effects/noise_gate.rs`:
   - Add `const HYSTERESIS_RATIO: f32 = 0.5;` (−6 dB close threshold relative to open threshold).
   - Add `is_open: bool` to `struct NoiseGate`, initialized to `false` in `NoiseGate::new`.
   - Change `release_coeff: smoother(10.0, sr)` to `release_coeff: smoother(25.0, sr)` in `NoiseGate::new` so low E (82.4 Hz) does not droop between half-cycles.
   - In `NoiseGate::process`:
     ```rust
     let open = if self.is_open {
         self.envelope >= threshold_lin * HYSTERESIS_RATIO
     } else {
         self.envelope >= threshold_lin
     };
     self.is_open = open;
     ```
2. In `src/dsp/amp/mesa.rs`:
   - Lower `stage_hp_1` from `225.0` to `160.0` (`Biquad::highpass(sr8, 160.0, 0.707)`) and `stage_hp_2` from `320.0` to `240.0` (`Biquad::highpass(sr8, 240.0, 0.707)`).
   - Adjust the final output trim scalar in `Mesa::process` (`src/dsp/amp/mesa.rs:315`) so `amps_are_loudness_matched` in `src/dsp/amp/mod.rs` remains within `0.0650 ± 0.0010` mid-band RMS.
3. Regenerate `docs/fidelity/baseline-synth-48k.toml`:
   Run: `cargo run --release --example fidelity_render -- --write-baseline docs/fidelity/baseline-synth-48k.toml`

- [ ] **Step 4: Run full test suite and fidelity check to verify everything passes**

Run:
- `cargo test`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo fmt --all -- --check`
- `cargo run --release --example fidelity_render -- --check docs/fidelity/baseline-synth-48k.toml`
Expected: PASS on all commands.

- [ ] **Step 5: Commit**

```bash
git add src/dsp/effects/noise_gate.rs src/dsp/amp/mesa.rs src/dsp/amp/mod.rs docs/fidelity/baseline-synth-48k.toml
git commit -m "fix(dsp): add 6dB noise-gate hysteresis, fix Mesa low-E sustain, and update baseline"
```

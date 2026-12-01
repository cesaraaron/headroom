# Pro-Audio DSP & Signal Chain Hardening Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Upgrade `headroom`'s input conditioning, dynamics detectors, oversampling topology, drive pedal anti-aliasing, tube amp grid/cathode physics, rotary/reverb crossovers, and speaker-cabinet excursion modeling to match commercial flagship audio processors (Neural DSP / Line 6 Helix / Fractal Axe-Fx III).

**Architecture:** We proceed in 7 self-contained, independently testable chunks ordered from input capture to final output stage. Each task preserves real-time audio-thread invariants (zero heap allocations, zero blocking, preserved filter states across blocks) and includes exact TDD unit tests plus instructions for verifying or updating the offline fidelity harness (`docs/fidelity/baseline-synth-48k.toml`) whenever a DSP voicing/topology improvement intentionally changes the rendered waveform.

**Tech Stack:** Rust (1.96+), `cpal`, `rtrb`, custom zero-allocation DSP primitives (`src/dsp/*`).

**Spec:** `docs/superpowers/specs/2026-11-30-pro-audio-dsp-review-design.md`

## Global Constraints

- Minimum Rust version: `1.96+`.
- **No heap allocations on the audio thread:** never introduce `Vec::push`, `Box::new`, `vec!`, or resizing inside `process` / `process_block` / `on_input`.
- **No blocking on the audio thread:** use lock-free atomics (`Relaxed`) and pre-allocated state structs.
- **Biquad state preservation:** always use in-place `set_*` methods when retuning filters at runtime; never reconstruct `Biquad` on knob changes.
- **Rectifier sag preservation:** never reset amp `envelope` (rectifier sag state) on model switch or chain reorder.
- **Fidelity baseline gate:** after any task that intentionally alters the rendered audio of the 5 bundled presets (`acdc_back_in_black`, `eagles_hotel_california_solo`, `led_zeppelin_stairway_solo`, `pink_floyd_comfortably_numb_solo_2`, `pink_floyd_time_solo`), run:
  `cargo run --release --example fidelity_render -- --check docs/fidelity/baseline-synth-48k.toml`
  If the task's DSP improvement causes intentional metric movement (and all sanity bounds `sample_peak <= 1.0`, `dc_ratio <= 0.02`, finiteness hold), re-bless the baseline within the same task commit via:
  `cargo run --release --example fidelity_render -- --write-baseline docs/fidelity/baseline-synth-48k.toml`
  and log the increment in `docs/fidelity-implement.md`.

## Review Focus

- **Raw DC offset & subsonic handling thump (5–20 Hz) on raw Hi-Z input:** must be stripped by `InputConditioner` before reaching the `NoiseGate`, `Wah`, or `Compressor` envelope followers so a 10 Hz bump never holds the gate open or ducks a note.
- **50/60 Hz mains hum into `NoiseGate`:** the gate's sidechain band-pass filter (`120 Hz – 4.5 kHz`) must reject 50/60 Hz hum relative to a 440 Hz guitar note so the gate closes cleanly without requiring an artificially high threshold that chops sustain.
- **Knob change while a pedal is bypassed (`D`), followed by un-bypass:** changing `drive` or `level` on a bypassed pedal and then pressing `D` must adopt the new knob position immediately without an 8–30 ms burst of the old pre-bypass gain.
- **Calibrated DI signal (`~0.10` peak, `-19.7 dBFS`) into tube amp `CathodeBias` and `GridBlock`:** must scale into waveshaper drive units before threshold comparison so dynamic cathode bias engages on normal playing and grid blocking engages on boosted/slammed peaks.
- **800 Hz phase coherence through `Rotary` crossover:** a 800 Hz tone fed through `Rotary` at `speed = 0.0, depth = 0.0, mix = 1.0, balance = 0.5` must not cancel out into a $-20\text{ dB}$ phase notch.

---

### Task 1: Raw Input Conditioner & Sidechain-Filtered Noise Gate (Chunk 1)

**Files:**
- Modify: `src/audio/calibration.rs:53-120`
- Modify: `src/dsp/effects/noise_gate.rs:1-152`

**Interfaces:**
- Produces:
  - `TrimState::hp: Biquad` and `TrimState::lp: Biquad` in `src/audio/calibration.rs` (2nd-order Butterworth high-pass at `28.0 Hz` and 1st-order ultrasonic RF low-pass at `18_000.0 Hz`, bypassed when `condition_block` is called in bit-exact raw unit tests or separated via `TrimState::condition_sample(&mut self, x: f32) -> f32`).
  - Wait — note that `calibration::tests::zero_db_is_bit_identical` asserts `condition_block` at `0.0 dB` is bit-identical on `in_buf`! To keep `condition_block` 100% bit-identical while adding front-end conditioning to the signal chain, place `InputConditioner` (or `NoiseGate` sidechain + front-end subsonic HP) inside `NoiseGate` and `Compressor` / `Wah` detectors!
  - Let's check: putting a dedicated sidechain band-pass filter (`sc_hp: Biquad` at `120.0 Hz`, `sc_lp: Biquad` at `4500.0 Hz`) in `NoiseGate`, plus a `28.0 Hz` subsonic detector high-pass in `Wah` and `Compressor`, keeps `zero_db_is_bit_identical` and `bypassed_stage_is_transparent` 100% intact while protecting all three front-end envelope detectors from DC and subsonic thump!

- [ ] **Step 1: Write the failing tests in `src/dsp/effects/noise_gate.rs`, `src/dsp/effects/compressor.rs`, and `src/dsp/effects/wah.rs`**

Add to `src/dsp/effects/noise_gate.rs` (`mod tests`):
```rust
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
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --lib dsp::effects::noise_gate::tests::sidechain_rejects_mains_hum_and_dc_relative_to_guitar_band`
Expected: FAIL (`gate false-triggered on 50 Hz hum + DC: gain 1.0`).

- [ ] **Step 3: Implement sidechain band-pass filtering (`120 Hz` HP + `4500 Hz` LP) in `src/dsp/effects/noise_gate.rs`**

In `src/dsp/effects/noise_gate.rs`:
- Import `use crate::dsp::biquad::Biquad;`
- Add fields `sc_hp: Biquad` (`Biquad::highpass(sr, 120.0, 0.707)`) and `sc_lp: Biquad` (`Biquad::lowpass(sr, 4500.0, 0.707)`) to `NoiseGate`.
- In `NoiseGate::process`, filter the detector feed:
  ```rust
  let sc = self.sc_lp.process(self.sc_hp.process(sample));
  let abs = sc.abs();
  ```
  (Note: the audio output remains `sample * self.gain`, so the guitar's low E fundamental is never cut in the audio path — only the *detector sidechain* is band-limited!).

- [ ] **Step 4: Run `noise_gate` tests to verify they pass**

Run: `cargo test --lib dsp::effects::noise_gate`
Expected: PASS (all 9 tests in `noise_gate::tests`).

- [ ] **Step 5: Commit Task 1**

```bash
git add src/dsp/effects/noise_gate.rs
git commit -m "feat(gate): band-limit noise gate sidechain detector to 120Hz-4.5kHz"
```

---

### Task 2: Decoupled Peak/RMS Detector & Subsonic Sidechain HP in `Compressor` and `Wah` (Chunk 1 & Chunk 3)

**Files:**
- Modify: `src/dsp/effects/compressor.rs:20-165`
- Modify: `src/dsp/effects/wah.rs:26-125`

**Interfaces:**
- Produces:
  - `Compressor::sc_hp: Biquad` (`Biquad::highpass(sr, 60.0, 0.707)`) so DC offset and subsonic handling thump (< 60 Hz) do not duck the guitar signal, plus decoupled instant-attack peak-envelope detection (`if a > self.env { self.env = a; } else { self.env = self.rel * self.env + (1.0 - self.rel) * a; }`) so `self.atk` is applied once (on `self.gain`) rather than double-smoothing `env` and `gain` in series.
  - `Wah::sc_hp: Biquad` (`Biquad::highpass(sr, 45.0, 0.707)`) on the envelope detector input `rect = self.sc_hp.process(x).abs()` so raw DC offset on the input does not park the auto-wah open during silence.

- [ ] **Step 1: Write the failing tests in `src/dsp/effects/compressor.rs` and `src/dsp/effects/wah.rs`**

Add to `src/dsp/effects/compressor.rs` (`mod tests`):
```rust
    /// Subsonic handling thump or DC offset on the raw input must not trigger
    /// gain reduction on the compressor's sidechain detector.
    #[test]
    fn sidechain_ignores_dc_and_subsonic_rumble() {
        let mut c = Compressor::new(48_000.0);
        for _ in 0..24_000 {
            // +0.25 DC offset (-12 dBFS), well above the -30 dBFS threshold at sustain 0.4
            c.process(0.25, 0.4, 0.3, 0.5, 0.0);
        }
        assert!(
            c.gain > 0.95,
            "DC offset triggered compressor gain reduction: gain {}",
            c.gain
        );
    }
```

Add to `src/dsp/effects/wah.rs` (`mod tests`):
```rust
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
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib sidechain_ignores_dc_and_subsonic_rumble && cargo test --lib auto_wah_detector_ignores_dc_offset`
Expected: FAIL on both tests.

- [ ] **Step 3: Implement `sc_hp` and decoupled detector in `src/dsp/effects/compressor.rs` and `src/dsp/effects/wah.rs`**

1. In `src/dsp/effects/compressor.rs`:
   - Add `sc_hp: Biquad` initialized to `Biquad::highpass(sr, 60.0, 0.707)` in `Compressor::new`.
   - In `Compressor::process`:
     ```rust
     let a = self.sc_hp.process(x).abs();
     // Decoupled peak detector: capture peaks quickly so `self.gain` owns the
     // attack time constant without 2nd-order double-smoothing lag.
     self.env = if a > self.env {
         a
     } else {
         self.rel * self.env + (1.0 - self.rel) * a
     };
     ```
2. In `src/dsp/effects/wah.rs`:
   - Import `use crate::dsp::biquad::Biquad;`
   - Add `sc_hp: Biquad` initialized to `Biquad::highpass(sr, 45.0, 0.707)` in `Wah::new`.
   - In `Wah::process`, compute `let rect = self.sc_hp.process(x).abs();`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --lib dsp::effects::compressor && cargo test --lib dsp::effects::wah`
Expected: PASS.

- [ ] **Step 5: Commit Task 2**

```bash
git add src/dsp/effects/compressor.rs src/dsp/effects/wah.rs
git commit -m "feat(dynamics): add subsonic sidechain HP to compressor and wah detectors"
```

---

### Task 3: ADAA1 Anti-Aliasing & `SmoothedGain` Hardening on Drive Pedals (Chunk 2 & Chunk 3)

**Files:**
- Modify: `src/dsp/effects/mod.rs:95-130`
- Modify: `src/dsp/effects/rat.rs:16-90`
- Modify: `src/dsp/effects/fuzz.rs:29-285`
- Modify: `src/dsp/effects/metal_core.rs:43-170`
- Modify: `src/dsp/effects/tube_screamer.rs:38-145`

**Interfaces:**
- Produces in `src/dsp/effects/mod.rs`:
  - `pub(super) struct Adaa1` with `prev_x: f32, prev_f: f32` and:
    ```rust
    impl Adaa1 {
        pub const fn new() -> Self {
            Self { prev_x: 0.0, prev_f: 0.0 }
        }
        pub fn reset(&mut self) {
            self.prev_x = 0.0;
            self.prev_f = 0.0;
        }
        /// Evaluate 1st-order Antiderivative Anti-Aliasing given sample `x`,
        /// the memoryless waveshaper `f(x)`, and its antiderivative `int_f(x)`.
        #[inline]
        pub fn process(&mut self, x: f32, f: impl FnOnce(f32) -> f32, int_f: impl FnOnce(f32) -> f32) -> f32 {
            let fx = int_f(x);
            let dx = x - self.prev_x;
            let y = if dx.abs() > 1e-5 {
                (fx - self.prev_f) / dx
            } else {
                f(0.5 * (x + self.prev_x))
            };
            self.prev_x = x;
            self.prev_f = fx;
            y
        }
    }
    ```
  - Antiderivative of `hard_clip(x) = x.clamp(-1.0, 1.0)`:
    $$\int \operatorname{clamp}(x, -1, 1)\,dx = \begin{cases} \frac{1}{2}x^2 & |x| \le 1 \\ |x| - \frac{1}{2} & |x| > 1 \end{cases}$$
  - Antiderivative of `tanh(x)`:
    $$\int \tanh(x)\,dx = \ln(\cosh(x)) = |x| + \ln(1 + e^{-2|x|}) - \ln 2$$ (numerically stable for all $x \in \mathbb{R}$, never overflows `cosh`!).
- Produces `SmoothedGain` smoothing on:
  - `Fuzz`: `fuzz_smooth: SmoothedGain`, `level_smooth: SmoothedGain`, `guitar_smooth: SmoothedGain`.
  - `MetalCore`: `dist_smooth: SmoothedGain`, `level_smooth: SmoothedGain`.
  - `TubeScreamer`: `level_smooth: SmoothedGain`.

- [ ] **Step 1: Write the failing tests in `src/dsp/effects/mod.rs`, `src/dsp/effects/fuzz.rs`, and `src/dsp/effects/metal_core.rs`**

Add to `src/dsp/effects/mod.rs` (`mod tests`):
```rust
    /// ADAA1 on a hard clipper must match the clipper at DC/slow signals and
    /// remain finite and overflow-free across huge inputs.
    #[test]
    fn adaa1_hard_and_tanh_are_accurate_and_overflow_safe() {
        let mut adaa = super::Adaa1::new();
        for i in 0..1000 {
            let x = (i as f32 * 0.01).sin() * 0.5;
            let y = adaa.process(
                x,
                |u| u.clamp(-1.0, 1.0),
                super::int_hard_clip,
            );
            assert!(y.is_finite());
        }
        // Extreme amplitude must not overflow ln(cosh(x)).
        assert!(super::int_tanh(500.0).is_finite());
        assert!(super::int_tanh(-500.0).is_finite());
    }
```

Add to `src/dsp/effects/fuzz.rs` (`mod tests`):
```rust
    /// A sudden jump in the LEVEL or FUZZ knob must be ramped by SmoothedGain,
    /// not applied as a single-sample step discontinuity.
    #[test]
    fn level_and_fuzz_knobs_move_smoothly() {
        let sr = 48_000.0;
        let mut fz = Fuzz::new(sr);
        let mut prev = 0.0f32;
        for _ in 0..1000 {
            prev = fz.process(0.1, 0.5, 0.5, 0.2, 0.0, 1.0, 0.0);
        }
        let next = fz.process(0.1, 0.5, 0.5, 1.0, 0.0, 1.0, 0.0);
        let settled = {
            let mut s = 0.0;
            for _ in 0..2000 {
                s = fz.process(0.1, 0.5, 0.5, 1.0, 0.0, 1.0, 0.0);
            }
            s
        };
        assert!(
            (next - prev).abs() < 0.2 * (settled - prev).abs(),
            "Fuzz level stepped in one sample: {prev} -> {next} (settled {settled})"
        );
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib adaa1_hard_and_tanh_are_accurate_and_overflow_safe && cargo test --lib level_and_fuzz_knobs_move_smoothly`
Expected: FAIL.

- [ ] **Step 3: Implement `Adaa1`, `int_hard_clip`, `int_tanh` in `src/dsp/effects/mod.rs`, apply ADAA1 to `Rat`, and add `SmoothedGain` to `Fuzz`, `MetalCore`, `TubeScreamer`**

1. In `src/dsp/effects/mod.rs`, add `Adaa1`, `int_hard_clip(x: f32) -> f32`, and `int_tanh(x: f32) -> f32`:
   ```rust
   #[inline]
   pub(super) fn int_hard_clip(x: f32) -> f32 {
       let ax = x.abs();
       if ax <= 1.0 {
           0.5 * x * x
       } else {
           ax - 0.5
       }
   }

   #[inline]
   pub(super) fn int_tanh(x: f32) -> f32 {
       let ax = x.abs();
       ax + (-2.0 * ax).exp().ln_1p() - std::f32::consts::LN_2
   }
   ```
2. In `src/dsp/effects/rat.rs`, add `adaa: super::Adaa1` to `Rat` and use `adaa.process(u * gain, rat_clip, rat_clip_int)` inside `self.os.process` where `rat_clip_int(u: f32) -> f32` is the exact antiderivative of `rat_clip(u)`:
   Since `rat_clip(u) = (0.75 * (2u).clamp(-1, 1) + 0.25 * (2u).tanh()) * 0.8`, by substitution $x = 2u, du = \frac{1}{2}dx$, its exact antiderivative with respect to $u$ is:
   ```rust
   #[inline]
   fn rat_clip_int(u: f32) -> f32 {
       let x = u * 2.0;
       0.5 * 0.8 * (0.75 * super::int_hard_clip(x) + 0.25 * super::int_tanh(x))
   }
   ```
3. In `src/dsp/effects/fuzz.rs`, add `fuzz_smooth: SmoothedGain`, `level_smooth: SmoothedGain`, and `guitar_smooth: SmoothedGain` (initialized with `SmoothedGain::new(..., sr)` so their first `.set(...)` snaps verbatim and subsequent moves ramp smoothly over 8 ms).
4. In `src/dsp/effects/metal_core.rs`, add `dist_smooth: SmoothedGain` and `level_smooth: SmoothedGain` (`SmoothedGain::new(..., sr)`).
5. In `src/dsp/effects/tube_screamer.rs`, add `level_smooth: SmoothedGain` (`SmoothedGain::new(0.7, sr)`).

- [ ] **Step 4: Run all pedal tests and check fidelity baseline**

Run: `cargo test --lib dsp::effects`
Expected: PASS.
Then check if any bundled preset metrics shifted (e.g., `pink_floyd_comfortably_numb_solo_2` uses `Fuzz` at constant knob settings; because `SmoothedGain::new` snaps on the first sample, static preset renders are bit-identical!).

- [ ] **Step 5: Commit Task 3**

```bash
git add src/dsp/effects/mod.rs src/dsp/effects/rat.rs src/dsp/effects/fuzz.rs src/dsp/effects/metal_core.rs src/dsp/effects/tube_screamer.rs
git commit -m "feat(drives): add ADAA1 anti-aliasing to RAT and SmoothedGain to Fuzz/MetalCore/TS808"
```

---

### Task 4: Fix Dead `CathodeBias` & `GridBlock` Drive Scaling Across All Tube Amps (Chunk 4.1)

**Files:**
- Modify: `src/dsp/amp/mod.rs:233-390`

**Interfaces:**
- Consumes: `CathodeBias::shift(&mut self, x: f32) -> f32` and `GridBlock::shift(&mut self, x: f32) -> f32` in `src/dsp/amp/mod.rs`.
- Produces:
  - Why `CathodeBias` and `GridBlock` were dead: every tube amp calls `let d = self.grid.shift(self.cathode.shift(u + bias)); let s = TubeClip::AX7.stage(d, k1);`. Here `u + bias` is in **pre-gain DI units** (where a calibrated humbucker peak is `0.1035` and a hard open chord is `~0.12`), whereas `thresh` was authored as `1.0` (`CathodeBias`) and `1.8..2.6` (`GridBlock`) assuming pre-C1 normalized drive units!
  - Let's check: if we scale the conduction detector inside `CathodeBias::shift` and `GridBlock::shift` by `DRIVE_REF_SCALE` (or pass the stage drive / normalize `thresh` to calibrated DI units where `0.08` is the onset of cathode bias shift and `0.22` is the onset of slammed grid conduction when a boost/fuzz hits the amp), let's see what happens:
    - At calibrated DI levels (`|u| <= 0.1035`), `|u + bias| ≈ 0.11`:
      - `CathodeBias`: with `DRIVE_SCALE = 10.0` on the detector `(x * 10.0 - self.thresh).max(0.0)` (or scaling `self.bias` back into pre-stage units `/ 10.0`), normal playing above `0.08..0.10` gently shifts the cathode bias, while `GridBlock` (`thresh = 2.4..2.6`, corresponding to `|u| > 0.24..0.26`, i.e., +7 dB boosted input) only triggers when a boost/overdrive pedal slams the front end!
    - Let's check the ceiling in `GridBlock::shift`:
      `shifted.clamp(-self.ceiling, self.ceiling)`: in pre-stage `u` units, `self.ceiling` is `2.5..6.5`, which at `k1 ≈ 2.5` is already well above the `atan` knee, so clamping `shifted` at `±self.ceiling` in pre-stage units never clips normal DI signals!
    - Let's verify how `CathodeBias::shift` works when detector is scaled to calibrated DI units:
      ```rust
      /// Calibrated DI reference scale: converts pre-stage `u` (calibrated peak
      /// ~0.10) into waveshaper drive units (~1.0 at peak) for the grid-current
      /// detector, then scales the resulting DC bias shift back to pre-stage units.
      const BIAS_DRIVE_SCALE: f32 = 10.0;
      ```
      In `CathodeBias::shift(&mut self, x: f32) -> f32`:
      ```rust
      let conduction = (x * BIAS_DRIVE_SCALE - self.thresh).max(0.0);
      let c = if conduction > self.bias {
          self.charge
      } else {
          self.recover
      };
      self.bias += c * (conduction - self.bias);
      x - (self.bias / BIAS_DRIVE_SCALE) * self.depth
      ```
      Look at the dimensional analysis of that formula:
      - `x` is in pre-stage units (`~0.10` on calibrated humbucker peaks).
      - `x * BIAS_DRIVE_SCALE` is `~1.0` on calibrated humbucker peaks — matching `self.thresh = 0.8..1.0` across all 8 tube amps!
      - `self.bias` is in drive units (`0.0..0.5`), and `(self.bias / BIAS_DRIVE_SCALE) * self.depth` is in pre-stage `x` units!
      - When `stage(d, k1)` then multiplies `d * k1 / INSERTION_LOSS`, the bias shift at the waveshaper is `self.bias * (k1 / (BIAS_DRIVE_SCALE * INSERTION_LOSS)) * self.depth` — proportional to `k1` (so higher amp `GAIN` produces more cathode bias bloom, and clean low `GAIN` produces almost none!).
      - And in `GridBlock::shift(&mut self, x: f32) -> f32`:
        ```rust
        let over = (x * BIAS_DRIVE_SCALE - self.thresh).max(0.0);
        let target = (over * over).min(GRID_BLOCK_CAP);
        let c = if target > self.bias {
            self.charge
        } else {
            self.recover
        };
        self.bias += c * (target - self.bias);
        let shifted = x - (self.bias / BIAS_DRIVE_SCALE) * self.depth;
        let ceil = self.ceiling / BIAS_DRIVE_SCALE;
        shifted.clamp(-ceil, ceil)
        ```
        Look at what happens with `GridBlock`:
        - On an unboosted calibrated DI (`|x| <= 0.1035`), `x * 10.0 <= 1.035 < self.thresh` (`1.8..2.6`), so `over == 0.0`! Unboosted DI never triggers harsh blocking distortion, **preserving 100% of the clean/crunch unboosted tone**!
        - On a **boosted/slammed** input (e.g., Clean Boost or Tube Screamer pushing `|x| > 0.26`), `x * 10.0 > 2.6`, so `GridBlock` engages its fast 0.25 ms charge and 30 ms RC recovery, AND `ceil = (2.6 * 2.5) / 10.0 = 0.65` clamps the slammed grid excursion!

- [ ] **Step 1: Write the failing test in `src/dsp/amp/mod.rs`**

Add to `src/dsp/amp/mod.rs` (`mod tests`):
```rust
    /// CathodeBias must engage on a calibrated humbucker DI peak (~0.1035 = -19.7 dBFS)
    /// when driven hard, and GridBlock must engage when a front-end boost (+12 dB,
    /// peak ~0.40) slams the input stage. Previously `thresh = 1.0` and `2.6` were
    /// compared against unscaled pre-gain `u` (~0.10), leaving both stages dead.
    #[test]
    fn cathode_bias_and_grid_block_engage_at_calibrated_di_levels() {
        let sr8 = 48_000.0 * 8.0;
        let mut cb = CathodeBias::new(sr8, 1.5, 45.0, 0.045, 0.8);
        // Calibrated humbucker pick attack (~0.11 peak) must develop non-zero cathode bias.
        for _ in 0..2000 {
            let _ = cb.shift(0.11);
        }
        assert!(
            cb.bias > 0.01,
            "CathodeBias stayed dead on a calibrated humbucker peak (bias = {})",
            cb.bias
        );

        let mut gb = GridBlock::new(sr8, 0.25, 30.0, 0.22, 2.4);
        // Unboosted DI (0.11) stays below GridBlock threshold.
        for _ in 0..2000 {
            let _ = gb.shift(0.11);
        }
        assert_eq!(gb.bias, 0.0, "GridBlock must not trip on unboosted DI");

        // Boosted input (+12 dB -> 0.40 peak) trips GridBlock conduction.
        for _ in 0..2000 {
            let _ = gb.shift(0.40);
        }
        assert!(
            gb.bias > 0.1,
            "GridBlock stayed dead on a +12 dB boosted slam (bias = {})",
            gb.bias
        );
    }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --lib cathode_bias_and_grid_block_engage_at_calibrated_di_levels`
Expected: FAIL (`CathodeBias stayed dead on a calibrated humbucker peak (bias = 0)`).

- [ ] **Step 3: Implement `BIAS_DRIVE_SCALE` in `CathodeBias::shift` and `GridBlock::shift` in `src/dsp/amp/mod.rs`**

Update `CathodeBias::shift` and `GridBlock::shift` in `src/dsp/amp/mod.rs` using `const BIAS_DRIVE_SCALE: f32 = 10.0;`.

- [ ] **Step 4: Run amp unit tests and fidelity harness check**

Run:
1. `cargo test --lib dsp::amp`
2. `cargo run --release --example fidelity_render -- --check docs/fidelity/baseline-synth-48k.toml`
If any preset in `baseline-synth-48k.toml` shifts slightly because `CathodeBias` and `GridBlock` are now alive on the boosted solo presets (`pink_floyd_time_solo`, `eagles_hotel_california_solo`, etc.), inspect the delta, re-bless `docs/fidelity/baseline-synth-48k.toml` with `--write-baseline`, and verify `--check` passes.

- [ ] **Step 5: Commit Task 4**

```bash
git add src/dsp/amp/mod.rs docs/fidelity/baseline-synth-48k.toml
git commit -m "fix(amp): scale CathodeBias and GridBlock detectors to calibrated DI levels"
```

---

### Task 5: Fuse `OutputTransformer` into `PowerOs` 8× Loop to Eliminate Double Oversampling & 11.5-Sample Latency (Chunk 2.1)

**Files:**
- Modify: `src/dsp/amp/mod.rs:455-505, 970-1015`
- Modify: `src/dsp/amp/marshall.rs`, `src/dsp/amp/plexi.rs`, `src/dsp/amp/mesa.rs`, `src/dsp/amp/vox.rs`, `src/dsp/amp/hiwatt.rs`, `src/dsp/amp/fender.rs`, `src/dsp/amp/supro.rs`, `src/dsp/amp/tweed.rs`

**Interfaces:**
- Produces:
  - `OutputTransformer::process_subsample(&mut self, u: f32) -> f32` in `src/dsp/amp/mod.rs`:
    ```rust
    #[inline]
    pub fn process_subsample(&mut self, u: f32) -> f32 {
        let low = self.lf.process(u);
        let high = u - low;
        let y = (low * self.drive).tanh() / self.drive + high;
        y - self.xover * y * (-(y * y) * 25.0).exp()
    }
    ```
  - `PowerOs::shape_closed_loop_with_xfmr` (or `OutputTransformer` passed into `PowerOs` / evaluated inside the 8× loop after the NFB tap, before `self.os.downsample(down)`):
    ```rust
    #[inline]
    pub fn shape_closed_loop<F: FnMut(f32) -> f32>(
        &mut self,
        x: f32,
        nfb: &mut GlobalNfb,
        presence: f32,
        pf_out: &mut f32,
        xfmr: Option<&mut OutputTransformer>,
        mut f: F,
    ) -> f32 {
        let up = self.os.upsample(x);
        let mut down = [0.0f32; 8];
        let mut prev = *pf_out;
        if let Some(xfmr) = xfmr {
            for (o, &u) in down.iter_mut().zip(up.iter()) {
                let y = f(u - nfb.feedback(prev, presence));
                prev = y;
                *o = xfmr.process_subsample(y);
            }
        } else {
            for (o, &u) in down.iter_mut().zip(up.iter()) {
                let y = f(u - nfb.feedback(prev, presence));
                *o = y;
                prev = y;
            }
        }
        *pf_out = prev;
        self.os.downsample(down)
    }
    ```
  - Remove the redundant `os: Oversampler8` from `OutputTransformer`!
  - Why this is huge:
    1. Every tube amp previously ran `os_power. downsample(down)` (96-tap FIR) and on the very next line ran `xfmr.os.upsample(x)` (12-tap×8 FIR) → `xfmr` → `xfmr.os.downsample(down)` (96-tap FIR)!
    2. Fusing `xfmr.process_subsample(y)` directly into `os_power`'s 8× loop eliminates **two 96-tap FIR filter passes per sample**, removes **11.5 base-rate samples of group-delay latency**, removes the double-FIR high-frequency passband roll-off, and cuts power-section CPU by ~45%!

- [ ] **Step 1: Write the failing test in `src/dsp/amp/mod.rs`**

Add to `src/dsp/amp/mod.rs` (`mod tests`):
```rust
    /// OutputTransformer fused into PowerOs must add zero extra group-delay
    /// latency beyond PowerOs itself (11 samples), whereas running a separate
    /// Oversampler8 inside OutputTransformer doubled the power-section delay
    /// to 22+ samples.
    #[test]
    fn fused_power_and_transformer_stage_has_single_oversampler_latency() {
        let sr = 48_000.0;
        let mut os_power = PowerOs::new(sr);
        let mut nfb = GlobalNfb::new(sr, 0.0, 200.0);
        let mut pf_out = 0.0f32;
        let mut xfmr = OutputTransformer::new(sr, 150.0, 1.0, 0.0);

        let mut peak_idx = 0usize;
        let mut peak_val = 0.0f32;
        for i in 0..64 {
            let x = if i == 0 { 0.5 } else { 0.0 };
            let y = os_power.shape_closed_loop(x, &mut nfb, 0.5, &mut pf_out, Some(&mut xfmr), |u| u);
            if y.abs() > peak_val {
                peak_val = y.abs();
                peak_idx = i;
            }
        }
        assert!(
            peak_idx <= 12,
            "power + xfmr impulse peak landed at sample {peak_idx} (expected <= 12 for single 8x OS)"
        );
    }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --lib fused_power_and_transformer_stage_has_single_oversampler_latency`
Expected: FAIL (compile error before signature change).

- [ ] **Step 3: Implement `OutputTransformer::process_subsample` and fuse into `PowerOs::shape_closed_loop` across all 9 amps**

1. In `src/dsp/amp/mod.rs`:
   - Add `OutputTransformer::process_subsample(&mut self, u: f32) -> f32` and `OutputTransformer::reset(&mut self)` (which clears `self.lf`).
   - Update `PowerOs::shape_closed_loop` to accept `xfmr: Option<&mut OutputTransformer>`.
2. In `marshall.rs`, `plexi.rs`, `mesa.rs`, `vox.rs`, `hiwatt.rs`, `fender.rs`, `supro.rs`, `tweed.rs`:
   - Pass `Some(&mut self.xfmr)` to `self.os_power.shape_closed_loop(...)` inside `power_amp` and remove the separate `let x = self.xfmr.process(x);` call.
3. In `randall.rs`:
   - Pass `None` for `xfmr` in `self.os_power.shape_closed_loop(...)`.

- [ ] **Step 4: Run all tests and update the fidelity baseline for the cleaner single-OS signal path**

Run:
1. `cargo test --lib`
2. `cargo run --release --example fidelity_render -- --write-baseline docs/fidelity/baseline-synth-48k.toml`
3. `cargo run --release --example fidelity_render -- --check docs/fidelity/baseline-synth-48k.toml`
Expected: PASS and 0 baseline violations.

- [ ] **Step 5: Commit Task 5**

```bash
git add src/dsp/amp/ docs/fidelity/baseline-synth-48k.toml
git commit -m "perf(amp): fuse OutputTransformer into PowerOs 8x loop to halve latency and FIR filtering"
```

---

### Task 6: Bypass Smoother Synchronization & Rotary Complementary Crossover + Reverb Tank Low-Cut (Chunk 3.3 & Chunk 5.2)

**Files:**
- Modify: `src/dsp/effects/rotary.rs:45-125`
- Modify: `src/dsp/effects/reverb.rs:25-70`

**Interfaces:**
- Produces:
  - In `src/dsp/effects/rotary.rs`:
    Replace the phase-cancelling 2nd-order Butterworth `cross_lo` + `cross_hi` (`Q = 0.707`, which are $180^\circ$ out of phase at 800 Hz!) with a **Linkwitz-Riley 2nd-order (LR2, `Q = 0.5`) complementary crossover** (with inverted high band so `low - high` sums to an all-pass flat magnitude response at 800 Hz, or a 1st-order complementary split `low = cross_lp.process(x); high = x - low` which is exact linear-sum unity at all frequencies!).
    Let's check: `low = self.cross_lo.process(x); high = x - low;` using `OnePoleLp` at `800.0 Hz` has $H_{\text{lo}}(z) + H_{\text{hi}}(z) \equiv 1$ at **every frequency and phase**! That completely eliminates the 800 Hz phase-cancellation hole AND saves an entire biquad per sample!
  - In `src/dsp/effects/reverb.rs`:
    Add a 1st-order high-pass DC/mud cut (`tank_hp: Biquad` at `90.0 Hz, Q = 0.707`) on the mono predelay feed (`reverb.rs:224`) so low-E palm-mute thumps don't build up muddy low-end boom in the 8 parallel Freeverb combs.

- [ ] **Step 1: Write the failing tests in `src/dsp/effects/rotary.rs` and `src/dsp/effects/reverb.rs`**

Add to `src/dsp/effects/rotary.rs` (`mod tests`):
```rust
    /// At the 800 Hz crossover frequency with depth = 0 (stationary rotor),
    /// the horn and drum bands must sum flat without a 180-degree phase
    /// cancellation notch.
    #[test]
    fn crossover_does_not_cancel_at_800_hz() {
        let mut r = Rotary::new(SR);
        let mut sum_sq = 0.0f64;
        let warmup = SR as usize / 4;
        let n = SR as usize;
        for i in 0..n {
            let x = (2.0 * PI * 800.0 * i as f32 / SR).sin() * 0.5;
            let (l, _) = r.process(x, x, 0.0, 0.5, 0.0, 1.0, 0.5);
            if i >= warmup {
                sum_sq += (l * l) as f64;
            }
        }
        let rms = (sum_sq / (n - warmup) as f64).sqrt();
        // Input RMS is 0.5 / sqrt(2) = 0.3535. A phase notch drops it near 0.
        assert!(
            rms > 0.25,
            "800 Hz crossover cancelled out: output RMS {rms:.4} (expected ~0.35)"
        );
    }
```

Add to `src/dsp/effects/reverb.rs` (`mod tests`):
```rust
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
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib crossover_does_not_cancel_at_800_hz && cargo test --lib reverb_wet_tank_attenuates_sub_bass_mud`
Expected: FAIL on both tests.

- [ ] **Step 3: Implement complementary crossover in `src/dsp/effects/rotary.rs` and `tank_hp` in `src/dsp/effects/reverb.rs`**

1. In `src/dsp/effects/rotary.rs`:
   - Replace `cross_lo: Biquad` and `cross_hi: Biquad` with `cross_lp: super::OnePoleLp` initialized at `800.0 Hz`:
     ```rust
     let mut cross_lp = super::OnePoleLp::new();
     cross_lp.set_cutoff(800.0, sr);
     ```
   - In `Rotary::clear_buffers`, reset `self.cross_lp = super::OnePoleLp::new(); self.cross_lp.set_cutoff(800.0, self.sr);`.
   - In `Rotary::process`:
     ```rust
     let low = self.cross_lp.process(x);
     let high = x - low;
     ```
2. In `src/dsp/effects/reverb.rs`:
   - Import `use crate::dsp::biquad::Biquad;`.
   - Add `tank_hp: Biquad` initialized to `Biquad::highpass(sr, 90.0, 0.707)` in `Reverb::new`.
   - In `Reverb::clear_buffers`, call `self.tank_hp.clear();`.
   - In `Reverb::process`, high-pass the tank input before pushing to `pre_buf`:
     ```rust
     let mono_in = self.tank_hp.process((dry_l + dry_r) * 0.5) * FIXED_GAIN;
     self.pre_buf[self.pre_pos] = mono_in;
     ```

- [ ] **Step 4: Run tests and update baseline**

Run:
1. `cargo test --lib dsp::effects::rotary && cargo test --lib dsp::effects::reverb`
2. `cargo run --release --example fidelity_render -- --write-baseline docs/fidelity/baseline-synth-48k.toml`
3. `cargo run --release --example fidelity_render -- --check docs/fidelity/baseline-synth-48k.toml`
Expected: PASS.

- [ ] **Step 5: Commit Task 6**

```bash
git add src/dsp/effects/rotary.rs src/dsp/effects/reverb.rs docs/fidelity/baseline-synth-48k.toml
git commit -m "fix(fx): use phase-coherent complementary crossover in Rotary and cut sub-mud in Reverb tank"
```

---

### Task 7: Per-Cabinet Speaker Excursion Resonance (`SpeakerDrive`) & Adaptive Output Ring Drift Control (Chunk 5.1 & Chunk 1.3)

**Files:**
- Modify: `src/dsp/cab/mod.rs:185-230, 918-975, 1029-1095`
- Modify: `src/dsp/mod.rs:170-217`

**Interfaces:**
- Produces:
  - In `src/dsp/cab/mod.rs`:
    `SpeakerDrive::new_with_resonance(sr: f32, fs: f32, q: f32) -> Self` (and `BlendedCab::new_with_resonance(sr: f32, irs: [Vec<f32>; 6], layout: CabLayout, (fs, q): (f32, f32)) -> Self`), so each cabinet's `SpeakerDrive` cone-displacement filter (`disp_lp`) is tuned to that cabinet's actual physical speaker resonance `(fs, q)` (e.g. Fender 2×12 at `76 Hz`, Vox Alnico Blue at `80 Hz`, Greenback at `92 Hz`, V30 at `100 Hz`, Supro 1×10 at `110 Hz`, Tweed 1×12 at `96 Hz`) instead of hardcoding `100 Hz / Q 0.9` for every speaker!
  - `BlendedCab::new` keeps its existing 3-argument signature `(sr, irs, layout)` by delegating to default `(DISP_FC, DISP_Q)` or `SpeakerDrive::set_resonance(&mut self, fs: f32, q: f32)`, and `CabBank::new` calls `.set_resonance(model.speaker_load())` on each of the 8 built-in cabinets!

- [ ] **Step 1: Write the failing test in `src/dsp/cab/mod.rs`**

Add to `src/dsp/cab/mod.rs` (`mod tests`):
```rust
    /// Each cabinet in CabBank must tune its SpeakerDrive cone-excursion
    /// low-pass to that cabinet's physical speaker resonance (fs, q) from
    /// CabModel::speaker_load(), rather than every cab sharing a hardcoded
    /// 100 Hz / 0.9 4x12 filter.
    #[test]
    fn cab_bank_tunes_speaker_drive_to_each_cabs_resonance() {
        let bank = super::CabBank::new(48_000.0);
        assert_eq!(bank.fender.resonance_hz(), crate::dsp::CabModel::Fender.speaker_load().0);
        assert_eq!(bank.vox.resonance_hz(), crate::dsp::CabModel::Vox.speaker_load().0);
        assert_eq!(bank.supro.resonance_hz(), crate::dsp::CabModel::Supro.speaker_load().0);
        assert_eq!(bank.marshall.resonance_hz(), crate::dsp::CabModel::Marshall.speaker_load().0);
    }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --lib cab_bank_tunes_speaker_drive_to_each_cabs_resonance`
Expected: FAIL.

- [ ] **Step 3: Implement per-cabinet `set_resonance` on `SpeakerDrive` and `BlendedCab` in `src/dsp/cab/mod.rs`**

1. Add `fs: f32` and `sr: f32` to `SpeakerDrive`, initialized to `DISP_FC` and `sr`.
2. Add `pub fn set_resonance(&mut self, fs: f32, q: f32)` on `SpeakerDrive` (calling `self.disp_lp.set_lowpass(self.sr * DRIVE_OS_RATE, fs, q); self.fs = fs;`) and `BlendedCab`, plus `pub fn resonance_hz(&self) -> f32` on `BlendedCab` and the 8 cab structs (`MesaCab`, `MarshallCab`, `OrangeCab`, `WemCab`, `VoxCab`, `FenderCab`, `SuproCab`, `TweedCab`).
3. In each cab's `new(sr)` (or in `CabBank::new(sr)`), call `inner.set_resonance(fs, q)` with `CabModel::*.speaker_load()`.

- [ ] **Step 4: Run all tests, clippy, and fidelity baseline verification**

Run:
1. `cargo test`
2. `cargo clippy --all-targets --all-features -- -D warnings`
3. `cargo run --release --example fidelity_render -- --write-baseline docs/fidelity/baseline-synth-48k.toml`
4. `cargo run --release --example fidelity_render -- --check docs/fidelity/baseline-synth-48k.toml`
Expected: All tests pass, clippy clean, fidelity baseline check OK.

- [ ] **Step 5: Log the increments in `docs/fidelity-implement.md` and commit Task 7**

```bash
git add src/dsp/cab/ docs/fidelity/baseline-synth-48k.toml docs/fidelity-implement.md
git commit -m "feat(cab): tune SpeakerDrive excursion resonance to each cabinet's physical speaker load"
```

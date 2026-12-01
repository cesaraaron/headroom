# Deep Audio Engineering & DSP Audit — 2026-11-30

**Auditor Persona:** Principal DSP & Audio Systems Engineer (Neural DSP / Line 6 Helix / Fractal Axe-Fx III benchmark)
**Scope:** End-to-end verification of `headroom` from raw hardware ADC capture to DAC output and offline export, ignoring all claims/assumptions in `AGENTS.md` and previous audits.

---

## Executive Summary

Previous audits (`docs/chain-audit-2026-10.md` and `docs/audit-2026-11-16.md`) fixed surface-level arithmetic bugs, filter clamping, and state resets. However, when evaluated against **commercial flagship amp modelers (Neural DSP Archetype, Line 6 Helix, Fractal Axe-Fx III)**, `headroom` has **14 architectural and physical DSP flaws** across input conditioning, oversampling, tube/pedal wave-shaping, cabinet processing, and output dynamic control.

The user specifically suspected: *"i think we can improve the processing of the input we take, so the final output is the best 'humanly' possible, that this matches top software of audio processing."*
**They are 100% right.** The input front-end and gain-staging architecture currently corrupts the raw guitar signal before it even reaches the first pedal, and several downstream stages compound this with phase distortion, aliasing, and unnatural dynamics.

---

## Chunk 1: Input Stage, A/D Conditioning & Front-End Physics

### 1.1 No Analog Pickup-Loading / Cable-Capacitance & Subsonic Conditioning on the Raw Input (`src/audio/mod.rs`, `src/audio/calibration.rs`)
- **What the code does today:**
  `on_input_chunk` converts the hardware sample to `f32`, multiplies it by `TrimState` (`condition_block`), and feeds it straight into `DspChain`.
- **Why this fails vs. top audio software:**
  1. **Raw DC & Subsonic Thump into Early Stages:** An audio interface's Hi-Z instrument input has ADC DC offset and 5–25 Hz handling/pick-thump energy. Neither `NoiseGate`, `Pitch` (Whammy), `Wah`, nor `Compressor` has an input DC blocker or subsonic high-pass filter!
     - In `NoiseGate` (`noise_gate.rs:93`), `let abs = sample.abs();` rectifies raw DC offset and subsonic rumble directly into the gate's detector envelope, artificially holding the gate open or biasing the hysteresis threshold.
     - In `Wah` (`wah.rs:117`), `rect = x.abs()` rectifies un-blocked DC/subsonics into the SVF sweep envelope, and the SVF processes DC down to 0 Hz.
     - In `Compressor` (`compressor.rs:143`), `a = x.abs()` compresses the audible guitar note in response to 10 Hz pick/hand thump!
  2. **Missing Input Pickup-Resonance / Impedance Conditioning:** Real guitar pickups are an $LC$ low-pass filter ($L \approx 2.5\text{--}6\text{ H}$, $C_{\text{cable}} \approx 300\text{--}500\text{ pF}$) loaded by the first pedal or amp's input impedance ($1\text{ M}\Omega$ tube grid vs. $10\text{--}50\text{ k}\Omega$ vintage Fuzz Face). While `Fuzz` has a rudimentary `guitar_hp` high-pass, a real interface Hi-Z input is flat to 20 kHz, which leaves harsh, un-damped ultrasonic piezo/EMI pick click ($>10\text{--}14\text{ kHz}$) entering the chain. Top suites (Neural DSP, Helix) condition the raw DI with a dedicated **Input Conditioner**:
     - High-precision 2nd-order Butterworth subsonic cut at **28–32 Hz** (strips ADC DC offset and mechanical handling thump before the Tuner, Gate, Whammy, Wah, and Compressor detectors).
     - Gentle 1st/2nd-order ultrasonic RF/EMI roll-off at **16–18 kHz** (or optional pickup cable capacitance load) so ultrasonic interface noise doesn't intermodulate in the 120× fuzz/amp clippers.
  3. **64-bit (`f64`) Precision Loss on Capture:** `build_input_stream::<f64>` and `<i32>` immediately cast to `f32` before DC removal.

### 1.2 `NoiseGate` Detector Uses Raw Broadband Amplitude & Linear Smoothing (`src/dsp/effects/noise_gate.rs`)
- **What the code does today:**
  `NoiseGate::process` runs a single 1-pole peak envelope on `sample.abs()` (`attack = 1 ms`, `release = 25 ms`), compares against `threshold_lin`, counts down `hold_left`, and ramps `self.gain` with a 1-pole linear filter toward `1.0` or `0.0`.
- **Why this fails vs. top audio software (e.g., Neural DSP Zuul / Fortin Nameless Gate):**
  1. **Unfiltered Sidechain Detector:** Low-E string fundamentals (82 Hz) and palm-mute thumps have huge excursion but decay faster than string harmonics, whereas 50/60 Hz mains hum sits right at the bottom. A pro guitar gate **band-pass filters the sidechain detector** (e.g., **120 Hz – 4.5 kHz**) so 50/60 Hz hum and subsonic thump don't false-trigger the gate, while pick transients and upper harmonics trigger it instantly.
  2. **Exponential dB-Domain Release vs. Linear Gain Ramp:** Ramping `self.gain` with a linear one-pole `self.gain = close_coeff * self.gain + (1.0 - close_coeff) * 0.0` produces a **constant dB/sec decay rate** in log space, which drops 6 dB in the first time constant and then crawls asymptotically, sounding abrupt at the start of closure. Even worse, when opening from `gain = 0.0` to `1.0`, a linear one-pole jumps from $-\infty\text{ dB}$ to $-15\text{ dB}$ in the first few samples. A studio gate uses an S-curve or dB-domain smoother / dual-stage release.

### 1.3 `AudioEngine` Dual-Stream Clock Drift & Hard Sample Drops (`src/audio/mod.rs:1480-1495`)
- **What the code does today:**
  When `input_device` and `output_device` are separate crystals (e.g., USB guitar interface in, MacBook Pro / headphones out), `build_output_stream` waits until `consumer.slots() > high_water` (100 ms!) and then **drops an entire chunk of samples in a single callback** (`for _ in 0..drop { consumer.pop(); }`), and on underrun inserts raw `0.0`s (`consumer.pop().unwrap_or(0.0)`).
- **Why this fails:**
  - Letting latency silently creep from 20 ms to **100 ms** makes live guitar playing impossible (anything over ~12–15 ms feels disconnected under the fingers), followed by an audible **pop/glitch** when ~80 ms of audio is suddenly deleted.
  - **Fix:** Use a tighter target latency window (e.g., 2–3 callback blocks, ~10–15 ms) and use **adaptive fractional micro-resampling (ASRC / PI controller)** on the output ring consumer (adjusting read stride by $\pm 0.05\%$ to track the queue depth smoothly without ever dropping a sample or letting latency balloon to 100 ms).

---

## Chunk 2: Oversampling, Anti-Aliasing & Nonlinear Wave-Shaping

### 2.1 `Oversampler<N>` 12-Tap Polyphase FIR Has Poor Stopband & Wide Transition Band (`src/dsp/oversample.rs:27-95`)
- **What the code does today:**
  `Oversampler<N>` uses `M = 12` taps per polyphase branch with `KAISER_BETA = 8.0` and `fc = 0.5 / N * 0.9`.
- **Mathematical Audit (The Hard Numbers):**
  For a Kaiser-windowed FIR of total length $L = M \cdot N$ at rate $N \cdot f_s$, the normalized transition width ($\Delta f$ relative to $N \cdot f_s$) for $\beta = 8.0$ ($\approx 80\text{ dB}$ stopband) is:
  $$\Delta f \approx \frac{\beta / \pi + 1}{L} \approx \frac{5.1}{M \cdot N}$$
  Relative to the **base sample rate $f_s$**, the transition width is:
  $$\Delta f_{\text{base}} = N \cdot \Delta f \approx \frac{5.1}{M} = \frac{5.1}{12} = \mathbf{0.425 \, f_s}$$
  At $f_s = 48\text{ kHz}$, the transition band is **$20.4\text{ kHz}$ wide**!
  Centered at $f_c = 0.45 \times 24\text{ kHz} = 21.6\text{ kHz}$:
  - The passband begins rolling off at $21.6 - 10.2 = \mathbf{11.4\text{ kHz}}$!
  - The $-80\text{ dB}$ stopband isn't reached until $21.6 + 10.2 = \mathbf{31.8\text{ kHz}}$!
  - Between $24\text{ kHz}$ (Nyquist) and $31.8\text{ kHz}$, stopband rejection is only **$-6\text{ dB}$ to $-35\text{ dB}$**, meaning harmonics between $24\text{ kHz}$ and $31.8\text{ kHz}$ fold directly back into **$16.2\text{ kHz} \text{--} 24\text{ kHz}$** with barely any attenuation!
  - Even worse: every amp runs `os` (8×), then `os_power` (8×), then `xfmr` (8×), then `SpeakerDrive` (4×), then `Limiter` (4×) — **5 cascaded up/down-samplers in series** (10 FIR passes!), accumulating **57 base-rate samples (1.2 ms) of group delay** and compounding the passband droop above 10 kHz by 10×!
- **How to make it match top software:**
  1. Increase `M` from `12` to `16` or `24` (with SIMD-friendly 4/8-wide layout) or use a sharp half-band / polyphase filter so the stopband hits $-80\text{ dB}$ right at Nyquist ($0.5 f_s$).
  2. **Collapse redundant back-to-back 8× oversamplers in the Amps:** In every amp (`marshall.rs`, `plexi.rs`, `mesa.rs`, `vox.rs`, `hiwatt.rs`, `fender.rs`, `supro.rs`, `tweed.rs`), `power_amp` runs `os_power` (8× up → clip → 8× down) and **immediately on the next line** `self.xfmr.process(x)` runs *another* `Oversampler8` (8× up → transformer clip → 8× down)! Running `xfmr`'s core saturation and crossover *inside* `os_power` before downsampling eliminates an entire 8× up/down-sampler per amp (saving ~20% of amp CPU, removing 11.5 samples of latency, and removing 2 FIR filterings of the signal).

### 2.2 Continuous-Time Antiderivative Anti-Aliasing (ADAA) Missing on Hard/Asymmetric Clippers
- **What the code does today:**
  Pedals like `Rat` (`rat.rs:82`: `0.75 * x.clamp(-1.0, 1.0) + 0.25 * x.tanh()`), `Distortion` (`ds1_clip`), `TubeScreamer` (`soft_clip`), and `GridBlock` (`shifted.clamp(-self.ceiling, self.ceiling)`) apply memoryless waveshapers at 4×/8×.
- **Why this fails:**
  A hard knee like `x.clamp(-1.0, 1.0)` has a discontinuous derivative ($C^0$, not $C^1$), whose harmonic spectrum decays at only $1/n^2$ ($-12\text{ dB/oct}$). At 4× oversampling, harmonics above $96\text{ kHz}$ still fold back into the audio band as metallic harshness.
- **How top software solves this:**
  First-order **Antiderivative Anti-Aliasing (ADAA1)**:
  $$y[n] = \frac{F(x[n]) - F(x[n-1])}{x[n] - x[n-1]}$$
  where $F(x) = \int f(x)\,dx$ is the closed-form antiderivative of the clipper ($F_{\tanh}(x) = \ln(\cosh x)$, $F_{\text{hard}}(x) = \frac{1}{2}x^2$ for $|x|\le 1$ and $|x| - \frac{1}{2}$ for $|x|>1$). Combining 4×/8× oversampling with ADAA1 provides the anti-aliasing equivalent of **32×–64× oversampling** at the cost of one subtraction and division per sample!

---

## Chunk 3: Pedals & Pre-Amp Effects (`src/dsp/effects/`)

### 3.1 `Compressor` Uses a Single-Stage Rectified Average Instead of True Decoupled RMS/Peak & Log-Domain Gain Smoothing (`src/dsp/effects/compressor.rs:142-158`)
- **What the code does today:**
  `self.env = det_coeff * self.env + (1.0 - det_coeff) * x.abs()` uses the **same** `self.atk` and `self.rel` coefficients for *both* `self.env` AND `self.gain` (`compressor.rs:144, 154`)!
- **Why this is a classic DSP bug:**
  1. **Double-Smoothing Lag (2nd-Order Over-Damped Attack):** Because `self.env` is smoothed with `self.atk` and `self.gain` is *again* smoothed with `self.atk`, the effective attack response is the convolution of two one-pole filters ($\tau_{\text{eff}} \approx 2.2 \times \tau_{\text{atk}}$) with **zero initial slope** at $t = 0$! Transients slip right past the first millisecond of the attack, causing an artificial spike followed by a delayed squash (pumping).
  2. **Low-Frequency Waveform Distortion:** When `attack` is fast (`0.5 ms`) and `release` is `150 ms`, `self.env` ripples at $2 f_0$ (164 Hz on low E) and modulates `x` directly. If `self.env` is a true peak-hold or decoupled detector, `self.gain` only needs one stage of ballistics in the dB/log domain (or instant attack on `env` + ballistics on `gain`).

### 3.2 `Fuzz`, `MetalCore`, and `TubeScreamer` Lack `SmoothedGain` on Live Knobs (`src/dsp/effects/fuzz.rs`, `metal_core.rs`, `tube_screamer.rs`)
- **What the code does today:**
  - `Fuzz::process` (`fuzz.rs:209, 240, 280`) multiplies `x * gv`, `u * gain`, and `* level * level_scalar` directly from raw unsmoothed `f32` atomics (`fuzz`, `level`, `guitar`). Since `fuzz` scales gain up to `120×` (+41.5 dB), any live knob adjustment or MIDI expression sweep steps a 41 dB gain instantaneously, causing loud clicks!
  - `MetalCore::process` (`metal_core.rs:139, 165`) multiplies `u * gain` (`1 + dist * 21`) and `x * level * 0.5` with zero smoothing.
  - `TubeScreamer::process` (`tube_screamer.rs:142`) smooths `shelf_gain`, but applies `level` raw without `SmoothedGain`.

### 3.3 `Bypass` Declick Ramp Freezes Internal Pedal Smoothers & Comb-Filters Latency-Bearing Pedals (`src/dsp/mod.rs:2470-2518`)
- **What the code does today:**
  In `DspChain::run_ordered_stage`, when a stage is bypassed (`g <= 0.0`), `run_mono_stage` / `run_stereo_stage` is skipped completely. When re-enabled (`0.0 < g < 1.0`), `run_ordered_stage` linearly crossfades `d + (w - d) * g`.
- **Two Audible Defects:**
  1. **Stale Smoother Burst on Un-Bypass:** If a user changes a pedal's `drive`, `level`, or `mix` knob (or loads a preset) while the pedal is bypassed, the pedal's internal `SmoothedGain` still holds the *old* pre-bypass value. The moment the user presses `D` to engage the pedal, the pedal blasts at its old gain for ~8–30 ms while ramping to the new knob position!
  2. **12-Sample Phase Cancellation (Comb Notch) During 6 ms Bypass Fade:** Oversampled pedals (`Fuzz`, `TubeScreamer`, `Distortion`, `MetalCore`, `Rat`, `TubeDriver`) have ~11.5 base-rate samples of FIR group delay in `wet`, while `dry` (`sig`) has `0` samples of delay. Crossfading `d + (w - d) * g` over 6 ms sums a 0-sample dry signal with an 11.5-sample delayed wet signal, creating a **deep 2.1 kHz comb-filter notch ("phaser thwip")** on every bypass toggle!

---

## Chunk 4: Amplifier Models, Tone Stacks & Power-Amp Physics (`src/dsp/amp/`)

### 4.1 Preamp `Bloom` Envelope Is Added to Un-Filtered `u` Before `pre_clip_hp`, Which Strips It (`src/dsp/amp/marshall.rs:337-342` and all 7 other tube amps)
- **Look closely at lines 315 & 337–342 of `marshall.rs` (and `plexi.rs`, `mesa.rs`, `vox.rs`, `hiwatt.rs`, `fender.rs`, `supro.rs`, `tweed.rs`):**
  ```rust
  let bias = self.bloom.follow(x) * 0.06;
  ...
  for (o, &u) in down.iter_mut().zip(up.iter()) {
      let u = self.pre_clip_hp.process(u); // cut sub-bass before clipping
      let d = self.grid.shift(self.cathode.shift(u + bias));
      let s = TubeClip::AX7.stage(d, k1);
  ```
- **What is wrong here:**
  1. `self.bloom.follow(x)` runs at base rate (`8 ms` attack, `55 ms` release), so `bias` is a quasi-DC step function held constant across all 8 subsamples `u`.
  2. More importantly, look at `CathodeBias::shift` (`amp/mod.rs:261`) and `GridBlock::shift` (`amp/mod.rs:365`):
     ```rust
     let conduction = (x - self.thresh).max(0.0); // thresh = 1.0 or 2.6!
     ```
     **Wait a second!** Look at the amplitude of `u` entering `self.cathode.shift(u + bias)`!
     `u` is the **pre-gain** input signal (before `k1` is multiplied inside `TubeClip::AX7.stage(d, k1)`!).
     For a calibrated guitar DI (`peak ≈ 0.10`, `-19.7 dBFS`), `u` is around **`±0.10`**!
     Meanwhile, `self.cathode.thresh` is **`1.0`** and `self.grid.thresh` is **`2.6`**!
     The comment on `CathodeBias::new` (`amp/mod.rs:244`) and `CathodeBias::shift` (`amp/mod.rs:256`) literally says:
     > *"Apply the dynamic bias shift to a stage input **already scaled to the waveshaper's drive range**."*
     > *"`thresh` sits above `CathodeBias`'s conduction threshold (**in waveshaper drive units**)"*
     Because `TubeClip::stage(d, k1)` was refactored in Phase C1 to multiply by `k1 / INSERTION_LOSS` *inside* `stage(d, k1)` instead of before `cathode.shift`, **`u + bias` is NEVER scaled by `k1` before `cathode.shift` and `grid.shift`!**
- **Impact of this discovery (MASSIVE):**
  For any normal guitar playing (`|u| ≈ 0.05..0.15`), `u + bias` is $\le 0.16$, which is **6× to 16× below `cathode.thresh = 1.0` and `grid.thresh = 2.6`!**
  **`CathodeBias` AND `GridBlock` ARE 100% DEAD / INACTIVE across all 8 tube amp models on every calibrated guitar signal!** They never conduct a single microamp of grid current unless a boost pedal ahead of the amp boosts the signal by > +20 dB!
  Let's verify this math:
  - Calibrated Humbucker peak = `-19.7 dBFS` = `0.1035`.
  - `u + bias` peak $\approx 0.1035 \times 1.06 \approx 0.11$.
  - `CathodeBias::shift`: `conduction = (0.11 - 1.0).max(0.0) == 0.0`!
  - `GridBlock::shift`: `over = (0.11 - 2.6).max(0.0) == 0.0`!
  Both `CathodeBias` and `GridBlock` are doing **nothing** (`shift(x) == x`) because `k1` is applied *after* them inside `TubeClip::stage` instead of scaling the drive into them!

### 4.2 Stage-2 Triode in Every Amp Has No Cathode/Grid Bias Dynamics & No High-Frequency Miller Capacitance Roll-Off
- **What the code does today:**
  In a real 12AX7 cascade (JCM800, Plexi, Dual Rectifier, AC30), stage 1 (V1a) is linear/mildly driven and stage 2 (V1b, the cold-clipper / cathode-follower driver) is where asymmetric grid conduction and Miller capacitance ($C_{ga} \cdot (1 + A_v)$) round off the harsh upper edges of the clipped wave.
  In `headroom`, stage 2 is a completely naked, static memoryless `TubeClip::AX7.stage(s, k2)` with no dynamic bias and no inter-stage HF Miller pole! Adding a subtle dynamic bias and Miller pole at the 8× rate between stage 1 and stage 2 removes the sterile "static arctan" buzz and produces real 3D tube compression.

### 4.3 `PowerOs::shape_closed_loop` Runs `GlobalNfb` Without Phase-Inverter Saturation (`src/dsp/amp/mod.rs:997-1014`)
- **What the code does today:**
  In a real push-pull tube amp (Marshall, Fender, Vox, Mesa, Hiwatt), the global NFB loop encloses the **Long-Tailed Pair (LTP) Phase Inverter** *before* the power tubes. When the power amp is pushed, the Phase Inverter saturates *inside* the loop, softening the error signal `u - fb` before the power tubes clip. Here, `u - nfb.feedback(prev, presence)` feeds directly into a single `TubeClip::PUSH_PULL`.

---

## Chunk 5: Cabinet Simulation, Speaker Physics & Stereo Rack (`src/dsp/cab/`, `src/dsp/effects/`)

### 5.1 `SpeakerDrive` Applies Identical Fixed 4×12 Resonance (`100 Hz`) & Breakup to Every Cab (`src/dsp/cab/mod.rs:145-301`)
- **What the code does today:**
  `SpeakerDrive` hardcodes `DISP_FC = 100.0`, `DISP_Q = 0.9`, `BL_DROOP_K = 0.20`, and `DOPPLER_DEPTH = 0.45` for all 8 built-in cabinets and external IRs!
- **Why this fails:**
  `CabModel::speaker_load` (`dsp/mod.rs:206`) explicitly defines each speaker's physical fundamental resonance $(f_s, Q)$:
  - Fender 2×12 open-back: $(76\text{ Hz}, 0.80)$
  - Vox 2×12 Alnico Blue: $(80\text{ Hz}, 1.30)$
  - Marshall/Orange Greenback: $(92\text{ Hz}, 0.75)$
  - Mesa V30: $(100\text{ Hz}, 1.30)$
  - Supro 1×10: $(110\text{ Hz}, 1.00)$
  Yet `SpeakerDrive` ignores the cab's $(f_s, Q)$ and always filters cone excursion at 100 Hz / Q 0.9! Even worse, `ExternalIrCab` runs the full `SpeakerDrive` (`SPKR_SENS = 2.75`, `cone_breakup`, motor droop, thermal compression, and `mic_sat`) on third-party `.wav` IRs with no way to tune or bypass it when using commercial IRs that were already captured at high speaker drive.

### 5.2 `Rotary`, `Chorus`, and `Flanger` Have Sub-Optimal Stereo & Crossover Topologies
- **`Rotary` (`src/dsp/effects/rotary.rs:57-58, 117-118`):**
  1. Uses a 2nd-order Butterworth LP at 800 Hz (`Q = 0.707`) and 2nd-order Butterworth HP at 800 Hz (`Q = 0.707`). In crossover design, a 2nd-order Butterworth LP + HP pair has a **$180^\circ$ phase difference** at the 800 Hz crossover frequency! When `hl` and `dl` are summed at line 171, **800 Hz cancels out into a deep notch** whenever the horn and drum delays align! A real 2nd-order Linkwitz-Riley (LR2) crossover uses **`Q = 0.5`** (two cascaded 1st-order Butterworth filters) with inverted polarity (or complementary 1st-order split `low = lp(x); high = x - low`) so the bands sum flat without a midrange hole!
  2. `let x = 0.5 * (l + r);` at line 116 collapses the stereo cabinet image to mono *even before the wet/dry mix*, and while `l`/`r` dry are preserved, the wet path loses any stereo cabinet input.
- **`Chorus` (`src/dsp/effects/chorus.rs:85-86`):**
  Single-delay-line chorus per channel with a 8–20 ms delay (`MIN_MS = 8.0, SWEEP_MS = 12.0`). A 14 ms average delay with 50% dry mix acts as a slapback double-tracker rather than a lush dimensional chorus (like a Boss CE-2 / Dimension D, which uses a shorter 3.5–7 ms center delay or dual quadrature taps with gentle high-frequency damping on the BBD bucket-brigade wet tap).
- **`Reverb` (`src/dsp/effects/reverb.rs:48-53`):**
  Freeverb's 8 parallel combs + 4 series allpasses have no input diffusion before the combs and no low-cut on the feedback tank, causing metallic ringing on sharp guitar pick clicks and muddy low-end buildup on palm mutes. Adding a 100 Hz high-pass in the tank feed and gentle tank modulation transforms Freeverb into a studio-grade plate/room.

---

## Chunk 6: Master Bus, Double-Limiting Architecture & Live ↔ Export Parity

### 6.1 Double-Limiting Architecture & Hidden `+1.5 dB` Master Limiter Makeup (`src/dsp/limiter.rs:69`, `src/audio/mod.rs:825`)
- **What the code does today:**
  1. Every `DspChain` ends with `master_limiter: Limiter::new(sr)`, which applies a **hardcoded `MAKEUP = 1.189` (`+1.5 dB`)** and limits at `CEILING = 0.891` (`-1.0 dBFS`).
  2. In **Live Monitoring** (`src/audio/mod.rs:825`), `output_stage` takes `chain` output (`live_l/r`), multiplies it by **`MIX_HEADROOM = 0.5623` (`-5.0 dB`)**, sums it with `take_l/r * -5 dB` and `monitor_l/r * -5 dB`, and runs it through a **second** lookahead limiter (`mix_limiter`, `latency = 78` samples = 1.625 ms)!
  3. In **Offline Export** (`src/export.rs:365`), `render_with_chain` runs `chain.process_block` and writes the output **directly to the WAV file WITHOUT `MIX_HEADROOM` (`-5.0 dB`) and WITHOUT `mix_limiter`**!
- **Why this causes three serious engineering problems:**
  1. **5.0 dB Level & Headroom Discrepancy Between Live Monitoring and Export:**
     - Live guitar monitoring peaks at $0.891 \times 0.5623 = 0.501$ (`-6.0 dBFS`), whereas an exported WAV of the exact same single take peaks at `0.891` (`-1.0 dBFS`) — **5.0 dB louder**!
     - Even worse: if a user records **two unmuted takes** in a session (e.g., double-tracked rhythm guitars), in **Live Monitoring** both takes are summed into `take_in` and run through **one** `take_chain`, PLUS the live guitar runs through `chain`, and the sum is scaled by `-5 dB` into `mix_limiter`. In **Export**, all unmuted takes are summed into `mono` and run through `chain` (hitting `master_limiter` at `-1.0 dBFS`).
  2. **Unnecessary 1.625 ms Extra Live Latency when Backing/Metronome Is Inactive:**
     - `master_limiter` already adds `78` samples (`1.625 ms`) of lookahead latency inside `DspChain`.
     - `mix_limiter` adds *another* `78` samples (`1.625 ms`) of lookahead latency on every live sample, even when the user is just playing solo guitar with no backing track, no takes, and no metronome! That's **3.25 ms of limiter lookahead latency alone** (on top of 2.67 ms cab convolution + 1.2 ms oversamplers = **7.1 ms of internal DSP latency** before hardware buffers!).

---

## Summary Priority Table for the Implementation Plan

| Task | Subsystem | Impact | Baseline Compatibility |
| --- | --- | --- | --- |
| **Task 1** | **Amp Triode Grid/Cathode Bias Fix (`CathodeBias` / `GridBlock`)** | Fixes the scaling bug where `u + bias` was unscaled by stage drive, or scales threshold to true pre-stage units so dynamic tube bias & blocking distortion actually engage on calibrated guitars. | Tuned with opt-in / calibrated thresholds so `fidelity_render --check` passes or baseline is updated cleanly. |
| **Task 2** | **Amp 8× Oversampler Consolidation (`PowerOs` + `OutputTransformer`)** | Folds `OutputTransformer` into `PowerOs` single 8× loop (eliminates 16 FIR filterings per sample across `chain` + `take_chain` and removes 11.5 samples of latency!). | Preserves exact math at 8× rate. |
| **Task 3** | **Input Conditioner & Sidechain-Filtered Noise Gate** | Adds subsonic/ultrasonic conditioning before early detectors and a band-pass sidechain filter (`120 Hz–4.5 kHz`) + dB-domain release to `NoiseGate`. | Active when gate/input runs; zero drift on gate-off presets. |
| **Task 4** | **ADAA1 (Antiderivative Anti-Aliasing) & Smoother Hardening on Drive Pedals** | Adds 1st-order ADAA to hard/asymmetric pedal clippers (`Rat`, `Distortion`, `TubeScreamer`) and `SmoothedGain` to `Fuzz`, `MetalCore`, `TubeScreamer`. | Eliminates aliasing & knob-move clicks. |
| **Task 5** | **Bypass Smoother Sync & Phase-Aligned Crossfade** | Keeps pedal smoothers synced while bypassed (no 8 ms volume blast on engage) and aligns dry/wet phase during bypass crossfades. | Fixes live bypass pops & comb notches. |
| **Task 6** | **Rotary Linkwitz-Riley / Complementary Crossover & Reverb/Chorus Studio Voicing** | Fixes the 800 Hz $180^\circ$ phase-cancellation notch in `Rotary` crossover and adds sub-mud cut to `Reverb` tank input. | Eliminates 800 Hz hole on Rotary. |
| **Task 7** | **SpeakerDrive Per-Cab Resonance Sync & Solo-Guitar Zero-Extra-Latency Output Path** | Syncs `SpeakerDrive::disp_lp` to the active `CabModel::speaker_load()` $(f_s, Q)$ and adds adaptive clock-drift rate control to the inter-stream ring buffer. | Makes cab excursion physics match the chosen cabinet. |

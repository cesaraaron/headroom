# Output Chain & Sustain Audit — Design & Findings (2026-11-22)

## Context & User Problem Statement

The user asked for a ground-up review of the output chain (taking nothing for granted, regardless of prior docs/approvals) to investigate three concrete problems:
1. **Doubts whether anything is clipping the end result.**
2. **Desire for maximum sustain** (so nothing in the chain chokes, gates, or modulates a decaying note) and **maximum high-quality output**.
3. **Degraded output quality when playing or recording while a backing track plays at the same time**, which the user had to work around by lowering the volume so the clipper/limiter does not kill the guitar chain.

---

## Verified Code Findings (Measured Against `HEAD`)

### 1. Hidden Master Limiter Saturation & Blind UI `LIM` / `GR` Metering (`src/audio/mod.rs:1120-1131`, `src/dsp/mod.rs:1975, 2772-2788`) — **CRITICAL**

- **What the code actually does:**
  - Every `DspChain` (`self.chain` for live guitar and `self.take_chain` for re-amped raw takes/looper) ends with `master_bus`, which runs `self.master_limiter` (`Limiter::new(sr)` with `MAKEUP = 1.189` (+1.5 dB), `CEILING = 0.891` (−1.0 dBFS), and knee `CEILING * MARGIN = 0.86427` (−1.27 dBFS)).
  - In `AudioEngine::output_stage` (`src/audio/mod.rs:821-836`), `(live + take)` and `monitor` (backing track + click) are scaled by `MIX_HEADROOM` and fed into a **second** lookahead limiter in series (`self.mix_limiter`, also `CEILING = 0.891`, knee `0.86427`).
  - However, `InputState::on_input` (`src/audio/mod.rs:1120-1131`) **only** reads `self.mix_limiter.take_gr_db()`:
    ```rust
    let mix_gr = self.mix_limiter.take_gr_db();
    self.levels.gr_db.store(mix_gr, Relaxed);
    if mix_gr < 0.0 {
        self.limit_indicator = 1.0;
    }
    ```
  - `self.chain.master_limiter.take_gr_db()` and `self.take_chain.master_limiter.take_gr_db()` are **never read** (`DspChain` does not even expose `take_gr_db()`).
- **Measured evidence:**
  - Running `cargo run --release --example fidelity_render` across all 5 bundled presets × 7 synthetic DI phrases (35 renders total, including `clean_arpeggio` and `dynamics`) shows `sample_peak = 0.8628..0.8793` and `lufs_i = -5.92..-8.63 LUFS` on **every single render**.
  - That means `self.chain.master_limiter` is in continuous gain reduction on every preset, while the TUI's `LIM` badge and `gr_db` readout report **`0.0 dB`** whenever solo guitar is played (because `self.chain.master_limiter` already clamps the guitar to `≤ 0.891`, which after `* MIX_HEADROOM (0.631)` enters `self.mix_limiter` at `0.562 < 0.864`).

---

### 2. `Limiter` Cycle-Rate (82 Hz) Envelope Drop, Hard-Clamp Overshoot & Pre-Corner Gain Smearing (`src/dsp/limiter.rs:28-35, 197-268`) — **CRITICAL**

- **What the code actually does:**
  1. `Limiter` uses an instantaneous peak follower with **zero hold time** and `ENV_RELEASE_MS = 40.0` ms (`src/dsp/limiter.rs:34, 213-217`), driving a gain smoother with `ATTACK_MS = 0.15` ms and `RELEASE_MS = 25.0` ms.
  2. An 82.41 Hz low-E guitar note has a period of `12.13 ms` (and drop-D 73.4 Hz is `13.6 ms`). Because all tube, fuzz, and drive stages in the engine use **asymmetric waveshapers**, one half-cycle peak is significantly taller than the other, so maximum peaks arrive once every `12.13 ms`.
  3. Over `12.13 ms`, `self.env` decays by $1 - e^{-12.13 / 40.0} = 26.2\%$ (`-2.64 dB`), which is **8.7× larger than the 3% `MARGIN` (`0.97`)**!
  4. As `self.env` droops by 26% between consecutive positive peaks of a sustained low note, `self.gain` opens up during each cycle and then slams back down in `0.15 ms` when the next positive peak hits:
     - This **modulates sustained low notes at 82.4 Hz** (intermodulation distortion / warble on sustained notes).
     - Because `self.gain` has opened up between cycles, the next cycle peak overshoots `0.864` (up to `0.879` base-rate peak) and slams into `corner_l/r`'s **4× hard clipper (`u.clamp(-ceil, ceil)`)** (`clamp_hits > 0`)!
  5. Additionally, in `Limiter::process` (`src/dsp/limiter.rs:239-253`), `self.delay_l[self.pos] * self.gain` applies `self.gain` **before** `self.corner_l.process(...)`. Because `corner_l` has an `up_hist` FIR interpolator delay of `~5.5` base-rate samples before its 4× closure clamps `u`, multiplying by `self.gain` before `corner_l` wastes `5.5` samples of lookahead (`67 - 6 = 61` samples effective lookahead instead of `66.5` samples) and smears fast 0.15 ms attack gain changes through the 12-tap upsampling FIR filter.

---

### 3. Backing Track + Guitar Intermodulation in `output_stage` & Sample-Peak Import Normalization (`src/audio/mod.rs:115, 821-836`, `src/ui/practice.rs:537-556`) — **CRITICAL**

- **What the code actually does:**
  1. `output_stage` (`src/audio/mod.rs:821-836`) scales `program` (`live + take`) and `monitor` (`backing + click`) by `MIX_HEADROOM = 0.630_957_3` (`-4.0 dB`), sums them, and runs them through `self.mix_limiter` (knee `0.891 * 0.97 = 0.86427`).
  2. Even on a single guitar at ceiling (`0.891`) plus a `-6.0 dBFS` backing track (`0.5012`), the sum after `-4.0 dB` `MIX_HEADROOM` is:
     $$(0.891 + 0.5012) \times 0.6309573 = 0.8784 > 0.86427 \text{ (limiter knee!)}$$
  3. Worse, `PracticeUi::normalize_import` (`src/ui/practice.rs:537-556`) normalizes imported backing tracks by **base-rate sample peak** rather than **4× true peak**. Mastered MP3/FLAC/WAV backing tracks routinely carry `+1.0 to +2.0 dB` of inter-sample true-peak overshoot (`~0.56–0.63`), pushing `mix_limiter`'s 4× `det_l/r` detector to `(0.891 + 0.60) * 0.631 = 0.941` (`+0.74 dB` over the knee).
  4. When a recorded take or loop (`take_l`) or metronome click (`0.5`) is also playing, the sum into `mix_limiter` reaches `1.42–1.73` (`+4.3 to +6.0 dB` over the knee).
  5. Because `mix_limiter` applies **one shared gain** to `program + monitor`, every kick and snare hit in the backing track modulates the guitar's gain (pumping the guitar's sustain to the beat of the backing track), and every guitar pick attack ducks the backing track—unless the user manually lowers the guitar volume so the sum drops below `0.86427`.

---

### 4. Newly Recorded Takes Play Back at Frame `0` Instead of `start_frame` (`src/ui/practice.rs:649-705`) — **CRITICAL**

- **What the code actually does:**
  - In `src/recording.rs:362-366`, the capture worker constructs the finished `PlayerTrack` with `start: 0`.
  - In `PracticeUi::poll_capture` (`src/ui/practice.rs:649-705`), the UI reads `let start_frame = capture.start_frame.load(Relaxed) as usize;` and stores `track.start_ticks = start_ticks` on the control-thread `Session` (so the TUI draws the waveform at the right place), **but never sets `player_track.start = start_frame` before calling `engine.install_track(...)`**!
- **Audio impact:**
  - Any raw take recorded anywhere other than frame `0` (e.g., after seeking into a backing track, or inside a loop region `[loop_start, loop_end)`) is installed into `PlayerVoice` at `start = 0`.
  - On playback, the recorded take either plays completely out of sync at the start of the timeline (`0:00`) or is completely silent inside the loop region where it was just recorded.

---

### 5. Sustain Chokepoints in `NoiseGate` (`src/dsp/effects/noise_gate.rs:60-129`) and `Mesa` Preamp Cascade (`src/dsp/amp/mesa.rs:141-145`) — **HIGH**

- **`NoiseGate` (`src/dsp/effects/noise_gate.rs`):**
  1. Uses a `10.0 ms` detector release (`release_coeff: smoother(10.0, sr)`), which droops between half-cycles of an 82.4 Hz low-E string (`6.07 ms` half-period), causing `self.envelope` to read ~5 dB below the true note peak and ripple at `2 * f0`.
  2. Has **zero hysteresis** (`let open = self.envelope >= threshold_lin;`). As a sustaining note decays near `threshold_lin`, the detector ripple causes `open` to drop false early (or chatter), cutting off the sustain tail ~6 dB earlier than necessary.
- **`Mesa` Low-String Sustain Collapse (`src/dsp/amp/mesa.rs`):**
  - Measured by `cargo run --release --example amp_analysis -- --cab`:
    `Mesa + Mesa cab` has `pluck E2: sustain -8.1 dB @300ms (DI -6.4)` — meaning a plucked low-E note on the high-gain Dual Rectifier decays **1.7 dB faster than the raw unamplified dry DI**!
  - Root cause: `stage_hp_1` (`225 Hz` 2nd-order HP) and `stage_hp_2` (`320 Hz` 2nd-order HP) strip `-21.4 dB` at `82.41 Hz` between stage 1 and stage 3 while `split_gain3` leaves `k2 ≈ 1.65` and `k3 ≈ 1.09`. As soon as an E2 note decays slightly in stage 1, stages 2 and 3 drop below their clipping knees and the note falls into the `-21.4 dB` inter-stage HP cut.

---

## Architecture of the Remediation

1. **`Limiter` Sustain-Safe Peak-Hold & Inner-Corner Gain Application (`src/dsp/limiter.rs`):**
   - Add a `15.0 ms` peak-hold window (`HOLD_MS = 15.0`, `hold_samples`, `hold_left`) to `Limiter`'s envelope follower so any sustained guitar note down to drop-D/C (`73–82 Hz`, period `12.1–13.6 ms`) holds `self.env` completely flat across full waveform cycles—eliminating 82 Hz gain modulation (IMD) and inter-cycle overshoot into `corner_l/r`'s hard clamp.
   - Move `* self.gain` inside `corner_l` and `corner_r`'s 4× closure (`|u| (u * g).clamp(-ceil, ceil)`) so `corner_l/r` interpolates the clean un-modulated signal and applies `g` at the exact center of the 4× oversampler (recovering 5.5 base-rate samples of lookahead while keeping `lim.latency() == 78`).
2. **Full Limiter Telemetry (`DspChain::take_gr_db`) & Non-Ducking `output_stage` Headroom (`src/dsp/mod.rs`, `src/audio/mod.rs`, `src/ui/practice.rs`):**
   - Expose `DspChain::take_gr_db(&mut self) -> f32` and combine `chain_gr`, `take_gr`, and `mix_gr` via `combined_gr_db(chain_gr, take_gr, mix_gr) = chain_gr.min(take_gr) + mix_gr` in `InputState::on_input`, so `Levels::gr_db` and `Levels::limiting` (`LIM`) truthfully report gain reduction from *any* limiter touching the guitar.
   - Upgrade `PracticeUi::normalize_import` to normalize imported backing tracks by **4× true peak** (using `Oversampler4`) to `-6.0 dBFS` (`0.5012`), preventing inter-sample overs on mastered tracks from eating the mix headroom.
   - Set `MIX_HEADROOM = 0.562_341_3` (`-5.0 dB`, down from `-4.0 dB` `0.630_957_3`) so a full-scale guitar (`0.891`) plus a `-6.0 dBFS` true-peak backing track (`0.5012`) sums to `0.7829` (`-2.13 dBFS`), sitting **`0.86 dB` strictly below `mix_limiter`'s `0.86427` knee** with **`0.0 dB` gain reduction** (zero ducking and zero backing-track intermodulation on guitar sustain).
   - Guard inter-stream ring pushes in `on_input_chunk` per whole frame (`self.producer.slots() >= self.out_channels`) so an overrun can never push a partial stereo frame and swap L/R channels.
3. **Recorded Take Alignment (`src/ui/practice.rs`):**
   - In `PracticeUi::poll_capture`, set `player_track.start = start_frame;` before `engine.install_track(...)` so newly recorded takes play back at the exact timeline frame they were captured at.
4. **Sustain Preservation in `NoiseGate` & `Mesa` (`src/dsp/effects/noise_gate.rs`, `src/dsp/amp/mesa.rs`, `docs/fidelity/baseline-synth-48k.toml`):**
   - Add 6 dB opening/closing hysteresis (`HYSTERESIS_RATIO = 0.5`, `is_open: bool`) and a `25.0 ms` detector release to `NoiseGate` so once a note opens the gate, it sustains 6 dB deeper into its decay without low-string ripple or chatter, while remaining closed in silence.
   - Lower `Mesa`'s inter-stage high-passes and re-match its output scalar so `Mesa`'s 300 ms E2 pluck sustain exceeds the dry DI rather than collapsing early.
   - **As built (2026-11-22):** `stage_hp_1 225 → 120 Hz`, `stage_hp_2 320 → 180 Hz`, the body shelf `320 Hz/+9 dB → 180 Hz/+7 dB`, the preamp gain taper `210 → 390`, and the output trim `5.7760 → 4.7768`. The originally proposed `160/240 Hz` corners were measured to still sustain 3.6 dB worse than the DI and to drop the A3 harmonic ratio below its 10% floor; see `docs/fidelity-implement.md` §2026-11-22 and the test `mesa_e2_pluck_sustains_at_least_as_long_as_dry_di`.
   - Re-bless `docs/fidelity/baseline-synth-48k.toml` and verify all CI gates pass.

# Agents.md — headroom

## Project overview

headroom is a real-time guitar amplifier emulator that runs in the terminal. It captures audio from an audio interface, processes it through a full signal chain (noise gate → overdrive pedals → amp model → cabinet simulation → EQ → flanger → delay → reverb), and writes the processed signal back out. The UI is a ratatui TUI with live VU meters, knob sections, and a preset browser.

**Platform:** multiplatform (via cpal)
**Language:** Rust
**Minimum Rust:** 1.96+

---

## Architecture

### Signal chain (in order)

```text
Guitar input
  → Noise Gate          (envelope follower + gain ramp)
  → Whammy              (pitch shift)
  → Wah                 (manual treadle + envelope auto-wah)
  → Compressor          (peak-follower detector → hard-knee gain computer)
  → Fuzz                (TYPE: Big Muff | Fuzz Face | Tone Bender; GUITAR knob models the guitar-volume cleanup/loading on the Fuzz Face)
  → TS-808 Tube Screamer (input coupling → 720 Hz clipping-stage gain shelf → symmetric diode soft-clip → variable tone LP)
  → DS-1 Distortion     (DC block → 80 Hz HP → silicon diode hard-clip → active tone LP/HP blend)
  → ML-2 Metal Core     (metal distortion)
  → RAT                 (LM308 op-amp distortion, reverse Filter)
  → Tube Driver         (starved-plate 12AX7 overdrive)
  → Pre-amp EQ          (low shelf 100 Hz / mid peak 650 Hz / high shelf 3 kHz — shapes what the amp clips)
  → Uni-Vibe            (0 = chorus, 1 = vibrato)
  → Clean boost         (linear Power-Boost-style front-end gain; Bass/Treble shelves, no clipping)
  → Amp model           (switchable: Marshall JCM800 | Mesa Dual Rectifier | Randall Warhead | Vox AC30 | Hiwatt DR103 | Marshall Plexi | Fender Twin | Supro Combo | Tweed Deluxe — 8× oversampled)
  → Cabinet sim         (switchable: Mesa 4×12 | Marshall 4×12 | Orange PPC412 | WEM 4×12 | Vox 2×12 | Fender 2×12 | Supro 1×10 | Tweed 1×12 — multi-mic IR)
  → Rotary              (RA-200-family spinning-speaker swirl, post-cab)
  → Graphic EQ          (band sliders)
  → Parametric EQ       (low shelf 120 Hz / mid peak 800 Hz Q 1.5 / high shelf 5 kHz)
  → Flanger             (TYPE: generic stereo LFO-swept comb | Electric Mistress — mono, shorter throw, filter-matrix freeze)
  → Chorus              (stereo chorus)
  → Phaser              (TYPE: generic four-stage stereo | Phase 90 — mono, script)
  → Tremolo / Vibrato   (amplitude modulation)
  → Delay               (three modes: digital ping-pong | tape/EP-3 | Binson Echorec drum echo; 0–500 ms)
  → Stereo Reverb       (dual decorrelated Freeverb cores + 15 ms predelay and a slow wet LFO)
  → Master-bus widener  (stereo mid/side enhancement)
  → Output limiter      (master-bus lookahead limiter, stereo-linked, −1 dBFS)
```

Every bypassable stage can be toggled independently with `D` (removal is `Del`);
the order can be changed at runtime with `[` / `]` (see `ChainStage::default_order`).
`Space` / `Enter` drive the practice transport from any panel.

**Monitor-only buses.** The practice metronome and the practice player (backing
track + recorded take) are summed into the output **after** the recording tap (see
`audio/mod.rs`), so none of them is ever captured in a rendered WAV. The backing
track and click ride a separate **monitor bus**; the live guitar and the re-amped
take/looper bus ride the **program** bus. At the output stage both buses get the
same −5 dB `MIX_HEADROOM` trim, are summed, and the whole mix goes through one
stereo-linked lookahead limiter at −1 dBFS (`MIX_CEILING`). The trim leaves a
full-scale guitar plus a −6 dBFS true-peak backing 0.86 dB below the limiter
knee, so the limiter stays fully open (0.0 dB gain reduction) and the backing is
never ducked under the guitar; the metronome click (`CLICK_GAIN = 0.12`) is
budgeted into that same margin. Any gain reduction it does apply is shared by both
buses, preserving the balance.
Loudness is made up after the converter (interface/headphone volume), not by
pushing the limiter. Imports are normalized to −6 dBFS true peak. The practice player
reads two pre-decoded stereo tracks against a shared timeline cursor with a loop
region; decoded buffers are installed lock-free and displaced buffers are
disposed of on the control thread.

### Key modules to know

| Area | What it does |
| ------ | ------------- |
| Audio engine | Real-time processing loop — latency-sensitive, no allocations on the hot path |
| Amp models | Three distinct DSP paths (tube soft-clip, silicon clip, solid-state rail-clip) with per-model tone stacks and rectifier sag simulation |
| Cabinet sim | Multi-stage biquad EQ chains that model close-mic'd 4×12 responses |
| TUI | ratatui-based UI: selector row (amp + cabinet), pedals row, amp/FX row, VU meters, practice timeline pane, preset browser overlay; the chain ribbon, amp panel, timeline, and pedalboard can be shown/hidden with `1`–`4` |
| Preset system | TOML files loaded from `./presets/` and `~/.config/headroom/presets/`. The boot rig is a **vanilla** clean Plexi + Greenback with every pedal off and neutral stereo width (`DEFAULT_*` in `src/dsp/mod.rs`) — deliberately not a sound in its own right. Twelve bundled presets were retired on 2026-09-29 because the tone models changed under them; eleven remain retired and are recoverable from git, indexed in [`docs/retired-presets.md`](docs/retired-presets.md). AC/DC — Back in Black was restored and re-voiced, the `_alt_` experiments were retired, and the bundle was curated to five presets in one commit on 2026-11-13 (`8ce656e`): Back in Black, Eagles solo, Stairway, Comfortably Numb outro solo, and Time solo. |
| Practice / jam-along | `src/practice.rs` (shared transport + offline decode via symphonia), `src/dsp/player.rs` (audio-thread `PlayerVoice`), `src/ui/practice.rs` (timeline pane + track browser), `src/dsp/resample.rs` (shared windowed-sinc resampler) |
| Sessions / export | `src/session.rs` (runtime session/track state), `src/project.rs` (portable project folders), `src/export.rs` (offline take render) |
| Plugin hosting | `src/host/` — CLAP effect insert (`clap` feature) and macOS Audio Unit amp override (`au` feature) |
| Analysis / calibration | `src/analysis/` — offline metrics (BS.1770 LUFS, LTAS), the deterministic synthetic DI corpus, and offline preset rendering; `examples/fidelity_render.rs` is the harness; `src/audio/calibration.rs` is the input trim/wizard state |

---

## Running the project

```bash
cargo run            # debug build
cargo run --release  # release build (use this when testing audio — debug can underrun)
```

Startup prompts for input device → input channel → output device. The processed signal is written to all output channels.

---

## Sound analysis tools

The repository includes several standalone analysis utilities under `examples/` for inspecting DSP behavior, cabinet response, and signal-chain characteristics. These are useful when debugging amp models, cabinet simulation, and tone-shaping stages:

- `examples/amp_analysis.rs` — analyzes amp-model behavior
- `examples/cab_analysis.rs` — inspects cabinet response curves
- `examples/cab_spectrum.rs` — visualizes cabinet frequency content
- `examples/au_cab_extract.rs` and `examples/au_params.rs` — inspect AudioUnit cabinet and parameter data
- `examples/cone_interference.rs`, `examples/di_compare.rs`, `examples/knob_match.rs`, and `examples/rig_loudness.rs` — compare signal paths, input stages, and loudness behavior
- `examples/fidelity_render.rs` — the fidelity harness: renders presets offline over the synthetic corpus or a DI manifest, reports loudness/tone/level metrics, and checks against `docs/fidelity/baseline-synth-48k.toml` (see `CONTRIBUTING.md` → "Fidelity harness")
- `examples/audio_probe.rs` — diagnoses audio-device startup failures (per-device stream probes)
- `examples/bench.rs` — plain timing harness for the DSP chain
- `examples/drive_analysis.rs` — nonlinear characterisation of the drive pedals

External impulse responses (IRs) for cabinet simulation are stored in `~/.config/headroom/irs/`.

---

## Documentation

The user-facing guide is the in-app help overlay (`K`), the README, and
`docs/guide.md` (the full key/feature reference). Design/as-built notes live in
`docs/` (`fidelity-plan.md`, `fidelity-implement.md`), and the off-path
product/engineering roadmap is `roadmap-next.md` at the root — its first section
is a **historical** handoff (2026-10-12, superseded); for current state read
`docs/audit-2026-11-16.md` and the latest commit. For running parallel feature
branches/agents, see `docs/parallel-work.md`. There is no separate docs website.

---

## Design docs (keep in sync)

- `docs/fidelity-plan.md` is the design/acceptance document;
  `docs/fidelity-implement.md` is the as-built record. Log every
  routed/topology commit in its increment log.
- `docs/fidelity-references.md` is the evidence matrix for historical gear claims.
- `docs/retired-presets.md` indexes the twelve retired bundled presets, why they
  were retired, and the one-line git recipe to restore any of them.
- `docs/dsp-findings-2026-09.md` is the previous DSP/tone audit (limiter
  ceiling, biquad state resets, amp gain staging, cab loading, export parity)
  that the current rework phases came from.
- `docs/chain-audit-2026-10.md` is the current end-to-end chain audit. Its
  status block at the top is the source of truth: Phases 1–2 are complete and
  Phase 3 is complete for everything offline-verifiable; the remaining items
  need a live interface or a control-thread redesign. The as-built record is the
  `chain-audit-*` rows in `docs/fidelity-implement.md`.
- The timeline/session export and storage contracts were folded into the module
  docs of `src/export.rs` and `src/project.rs`; the session invariants live in
  `src/session.rs`.
- Reference input calibration (the `target_peak_dbfs` values, `REFERENCE_VERSION`,
  and the harness baseline) is a maintainer task with its own runbook in
  `CONTRIBUTING.md` → "Reference calibration (maintainers)"; the measured rig is
  recorded in `docs/fidelity-implement.md`. Don't change those targets without
  following that procedure.
- There is no docs-parity rule for a website; user-facing behavior is documented in
  the README and the in-app `K` reference.

---

## DSP constraints (important for agents touching audio code)

- **No heap allocations on the audio thread.** All buffers must be pre-allocated. Do not introduce `Vec::push`, `Box::new`, channels that allocate, or any other allocating call inside the real-time callback.
- **No blocking on the audio thread.** No mutexes that can be held by the UI thread while the audio thread waits. Use lock-free primitives (atomics, `Arc`, single-producer channels) for communication between the UI and audio threads.
- **Biquad state must be preserved across buffer boundaries.** Filter state lives outside the processing loop and is passed in by reference each call.
- **Knob values are normalized 0.0–1.0 internally.** The TUI displays them as 0–10; conversion happens at the UI layer.
- **Rectifier sag is stateful.** The sag envelope has attack and release times that differ per amp model; do not reset this state on model switch unless explicitly tested.
- **Practice tracks are never freed on the audio thread.** Decode/resample offline on the control thread, hand the finished track over through an `rtrb` ring, and ship any displaced track back for disposal (the same discipline as plugin inserts and external IRs). The transport is a per-callback `Transport` snapshot of relaxed atomics.

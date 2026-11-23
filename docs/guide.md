# headroom user guide

A practical walkthrough of the terminal guitar rig. For the exhaustive key list
press `K` in the app; this guide covers the workflows most people need.

## Build & run

Requires Rust 1.96+, a guitar, an audio interface with a high-impedance
instrument input, and speakers or headphones.

```bash
git clone https://github.com/cesaraaron/headroom
cd headroom
cargo run --release
```

Use `--release`: a debug build can underrun the audio callback. On first launch
the app prompts for your **input device**, then **input channel**, then **output
device**. The processed signal is written to all output channels.

## Panels

The UI is split into panels you focus with the number keys; pressing the same
number again hides the panel. The app opens with every panel visible; `1`–`4`
focus the chain, amp, timeline, or pedalboard, and pressing the focused number
again hides it. When a panel closes, focus returns to the **practice timeline**
if it is open (otherwise the chain ribbon):

| Key | Panel |
| --- | --- |
| `1` | Chain / signal flow |
| `2` | Amp |
| `3` | Practice timeline |
| `4` | Pedals |

`Tab` / `Shift-Tab` cycle focus through the visible panels (1–4), `←`/`→` move
within the focused panel, and `D` bypasses a pedal while leaving it on the board,
so the same key turns it back on. `Del` removes a pedal from the board and
`A` adds one. Amp and cab have no bypass. On the pedalboard, `A` opens the
**add-pedal** picker; elsewhere `A` opens the amp model browser.

`Space` and `Enter` are the practice transport from **any** panel, without
moving focus: `Space` plays/pauses and `Enter` jumps to the start (the loop
in-point when looping). If the timeline is hidden, either key reveals it so the
playhead is visible; the cursor stays on the panel you were using.

The mouse is a second way to move focus, never a way to edit a value: click a
panel to focus it (a hidden panel is shown), click a knob or tile to focus it,
and in the timeline click a track row to select it or the waveform to move the
playhead. Clicks are ignored while a browser or dialog is open.

## Calibrate the input

Amp breakup depends on how hard your interface drives the input, so calibrate
once per guitar/interface combination.

1. Press `N`.
2. Set the interface gain as low as practical (so hard strums don't clip) and
   leave it there.
3. Choose the **pickup class** with `←`/`→`.
4. `Enter` to start. Mute the strings for the ~2 s noise capture, then strum an
   open E hard four times for the ~8 s level capture.
5. Review the measured P99 peak, noise floor, and proposed trim. `Enter` saves,
   `R` retries, `0` resets to no trim, `Space` A/Bs the proposed trim.

The header reads `IN uncal` until you calibrate and shows the applied trim after
(e.g. `IN +7.5`). The trim is applied to the dry input **before** the noise gate,
so the tuner, meters, recordings, and every effect see the calibrated signal.
Recalibrate with `N` whenever you change the interface gain, guitar, or pickups.

## Signal chain

The default order is:

```text
NOISE GATE → WHAMMY → CRY BABY → DYNA COMP → BIG MUFF → TS-808 → DS-1 → ML-2 METAL CORE
  → RAT → TUBE DRIVER → PRE-AMP EQ → UNI-VIBE → POWER BOOST → AMP → CAB
  → ROTARY → GE-7 → PARAMETRIC EQ → FLANGER → CE-2 → PHASER → TREMOLO/VIBRATO
  → DELAY → SPRING REVERB
```

Stages are **reorderable**: focus the chain (`1`) and use `[` / `]` to move the
selected stage earlier or later. The shipped order keeps the amp and cab
consecutive; rack effects normally sit after the cab. A stage placed between
`AMP` and `CAB` is processed at line level, as if in a virtual load box or
effects loop — it is not a pedal wired into the speaker cable.

Amp and cabinet are switchable: `A` opens the amp model browser and `C` the
cabinet browser. Each built-in amp has its own front-panel knobs; the cabinet
stage adds mic position, dynamic/ribbon blend, and room amount. `I` opens the
external IR browser and `X` bypasses the IR.

The **MASTER** cell sits at the end of the chain header (panel 1), just before the
`OUTPUT` label: it is the rig's output level, `-6` to `+6 dB` with `0.0` (unity)
at centre. Select it with `←`/`→` in panel 1 and adjust it with `↑`/`↓`; `D`
resets it to unity. Unlike the stages it cannot be reordered. When the board is
too long for the header, the row scrolls to keep the selected stage visible and
marks the clipped end with `…`. It is a level control, not a tone control: unlike
an amp's own master it does not sit in the feedback path, and it works the same on
every amp model — including the five that have no master knob of their own. It
scales the guitar signal only, so turning it up does not also turn up a backing
track, the metronome, or the looper, which is what makes it useful for balancing
the guitar against a backing track. The top of its range reaches the chain's
output ceiling, so turning it up past the point where the signal is already loud
engages the limiter — just as winding up a real power amp does. At the output the
guitar, backing, and metronome click are summed and the mix is given 5 dB of
internal headroom before one safety limiter, so the backing is never ducked under
your playing and the guitar/backing balance is preserved; the limiter stays fully
open on ordinary playing — including with the metronome running — and only catches
a stacked take or an over-hot backing. That costs about 5 dB of
output level — turn up your interface or headphones to compensate. Imports are
normalized to −6 dBFS true peak, and you balance the two with the track gain and
the MASTER.

The **OUT** meter shows the output level, the held true-peak tick, and the
total gain reduction in dB beside the `LIM` badge — the rig's own master limiter
plus the output ceiling, so a solo guitar that is being held down shows it even
when the final mix limiter is untouched. Press **`F3`** to cycle the UI theme —
`rust` (the
default, the warm amber-orange of the project this one is forked from) or `teal`;
the choice is saved and restored on restart.

Moving the focus between panels cross-fades the highlight over about a sixth of a
second, so a `Tab` or a number key reads as a move rather than a jump. Press
**`F6`** to turn that animation off — the highlight then switches instantly, which
some people prefer and some slow terminals need. It is on by default, and the
choice is saved with the theme (`~/.config/headroom/ui.conf`) and restored on
restart.

`W` toggles the master-bus stereo width (neutral / wide).

`S` saves the session to its folder; when the session is new the session
browser opens asking for a name. (Saving the rig as a preset lives on `s`
inside the preset browser.)

## Expression pedal (MIDI)

MIDI is on by default: headroom connects to the first MIDI input and binds the
standard **Expression** CC (11). Moving the pedal drives the wah's treadle and
switches it to manual mode, overriding a preset's auto-wah. You can also set the
wah's `MODE` knob to manual and play `POSITION` by hand.

Press **`F2`** for the **MIDI bindings** screen: it lists every bindable target
with its current CC. Move to a target, press `Enter`, then move the control you
want to use — the next CC it sends binds to that target. `D` unbinds, `↑`/`↓`
move, `R` reconnects the input, and `Esc` leaves. Every change is written straight
back to `midi.conf`, and bindings take effect immediately.

You can also edit `~/.config/headroom/midi.conf` by hand (`<cc> = <target>` maps
another CC; targets include `wah_position`, `wah_mode`, `delay_time`, `delay_mix`,
`reverb_mix`, `boost_gain`, `master_width`, …):

```text
enabled = true
clock = true            # follow MIDI clock → delay TIME
cc = 11                 # wah treadle
20 = delay_mix
21 = reverb_mix
```

With `clock = true`, an incoming 24-ppqn **MIDI clock** sets the delay `TIME` to
the beat when it fits the 0–500 ms delay range (slower tempos clamp to 500 ms),
and the footer shows `MIDI CLK <bpm>`; `Start`/`Continue`/`Stop` are followed. When the clock stops, the `TIME` knob and the `;` tap-tempo take back
over (the last clocked value stays until you change it).

## Presets

A preset is a snapshot of the whole rig. Press `P` to open the browser:

| Key | Action |
| --- | --- |
| `↑` / `↓`, `Enter` | Navigate / apply (audio stays uninterrupted) |
| `/` | Search: type to filter by name (`Backspace`; `Esc` clears) |
| `s` | Save the current rig as a preset |
| `e` / `i` | Export / import a preset file |
| `f` | Favorite the selected preset |
| `x` | A/B: swap the last two applied presets |
| `d` | Delete (user presets only) |
| `p` | Close the browser |

Applying a preset switches the rig without stopping audio. Favorites are marked
with a star and tags (artist / genre / role) show in brackets; bundled presets
ship with the app and your saved ones add a `user` tag.

Where things live:

- Presets: `~/.config/headroom/presets/`
- External IRs: `~/.config/headroom/irs/`
- Sessions: `~/.config/headroom/sessions/`
- Recoverable takes: `~/.config/headroom/recovery/`
- Import library: `~/.config/headroom/practice.conf`

Sessions bundle the rig plus timeline tracks (and clips the referenced IR) into a
portable folder. Press `J` for the session browser: `N` new, `S` save, `A` save
as, `Enter` load, `D` delete, and `/` to search. A new session starts on the
factory rig. Abandoned dry takes also appear here as "recoverable takes" you can
restore into the current session.

The session's name is shown at the bottom-left, with a `*` while there are unsaved
changes. Quitting (`Q` / Ctrl-C), starting a new session (`N`), or loading another
(`Enter`) while there are unsaved changes asks first — `S` save · `D` discard ·
`Esc` cancel — rather than silently dropping the work. Saving a session that has
never been named asks for a name. Discard also drops that session's unsaved takes,
so abandoned recordings are only offered back after a crash.

## Practice & recording

- **Metronome** — `M` opens it (on the timeline, lowercase `m` mutes the selected
  track, so use uppercase **`M`** there). `←`/`→` set the tempo, `Space`
  starts/stops. The metronome is monitor-only and is never recorded.
- **Backing track** — `B` opens the import browser (MP3 / WAV / FLAC). Selecting
  a file adds it as a track at the playhead; `/` searches the list. `L` opens the
  **library** settings: the directory to fetch from, plus *only this path* and
  *include subpaths* (off by default), persisted in
  `~/.config/headroom/practice.conf`:

  ```text
  path     = ~/Music/guitar
  only     = false   # true = use only this path
  subpaths = false   # recurse into subdirectories
  ```

  `$HEADROOM_PRACTICE_DIR` overrides `path` (the legacy
  `$RUSTY_AMP_PRACTICE_DIR` is still read).
- **Dry-take recording** — `R` arms and stops a dry (pre-rig) raw take. The take
  auto-plays and lands on the timeline; its row expands to the full pane while
  recording (it returns to the previous height when you stop). Backing tracks and
  recorded takes are summed into the output **after** the recording tap, so they
  are never captured into a rendered WAV.
- **Timeline** — focus it with `3`, or use the global transport at any time:
  `Space` plays/pauses and `Enter` jumps to the start (the loop in-point when
  looping), both without moving focus and both revealing the pane if it was
  hidden. `↑`/`↓`
  select a track, `←`/`→` seek, `+`/`−` pick the step
  (0.01/0.05/0.1/0.5/1/5/10/30 s, clamped at both ends), `m` mutes
  (uppercase `M` opens the metronome), `G` sets track gain, `H` moves a clip (its arrows move by the step and
  `+`/`−` change it), `Z` changes the selected row's height (full, then 50/50
  with a second row, then back) and `V` cycles the waveform glyph
  style (braille / sextant / quadrant / half-block), `Shift`+`A` toggles the
  waveform's vertical gain (normalized to each track's peak, or absolute),
  `Shift`+`↑`/`↓` zoom the time axis around the playhead for millisecond detail,
  `[`/`]`/`L` set the loop
  in/out and toggle looping, `Del` removes a track, and `E` exports the unmuted
  raw takes as a WAV (`Tab` in the export dialog switches between the **full
  session** — the default — and exactly the **loop region**). A time ruler above
  the rows shows where the playhead sits,
  the waveform is drawn as a fine envelope that grows live while a take records,
  and rows default to three lines so the waveform is readable.
- **Tuner** — `T` opens a chromatic tuner with a cents meter and spectrum. The
  rig is bypassed while it is open so you tune the dry signal.

## Plugins

The default build includes plugin hosting; both features can be disabled at
compile time.

- **CLAP effect insert** (`clap` feature) — press `V` to scan and browse
  installed CLAP plugins. `Enter` loads the selected plugin as the chain's
  stereo insert (the first row clears it); `Tab` opens its parameter editor,
  where `↑`/`↓` select and `←`/`→` adjust.
- **macOS Audio Unit amp override** (`au` feature, macOS only) — press `U` to
  scan and browse installed AUs. `Enter` loads one in the amp position and
  activates it (the built-in amp and cab are bypassed by default); `Z` toggles
  the override live, and inside the browser `C` switches between the plugin's
  own cab and feeding the built-in cab / external IR. On non-macOS this feature
  is a no-op.

Loaded plugins and AUs are captured in sessions and included in offline take
renders.

## License

Apache 2.0. See [`LICENSE`](../LICENSE) and [`NOTICE`](../NOTICE).

# Record engine review: accuracy, performance, and sound aesthetics

## Scope and architecture

This review audits the active turntable physics, resampling, phono coloration, scratch gating, vinyl surface modeling, and browser AudioWorklet integration across:

1. Core Rust DSP crate in [`src/acoustic.rs`](../src/acoustic.rs), [`src/mechanics.rs`](../src/mechanics.rs), [`src/resampler.rs`](../src/resampler.rs), [`src/scratch_gate.rs`](../src/scratch_gate.rs), [`src/vinyl_vfx.rs`](../src/vinyl_vfx.rs), and [`src/gesture.rs`](../src/gesture.rs).
2. Browser AudioWorklet processor and deck hosts in `bitneedle-app` (`web/js/player/player-worklet.js`, `web/js/player/headless-player.js`, `player-contract/src/player_deck.rs`) and `wavey.baby` (`src/bitneedle-deck.js`, `src/record-groove.js`).

```mermaid
flowchart LR
  Pointer["Pointer and transport input"] --> Host["Deck host (headless-player.js / bitneedle-deck.js)"]
  Host -->|"MessagePort commands + PCM windows"| Worklet["BitneedlePlayerProcessor (player-worklet.js)"]
  Worklet --> Mechanics["DeckMechanicalState (mechanics.rs)"]
  Mechanics --> Resampler["Catmull-Rom + windowed sinc (resampler.rs)"]
  Resampler --> Phono["Velocity law + RiaaSpeedTilt (acoustic.rs)"]
  Phono --> VFX["Surface foley + VinylVfxProcessor (vinyl_vfx.rs)"]
  VFX --> Gate["ScratchGate v11 + fader (scratch_gate.rs)"]
```

---

## Measured baseline

Release benchmarks on Apple Silicon at `48 kHz` (`128`-frame blocks):

| Benchmark or probe | Measured result | Engineering takeaway |
| --- | --- | --- |
| Mechanics solver (`48 kHz`, tight servo) | `228.95x` real time (`0.44%` of budget) | Active-set friction solver costs minimal CPU at audio rate. |
| Mechanics solver (`192 kHz` substeps) | `72.12x` real time (`1.39%` of budget) | Four-substep oversampling remains well inside callback limits. |
| Full `ScratchAcousticDsp` (`2.5x` sine scratch) | `78.68x` real time (`1.27%` of budget) | Scalar Rust path leaves wide headroom; `8x–16x` stereo sinc is the peak hotspot. |
| Gentle dub stroke (`0.5 Hz`, `±0.3x` peak) | Tracking RMS error `0.0014`, LF share `0.990` | Low-speed hand servo tracks smooth sinusoidal motion closely. |
| Full-grip grab (`1.0x -> 0.0x`) | Settled in `8 ms` (`1.0 ms` audio sweep) | Palm stop feels immediate without excessive reverse bounce in continuous feed. |
| Powered electronic brake (`1.0x -> rest`) | Settled in `451 ms` | Linear pitch ramp matches direct-drive DJ braking duration. |
| Pointer filter (`60 Hz`, `35 ms` EMA) | `9.2%` mid-stroke wobble, `57.3 ms` reversal | Fixed `35 ms` rate EMA adds reversal lag. |
| Pointer filter (`60 Hz`, adaptive `8..35 ms`) | `4.5%` mid-stroke wobble, `18.0 ms` reversal | Departure-adaptive rate filtering cuts reversal lag by `68%`. |

---

## Part 1: Accuracy findings

### 1.1 Unbounded dead-reckoning invents reverse motion when a finger stops (`P0`)

In [`src/acoustic.rs`](../src/acoustic.rs), `reckoned_rate` extrapolates velocity slope across `reach_frames` (`50 ms` = `2,400` frames at `48 kHz`) rather than `motion_interval_frames` (`~400–800` frames at `120–60 Hz`). When a finger decelerates to a stop on the platter and `pointermove` stops firing, extrapolating a negative slope across `2,400` frames drives `reckoned_rate` past `0.0` into reverse motion (up to `-3.4x`) for `~45 ms` before snapping back to `target_rate`.

**Resolution:** Bound the slope horizon to `frames_since_motion.min(motion_interval_frames)` and prevent extrapolated rate from crossing `0.0` when `target_rate` and `previous_target_rate` share the same sign.

### 1.2 Locked-playback fast path freezes `release_grip`, causing a 5 ms slam on pause (`P0`)

In [`src/acoustic.rs`](../src/acoustic.rs), servo capture locks `platter_rate` and `record_rate` to `motor_rate` while checking `!self.hand_contact` without checking `self.release_grip == 0.0`. Once locked, `advance_deck_mechanics_with_factors` returns early before `self.release_grip *= release_grip_decay`. If servo capture locks within `31 ms` of a hand release near `1.0x`, `release_grip` stays frozen above `0.0` and re-engages phantom palm friction on the next motor stop, halting the record in `~5 ms` instead of running the `451 ms` motor brake.

**Resolution:** Require `self.release_grip == 0.0` in both the locked-playback fast path and the servo-capture snap.

### 1.3 Settled `1.0x` bit-transparency gaps (`P0`)

Three production paths depart from unity pass-through during settled `1.0x` playback:

1. **Sub-sample fractional phase lock after spin-up or scratch release** ([`src/resampler.rs`](../src/resampler.rs), [`src/acoustic.rs`](../src/acoustic.rs)): Locking `effective_rate` to `1.0` freezes `self.position.fract()` at whatever random fractional offset $t \in [0, 1)$ the read head landed on. At $t = 0.5$, 4-tap Catmull-Rom attenuates `12 kHz` by `-1.07 dB`, `16 kHz` by `-3.25 dB`, and `20 kHz` by `-8.2 dB` at `48 kHz`.
2. **Permanent 19 kHz pole when `acoustic_enabled == true`**: `drag_lowpass_alpha(1.0)` evaluates to `0.91685` (`19 kHz` 1-pole IIR, `-2.07 dB` at `15 kHz`) during nominal `1.0x` playback.
3. **Full-range `tanh()` compression when `soft_clip == true`**: `mixed.tanh()` compresses every sample without a linear knee (`0.95 -> 0.740`, `-2.17 dB`). Matching `vinyl_vfx::soft_limit` (`KNEE = 0.75`) keeps nominal levels bit-exact linear while protecting peaks above `0.75`.

### 1.4 Three-stick static indeterminacy under nonzero holding torque (`P0`)

In [`src/mechanics.rs`](../src/mechanics.rs), simultaneous sticking across bearing, slipmat, and hand produces a rank-4 `5x5` matrix. The rest-equilibrium shortcut only handles `motor_torque_nm == 0.0 && stylus_torque_nm == 0.0`. Any nonzero motor or stylus torque inside the static holding envelope while a stationary hand holds a stopped record fails all 27 active-set combinations and triggers `DeckRecoveryOperation::MechanicalAdvance`. In addition, `STATIC_ENTRY_RATIO = 0.98` needs `(static_limit * 0.98).max(kinetic_limit)` so configs with `kinetic_limit > 0.98 * static_limit` never hit a deadband.

**Resolution:** Compute closed-form static torque allocation across bearing, slipmat, and hand whenever all three velocities sit within `REST_ANGULAR_VELOCITY_RAD_S` and total load fits inside static limits.

### 1.5 Locked-groove paging, seam continuity, and host release lock (`P0` / `P1`)

1. **WASM `commit_window` clears active groove locks**: `commit_window` in [`src/acoustic.rs`](../src/acoustic.rs) resets `self.locked_groove_start = -1.0` even on streamed window swaps (`reset_position == None`). Preserve `locked_groove_start` unless `reset_position` explicitly relocates transport.
2. **Locked-groove seam step and window clamping**: The 24-sample (`0.5 ms`) Hermite bridge enters at `t = 1/25 = 0.04` instead of `0.0` at `offset = -12.0`, clamps out-of-window indices instead of returning `None`, and turns phase-mismatched seams into a `200 Hz – 2 kHz` thud every revolution. Replacing it with a clean `5 ms` equal-power loop crossfade plus an authentic physical groove-jump stylus tick when `surface_enabled` is active gives clean musical loops with real vinyl pulse.
3. **`stylus_tap_degrees` wrap and host release anchor**: Wrap backward stylus-tap offsets through `normalize_locked_groove_position`, and support `atCurrentPosition` in `player-worklet.js` so scratch release re-locks directly on sample-accurate `dsp.position`.

### 1.6 Browser deck host mismatches (`P0` / `P1`)

- **Scratch gain parity (`0.55` / `-5.2 dB`)**: `ScratchAcousticDsp`'s `1.50x` overspeed cap is calibrated for `default_scratch_level = 0.55`. Hosts must apply `0.55` scratch output-gain trim on grab and restore program volume on release.
- **Sample-timed pointer transport**: Hosts must stamp `outputFrame` and `inputAudioTime` via `AudioContext.getOutputTimestamp()` so `player-worklet.js` advances `handPositionNow` by actual message latency.
- **Cross-sample-rate source swap**: Rescale `positionFrames` by `newSampleRate / oldSampleRate` when swapping between `48 kHz` decoded streams and `AudioContext`-rate mastered buffers, and resume active playback after `window-transport-init`.

---

## Part 2: Performance findings

1. **Stereo-fused resampler (`P1`)**: `bandlimited` in [`src/resampler.rs`](../src/resampler.rs) runs `256–512` `f64` divisions and `8` `sin_cos()` calls per stereo frame at `8x–16x`, duplicating identical kernel weights across Left and Right channels. Fusing stereo channel interpolation halves high-speed sinc work immediately.
2. **Steady-state transcendental elimination (`P1`)**:
   - Short-circuit `ScratchGate::advance_envelope` in [`src/scratch_gate.rs`](../src/scratch_gate.rs) when `(target - gate).abs() <= 1e-12` (eliminates `48,000` `exp()`/s during settled `1.0x` playback).
   - Cache `drag_lowpass_alpha` across constant-rate runs and bypass at settled `1.0x`.
   - Replace the three Gaussian `(-d*d/k).exp()` dips in [`src/acoustic.rs`](../src/acoustic.rs) with rational `1.0 / (1.0 + x + 0.5 * x * x)` approximations.
   - Hoist `stylus_tracing_alpha`, `hold_release` decay, `INNER_FIRE` block filter alpha, and `WORN_HALO` bin filter alpha out of inner channel/sample loops.
   - Zero only unrendered tail frames in `self.output` rather than pre-filling the full buffer before overwriting.
3. **Zero-allocation audio-thread safety (`P1`)**:
   - Replace 2-channel `Vec<f64>` fields (`drag_lowpass_state`, `last_output_samples`, `last_emitted_samples`, `seam_repair_from`) with inline `[f64; 2]` stack arrays so `render()` allocates zero heap memory from frame 0.
   - Export `install_vinyl_vfx_polar` and `reserve_groove_wear_for_frames` to WASM so hosts can pre-allocate polar delay memory outside active playback.
   - Batch coalesced pointer events to one worklet `motion` post per frame and avoid duplicate full-track PCM copies in browser hosts.

---

## Part 3: Sound aesthetics findings

1. **Overspeed headroom and slow-drag anti-imaging**: Apply the smooth $C^1$ `1.50x` phono headroom curve whenever `cartridge_velocity_gain` is enabled (even when `acoustic_enabled == false`) so fast `3x–4x` chirps and flares never hard-clip `[-1, 1]`, and attenuate slow-drag cubic spectral images whenever `riaa_speed_tilt` boosts off-speed highs.
2. **Off-speed tonearm subsonic rolloff**: Real tonearm compliance (`~10–12 Hz`) and preamp filtering reject subsonic excursions. Adding an off-speed `12 Hz` high-pass removes quasi-DC turnaround pulses and fader-cut thumps while leaving settled `1.0x` playback bit-exact.
3. **Manual crossfader de-click in `Baby` mode**: Smooth `manual_fader_gain` inside `ScratchAcousticDsp::apply_crossfader_trace` with a fast optical-fader time constant (`~0.8 ms`) so manual `Baby`-mode cuts never emit 1-sample step clicks.
4. **Authentic `WORN_HALO`, `SurfaceBed`, and locked-groove jump tick**:
   - `VINYL_VFX_WORN_HALO` previously held one crackle hash across an entire `1/2048` angular bin (`42` samples = `0.88 ms` rectangular pulse at `33.33 RPM`) and re-randomized angles every turn. Pinning narrow `1–2` sample bipolar impulses to fixed disc angles sounds like real physical wear on the vinyl surface.
   - Scale `SurfaceBed` (`needle-surface.opus` and sparse crackle fallback) pitch advancement and gain by platter speed so stopping the platter brings surface noise naturally to rest, and reduce synthetic fallback noise to realistic vinyl surface floor.
   - Pair the `5 ms` equal-power locked-groove seam crossfade with a subtle groove-wall stylus jump tick (`contact_impulse`) on each revolution wrap when `surface_enabled` is active, matching the rhythmic tactile click of a physical locked groove.

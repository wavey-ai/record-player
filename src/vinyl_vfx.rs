//! Geometry-driven vinyl VFX shared by live playback and offline REMIX.
//!
//! The processors in this module use record coordinates rather than wall
//! clock time. A scene therefore keeps its phase when the platter slows,
//! reverses, or moves under a hand.
//!
//! The polar memory stores one revolution of audio indexed by angle at
//! full fidelity: 2^17 bins per turn oversamples a 33 1/3 RPM revolution
//! at 48 kHz (86,400 frames) by ~1.5x, writes fill every bin the stylus
//! crosses, and reads interpolate between bins. Each bin is tagged with
//! the unwrapped turn time it was written, so a read only returns audio
//! the stylus actually cut on the pass being asked for.

use std::f64::consts::TAU;

pub const VINYL_VFX_NONE: u32 = 0;
/// Retired from the picker on 2026-12-12, with every scene below that says
/// so. THREE NEEDLES is the one scene the picker keeps. Each retired code
/// stays reserved and each branch stays in `process_frame`: a take cut with
/// one of these scenes, and a share code carrying it, still render as they
/// were made.
///
/// ADJACENT GHOST folds into the stylus tap — a second stylus up to a turn
/// behind the first — which takes its name.
pub const VINYL_VFX_ADJACENT_GHOST: u32 = 1;
/// Kept, and locked as it stands on 2026-12-12: see the
/// `three_needles_is_locked_*` tests. A change to what it sounds like
/// belongs in a new scene code beside this one.
pub const VINYL_VFX_THREE_NEEDLES: u32 = 2;
/// Retired from the picker on 2026-12-12. The angle gate already cuts
/// sectors out of the turn.
pub const VINYL_VFX_CUT_CONSTELLATION: u32 = 3;
/// Retired from the picker on 2026-12-12. The stylus tracing limit already
/// tightens toward the label.
pub const VINYL_VFX_INNER_FIRE: u32 = 4;
/// Retired from the picker on 2026-12-12. It is THREE NEEDLES with its heads
/// sent to opposite walls, at two spacings that follow nothing.
pub const VINYL_VFX_SPLIT_WALLS: u32 = 5;
/// Retired from the picker on 2026-12-12. It wears as it plays, and nothing
/// the picker keeps builds while the record turns.
pub const VINYL_VFX_WORN_HALO: u32 = 6;
/// Retired from the picker on 2026-12-12, with the scenes cut to leave fewer.
pub const VINYL_VFX_PINCH: u32 = 7;
/// Retired from the picker on 2026-09-09. The code stays reserved and the
/// branch stays in `process_frame`: a take cut with this scene, and a share
/// code carrying it, still render as they were made. See `docs/DECK_VFX.md`.
pub const VINYL_VFX_NULL_POINTS: u32 = 8;
/// Retired from the picker on 2026-12-12. It builds turn on turn, and on a
/// locked groove — where one turn is the next — what it adds is level into
/// the limiter.
pub const VINYL_VFX_OVERCUT: u32 = 9;
pub const VINYL_VFX_MAX_SCENE: u32 = VINYL_VFX_OVERCUT;

/// Where THREE NEEDLES stands its other two heads, as a fraction of one
/// revolution — the near head at the spacing, the far one at twice it.
///
/// SPREAD steps this ladder rather than sweeping it. What makes the scene
/// work is the heads landing on the beat, and a locked groove is exactly one
/// turn, so these are fractions of the loop itself and are musical without
/// anything knowing the tempo. Even thirds — where the scene was nailed
/// down, and right only for a loop holding a multiple of three beats — is
/// one rung among them now.
///
/// Nothing reaches half a turn. The far head sits at twice the near one, so
/// at a half it would land a full revolution back, which on a locked groove
/// is the needle itself.
const THREE_NEEDLE_SPACINGS: [f64; 6] = [
    1.0 / 16.0,
    1.0 / 8.0,
    3.0 / 16.0,
    1.0 / 4.0,
    1.0 / 3.0,
    3.0 / 8.0,
];

/// Where each rung of the ladder stands on the SPREAD's throw: the centre
/// of its sixth, so the amounts that landed the rungs when the ladder was
/// stepped land them still.
fn three_needle_anchor(index: usize) -> f64 {
    (index as f64 + 0.5) / THREE_NEEDLE_SPACINGS.len() as f64
}

/// The spacing SPREAD is standing on. The ladder's six rungs are anchors
/// and the throw between them is continuous: a record's own beat divides a
/// turn where it divides it — `cut_rpm ÷ (k × BPM₀)`, which is 0.267 on an
/// 84 BPM pressing and on no rung — and the heads have to be able to stand
/// there, or they beat against every record that is not cut at a round
/// number. Below the first anchor is the first rung, above the last the
/// last; zero never arrives, an amount that low having already turned the
/// processor off upstream.
pub(crate) fn three_needle_spacing(amount: f64) -> f64 {
    let count = THREE_NEEDLE_SPACINGS.len();
    let amount = if amount.is_finite() { amount.clamp(0.0, 1.0) } else { three_needle_anchor(4) };
    if amount <= three_needle_anchor(0) {
        return THREE_NEEDLE_SPACINGS[0];
    }
    for index in 1..count {
        let (low, high) = (three_needle_anchor(index - 1), three_needle_anchor(index));
        if amount <= high {
            let along = (amount - low) / (high - low);
            return THREE_NEEDLE_SPACINGS[index - 1] + (THREE_NEEDLE_SPACINGS[index] - THREE_NEEDLE_SPACINGS[index - 1]) * along;
        }
    }
    THREE_NEEDLE_SPACINGS[count - 1]
}

/// The inverse: the amount that lands a spacing, on a rung or between two.
#[cfg(test)]
pub(crate) fn three_needle_amount(spacing: f64) -> f64 {
    let count = THREE_NEEDLE_SPACINGS.len();
    let spacing = if spacing.is_finite() { spacing } else { THREE_NEEDLE_SPACINGS[4] };
    if spacing <= THREE_NEEDLE_SPACINGS[0] {
        return three_needle_anchor(0);
    }
    for index in 1..count {
        let (low, high) = (THREE_NEEDLE_SPACINGS[index - 1], THREE_NEEDLE_SPACINGS[index]);
        if spacing <= high {
            let along = (spacing - low) / (high - low);
            return three_needle_anchor(index - 1) + (three_needle_anchor(index) - three_needle_anchor(index - 1)) * along;
        }
    }
    three_needle_anchor(count - 1)
}

/// The swing that pinches: only the slow, wide lateral motion carries the
/// stylus far enough up the walls to matter, and band-limiting to it keeps
/// the octave it generates well clear of Nyquist.
const PINCH_SWING_HZ: f64 = 900.0;
/// How hard the ride is driven before it is bounded.
///
/// At 3.4 a mastered track reached full scale and clipped. The scene stands
/// clear of the ceiling at this figure and still widens the record.
const PINCH_RIDE: f64 = 2.5;
/// The room the ride needs, as a fraction of the cut, at full RIDE.
///
/// The ride is added to one wall and taken off the other, so it costs
/// headroom. A record mastered to the ceiling has none to give: played at
/// unity it clipped 1,584 samples of a twenty second passage whatever the
/// drive was set to, because the cut was already at full scale before the
/// scene added anything. So the cut steps back by what the ride can put on
/// top of it, which costs about 2 dB at full RIDE and clips nine samples of
/// the same passage.
const PINCH_HEADROOM: f64 = 0.35;
/// The floor under the ride, and how many poles hold it.
///
/// Squaring a band returns the difference of every pair of partials as well
/// as their sum. The sums are the octave the scene is for. The differences
/// run down to zero, and dense music puts most of its pairs close together,
/// so most of the square's energy lands below the music.
///
/// The ride enters the groove antiphase, which makes all of it side channel.
/// A lathe cannot cut bass into the sides — the stylus lifts out of the
/// groove — so a cutting chain takes the bass to the middle first, and an
/// elliptical equaliser does it between 150 and 300 Hz. This floor stands at
/// the top of that range. Measured on a mastered track, the ride carried 467
/// times the record's own side-channel bass at 70 Hz and 16 times at 300 Hz.
const PINCH_RIDE_FLOOR_HZ: f64 = 300.0;
/// The floor in OVERCUT's loop, for the same reason and against a longer
/// arithmetic: the loop repeats once a revolution, so what it sums under
/// this floor is slower than the turn itself.
const OVERCUT_FLOOR_HZ: f64 = 28.0;

/// The lathe's protection circuit, and where it holds the low end.
///
/// A cutter head moves the stylus vertically for the side channel, and it can
/// only move so far before the stylus leaves the groove. So a cutting chain
/// carries an elliptical equaliser, which takes the low end toward the middle
/// as it approaches that limit. It is a dynamic circuit and not a fixed
/// filter: it acts on the passages that ask for it and leaves the rest alone.
///
/// Two scenes here manufacture side content. PINCH makes it by construction,
/// because the ride enters the groove antiphase. OVERCUT makes it by
/// compounding, because one generation's difference between the walls is fed
/// into the next. Both end on this, so the gain each is set to is a question
/// about what it sounds like rather than about what it does to the sides.
///
/// `ELLIPTICAL_RATIO` is how much low side the circuit allows against the low
/// middle beside it. Below that figure nothing happens at all.
const ELLIPTICAL_HZ: f64 = 200.0;
const ELLIPTICAL_RATIO: f64 = 0.50;
const ELLIPTICAL_ATTACK_HZ: f64 = 60.0;
const ELLIPTICAL_RELEASE_HZ: f64 = 3.0;
/// The gain the previous revolution is mixed back at, from LAYERS at zero to
/// LAYERS at full.
///
/// A locked groove hands the loop the same audio every turn, so the returns
/// add to each other instead of decaying and the sum converges on
/// `1 / (1 - gain)` times the cut. The gain used to run to 0.92 into a hard
/// clamp, which on a mastered track came back 4.8 dB above the record with
/// sixty times its side-channel bass.
///
/// The ceiling under it is a knee now, so the loop has room to be worth
/// hearing. Measured on a locked groove cut from a master already at 0.98,
/// with LAYERS at full:
///
/// Measured on a master already at 0.98, at full LAYERS. `locked` is one
/// revolution repeated; `playing` is a record walking through the passage.
///
/// | gain | locked | playing | peak | clipped | side/mid bass |
/// | ---- | ------ | ------- | ---- | ------- | ------------- |
/// | 0.50 |  1.6dB |  -0.4dB | 0.88 |       0 |         0.012 |
/// | 0.70 |  2.5dB |  +0.1dB | 0.90 |       0 |         0.021 |
/// | 0.85 |  3.2dB |  +0.6dB | 0.91 |       0 |         0.031 |
///
/// Neither the ceiling nor the sides set this. The knee holds the peak well
/// past a gain of one, and the elliptical circuit acts at a side-to-middle
/// figure of 0.5, which the loop does not approach.
///
/// Two things do. Stability is the hard limit: what one revolution returns is
/// `gain` less what the 7 kHz lowpass, the floor and the interpolation of the
/// polar read take — about half of it for ordinary programme, but nearly all
/// of it for content that is low, coherent and repeating, which is exactly
/// what a locked groove hands back. A gain of one against a return of one is
/// a loop that never decays, so the range stops well short of it.
///
/// Taste is the other, and it is what set the figure. At 0.70 a playing
/// record keeps the level it came in at, so LAYERS changes the record rather
/// than its loudness, and the build arrives on the locked groove where the
/// scene is for. The sum is taken through `tanh`, so the loop must not drive
/// it far past the knee: at a layer near the old 0.70 the resonant return
/// reached about 1.7 times the dry and every peak arrived compressed, which
/// reads as crackle. A ceiling of 0.45 keeps the return under about 0.8.
const OVERCUT_LAYER_MINIMUM: f64 = 0.10;
const OVERCUT_LAYER_RANGE: f64 = 0.35;

/// Where a pivoted arm is tangent to the groove, as a fraction of the way
/// through the programme — the outer null first, because a record plays
/// outward-in. Baerwald's two radii on a twelve inch, over the band a record
/// is actually cut in.
const NULL_POINT_OUTER: f64 = 0.29;
const NULL_POINT_INNER: f64 = 0.93;
/// The tangency error at its worst — the outer edge — brought to one.
const NULL_POINT_ERROR_SCALE: f64 = 3.6;

const POLAR_BIN_SHIFT: u32 = 17;
const POLAR_BINS: usize = 1 << POLAR_BIN_SHIFT;
const POLAR_BIN_MASK: usize = POLAR_BINS - 1;
const POLAR_UNWRITTEN_TURN: i32 = i32::MIN;
const WEAR_BINS: usize = 2_048;
/// How long one groove position takes to wear through, at full amount and
/// under a stylus that keeps returning to it.
const WEAR_FULL_SECONDS: f64 = 20.0;
const CONSTELLATION_SECTORS: u32 = 12;
const CONSTELLATION_DEFAULT_PATTERN: u32 = 0b1011_0100_1101;

/// One revolution of stereo polar memory, allocated lazily when a polar scene
/// (Adjacent Ghost, Three Needles, Split Walls, or Overcut) is activated.
///
/// Each bin stores its stereo sample (`[f32; 2]`) and the exact signed
/// revolution index (`i32`, `POLAR_UNWRITTEN_TURN` when empty), cutting tag
/// storage in half compared to `f64` timestamps while remaining exact across
/// ±2^31 revolutions.
pub struct VinylVfxPolarMemory {
    samples: Vec<[f32; 2]>,
    written: Vec<i32>,
    filled: usize,
}

impl VinylVfxPolarMemory {
    pub fn new() -> Self {
        Self {
            samples: vec![[0.0; 2]; POLAR_BINS],
            written: vec![POLAR_UNWRITTEN_TURN; POLAR_BINS],
            filled: 0,
        }
    }

    fn reset(&mut self) {
        self.samples.fill([0.0; 2]);
        self.written.fill(POLAR_UNWRITTEN_TURN);
        self.filled = 0;
    }

    fn memory_bytes(&self) -> usize {
        self.samples.len() * std::mem::size_of::<[f32; 2]>()
            + self.written.len() * std::mem::size_of::<i32>()
    }
}

impl Default for VinylVfxPolarMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for VinylVfxPolarMemory {
    fn clone(&self) -> Self {
        Self {
            samples: self.samples.clone(),
            written: self.written.clone(),
            filled: self.filled,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.samples.clone_from(&source.samples);
        self.written.clone_from(&source.written);
        self.filled = source.filled;
    }
}

#[derive(Clone, Copy)]
struct VfxBlockCoeffs {
    sample_rate: f64,
    inv_frame_span: f64,
    inv_total_frames: f64,
    start_turns: f64,
    delta_turns: f64,
    start_position: f64,
    delta_position: f64,
    direction: f64,
    needs_polar: bool,
    three_needle_spacing: f64,
    constellation_pattern: u32,
    constellation_alpha: f64,
    pinch_swing_alpha: f64,
    pinch_floor_alpha: f64,
    null_dc_alpha: f64,
    overcut_alpha: f64,
    overcut_floor_alpha: f64,
    elliptical_corner: f64,
    elliptical_attack: f64,
    elliptical_release: f64,
    ghost_alpha: f64,
    inner_fire_heat_start: f64,
    inner_fire_delta_heat: f64,
    inner_fire_alpha_start: f64,
    inner_fire_delta_alpha: f64,
}

impl VfxBlockCoeffs {
    fn new(scene: u32, amount: f64, frame_count: usize, context: VinylVfxContext) -> Self {
        let sample_rate = finite_or(context.sample_rate, 48_000.0).max(1.0);
        let start_turns = finite_or(context.start_turns, 0.0);
        let end_turns = finite_or(context.end_turns, start_turns);
        let start_position = finite_or(context.start_position, 0.0);
        let end_position = finite_or(context.end_position, start_position);
        let delta_turns = end_turns - start_turns;
        let inv_total_frames = 1.0 / context.total_frames.max(1) as f64;
        let uses_elliptical = matches!(scene, VINYL_VFX_PINCH | VINYL_VFX_OVERCUT);
        let (
            inner_fire_heat_start,
            inner_fire_delta_heat,
            inner_fire_alpha_start,
            inner_fire_delta_alpha,
        ) = if scene == VINYL_VFX_INNER_FIRE {
            let r0 = (start_position * inv_total_frames).clamp(0.0, 1.0);
            let r1 = (end_position * inv_total_frames).clamp(0.0, 1.0);
            let h0 = amount * (0.35 + 0.65 * r0.powf(1.35));
            let h1 = amount * (0.35 + 0.65 * r1.powf(1.35));
            let a0 = 1.0 - (-TAU * (18_000.0 - h0 * 11_000.0) / sample_rate).exp();
            let a1 = 1.0 - (-TAU * (18_000.0 - h1 * 11_000.0) / sample_rate).exp();
            (h0, h1 - h0, a0, a1 - a0)
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };
        Self {
            sample_rate,
            inv_frame_span: if frame_count > 1 {
                1.0 / (frame_count - 1) as f64
            } else {
                0.0
            },
            inv_total_frames,
            start_turns,
            delta_turns,
            start_position,
            delta_position: end_position - start_position,
            direction: if delta_turns < 0.0 { -1.0 } else { 1.0 },
            needs_polar: VinylVfxProcessor::needs_polar_memory(scene),
            three_needle_spacing: if scene == VINYL_VFX_THREE_NEEDLES {
                three_needle_spacing(amount)
            } else {
                0.0
            },
            constellation_pattern: if scene == VINYL_VFX_CUT_CONSTELLATION {
                constellation_pattern(context.pressing_seed)
            } else {
                0
            },
            constellation_alpha: if scene == VINYL_VFX_CUT_CONSTELLATION {
                1.0 - (-1.0 / (sample_rate * 0.0018)).exp()
            } else {
                0.0
            },
            pinch_swing_alpha: if scene == VINYL_VFX_PINCH {
                1.0 - (-TAU * PINCH_SWING_HZ / sample_rate).exp()
            } else {
                0.0
            },
            pinch_floor_alpha: if scene == VINYL_VFX_PINCH {
                1.0 - (-TAU * PINCH_RIDE_FLOOR_HZ / sample_rate).exp()
            } else {
                0.0
            },
            null_dc_alpha: if scene == VINYL_VFX_NULL_POINTS {
                1.0 - (-TAU * 18.0 / sample_rate).exp()
            } else {
                0.0
            },
            overcut_alpha: if scene == VINYL_VFX_OVERCUT {
                1.0 - (-TAU * 7_000.0 / sample_rate).exp()
            } else {
                0.0
            },
            overcut_floor_alpha: if scene == VINYL_VFX_OVERCUT {
                1.0 - (-TAU * OVERCUT_FLOOR_HZ / sample_rate).exp()
            } else {
                0.0
            },
            elliptical_corner: if uses_elliptical {
                1.0 - (-TAU * ELLIPTICAL_HZ / sample_rate).exp()
            } else {
                0.0
            },
            elliptical_attack: if uses_elliptical {
                1.0 - (-TAU * ELLIPTICAL_ATTACK_HZ / sample_rate).exp()
            } else {
                0.0
            },
            elliptical_release: if uses_elliptical {
                1.0 - (-TAU * ELLIPTICAL_RELEASE_HZ / sample_rate).exp()
            } else {
                0.0
            },
            ghost_alpha: if scene == VINYL_VFX_ADJACENT_GHOST {
                1.0 - (1.0 - 0.22_f64).powf(48_000.0 / sample_rate)
            } else {
                0.0
            },
            inner_fire_heat_start,
            inner_fire_delta_heat,
            inner_fire_alpha_start,
            inner_fire_delta_alpha,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct VinylVfxContext {
    pub sample_rate: f64,
    pub rpm: f64,
    pub start_turns: f64,
    pub end_turns: f64,
    pub start_position: f64,
    pub end_position: f64,
    pub total_frames: usize,
    pub pressing_seed: u32,
}

impl Default for VinylVfxContext {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            rpm: 33.333_333,
            start_turns: 0.0,
            end_turns: 0.0,
            start_position: 0.0,
            end_position: 0.0,
            total_frames: 0,
            pressing_seed: 0,
        }
    }
}

/// Preallocated state for one graph instance.
///
/// Live players keep one instance beside the acoustic DSP. Offline buses use
/// the same type, so a scene's block order and state transitions are shared.
///
/// `Clone` is for the replay snapshot: a replay is a transaction on the live
/// deck, and the revolution memory and the halo it leaves behind belong to
/// the record that was playing, not to the take that was replayed.
pub struct VinylVfxProcessor {
    scene: u32,
    amount: f64,
    polar: Option<Box<VinylVfxPolarMemory>>,
    last_write: Option<(f64, [f32; 2])>,
    wear: Vec<f32>,
    lowpass: [f64; 2],
    /// The floor PINCH and OVERCUT put under what they add. PINCH stands
    /// three of its four poles here, the first being `lowpass[0]`; OVERCUT
    /// stands one per channel.
    highpass: [f64; 3],
    /// The elliptical circuit: the low band of the side and of the middle,
    /// then an envelope on each.
    elliptical: [f64; 4],
    gate_gain: f64,
}

impl Clone for VinylVfxProcessor {
    fn clone(&self) -> Self {
        Self {
            scene: self.scene,
            amount: self.amount,
            polar: self.polar.clone(),
            last_write: self.last_write,
            wear: self.wear.clone(),
            lowpass: self.lowpass,
            highpass: self.highpass,
            elliptical: self.elliptical,
            gate_gain: self.gate_gain,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.scene = source.scene;
        self.amount = source.amount;
        match (&mut self.polar, &source.polar) {
            (Some(dst), Some(src)) => dst.clone_from(src),
            (dst, Some(src)) => *dst = Some(src.clone()),
            (dst, None) => *dst = None,
        }
        self.last_write = source.last_write;
        self.wear.clone_from(&source.wear);
        self.lowpass = source.lowpass;
        self.highpass = source.highpass;
        self.elliptical = source.elliptical;
        self.gate_gain = source.gate_gain;
    }
}

/// Two million bins are not a debug line. The scene, the amount and how
/// much of each buffer is holding something are.
impl std::fmt::Debug for VinylVfxProcessor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VinylVfxProcessor")
            .field("scene", &self.scene)
            .field("amount", &self.amount)
            .field("polar_filled", &self.polar.as_ref().map_or(0, |p| p.filled))
            .field("wear_level", &self.wear_level())
            .finish_non_exhaustive()
    }
}

impl Default for VinylVfxProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl VinylVfxProcessor {
    pub fn new() -> Self {
        Self {
            scene: VINYL_VFX_NONE,
            amount: 1.0,
            polar: None,
            last_write: None,
            wear: Vec::new(),
            lowpass: [0.0; 2],
            highpass: [0.0; 3],
            elliptical: [0.0; 4],
            gate_gain: 1.0,
        }
    }

    /// True for scenes that read back from the revolution polar buffer.
    pub const fn needs_polar_memory(scene: u32) -> bool {
        matches!(
            scene,
            VINYL_VFX_ADJACENT_GHOST
                | VINYL_VFX_THREE_NEEDLES
                | VINYL_VFX_SPLIT_WALLS
                | VINYL_VFX_OVERCUT
        )
    }

    pub fn has_polar_memory(&self) -> bool {
        self.polar.is_some()
    }

    /// Installs a pre-allocated polar buffer off-RT so selecting a polar scene
    /// inside an audio callback never allocates.
    pub fn install_polar_memory(&mut self, memory: Box<VinylVfxPolarMemory>) {
        if self.polar.is_none() {
            self.polar = Some(memory);
        }
    }

    pub fn set_scene(&mut self, scene: u32, amount: f64) {
        let scene = scene.min(VINYL_VFX_MAX_SCENE);
        let amount = finite_or(amount, 1.0).clamp(0.0, 1.0);
        if Self::needs_polar_memory(scene) && self.polar.is_none() {
            self.polar = Some(Box::new(VinylVfxPolarMemory::new()));
        }
        if scene == VINYL_VFX_WORN_HALO && self.wear.is_empty() {
            self.wear.resize(WEAR_BINS, 0.0);
        }
        if self.scene != scene {
            self.scene = scene;
            self.reset_transient_state();
        }
        self.amount = amount;
    }

    pub fn scene(&self) -> u32 {
        self.scene
    }

    pub fn amount(&self) -> f64 {
        self.amount
    }

    pub fn reset_transient_state(&mut self) {
        if let Some(polar) = self.polar.as_mut() {
            polar.reset();
        }
        self.last_write = None;
        self.lowpass = [0.0; 2];
        self.highpass = [0.0; 3];
        self.elliptical = [0.0; 4];
        self.gate_gain = 1.0;
    }

    /// Clears the wear bins.
    ///
    /// Wear deliberately survives a scene change — `set_scene` resets the
    /// transient state and leaves this standing, because a worn record is
    /// worn whichever scene is reading it. So this is the only way it goes
    /// away, short of a new record on the platter.
    pub fn reset_wear(&mut self) {
        self.wear.fill(0.0);
    }

    /// Everything this processor has accumulated: the revolution memory,
    /// the wear, and the filters riding on both.
    pub fn reset_all(&mut self) {
        self.reset_transient_state();
        self.reset_wear();
    }

    /// The halo, for a take's world: WORN HALO's bins, 0..=1 by phase
    /// within one revolution.
    pub fn halo_wear_map(&self) -> Vec<f32> {
        self.wear.clone()
    }

    /// Restores a halo. Shorter maps leave the rest of the turn mint;
    /// longer ones are cut to the bins there are.
    pub fn restore_halo_wear(&mut self, map: &[f32]) {
        if map.is_empty() || !map.iter().any(|value| value.is_finite() && *value > 0.0) {
            self.wear.fill(0.0);
            return;
        }
        if self.wear.len() != WEAR_BINS {
            self.wear.resize(WEAR_BINS, 0.0);
        }
        self.wear.fill(0.0);
        for (slot, value) in self.wear.iter_mut().zip(map.iter()) {
            *slot = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 };
        }
    }

    /// Mean wear around the revolution, 0..=1 — the number the meter fills to.
    pub fn wear_level(&self) -> f64 {
        if self.wear.is_empty() {
            return 0.0;
        }
        let total: f64 = self.wear.iter().map(|value| f64::from(*value)).sum();
        total / self.wear.len() as f64
    }

    /// The worst-worn bin, 0..=1 — the meter's tick. A record worn through
    /// in one bar reads far worse here than its mean admits.
    pub fn wear_peak(&self) -> f64 {
        self.wear
            .iter()
            .fold(0.0_f64, |peak, value| peak.max(f64::from(*value)))
    }

    /// How much of the revolution memory holds this record, 0..=1.
    pub fn polar_fill_ratio(&self) -> f64 {
        let filled = self.polar.as_ref().map_or(0, |polar| polar.filled);
        filled as f64 / POLAR_BINS as f64
    }

    /// What this processor is holding, in bytes. Reported rather than
    /// assumed: the Vfx row shows the real cost of the memory a scene reads
    /// back from, and the buffers are the largest thing on a deck.
    pub fn memory_bytes(&self) -> usize {
        self.polar.as_ref().map_or(0, |polar| polar.memory_bytes())
            + self.wear.len() * std::mem::size_of::<f32>()
    }

    pub const fn wear_bin_count() -> usize {
        WEAR_BINS
    }

    pub const fn polar_bin_count() -> usize {
        POLAR_BINS
    }

    pub fn process_interleaved(
        &mut self,
        samples: &mut [f32],
        channel_count: usize,
        context: VinylVfxContext,
    ) {
        if self.scene == VINYL_VFX_NONE
            || self.amount <= f64::EPSILON
            || !(1..=2).contains(&channel_count)
        {
            return;
        }
        let frame_count = samples.len() / channel_count;
        if frame_count == 0 {
            return;
        }
        let coeffs = VfxBlockCoeffs::new(self.scene, self.amount, frame_count, context);
        for frame_index in 0..frame_count {
            let offset = frame_index * channel_count;
            let mut frame = [samples[offset], samples[offset]];
            if channel_count == 2 {
                frame[1] = samples[offset + 1];
            }
            self.process_frame(&mut frame, channel_count, frame_index, context, &coeffs);
            samples[offset] = frame[0];
            if channel_count == 2 {
                samples[offset + 1] = frame[1];
            }
        }
    }

    pub fn process_planar(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        context: VinylVfxContext,
    ) {
        if self.scene == VINYL_VFX_NONE || self.amount <= f64::EPSILON {
            return;
        }
        let frame_count = left.len().min(right.len());
        if frame_count == 0 {
            return;
        }
        let coeffs = VfxBlockCoeffs::new(self.scene, self.amount, frame_count, context);
        for frame_index in 0..frame_count {
            let mut frame = [left[frame_index], right[frame_index]];
            self.process_frame(&mut frame, 2, frame_index, context, &coeffs);
            left[frame_index] = frame[0];
            right[frame_index] = frame[1];
        }
    }

    /// Takes the low end toward the middle when the sides ask for more than a
    /// groove will hold. See `ELLIPTICAL_HZ`.
    fn bass_to_middle(&mut self, frame: &mut [f32; 2], coeffs: &VfxBlockCoeffs) {
        let mid = (f64::from(frame[0]) + f64::from(frame[1])) * 0.5;
        let side = (f64::from(frame[0]) - f64::from(frame[1])) * 0.5;
        let corner = coeffs.elliptical_corner;
        self.elliptical[0] += (side - self.elliptical[0]) * corner;
        self.elliptical[1] += (mid - self.elliptical[1]) * corner;
        let side_low = self.elliptical[0];
        let mid_low = self.elliptical[1];

        // The envelope rises quickly and falls slowly, so the circuit answers
        // a bass note as it arrives and does not chatter between them.
        let attack = coeffs.elliptical_attack;
        let release = coeffs.elliptical_release;
        for (slot, level) in [(2usize, side_low.abs()), (3usize, mid_low.abs())] {
            let rate = if level > self.elliptical[slot] { attack } else { release };
            self.elliptical[slot] += (level - self.elliptical[slot]) * rate;
        }

        let allowed = self.elliptical[3] * ELLIPTICAL_RATIO;
        let carried = self.elliptical[2];
        // Only what is over the allowance moves, and only the low band moves:
        // the sides keep everything above the corner.
        let held = if carried > allowed && carried > 1.0e-9 {
            side_low * (1.0 - allowed / carried)
        } else {
            0.0
        };
        let corrected = side - held;
        frame[0] = soft_limit(mid + corrected);
        frame[1] = soft_limit(mid - corrected);
    }

    fn process_frame(
        &mut self,
        frame: &mut [f32; 2],
        channel_count: usize,
        frame_index: usize,
        context: VinylVfxContext,
        coeffs: &VfxBlockCoeffs,
    ) {
        let progress = frame_index as f64 * coeffs.inv_frame_span;
        let turns = coeffs.start_turns + coeffs.delta_turns * progress;
        let position = coeffs.start_position + coeffs.delta_position * progress;
        let radius = (position * coeffs.inv_total_frames).clamp(0.0, 1.0);
        let direction = coeffs.direction;
        let dry = *frame;

        match self.scene {
            VINYL_VFX_ADJACENT_GHOST => {
                let previous_turn = self.read_polar(turns - direction, channel_count);
                let transfer = self.amount * 0.72;
                // The ghost is summed with the dry, and a correlated previous
                // turn sums toward twice the dry, deep into `soft_limit` — the
                // crackle. Normalise by the most it can add, so the dry keeps
                // its level and the sum cannot leave the linear region.
                let normalise = 1.0 / (1.0 + transfer);
                for channel in 0..channel_count {
                    self.lowpass[channel] +=
                        (f64::from(previous_turn[channel]) - self.lowpass[channel])
                            * coeffs.ghost_alpha;
                    frame[channel] = soft_limit(
                        (f64::from(dry[channel]) + self.lowpass[channel] * transfer) * normalise,
                    );
                }
            }
            VINYL_VFX_THREE_NEEDLES => {
                // SPREAD moves the heads, not their level: a needle that is
                // merely quieter is the same needle in the same wrong place.
                let spacing = coeffs.three_needle_spacing;
                let second = self.read_polar(turns - direction * spacing, channel_count);
                let third = self.read_polar(turns - direction * spacing * 2.0, channel_count);
                let level = 0.52;
                for channel in 0..channel_count {
                    let head_mix =
                        f64::from(second[channel]) * 0.58 + f64::from(third[channel]) * 0.42;
                    frame[channel] = soft_limit(f64::from(dry[channel]) + head_mix * level);
                }
            }
            VINYL_VFX_CUT_CONSTELLATION => {
                let phase = turns.rem_euclid(1.0);
                let sector = ((phase * f64::from(CONSTELLATION_SECTORS)).floor() as u32)
                    .min(CONSTELLATION_SECTORS - 1);
                let open = coeffs.constellation_pattern & (1 << sector) != 0;
                let target = if open { 1.0 } else { 1.0 - self.amount * 0.96 };
                self.gate_gain += (target - self.gate_gain) * coeffs.constellation_alpha;
                for sample in frame.iter_mut().take(channel_count) {
                    *sample = (f64::from(*sample) * self.gate_gain) as f32;
                }
            }
            VINYL_VFX_INNER_FIRE => {
                let heat = coeffs.inner_fire_heat_start + coeffs.inner_fire_delta_heat * progress;
                let alpha =
                    coeffs.inner_fire_alpha_start + coeffs.inner_fire_delta_alpha * progress;
                for channel in 0..channel_count {
                    let driven = (f64::from(dry[channel]) * (1.0 + heat * 1.8)).tanh();
                    self.lowpass[channel] += (driven - self.lowpass[channel]) * alpha;
                    frame[channel] = soft_limit(self.lowpass[channel] * (1.0 - heat * 0.22));
                }
                if channel_count == 2 {
                    narrow_stereo(frame, heat * 0.6);
                }
            }
            VINYL_VFX_SPLIT_WALLS => {
                let left_head = self.read_polar(turns - direction * 0.25, channel_count);
                let right_head = self.read_polar(turns - direction * 0.625, channel_count);
                let wall = self.amount * 0.68;
                if channel_count == 2 {
                    let lateral = (f64::from(dry[0]) + f64::from(dry[1])) * 0.5;
                    let vertical = (f64::from(dry[0]) - f64::from(dry[1])) * 0.5;
                    let delayed_lateral = (f64::from(left_head[0]) + f64::from(left_head[1])) * 0.5;
                    let delayed_vertical =
                        (f64::from(right_head[0]) - f64::from(right_head[1])) * 0.5;
                    frame[0] = soft_limit(lateral + vertical + delayed_lateral * wall);
                    frame[1] = soft_limit(lateral - vertical - delayed_vertical * wall);
                } else {
                    frame[0] = soft_limit(
                        f64::from(dry[0])
                            + (f64::from(left_head[0]) - f64::from(right_head[0])) * wall,
                    );
                }
            }
            VINYL_VFX_WORN_HALO => {
                let wear_index = wear_bin(turns);
                let sample_rate = coeffs.sample_rate;
                let increment =
                    self.amount * WEAR_BINS as f64 / (sample_rate * WEAR_FULL_SECONDS);
                let updated_wear =
                    (f64::from(self.wear[wear_index]) + increment).clamp(0.0, 1.0) as f32;
                self.wear[wear_index] = updated_wear;
                let worn = f64::from(updated_wear).sqrt() * self.amount;
                // Rational Padé approximation of `1 - exp(-x)` for x in [0, 3.0]:
                // <0.2% cutoff error across 44.1-96 kHz with zero per-sample `exp()`.
                let x = TAU * (19_000.0 - worn * 11_000.0) / sample_rate;
                let alpha = (x * (1.0 + 0.1667 * x)) / (1.0 + x * (0.6667 + 0.1667 * x));
                let crackle = deterministic_angle_crackle(turns, context.pressing_seed, worn);
                for channel in 0..channel_count {
                    self.lowpass[channel] +=
                        (f64::from(dry[channel]) - self.lowpass[channel]) * alpha;
                    frame[channel] = soft_limit(self.lowpass[channel] + crackle);
                }
            }
            VINYL_VFX_PINCH => {
                let lateral = (f64::from(dry[0]) + f64::from(dry[1])) * 0.5;
                let vertical = (f64::from(dry[0]) - f64::from(dry[1])) * 0.5;
                self.lowpass[1] += (lateral - self.lowpass[1]) * coeffs.pinch_swing_alpha;
                let squared = self.lowpass[1] * self.lowpass[1];
                let floor_alpha = coeffs.pinch_floor_alpha;
                self.lowpass[0] += (squared - self.lowpass[0]) * floor_alpha;
                let mut ridden = squared - self.lowpass[0];
                for pole in 0..3 {
                    self.highpass[pole] += (ridden - self.highpass[pole]) * floor_alpha;
                    ridden -= self.highpass[pole];
                }
                let ride = (ridden * self.amount * PINCH_RIDE).tanh();
                let headroom = 1.0 / (1.0 + self.amount * PINCH_HEADROOM);
                frame[0] = soft_limit((lateral + vertical + ride) * headroom);
                frame[1] = soft_limit((lateral - vertical - ride) * headroom);
                if channel_count == 2 {
                    self.bass_to_middle(frame, coeffs);
                }
            }
            VINYL_VFX_NULL_POINTS => {
                let tangency = (radius - NULL_POINT_OUTER) * (radius - NULL_POINT_INNER);
                let bend = (tangency.abs() * NULL_POINT_ERROR_SCALE).min(1.0)
                    * self.amount
                    * 0.9;
                let dc_alpha = coeffs.null_dc_alpha;
                let lean = [bend, bend * 0.72];
                for channel in 0..channel_count {
                    let sample = f64::from(dry[channel]);
                    let squared = sample * sample;
                    self.lowpass[channel] += (squared - self.lowpass[channel]) * dc_alpha;
                    frame[channel] =
                        soft_limit(sample + (squared - self.lowpass[channel]) * lean[channel] * 2.4);
                }
            }
            VINYL_VFX_OVERCUT => {
                let previous = self.read_polar(turns - direction, channel_count);
                let layer = OVERCUT_LAYER_MINIMUM + self.amount * OVERCUT_LAYER_RANGE;
                let alpha = coeffs.overcut_alpha;
                let floor_alpha = coeffs.overcut_floor_alpha;
                for channel in 0..channel_count {
                    self.lowpass[channel] +=
                        (f64::from(previous[channel]) - self.lowpass[channel]) * alpha;
                    self.highpass[channel] +=
                        (self.lowpass[channel] - self.highpass[channel]) * floor_alpha;
                    let layered = self.lowpass[channel] - self.highpass[channel];
                    frame[channel] =
                        (f64::from(dry[channel]) + layered * layer).tanh() as f32;
                }
                if channel_count == 2 {
                    self.bass_to_middle(frame, coeffs);
                }
            }
            _ => {}
        }

        // Only scenes backed by polar memory need to record passes into it.
        // OVERCUT keeps what it made; the other polar scenes record the dry pass.
        if coeffs.needs_polar {
            let cut = if self.scene == VINYL_VFX_OVERCUT {
                *frame
            } else {
                dry
            };
            self.write_polar(turns, cut);
        }
    }

    /// Interpolated read at an unwrapped turn coordinate. Bins whose write
    /// tag disagrees with the requested revolution contribute silence rather
    /// than another revolution's audio.
    fn read_polar(&self, turns: f64, channel_count: usize) -> [f32; 2] {
        let Some(polar) = self.polar.as_deref() else {
            return [0.0; 2];
        };
        let turns = finite_or(turns, 0.0);
        let bin_position = turns * POLAR_BINS as f64;
        let base_f = bin_position.floor();
        let fraction = bin_position - base_f;
        let base = base_f as i64;
        let mut value = [0.0_f64; 2];
        for (step, weight) in [(0_i64, 1.0 - fraction), (1_i64, fraction)] {
            let unwrapped = base.wrapping_add(step);
            let index = (unwrapped as usize) & POLAR_BIN_MASK;
            let expected_turn = (unwrapped >> POLAR_BIN_SHIFT) as i32;
            if polar.written[index] == expected_turn && expected_turn != POLAR_UNWRITTEN_TURN {
                let sample = polar.samples[index];
                value[0] += f64::from(sample[0]) * weight;
                value[1] += f64::from(sample[1]) * weight;
            }
        }
        let mut frame = [value[0] as f32, value[1] as f32];
        if channel_count == 1 {
            frame[1] = frame[0];
        }
        frame
    }

    /// Records the stylus pass, filling every bin crossed since the last
    /// write with linearly interpolated audio so the memory has no holes at
    /// any platter speed, in either direction.
    fn write_polar(&mut self, turns: f64, frame: [f32; 2]) {
        let Some(polar) = self.polar.as_deref_mut() else {
            return;
        };
        let turns = finite_or(turns, 0.0);
        let bin_position = turns * POLAR_BINS as f64;
        if let Some((previous_turns, previous_frame)) = self.last_write {
            let previous_position = previous_turns * POLAR_BINS as f64;
            let span = bin_position - previous_position;
            // A jump wider than a quarter turn is a seek, not a pass.
            if span != 0.0 && span.abs() <= POLAR_BINS as f64 * 0.25 {
                let inv_span = 1.0 / span;
                let low = previous_position.min(bin_position);
                let high = previous_position.max(bin_position);
                let start_bin = low.ceil() as i64;
                let end_bin = high.floor() as i64;
                for bin_i in start_bin..=end_bin {
                    let t = ((bin_i as f64 - previous_position) * inv_span).clamp(0.0, 1.0);
                    let index = (bin_i as usize) & POLAR_BIN_MASK;
                    let turn_tag = (bin_i >> POLAR_BIN_SHIFT) as i32;
                    polar.samples[index] = [
                        lerp(previous_frame[0], frame[0], t),
                        lerp(previous_frame[1], frame[1], t),
                    ];
                    if polar.written[index] == POLAR_UNWRITTEN_TURN {
                        polar.filled += 1;
                    }
                    polar.written[index] = turn_tag;
                }
                self.last_write = Some((turns, frame));
                return;
            }
        }
        let bin_i = bin_position.floor() as i64;
        let index = (bin_i as usize) & POLAR_BIN_MASK;
        let turn_tag = (bin_i >> POLAR_BIN_SHIFT) as i32;
        polar.samples[index] = frame;
        if polar.written[index] == POLAR_UNWRITTEN_TURN {
            polar.filled += 1;
        }
        polar.written[index] = turn_tag;
        self.last_write = Some((turns, frame));
    }
}

fn wear_bin(turns: f64) -> usize {
    let phase = finite_or(turns, 0.0).rem_euclid(1.0);
    ((phase * WEAR_BINS as f64).floor() as usize).min(WEAR_BINS - 1)
}

fn lerp(start: f32, end: f32, t: f64) -> f32 {
    (f64::from(start) + (f64::from(end) - f64::from(start)) * t) as f32
}

/// The sector map is a property of the pressing: seed zero keeps the house
/// cut, any other pressing carves its own — always with at least three open
/// and three closed sectors so the gate stays a rhythm, not a mute.
fn constellation_pattern(seed: u32) -> u32 {
    if seed == 0 {
        return CONSTELLATION_DEFAULT_PATTERN;
    }
    let mut hash = u64::from(seed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for _ in 0..8 {
        hash ^= hash >> 30;
        hash = hash.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        hash ^= hash >> 27;
        let pattern = (hash as u32) & 0xFFF;
        let open = pattern.count_ones();
        if (3..=9).contains(&open) {
            return pattern;
        }
        hash = hash.wrapping_add(0x9E37_79B9);
    }
    CONSTELLATION_DEFAULT_PATTERN
}

fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        fallback
    }
}

/// The ceiling every scene ends on.
///
/// This was `clamp(-1.0, 1.0)`, which is a square corner, and a corner is
/// every odd harmonic at once — the harshest sound a limiter can make, and
/// the one a scene reaches for exactly when it is already loud. Below the
/// knee the value passes through unchanged. Above it the curve carries it
/// toward one and never past, with the slope matched at the knee so there is
/// no corner anywhere.
fn soft_limit(value: f64) -> f32 {
    const KNEE: f64 = 0.75;
    let magnitude = value.abs();
    if magnitude <= KNEE {
        return value as f32;
    }
    let over = (magnitude - KNEE) / (1.0 - KNEE);
    (value.signum() * (KNEE + (1.0 - KNEE) * over.tanh())) as f32
}

fn narrow_stereo(frame: &mut [f32; 2], amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    let mid = (f64::from(frame[0]) + f64::from(frame[1])) * 0.5;
    let side = (f64::from(frame[0]) - f64::from(frame[1])) * 0.5 * (1.0 - amount);
    frame[0] = soft_limit(mid + side);
    frame[1] = soft_limit(mid - side);
}

/// Angle-pinned bipolar vinyl micro-crackle.
///
/// Divides one disc revolution into 65,536 fine angular slots (~1.3 samples at
/// 33.33 RPM / 48 kHz) hashed without the integer turn counter, so physical
/// surface ticks remain fixed on the record across passes and emit brief
/// zero-DC bipolar impulses rather than 42-sample rectangular bin pulses.
fn deterministic_angle_crackle(turns: f64, seed: u32, worn: f64) -> f64 {
    if worn <= f64::EPSILON {
        return 0.0;
    }
    const SLOTS_PER_TURN: u64 = 65_536;
    let slot = ((turns.rem_euclid(1.0) * SLOTS_PER_TURN as f64).floor() as u64)
        .min(SLOTS_PER_TURN - 1);
    let prev_slot = if slot == 0 { SLOTS_PER_TURN - 1 } else { slot - 1 };
    let impulse_at = |s: u64| -> f64 {
        let mut hash = s
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(u64::from(seed).wrapping_mul(0xD1B5_4A32_D192_ED03));
        hash ^= hash >> 30;
        hash = hash.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        hash ^= hash >> 27;
        let chance = hash & 0x7ff;
        if chance >= (worn * 22.0) as u64 {
            return 0.0;
        }
        let bipolar = ((hash >> 16) & 0xffff) as f64 / 32_767.5 - 1.0;
        bipolar * worn * 0.085
    };
    impulse_at(slot) - 0.72 * impulse_at(prev_slot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spread_walks_the_three_needle_ladder_and_still_reaches_even_thirds() {
        // Every rung is reachable, in order, at its anchor on the throw —
        // the same amounts that landed it when the ladder was stepped.
        let walked = (0..THREE_NEEDLE_SPACINGS.len())
            .map(|index| three_needle_spacing(three_needle_anchor(index)))
            .collect::<Vec<_>>();
        assert_eq!(walked, THREE_NEEDLE_SPACINGS.to_vec());
        // Between two rungs the throw is continuous and monotonic, and the
        // inverse lands back where it started: a record's own division of a
        // turn, 0.267 on an 84 BPM pressing, is a place the heads can stand.
        let mut last = 0.0;
        for step in 0..=200 {
            let spacing = three_needle_spacing(step as f64 / 200.0);
            assert!(spacing >= last, "the ladder went backwards at {step}");
            last = spacing;
            assert!((three_needle_spacing(three_needle_amount(spacing)) - spacing).abs() < 1e-9);
        }
        assert!((three_needle_spacing(three_needle_amount(0.267)) - 0.267).abs() < 1e-9);
        // The placement the scene was nailed down at is one of them.
        assert!(THREE_NEEDLE_SPACINGS.contains(&(1.0 / 3.0)));
        // The bottom of the throw is the closest spacing, not silence: an
        // amount that low has already turned the processor off upstream.
        assert_eq!(three_needle_spacing(0.0), THREE_NEEDLE_SPACINGS[0]);
        // The far head never lands a whole revolution back, which on a
        // locked groove would be the needle itself.
        for spacing in THREE_NEEDLE_SPACINGS {
            assert!(spacing * 2.0 < 1.0);
        }
    }

    /// One frame of a programme made with integer arithmetic alone, so every
    /// target builds the same samples: three triangle partials and a little
    /// side, peaking near 0.45. Both heads summed in at their level stay
    /// under the limiter's knee, so nothing the locks below hear has been
    /// through `tanh`, and the bits are the same wherever they are built.
    fn lock_frame(index: usize) -> [f32; 2] {
        let triangle = |period: usize| {
            let phase = (index % period) as f64 / period as f64;
            if phase < 0.5 {
                4.0 * phase - 1.0
            } else {
                3.0 - 4.0 * phase
            }
        };
        let mono = triangle(437) * 0.24 + triangle(291) * 0.12 + triangle(109) * 0.06;
        let side = triangle(23) * 0.03;
        [(mono + side) as f32, (mono - side) as f32]
    }

    /// FNV-1a over the bits of every sample: one flipped bit anywhere in a
    /// pass is a different fingerprint.
    fn fingerprint(samples: &[f32]) -> u64 {
        samples
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, sample| {
                sample
                    .to_bits()
                    .to_le_bytes()
                    .iter()
                    .fold(hash, |hash, byte| {
                        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
                    })
            })
    }

    fn under_the_knee(samples: &[f32]) -> bool {
        samples.iter().all(|sample| sample.abs() < 0.75)
    }

    /// THREE NEEDLES is locked. It was judged right as it stands on
    /// 2026-12-12 and is not to change: no rebuild, no second control, no
    /// tempo. These fingerprints are what the scene put out, bit for bit, at
    /// that decision — every rung of SPREAD and one place between two rungs,
    /// three turns of a locked groove each, the first turn included, so the
    /// way the heads come in is held as well as the way they sit.
    ///
    /// A change that moves one of them has changed what the scene sounds
    /// like. It belongs in a new scene code beside this one, where a take cut
    /// with THREE NEEDLES still renders as it was made.
    #[test]
    fn three_needles_is_locked_on_a_locked_groove() {
        let amounts = (0..THREE_NEEDLE_SPACINGS.len())
            .map(three_needle_anchor)
            .chain([three_needle_amount(0.267)]);
        let locked: [u64; 7] = [
            0xbcbf_7c42_057b_f34b,
            0x86c0_b2e5_b8e0_3f9a,
            0x05f6_4db2_52f3_c403,
            0x89f2_1460_26e1_c844,
            0x858b_4a53_3819_3aef,
            0x0505_12b2_4ea2_1e9a,
            0x84ea_ebb2_06c3_0301,
        ];
        for (amount, locked) in amounts.zip(locked) {
            let mut processor = VinylVfxProcessor::new();
            processor.set_scene(VINYL_VFX_THREE_NEEDLES, amount);
            let mut heard = Vec::with_capacity(REVOLUTION * 2 * 3);
            for turn in 0..3 {
                let mut wet: Vec<f32> = (0..REVOLUTION).flat_map(lock_frame).collect();
                processor.process_interleaved(&mut wet, 2, locked_groove(turn));
                heard.extend_from_slice(&wet);
            }
            assert!(
                under_the_knee(&heard),
                "the lock at SPREAD {amount} reached the limiter"
            );
            assert_eq!(
                fingerprint(&heard),
                locked,
                "THREE NEEDLES moved at SPREAD {amount}: {:#018x}",
                fingerprint(&heard)
            );
        }
    }

    /// The same lock where the deck actually drives the scene: 128 frames at
    /// a time, each block starting on the turn the last one ended on, over a
    /// record that is playing rather than looping. Two turns forward, a
    /// quarter turn dragged back at half speed, then half a turn forward —
    /// so the pass under a hand is held too, heads dropping out and all.
    #[test]
    fn three_needles_is_locked_on_a_playing_record_and_under_the_hand() {
        const BLOCK: usize = 128;
        // Half-frames, so the half-speed drag stays in whole numbers.
        let passes: [(usize, i64); 3] = [
            (REVOLUTION * 2, 2),
            (REVOLUTION / 2, -1),
            (REVOLUTION / 2, 2),
        ];
        let turns_at = |half_frames: i64| half_frames as f64 / (2.0 * REVOLUTION as f64);
        let amounts = [
            three_needle_anchor(1),
            three_needle_anchor(4),
            three_needle_amount(0.267),
        ];
        let locked: [u64; 3] = [
            0xc0a2_b675_5212_e19f,
            0xb3f8_520a_fb00_514a,
            0xaa0d_6782_df38_68ce,
        ];
        for (amount, locked) in amounts.into_iter().zip(locked) {
            let mut processor = VinylVfxProcessor::new();
            processor.set_scene(VINYL_VFX_THREE_NEEDLES, amount);
            let mut heard = Vec::new();
            let mut half_frames = 0_i64;
            for (frames, step) in passes {
                let mut done = 0;
                while done < frames {
                    let count = BLOCK.min(frames - done);
                    let start = half_frames;
                    let mut wet: Vec<f32> = (0..count as i64)
                        .flat_map(|frame| lock_frame(((start + frame * step) / 2) as usize))
                        .collect();
                    half_frames += count as i64 * step;
                    let context = VinylVfxContext {
                        start_turns: turns_at(start),
                        end_turns: turns_at(half_frames),
                        start_position: start as f64 / 2.0,
                        end_position: half_frames as f64 / 2.0,
                        total_frames: REVOLUTION * 40,
                        ..VinylVfxContext::default()
                    };
                    processor.process_interleaved(&mut wet, 2, context);
                    heard.extend_from_slice(&wet);
                    done += count;
                }
            }
            assert!(
                under_the_knee(&heard),
                "the lock at SPREAD {amount} reached the limiter"
            );
            assert_eq!(
                fingerprint(&heard),
                locked,
                "THREE NEEDLES moved at SPREAD {amount}: {:#018x}",
                fingerprint(&heard)
            );
        }
    }

    fn context(turns: f64, frames: usize) -> VinylVfxContext {
        VinylVfxContext {
            start_turns: turns,
            end_turns: turns + frames as f64 / 4_800.0,
            end_position: frames as f64,
            total_frames: frames * 4,
            ..VinylVfxContext::default()
        }
    }

    #[test]
    fn bypass_is_bit_exact() {
        let mut processor = VinylVfxProcessor::new();
        let mut samples = vec![0.25_f32, -0.5, 0.75, -0.125];
        let expected = samples.clone();
        processor.process_interleaved(&mut samples, 2, context(0.0, 2));
        assert_eq!(samples, expected);
    }

    #[test]
    fn constellation_is_painted_on_turns_not_clock_time() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_CUT_CONSTELLATION, 1.0);
        let mut first = vec![0.5_f32; 9_600];
        processor.process_interleaved(&mut first, 2, context(0.0, 4_800));
        assert!(first.iter().any(|sample| sample.abs() < 0.2));
        assert!(first.iter().any(|sample| sample.abs() > 0.45));
    }

    #[test]
    fn constellation_repeats_the_same_cut_every_revolution() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_CUT_CONSTELLATION, 1.0);
        let mut first = vec![0.5_f32; 9_600];
        processor.process_interleaved(&mut first, 2, context(0.0, 4_800));
        let mut second = vec![0.5_f32; 9_600];
        processor.process_interleaved(&mut second, 2, context(1.0, 4_800));
        let mut third = vec![0.5_f32; 9_600];
        processor.process_interleaved(&mut third, 2, context(2.0, 4_800));
        // Once the gate slew has settled, revolution three must retrace
        // revolution two sample for sample.
        let drift = second
            .iter()
            .zip(third.iter())
            .skip(1_000)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(drift < 0.01, "cut drifted between revolutions: {drift}");
    }

    #[test]
    fn constellation_cut_belongs_to_the_pressing() {
        let mut house = VinylVfxProcessor::new();
        house.set_scene(VINYL_VFX_CUT_CONSTELLATION, 1.0);
        let mut pressed = VinylVfxProcessor::new();
        pressed.set_scene(VINYL_VFX_CUT_CONSTELLATION, 1.0);
        let mut house_output = vec![0.5_f32; 9_600];
        house.process_interleaved(&mut house_output, 2, context(0.0, 4_800));
        let mut pressed_output = vec![0.5_f32; 9_600];
        let seeded = VinylVfxContext {
            pressing_seed: 0xB17_5EED,
            ..context(0.0, 4_800)
        };
        pressed.process_interleaved(&mut pressed_output, 2, seeded);
        assert!(house_output
            .iter()
            .zip(pressed_output.iter())
            .any(|(a, b)| (a - b).abs() > 0.1));
    }

    #[test]
    fn adjacent_ghost_reads_the_previous_revolution() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_ADJACENT_GHOST, 1.0);
        let mut first = vec![0.4_f32; 9_600];
        processor.process_interleaved(&mut first, 2, context(0.0, 4_800));
        let mut second = vec![0.0_f32; 9_600];
        processor.process_interleaved(&mut second, 2, context(1.0, 4_800));
        assert!(second.iter().any(|sample| sample.abs() > 0.05));
    }

    #[test]
    fn ghost_echo_is_smooth_not_stair_stepped() {
        // A sine cut on revolution one must come back on revolution two as
        // a smooth (filtered) wave. The old 4,096-bin memory returned a
        // zero-order-hold staircase whose sample-to-sample jumps rival the
        // signal itself.
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_ADJACENT_GHOST, 1.0);
        let frames = 4_800_usize;
        let mut first: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let value = (i as f64 / frames as f64 * TAU * 96.0).sin() as f32 * 0.6;
                [value, value]
            })
            .collect();
        processor.process_interleaved(&mut first, 2, context(0.0, frames));
        let mut second = vec![0.0_f32; frames * 2];
        processor.process_interleaved(&mut second, 2, context(1.0, frames));
        let ghost: Vec<f32> = second.chunks_exact(2).map(|f| f[0]).collect();
        let peak = ghost.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        assert!(peak > 0.05, "no ghost came back: {peak}");
        let max_jump = ghost
            .windows(2)
            .skip(200)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        // 96 cycles per 4,800-frame turn moves at most ~7.5% of the peak
        // per sample; allow filter transients double that.
        assert!(
            max_jump < peak * 0.15,
            "ghost is stair-stepped: jump {max_jump} against peak {peak}"
        );
    }

    #[test]
    fn pinch_makes_width_out_of_a_mono_cut() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_PINCH, 1.0);
        let frames = 4_800_usize;
        // Dead centre: nothing but lateral motion, no side at all.
        let mut samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let value = (i as f64 / frames as f64 * TAU * 40.0).sin() as f32 * 0.6;
                [value, value]
            })
            .collect();
        processor.process_interleaved(&mut samples, 2, context(0.0, frames));
        let side = samples
            .chunks_exact(2)
            .fold(0.0_f32, |peak, frame| peak.max((frame[0] - frame[1]).abs()));
        assert!(side > 0.05, "a mono cut should ride its way into width");
        let peak = samples.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        assert!(peak <= 1.0);

        // The width it makes is an octave, not a fuzzbox. Rectifying used to
        // put a corner in the signal, and a corner is every even harmonic at
        // once — most of them past Nyquist and folding back. A squared,
        // band-limited swing keeps the side smooth: consecutive samples move
        // by about what a 80 Hz tone moves by, not by a step.
        let side_track: Vec<f32> = samples
            .chunks_exact(2)
            .map(|frame| (frame[0] - frame[1]) * 0.5)
            .collect();
        //
        // How fast a signal moves against how big it is places where its
        // energy sits. A clean octave of a 400 Hz cut is 800 Hz, which moves
        // about a tenth of its own height per sample; a rectified corner
        // sprays energy far above that.
        let energy = |track: &[f32]| -> f64 {
            (track.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>()
                / track.len() as f64)
                .sqrt()
        };
        let steps: Vec<f32> = side_track
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect();
        let brightness = energy(&steps) / energy(&side_track).max(1.0e-9);
        assert!(
            brightness < 0.2,
            "the ride should be an octave, not a fuzzbox: {brightness}"
        );
    }

    #[test]
    fn null_points_are_clean_and_the_edge_is_not() {
        fn grit(radius_progress: f64) -> f32 {
            let mut processor = VinylVfxProcessor::new();
            processor.set_scene(VINYL_VFX_NULL_POINTS, 1.0);
            let frames = 4_800_usize;
            let mut samples: Vec<f32> = (0..frames)
                .flat_map(|i| {
                    let value = (i as f64 / frames as f64 * TAU * 40.0).sin() as f32 * 0.6;
                    [value, value]
                })
                .collect();
            let dry = samples.clone();
            let mut context = context(0.0, frames);
            // Park the needle at one radius for the whole block.
            context.start_position = radius_progress * frames as f64 * 4.0;
            context.end_position = context.start_position;
            processor.process_interleaved(&mut samples, 2, context);
            samples
                .iter()
                .zip(dry.iter())
                .fold(0.0_f32, |peak, (wet, dry)| peak.max((wet - dry).abs()))
        }
        // Tangent at the nulls, and worst out at the edge.
        assert!(grit(NULL_POINT_OUTER) < 0.001);
        assert!(grit(NULL_POINT_INNER) < 0.001);
        assert!(grit(0.0) > grit(0.6));
        assert!(grit(0.6) > grit(NULL_POINT_OUTER));
    }

    #[test]
    fn overcut_cuts_its_own_pass_back_into_the_groove() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_OVERCUT, 1.0);
        let frames = 4_800_usize;
        let loud = vec![0.4_f32; frames * 2];
        // One turn of programme, then silence over the same groove twice.
        let mut first = loud.clone();
        processor.process_interleaved(&mut first, 2, context(0.0, frames));
        let mut second = vec![0.0_f32; frames * 2];
        processor.process_interleaved(&mut second, 2, context(1.0, frames));
        let mut third = vec![0.0_f32; frames * 2];
        processor.process_interleaved(&mut third, 2, context(2.0, frames));
        let second_peak = second.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        let third_peak = third.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        // The second turn hears the first, and the third hears the second —
        // which it could only do if the pass was written back.
        assert!(second_peak > 0.05);
        assert!(third_peak > 0.05);
        assert!(third.iter().all(|sample| sample.abs() <= 1.0));
    }

    #[test]
    fn split_walls_keeps_stereo_channels_distinct() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_SPLIT_WALLS, 1.0);
        let mut warmup = Vec::with_capacity(9_600);
        for _ in 0..4_800 {
            warmup.extend_from_slice(&[0.7, -0.2]);
        }
        processor.process_interleaved(&mut warmup, 2, context(0.0, 4_800));
        let mut output = warmup.clone();
        processor.process_interleaved(&mut output, 2, context(1.0, 4_800));
        assert!(output.chunks_exact(2).any(|frame| frame[0] != frame[1]));
    }

    #[test]
    fn inner_fire_is_audible_but_not_blown_out() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_INNER_FIRE, 1.0);
        let frames = 4_800_usize;
        let mut samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let value = (i as f64 / frames as f64 * TAU * 48.0).sin() as f32 * 0.5;
                [value, value]
            })
            .collect();
        let dry = samples.clone();
        processor.process_interleaved(&mut samples, 2, context(0.0, frames));
        let wet_peak = samples.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        let dry_peak = dry.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        assert!(
            samples
                .iter()
                .zip(dry.iter())
                .any(|(a, b)| (a - b).abs() > 0.02),
            "fire did nothing"
        );
        assert!(
            wet_peak < dry_peak * 1.6,
            "fire blew out: {wet_peak} against dry {dry_peak}"
        );
    }

    /// One revolution at 33 1/3 rpm and 48 kHz, and a programme whose every
    /// partial is a whole number of cycles in it. The loop joins seamlessly,
    /// so anything sub-audio in the output was made by the scene.
    const REVOLUTION: usize = 86_400;

    fn revolution_programme() -> Vec<f32> {
        let bin = |k: f64| k / 1.8;
        (0..REVOLUTION)
            .flat_map(|i| {
                let t = i as f64 / 48_000.0;
                let mono = (t * TAU * bin(99.0)).sin() * 0.45
                    + (t * TAU * bin(148.0)).sin() * 0.20
                    + (t * TAU * bin(396.0)).sin() * 0.16
                    + (t * TAU * bin(594.0)).sin() * 0.12;
                let side = (t * TAU * bin(5_580.0)).sin() * 0.05;
                [(mono + side) as f32, (mono - side) as f32]
            })
            .collect()
    }

    fn locked_groove(turn: usize) -> VinylVfxContext {
        VinylVfxContext {
            start_turns: turn as f64,
            end_turns: turn as f64 + 1.0,
            start_position: 0.55 * REVOLUTION as f64 * 40.0,
            end_position: 0.55 * REVOLUTION as f64 * 40.0,
            total_frames: REVOLUTION * 40,
            ..VinylVfxContext::default()
        }
    }

    /// What is left of a track under 20 Hz. Six poles, so a 55 Hz bass does
    /// not leak into the reading.
    fn sub_audio(track: &[f64]) -> f64 {
        let alpha = 1.0 - (-TAU * 20.0 / 48_000.0f64).exp();
        let mut state = [0.0f64; 6];
        let mut sum = 0.0;
        for sample in track {
            state[0] += (sample - state[0]) * alpha;
            for stage in 1..6 {
                state[stage] += (state[stage - 1] - state[stage]) * alpha;
            }
            sum += state[5] * state[5];
        }
        (sum / track.len() as f64).sqrt()
    }

    fn mid_of(frames: &[f32]) -> Vec<f64> {
        frames
            .chunks_exact(2)
            .map(|f| (f64::from(f[0]) + f64::from(f[1])) * 0.5)
            .collect()
    }

    fn side_of(frames: &[f32]) -> Vec<f64> {
        frames
            .chunks_exact(2)
            .map(|f| (f64::from(f[0]) - f64::from(f[1])) * 0.5)
            .collect()
    }

    fn last_turn_of(scene: u32, turns: usize) -> Vec<f32> {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(scene, 1.0);
        let mut last = Vec::new();
        for turn in 0..turns {
            let mut wet = revolution_programme();
            processor.process_interleaved(&mut wet, 2, locked_groove(turn));
            last = wet;
        }
        last
    }

    #[test]
    fn pinch_keeps_the_sub_audio_out_of_the_sides() {
        // Squaring a band returns every difference as well as every sum, and
        // a dense band puts most of its pairs close together. The ride goes
        // in antiphase, so without a floor under it that pile arrives as
        // sub-audio in the side channel — which is the one place a record
        // may never carry bass, and the one a headphone reproduces.
        let wet = last_turn_of(VINYL_VFX_PINCH, 6);
        let side = sub_audio(&side_of(&wet));
        let mid = sub_audio(&mid_of(&wet));
        assert!(
            side < 0.005,
            "pinch put sub-audio in the sides: {side} against {mid} in the middle"
        );
        // And it is still the scene. Width is how much side the cut carries
        // against its own middle, not against the level it came in at: the
        // scene steps the cut back by `PINCH_HEADROOM` to make room for the
        // ride, so a reading taken against the input measures that trim
        // rather than the widening.
        let spread = |frames: &[f32]| -> f64 {
            let sum = |v: Vec<f64>| v.iter().map(|s| s.abs()).sum::<f64>();
            sum(side_of(frames)) / sum(mid_of(frames)).max(1.0e-12)
        };
        let width = spread(&wet) / spread(&revolution_programme());
        assert!(width > 1.2, "pinch stopped making width: {width}");
    }

    #[test]
    fn overcut_does_not_sum_its_own_offset() {
        // The loop's lowpass passes DC at unity. With no floor the pass adds
        // its own offset and everything under the turn rate to itself, at
        // `layer` a revolution, and twelve turns of that is a rumble.
        let wet = last_turn_of(VINYL_VFX_OVERCUT, 12);
        let dry = revolution_programme();
        let mid = sub_audio(&mid_of(&wet));
        let dry_mid = sub_audio(&mid_of(&dry));
        assert!(
            mid < dry_mid * 3.0,
            "overcut piled up under the music: {mid} against {dry_mid} dry"
        );
        // The layers are still there: the scene departs from what it was
        // handed, and stays bounded while it does.
        let departure = wet
            .iter()
            .zip(dry.iter())
            .fold(0.0_f32, |peak, (w, d)| peak.max((w - d).abs()));
        assert!(departure > 0.1, "overcut stopped layering: {departure}");
        assert!(wet.iter().all(|sample| sample.abs() <= 1.0));
    }

    #[test]
    fn worn_halo_wears_in_seconds_rather_than_hours() {
        // A wear bin is one angle of the revolution, so the stylus is over
        // it for a fraction of each pass. The rate has to carry that factor:
        // without it the scene needs eleven hours on one locked groove to
        // reach the wear its constant asks for in twenty seconds.
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_WORN_HALO, 1.0);
        let dry = revolution_programme();
        let rms = |v: &[f32]| -> f64 {
            (v.iter().map(|s| f64::from(*s) * f64::from(*s)).sum::<f64>() / v.len() as f64).sqrt()
        };
        let departure = |wet: &[f32]| -> f64 {
            let delta: Vec<f32> = wet.iter().zip(dry.iter()).map(|(w, d)| w - d).collect();
            rms(&delta) / rms(&dry)
        };
        // A revolution is 1.8 s, so twelve of them is a little over twenty.
        let mut early = 0.0;
        let mut late = 0.0;
        for turn in 0..12 {
            let mut wet = revolution_programme();
            processor.process_interleaved(&mut wet, 2, locked_groove(turn));
            if turn == 0 {
                early = departure(&wet);
            }
            late = departure(&wet);
        }
        assert!(early > 0.004, "the first pass left no mark at all: {early}");
        assert!(
            late > early * 2.5,
            "the halo stopped building: {early} then {late}"
        );
    }

    #[test]
    fn overcut_converges_instead_of_running_away() {
        // The scene is meant to build: LAYERS asks the groove to carry more
        // of its own history, and on a locked groove these sines repeat
        // exactly, so this is the most the loop can ever be handed.
        //
        // What must hold is that it arrives somewhere. A loop whose return
        // reaches one never decays, and the old arithmetic was still
        // climbing at the twelfth revolution with the clamp doing the rest.
        let dry: Vec<f32> = revolution_programme().iter().map(|s| s * 0.55).collect();
        let rms = |v: &[f32]| -> f64 {
            (v.iter().map(|s| f64::from(*s) * f64::from(*s)).sum::<f64>() / v.len() as f64).sqrt()
        };
        let peak = |v: &[f32]| v.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_OVERCUT, 1.0);
        let mut first = 0.0;
        let mut sixth = 0.0;
        let mut twelfth = 0.0;
        let mut top = 0.0_f32;
        for turn in 0..12 {
            let mut wet = dry.clone();
            processor.process_interleaved(&mut wet, 2, locked_groove(turn));
            top = top.max(peak(&wet));
            match turn {
                0 => first = rms(&wet) / rms(&dry),
                5 => sixth = rms(&wet) / rms(&dry),
                11 => twelfth = rms(&wet) / rms(&dry),
                _ => {}
            }
        }
        // Settled: the last half of the run is going nowhere.
        let drift = (twelfth - sixth).abs() / sixth;
        assert!(
            drift < 0.06,
            "overcut had not settled by the twelfth turn: {sixth} then {twelfth}"
        );
        // It builds, and it arrives.
        assert!(twelfth > first * 1.2, "overcut stopped layering: {first} then {twelfth}");
        // The knee holds it clear of the ceiling without clamping.
        assert!(top < 0.99, "overcut reached the ceiling: {top}");
    }
    #[test]
    fn the_elliptical_circuit_takes_wide_bass_to_the_middle() {
        // A cutter head cannot move the stylus far enough vertically to hold
        // bass that exists only in the sides. This is a record that asks it
        // to: a 55 Hz tone in antiphase, with the rest of the programme down
        // the middle where it belongs.
        const TURN: usize = 86_400;
        let wide: Vec<f32> = (0..TURN)
            .flat_map(|i| {
                let t = i as f64 / 48_000.0;
                let middle = (t * TAU * 220.0).sin() * 0.30 + (t * TAU * 660.0).sin() * 0.12;
                let bass = (t * TAU * 55.0).sin() * 0.40;
                [(middle + bass) as f32, (middle - bass) as f32]
            })
            .collect();

        // Everything under 200 Hz that the sides are carrying.
        let low_side = |frames: &[f32]| -> f64 {
            let alpha = 1.0 - (-TAU * 200.0 / 48_000.0f64).exp();
            let mut state = [0.0f64; 4];
            let mut sum = 0.0;
            for pair in frames.chunks_exact(2) {
                let side = (f64::from(pair[0]) - f64::from(pair[1])) * 0.5;
                state[0] += (side - state[0]) * alpha;
                for stage in 1..4 {
                    state[stage] += (state[stage - 1] - state[stage]) * alpha;
                }
                sum += state[3] * state[3];
            }
            (sum / (frames.len() / 2) as f64).sqrt()
        };

        let before = low_side(&wide);
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_OVERCUT, 1.0);
        let mut wet = wide.clone();
        processor.process_interleaved(&mut wet, 2, locked_groove(0));
        let after = low_side(&wet);

        // The loop would otherwise add to this, not take from it.
        assert!(
            after < before * 0.5,
            "the sides kept their bass: {before} then {after}"
        );
        // And the middle is left alone: this is a circuit for the sides.
        let middle = |frames: &[f32]| -> f64 {
            let m: Vec<f64> = frames
                .chunks_exact(2)
                .map(|p| (f64::from(p[0]) + f64::from(p[1])) * 0.5)
                .collect();
            (m.iter().map(|s| s * s).sum::<f64>() / m.len() as f64).sqrt()
        };
        let kept = middle(&wet) / middle(&wide);
        assert!(kept > 0.8, "the circuit took the middle with it: {kept}");
    }

    /// The house scenes add to the groove, they do not overload it. GHOST
    /// sums a correlated previous turn with the dry and OVERCUT recirculates;
    /// at the old gains the sum reached deep into `soft_limit` and read as
    /// crackle. Both must keep clear of the knee on a hot, wide bass.
    #[test]
    fn ghost_and_overcut_do_not_overdrive_the_limiter() {
        let bass: Vec<f32> = (0..REVOLUTION)
            .flat_map(|i| {
                let t = i as f64 / 48_000.0;
                let mid = (t * TAU * 82.0).sin() * 0.55;
                let side = (t * TAU * 55.0).sin() * 0.42;
                [(mid + side) as f32, (mid - side) as f32]
            })
            .collect();
        let hot = |frames: &[f32]| frames.iter().filter(|s| s.abs() > 0.95).count();
        for (name, scene, turns) in [
            ("adjacent ghost", VINYL_VFX_ADJACENT_GHOST, 3),
            ("overcut", VINYL_VFX_OVERCUT, 12),
        ] {
            let mut processor = VinylVfxProcessor::new();
            processor.set_scene(scene, 1.0);
            let mut worst = 0;
            for turn in 0..turns {
                let mut wet = bass.clone();
                processor.process_interleaved(&mut wet, 2, locked_groove(turn));
                worst = worst.max(hot(&wet));
            }
            assert_eq!(worst, 0, "{name} drove the limiter into saturation");
        }
    }

    #[test]
    fn worn_halo_crackle_stays_angle_pinned_and_avoids_rectangular_bin_pulses() {
        let mut processor = VinylVfxProcessor::new();
        processor.set_scene(VINYL_VFX_WORN_HALO, 1.0);
        // Warm up wear across 10 revolutions on silence so only crackle prints.
        for turn in 0..10 {
            let mut silent = vec![0.0_f32; REVOLUTION * 2];
            processor.process_interleaved(&mut silent, 2, locked_groove(turn));
        }
        let mut turn_a = vec![0.0_f32; REVOLUTION * 2];
        processor.process_interleaved(&mut turn_a, 2, locked_groove(10));
        // Longest run of identical non-zero crackle values must be brief (<6 frames),
        // never a 42-frame rectangular wear-bin pulse.
        let mono_a: Vec<f32> = turn_a.chunks_exact(2).map(|f| f[0]).collect();
        let mut max_flat_run = 0usize;
        let mut cur_run = 0usize;
        let mut prev = 0.0_f32;
        for &v in &mono_a {
            if v.abs() > 1e-6 && (v - prev).abs() < 1e-7 {
                cur_run += 1;
                max_flat_run = max_flat_run.max(cur_run);
            } else {
                cur_run = 1;
            }
            prev = v;
        }
        assert!(
            max_flat_run < 6,
            "worn halo emitted a {max_flat_run}-sample rectangular pulse"
        );
    }
}

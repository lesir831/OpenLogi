//! The swipe-gesture runtime machinery: travel thresholds, the
//! [`detect_swipe`] classifier, and the [`SwipeAccumulator`] state machine
//! shared by both gesture-capture paths. This is input processing, distinct
//! from the `Action` vocabulary the parent [`binding`](super) module defines.

use std::time::Instant;

use super::GestureDirection;
use crate::config::SwipeHoldDelay;

/// Minimum dominant-axis travel (raw-XY units) before a held gesture commits to
/// a direction. Tuned to match Logitech Options+'s responsiveness.
pub const GESTURE_SWIPE_THRESHOLD: i32 = 50;
/// Maximum cross-axis travel allowed at the threshold, so only a reasonably
/// straight swipe commits. Grows with the dominant axis (`max(deadzone, 35%)`).
pub const GESTURE_SWIPE_DEADZONE: i32 = 40;
/// Dominant-axis travel (raw-XY units) that commits a clean swipe immediately
/// without waiting for the configured hold delay. A fast wrist flick often
/// finishes under 160 ms while covering 600–1000+ units; at 6× the normal
/// threshold (300 units), deliberate flicks commit mid-motion while quick
/// clicks with incidental cursor drift still resolve to
/// [`GestureDirection::Click`].
pub const GESTURE_FLICK_DISTANCE: i32 = 6 * GESTURE_SWIPE_THRESHOLD;
/// Net travel that keeps going the committed direction before that direction
/// fires again, so one continuous motion steps through several desktops like
/// Options+. Larger than [`GESTURE_SWIPE_THRESHOLD`] so the overshoot of a
/// single swipe doesn't double-fire; backtracking subtracts from it, so a
/// wobble never accumulates into a repeat.
///
/// A fast hand-width sweep on an MX Master 3 over Bluetooth is about 2000
/// raw-XY units. At 150 (3x the threshold) such a sweep repeated every
/// 30-40 ms and ran past four desktops; 600 gives about three repeats per hand
/// width (#1652).
// ponytail: fixed constant, make it a user setting if people want to tune it.
pub const GESTURE_REPEAT_DISTANCE: i32 = 12 * GESTURE_SWIPE_THRESHOLD;
/// How long the pointer must rest mid-hold to end a stroke: the next swipe then
/// starts fresh and may repeat the last direction at the normal threshold.
pub const GESTURE_REARM_PAUSE: std::time::Duration = std::time::Duration::from_millis(250);

/// Classify the *running* raw-XY travel of a held gesture button into a
/// directional swipe, the instant it commits — or `None` while it's still too
/// short or too diagonal.
///
/// The dominant axis must pass [`GESTURE_SWIPE_THRESHOLD`] while the cross axis
/// stays within `max(`[`GESTURE_SWIPE_DEADZONE`]`, 35% of dominant)`. Callers
/// fire the bound action the moment this returns `Some` — mid-swipe, like
/// Options+ — or re-evaluate accumulated travel on button release once
/// the configured hold delay has passed; a press that still does not qualify
/// is treated as [`GestureDirection::Click`] on release.
///
/// Coordinates follow the device's raw-XY convention (`+x` = right, `+y` =
/// down), so an upward swipe (negative `dy`) maps to [`GestureDirection::Up`].
#[must_use]
pub fn detect_swipe(dx: i32, dy: i32) -> Option<GestureDirection> {
    // Saturating throughout: a [`SwipeAccumulator`] hold that never commits (a
    // sustained diagonal) keeps summing travel, so `dx`/`dy` can reach the i32
    // bounds. `i32::MIN.abs()` would panic and a plain `dominant * 35` would
    // overflow — and a panic in the input-hook callback is exactly the freeze
    // hazard we must never hit. The clamp is inert in the normal range.
    let (abs_x, abs_y) = (dx.saturating_abs(), dy.saturating_abs());
    let dominant = abs_x.max(abs_y);
    if dominant < GESTURE_SWIPE_THRESHOLD {
        return None;
    }
    let cross_limit = GESTURE_SWIPE_DEADZONE.max(dominant.saturating_mul(35) / 100);
    if abs_x > abs_y {
        if abs_y > cross_limit {
            return None;
        }
        Some(if dx > 0 {
            GestureDirection::Right
        } else {
            GestureDirection::Left
        })
    } else {
        if abs_x > cross_limit {
            return None;
        }
        Some(if dy > 0 {
            GestureDirection::Down
        } else {
            GestureDirection::Up
        })
    }
}

/// Accumulated raw-XY travel for an in-progress swipe or reversal.
#[derive(Debug, Default, Clone, Copy)]
struct Travel {
    x: i32,
    y: i32,
}

impl Travel {
    /// Add one motion report with saturating arithmetic so an arbitrarily long
    /// hold can never overflow.
    fn add(&mut self, dx: i32, dy: i32) {
        self.x = self.x.saturating_add(dx);
        self.y = self.y.saturating_add(dy);
    }

    /// Reset accumulated travel to the origin.
    fn clear(&mut self) {
        self.x = 0;
        self.y = 0;
    }

    /// Dominant-axis magnitude, saturating at `i32::MAX`.
    fn dominant(self) -> i32 {
        self.x.saturating_abs().max(self.y.saturating_abs())
    }

    /// Drop summed partial travel that a post-rest report heads against, while
    /// keeping travel it continues (so a reversal paused halfway still
    /// completes).
    fn drop_if_opposed(&mut self, dx: i32, dy: i32) {
        let dot =
            (i64::from(self.x) * i64::from(dx)).saturating_add(i64::from(self.y) * i64::from(dy));
        if dot < 0 {
            self.clear();
        }
    }

    /// Once reversing, backtracking subtracts, but travel never banks past the
    /// turning point: a reversal counts from there at the normal threshold, and
    /// a net-zero wobble never fires.
    fn clamp_reversal(&mut self, direction: GestureDirection) {
        match direction {
            GestureDirection::Right => self.x = self.x.min(0),
            GestureDirection::Left => self.x = self.x.max(0),
            GestureDirection::Down => self.y = self.y.min(0),
            GestureDirection::Up => self.y = self.y.max(0),
            GestureDirection::Click => {}
        }
    }
}

/// Active repeat tracking for a stroke that has already committed a direction.
#[derive(Debug)]
struct ActiveStroke {
    /// The direction committed by the current stroke.
    direction: GestureDirection,
    /// Net travel continuing `direction` since it committed; fires `direction`
    /// again at [`GESTURE_REPEAT_DISTANCE`].
    repeat: i32,
    /// Signed sideways drift accompanying `repeat`, held to the same
    /// straightness rule as a fresh swipe so a diagonal can't repeat.
    repeat_cross: i32,
}

impl ActiveStroke {
    fn new(direction: GestureDirection) -> Self {
        Self {
            direction,
            repeat: 0,
            repeat_cross: 0,
        }
    }

    /// Update repeat progress and drift for one report. Returns `true` when net
    /// travel continuing `self.direction` crosses [`GESTURE_REPEAT_DISTANCE`]
    /// while remaining straight enough to qualify as a swipe.
    fn advance_repeat(&mut self, dx: i32, dy: i32, a: i32, c: i32) -> bool {
        // Net travel continuing the committed way fires it again every
        // GESTURE_REPEAT_DISTANCE, so a continuous motion keeps stepping.
        // Backtracking takes back that progress and its drift alike, so a
        // wobble never repeats and a corrected stroke isn't held to drift it
        // has undone.
        let earlier = self.repeat;
        let total = earlier.saturating_add(a);
        // Only backtracking to the start clears drift: a purely sideways report
        // at zero progress is still part of the stroke.
        self.repeat_cross = if a < 0 && total <= 0 {
            0
        } else {
            self.repeat_cross.saturating_add(c)
        };
        self.repeat = total.max(0);
        if continues(self.direction, dx, dy) {
            // The same straightness rule as a fresh swipe, seen in the
            // committed direction's frame (`Right` = along it).
            let straight =
                detect_swipe(self.repeat, self.repeat_cross) == Some(GestureDirection::Right);
            if self.repeat >= GESTURE_REPEAT_DISTANCE && straight {
                // Carry the excess, so a report spanning two repeat distances
                // fires again on the next report. The excess is the stroke's
                // tail, so it keeps the tail's drift: this report's share
                // first, then earlier travel's.
                let excess = self.repeat - GESTURE_REPEAT_DISTANCE;
                let tail = excess.min(a);
                let mut carried = i64::from(c) * i64::from(tail) / i64::from(a);
                if excess > a && earlier > 0 {
                    carried += i64::from(self.repeat_cross.saturating_sub(c))
                        * i64::from(excess - a)
                        / i64::from(earlier);
                }
                self.repeat = excess;
                self.repeat_cross =
                    i32::try_from(carried).unwrap_or(if carried < 0 { i32::MIN } else { i32::MAX });
                return true;
            }
        }
        false
    }
}

impl SwipeHoldDelay {
    fn elapsed(self, held_since: Instant, now: Instant) -> bool {
        now.saturating_duration_since(held_since) >= self.duration()
    }
}

/// Lifecycle phase of a [`SwipeAccumulator`]. Encoding the hold stage as a sum
/// type keeps impossible combinations (e.g. an uncommitted stroke with repeat
/// state, or travel retained while idle) unrepresentable.
#[derive(Debug, Default)]
enum Phase {
    /// No hold is in progress; motion and stray releases are ignored.
    #[default]
    Idle,
    /// A hold has begun and no swipe has committed yet.
    Pending {
        /// When the current hold began.
        held_since: Instant,
        /// Accumulated raw-XY travel since the hold began.
        travel: Travel,
        /// When the last motion arrived, to detect a pause that clears an
        /// abandoned partial swipe.
        moved_at: Option<Instant>,
    },
    /// At least one swipe has committed and the active stroke is tracking
    /// repeats and reversals. Release never emits [`GestureDirection::Click`].
    Committed {
        /// When the current hold began.
        held_since: Instant,
        /// Active stroke repeat tracker.
        stroke: ActiveStroke,
        /// Summed travel toward a reversal (clamped at the turning point).
        travel: Travel,
        /// When the last motion arrived, to detect the pause that ends a stroke.
        moved_at: Instant,
    },
    /// At least one swipe committed earlier in this hold and a
    /// [`GESTURE_REARM_PAUSE`] rest ended that stroke, so the next swipe starts
    /// fresh at the normal threshold without releasing as
    /// [`GestureDirection::Click`].
    Rearmed {
        /// When the current hold began.
        held_since: Instant,
        /// Accumulated raw-XY travel toward the next swipe.
        travel: Travel,
        /// When the last motion arrived, to detect another pause.
        moved_at: Instant,
    },
}

/// The mid-swipe state machine shared by both gesture-capture paths: the HID++
/// gesture sources (`openlogi-hid`'s `0x1b04` raw-XY divert) and the OS-hook
/// Middle/Back/Forward buttons (`openlogi-agent-core`'s CGEventTap). A gesture
/// button's hold accumulates travel; [`Self::accumulate`] commits a direction
/// mid-motion once travel passes [`GESTURE_SWIPE_THRESHOLD`] after
/// the configured hold delay, or immediately before the hold gate on a clean
/// fast flick reaching [`GESTURE_FLICK_DISTANCE`]. Travel then restarts so one
/// hold can chain reversals or repeat continuously past the hold gate like
/// Logitech Options+.
///
/// On release, [`Self::end`] returns `None` when no hold was active or a swipe
/// already fired; if nothing committed mid-motion, it re-evaluates accumulated
/// travel once the configured hold delay has passed and otherwise falls back
/// to [`GestureDirection::Click`].
///
/// The two paths differ only in *what identifies the held control* (a
/// [`ButtonId`](super::ButtonId) for the OS hook, a diverted CID for the HID++
/// gesture control), so each owns that and embeds this for the shared travel
/// logic. Keeping the logic in one place is deliberate: the two copies it
/// replaced had already drifted apart (one resolved a swipe only on release),
/// which mis-fired the click.
#[derive(Debug, Default)]
pub struct SwipeAccumulator {
    phase: Phase,
    delay: SwipeHoldDelay,
}

impl SwipeAccumulator {
    /// Start a hold with the delay in effect at button-down. A settings
    /// change during this gesture applies to the next press.
    #[must_use]
    pub fn started(delay: SwipeHoldDelay) -> Self {
        Self::started_at(delay, Instant::now())
    }

    fn started_at(delay: SwipeHoldDelay, held_since: Instant) -> Self {
        Self {
            delay,
            phase: Phase::Pending {
                held_since,
                travel: Travel::default(),
                moved_at: None,
            },
        }
    }

    /// Begin a fresh hold with the same delay, clearing all previous travel.
    pub fn begin(&mut self) {
        *self = Self::started(self.delay);
    }

    /// Whether a hold is in progress (between [`Self::begin`] and [`Self::end`]),
    /// so callers can do rising/falling-edge detection without a second flag.
    #[must_use]
    pub fn is_holding(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    /// Feed a pointer-move / raw-XY delta into the current hold. Returns
    /// `Some(direction)` the instant travel commits — after
    /// the configured hold delay at [`GESTURE_SWIPE_THRESHOLD`], or
    /// immediately before the hold gate on a clean flick reaching
    /// [`GESTURE_FLICK_DISTANCE`] — then restarts travel so the same hold can
    /// commit again; `None` while still too short, too diagonal, or not
    /// holding.
    pub fn accumulate(&mut self, dx: i32, dy: i32) -> Option<GestureDirection> {
        self.accumulate_at(dx, dy, Instant::now())
    }

    fn accumulate_at(&mut self, dx: i32, dy: i32, now: Instant) -> Option<GestureDirection> {
        if !self.is_holding() {
            return None;
        }
        self.apply_rest_pause(now, dx, dy);

        let (held_since, travel, active_dir) = match &mut self.phase {
            Phase::Idle => return None,
            Phase::Pending {
                held_since, travel, ..
            }
            | Phase::Rearmed {
                held_since, travel, ..
            } => (*held_since, travel, None),
            Phase::Committed {
                held_since,
                stroke,
                travel,
                ..
            } => {
                let held_long_enough = self.delay.elapsed(*held_since, now);
                let dir = stroke.direction;
                let (a, c) = (along(dir, dx, dy), across(dir, dx, dy));
                // Continuation that arrives before the hold gate belongs to the
                // fast flick that just committed and must not accrue toward a
                // repeat (so a 950–2000-unit flick fires once). Backtracking is
                // still applied immediately.
                if (held_long_enough || a < 0) && stroke.advance_repeat(dx, dy, a, c) {
                    // The stroke went back past any partial reversal.
                    travel.clear();
                    return Some(dir);
                }
                // Before any reversal, any non-backtracking report — including
                // a curved wrist-flick arc tail whose sideways component
                // outruns its forward component — belongs to the current stroke
                // and must not seed a perpendicular swipe.
                if a >= 0 && reversal(dir, travel.x, travel.y) == 0 {
                    return None;
                }
                (*held_since, travel, Some(dir))
            }
        };

        travel.add(dx, dy);
        if let Some(dir) = active_dir {
            travel.clamp_reversal(dir);
        }
        let held_long_enough = self.delay.elapsed(held_since, now);
        let flick = travel.dominant() >= GESTURE_FLICK_DISTANCE;
        if (held_long_enough || flick)
            && let Some(dir) = detect_swipe(travel.x, travel.y)
        {
            self.phase = Phase::Committed {
                held_since,
                stroke: ActiveStroke::new(dir),
                travel: Travel::default(),
                moved_at: now,
            };
            return Some(dir);
        }
        None
    }

    /// Apply a [`GESTURE_REARM_PAUSE`] rest if enough idle time elapsed since
    /// the last motion report, then stamp `moved_at = now`.
    fn apply_rest_pause(&mut self, now: Instant, dx: i32, dy: i32) {
        match &mut self.phase {
            Phase::Idle => {}
            Phase::Pending {
                travel, moved_at, ..
            } => {
                if moved_at.is_some_and(|t| now.saturating_duration_since(t) >= GESTURE_REARM_PAUSE)
                {
                    travel.drop_if_opposed(dx, dy);
                }
                *moved_at = Some(now);
            }
            Phase::Rearmed {
                travel, moved_at, ..
            } => {
                if now.saturating_duration_since(*moved_at) >= GESTURE_REARM_PAUSE {
                    travel.drop_if_opposed(dx, dy);
                }
                *moved_at = now;
            }
            Phase::Committed {
                held_since,
                travel,
                moved_at,
                ..
            } => {
                if now.saturating_duration_since(*moved_at) >= GESTURE_REARM_PAUSE {
                    travel.drop_if_opposed(dx, dy);
                    self.phase = Phase::Rearmed {
                        held_since: *held_since,
                        travel: *travel,
                        moved_at: now,
                    };
                } else {
                    *moved_at = now;
                }
            }
        }
    }

    /// End the current hold and return the gesture resolved on release, if any:
    ///
    /// - `None` when no hold was active (a stray or duplicate release) or when
    ///   a swipe already fired during this hold.
    /// - `Some(dir)` for a directional swipe when no swipe fired mid-motion,
    ///   the hold passed the configured hold delay by release time, and the
    ///   accumulated travel qualifies under [`detect_swipe`].
    /// - `Some(`[`GestureDirection::Click`]`)` for any other uncommitted hold
    ///   (including a quick tap released before the configured hold delay with
    ///   modest cursor drift below [`GESTURE_FLICK_DISTANCE`]).
    pub fn end(&mut self) -> Option<GestureDirection> {
        self.end_at(Instant::now())
    }

    fn end_at(&mut self, now: Instant) -> Option<GestureDirection> {
        match std::mem::take(&mut self.phase) {
            Phase::Pending {
                held_since, travel, ..
            } => {
                if self.delay.elapsed(held_since, now) {
                    detect_swipe(travel.x, travel.y).or(Some(GestureDirection::Click))
                } else {
                    Some(GestureDirection::Click)
                }
            }
            Phase::Idle | Phase::Committed { .. } | Phase::Rearmed { .. } => None,
        }
    }

    /// Test-only seam: backdate the current hold so its configured hold
    /// delay is already satisfied, letting a test exercise a committed swipe
    /// without sleeping. Real code never calls this — [`Self::begin`] records the
    /// true start instant. A no-op when not currently holding.
    #[doc(hidden)]
    pub fn backdate_hold_for_test(&mut self) {
        let Some(backdated) = Instant::now().checked_sub(self.delay.duration() * 2) else {
            return;
        };
        match &mut self.phase {
            Phase::Idle => {}
            Phase::Pending { held_since, .. }
            | Phase::Committed { held_since, .. }
            | Phase::Rearmed { held_since, .. } => {
                *held_since = (*held_since).min(backdated);
            }
        }
    }

    /// Test-only seam: age the hold and its last motion past
    /// [`GESTURE_REARM_PAUSE`], as if the pointer had rested, without sleeping.
    /// Keeps `held_since <= moved_at` so resting cannot leave an unreachable
    /// pre-gate timestamp behind a rested motion report.
    #[doc(hidden)]
    pub fn rest_for_test(&mut self) {
        let pause = GESTURE_REARM_PAUSE * 2;
        match &mut self.phase {
            Phase::Idle => {}
            Phase::Pending {
                held_since,
                moved_at,
                ..
            } => {
                if let Some(t) = *moved_at
                    && let (Some(aged_held), Some(aged_moved)) =
                        (held_since.checked_sub(pause), t.checked_sub(pause))
                {
                    *held_since = aged_held;
                    *moved_at = Some(aged_moved);
                }
            }
            Phase::Committed {
                held_since,
                moved_at,
                ..
            }
            | Phase::Rearmed {
                held_since,
                moved_at,
                ..
            } => {
                if let (Some(aged_held), Some(aged_moved)) =
                    (held_since.checked_sub(pause), moved_at.checked_sub(pause))
                {
                    *held_since = aged_held;
                    *moved_at = aged_moved;
                }
            }
        }
    }
}

/// The signed component of one report along `direction` (positive continues it).
fn along(direction: GestureDirection, dx: i32, dy: i32) -> i32 {
    match direction {
        GestureDirection::Left => dx.saturating_neg(),
        GestureDirection::Right => dx,
        GestureDirection::Up => dy.saturating_neg(),
        GestureDirection::Down => dy,
        GestureDirection::Click => 0,
    }
}

/// The signed component of one report across `direction` (its sideways drift).
fn across(direction: GestureDirection, dx: i32, dy: i32) -> i32 {
    match direction {
        GestureDirection::Left | GestureDirection::Right => dy,
        GestureDirection::Up | GestureDirection::Down => dx,
        GestureDirection::Click => 0,
    }
}

/// How far summed travel has moved back against the committed `direction`.
fn reversal(direction: GestureDirection, dx: i32, dy: i32) -> i32 {
    match direction {
        GestureDirection::Left => dx,
        GestureDirection::Right => dx.saturating_neg(),
        GestureDirection::Up => dy,
        GestureDirection::Down => dy.saturating_neg(),
        GestureDirection::Click => 0,
    }
    .max(0)
}

/// Whether one motion report keeps heading in the already-committed direction
/// (dominant along it), rather than reversing or turning.
fn continues(direction: GestureDirection, dx: i32, dy: i32) -> bool {
    let (ax, ay) = (dx.saturating_abs(), dy.saturating_abs());
    match direction {
        GestureDirection::Left => dx < 0 && ax >= ay,
        GestureDirection::Right => dx > 0 && ax >= ay,
        GestureDirection::Up => dy < 0 && ay >= ax,
        GestureDirection::Down => dy > 0 && ay >= ax,
        GestureDirection::Click => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Gesture classification ────────────────────────────────────────────────

    #[test]
    fn detect_swipe_below_threshold_keeps_accumulating() {
        // Too little travel to commit — caller keeps summing raw-XY.
        assert_eq!(detect_swipe(40, 5), None);
        assert_eq!(detect_swipe(0, 0), None);
    }

    #[test]
    fn detect_swipe_commits_clean_direction() {
        assert_eq!(detect_swipe(120, 5), Some(GestureDirection::Right));
        assert_eq!(detect_swipe(-120, 5), Some(GestureDirection::Left));
        assert_eq!(detect_swipe(5, 120), Some(GestureDirection::Down));
        assert_eq!(detect_swipe(5, -120), Some(GestureDirection::Up));
    }

    #[test]
    fn detect_swipe_rejects_diagonal() {
        // Past the threshold but too diagonal (cross axis beyond the band).
        assert_eq!(detect_swipe(60, 60), None);
        assert_eq!(detect_swipe(-60, -60), None);
    }

    #[test]
    fn detect_swipe_threshold_and_cross_band_boundaries() {
        // The threshold bound is inclusive (`< THRESHOLD` rejects), so exactly at
        // it commits and one below does not.
        assert_eq!(
            detect_swipe(GESTURE_SWIPE_THRESHOLD, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(detect_swipe(GESTURE_SWIPE_THRESHOLD - 1, 0), None);

        // The cross-axis band is max(deadzone, 35% of dominant). For a large
        // dominant the 35% term wins (200 → 70): 69 commits, 71 is too diagonal.
        assert_eq!(detect_swipe(200, 69), Some(GestureDirection::Right));
        assert_eq!(detect_swipe(200, 71), None);
        // For a small dominant the 40-unit floor wins (100 → max(40, 35) = 40).
        assert_eq!(detect_swipe(100, 39), Some(GestureDirection::Right));
        assert_eq!(detect_swipe(100, 41), None);
    }

    #[test]
    fn detect_swipe_does_not_panic_on_extreme_values() {
        // Saturated accumulator travel can reach the i32 bounds. `i32::MIN.abs()`
        // panics and `dominant * 35` overflows — both must be clamped, not crash.
        assert_eq!(detect_swipe(i32::MAX, 0), Some(GestureDirection::Right));
        assert_eq!(detect_swipe(i32::MIN, 0), Some(GestureDirection::Left));
        assert_eq!(detect_swipe(0, i32::MAX), Some(GestureDirection::Down));
        assert_eq!(detect_swipe(0, i32::MIN), Some(GestureDirection::Up));
        // A diagonal at the extremes is still rejected, without panicking.
        assert_eq!(detect_swipe(i32::MIN, i32::MIN), None);
    }

    // ── SwipeAccumulator (the shared mid-swipe state machine) ─────────────────

    #[test]
    fn swipe_hold_delay_controls_motion_release_and_repeats_at_the_boundary() {
        let delay = SwipeHoldDelay::try_new(420).unwrap();
        let mut immediate = SwipeAccumulator::started(SwipeHoldDelay::MIN);
        assert_eq!(immediate.accumulate(49, 0), None);
        assert_eq!(immediate.accumulate(1, 0), Some(GestureDirection::Right));
        assert_eq!(immediate.end(), None);

        let start = Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        for (release_ms, expected) in [
            (419, GestureDirection::Click),
            (420, GestureDirection::Right),
        ] {
            let mut acc = SwipeAccumulator::started_at(delay, start);
            assert_eq!(acc.accumulate_at(120, 0, at(419)), None);
            assert_eq!(acc.end_at(at(release_ms)), Some(expected));
        }

        let mut acc = SwipeAccumulator::started_at(delay, start);
        assert_eq!(
            acc.accumulate_at(GESTURE_FLICK_DISTANCE, 0, at(200)),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate_at(GESTURE_REPEAT_DISTANCE, 0, at(419)), None);
        assert_eq!(
            acc.accumulate_at(GESTURE_REPEAT_DISTANCE, 0, at(420)),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.end_at(at(420)), None);
    }

    #[test]
    fn accumulator_commits_a_direction_once_after_the_hold_gate() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        // A clear rightward swipe commits exactly once, mid-motion.
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        // Continuing the same swipe must not re-fire.
        assert_eq!(acc.accumulate(50, 0), None);
    }

    #[test]
    fn accumulator_chains_reversals_within_one_hold() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        let t = GESTURE_SWIPE_THRESHOLD + 10;
        // Each reversal fires at the normal threshold (issue #1634).
        assert_eq!(acc.accumulate(-t, 0), Some(GestureDirection::Left));
        assert_eq!(acc.accumulate(t, 0), Some(GestureDirection::Right));
        assert_eq!(acc.accumulate(-t, 0), Some(GestureDirection::Left));
        assert_eq!(acc.end(), None, "a hold that swiped is not a click");
    }

    #[test]
    fn accumulator_continuous_swipe_keeps_stepping() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        // Keep going right without stopping, drifting a little upward: one more
        // Right per GESTURE_REPEAT_DISTANCE, and the drift never fires Up.
        let mut fired = Vec::new();
        for _ in 0..(2 * GESTURE_REPEAT_DISTANCE / 10) {
            fired.extend(acc.accumulate(10, -3));
        }
        assert_eq!(fired, [GestureDirection::Right, GestureDirection::Right]);
    }

    #[test]
    fn accumulator_diagonal_motion_does_not_repeat() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        // Each report leans right, but together they are too diagonal to be
        // a swipe, so they must not repeat Right.
        for _ in 0..(GESTURE_REPEAT_DISTANCE / 10 + 5) {
            assert_eq!(acc.accumulate(10, 9), None);
        }
    }

    #[test]
    fn accumulator_large_report_carries_into_the_next_repeat() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        // One report spanning two repeat distances: one Right now, and the
        // carried excess fires the second on the next report.
        assert_eq!(
            acc.accumulate(2 * GESTURE_REPEAT_DISTANCE, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate(1, 0), Some(GestureDirection::Right));
    }

    #[test]
    fn accumulator_carried_travel_keeps_its_drift() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate(GESTURE_REPEAT_DISTANCE - 10, 0), None);
        // Straight enough overall to repeat, but the carried tail is this
        // diagonal report, so it must not fire again on a nudge.
        assert_eq!(
            acc.accumulate(
                GESTURE_REPEAT_DISTANCE + 10,
                GESTURE_REPEAT_DISTANCE * 2 / 5
            ),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate(1, 0), None);
    }

    #[test]
    fn accumulator_backtracking_takes_back_drift() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        // A repeat distance along with 40% of it as drift: too diagonal to
        // repeat yet.
        for _ in 0..(GESTURE_REPEAT_DISTANCE / 10) {
            assert_eq!(acc.accumulate(10, -4), None);
        }
        // Backing up undoes drift too, so the corrected stroke repeats.
        assert_eq!(acc.accumulate(-20, 40), None);
        assert_eq!(acc.accumulate(20, 0), Some(GestureDirection::Right));
    }

    #[test]
    fn accumulator_keeps_sideways_drift_at_zero_progress() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        // 1.2 repeat distances along: the last report's drift alone is
        // straight enough to repeat, but with the sideways report at zero
        // progress the stroke is too diagonal.
        let half = GESTURE_REPEAT_DISTANCE * 3 / 5;
        assert_eq!(acc.accumulate(0, -40), None);
        assert_eq!(acc.accumulate(half, 0), None);
        assert_eq!(
            acc.accumulate(half, -(GESTURE_REPEAT_DISTANCE * 2 / 5 - 20)),
            None
        );
    }

    #[test]
    fn accumulator_overshoot_alone_does_not_repeat() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate(GESTURE_REPEAT_DISTANCE - 1, 0), None);
    }

    #[test]
    fn accumulator_reverses_from_the_turning_point_after_an_overshoot() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(-(GESTURE_SWIPE_THRESHOLD + 10), 0),
            Some(GestureDirection::Left)
        );
        // Overshoot 100 units left, then turn: the normal threshold suffices.
        for _ in 0..10 {
            assert_eq!(acc.accumulate(-10, 0), None);
        }
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
    }

    #[test]
    fn accumulator_reversal_survives_jitter_back_toward_the_last_swipe() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        // Left 30, a one-unit rightward jitter packet, then left 30 more.
        assert_eq!(acc.accumulate(-30, 0), None);
        assert_eq!(acc.accumulate(1, 0), None);
        assert_eq!(acc.accumulate(-30, 0), Some(GestureDirection::Left));
    }

    #[test]
    fn accumulator_reversal_survives_a_rest_halfway() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate(-30, 0), None);
        acc.rest_for_test();
        assert_eq!(acc.accumulate(-30, 0), Some(GestureDirection::Left));
    }

    #[test]
    fn accumulator_repeats_a_direction_after_a_rest() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        let t = GESTURE_SWIPE_THRESHOLD + 10;
        assert_eq!(acc.accumulate(t, 0), Some(GestureDirection::Right));
        assert_eq!(acc.accumulate(t, 0), None, "still the same stroke");
        acc.rest_for_test();
        assert_eq!(acc.accumulate(t, 0), Some(GestureDirection::Right));
    }

    #[test]
    fn accumulator_repeat_after_a_rest_ignores_an_abandoned_reversal() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        let t = GESTURE_SWIPE_THRESHOLD + 10;
        assert_eq!(acc.accumulate(t, 0), Some(GestureDirection::Right));
        assert_eq!(acc.accumulate(-30, 0), None);
        acc.rest_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD, 0),
            Some(GestureDirection::Right)
        );
    }

    #[test]
    fn accumulator_backtracking_counts_against_a_reversal() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        let t = GESTURE_SWIPE_THRESHOLD + 10;
        assert_eq!(acc.accumulate(t, 0), Some(GestureDirection::Right));
        // Net Left travel is only 40.
        assert_eq!(acc.accumulate(-30, 0), None);
        assert_eq!(acc.accumulate(25, 0), None);
        assert_eq!(acc.accumulate(-35, 0), None);
    }

    #[test]
    fn accumulator_net_zero_wobble_after_a_swipe_never_fires() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        let t = GESTURE_SWIPE_THRESHOLD + 10;
        assert_eq!(acc.accumulate(t, 0), Some(GestureDirection::Right));
        for _ in 0..20 {
            assert_eq!(acc.accumulate(-15, 0), None);
            assert_eq!(acc.accumulate(15, 0), None);
        }
    }

    #[test]
    fn accumulator_does_not_commit_before_the_hold_gate() {
        let mut acc = SwipeAccumulator::default();
        acc.begin(); // held_since = now, so the gate is not yet satisfied
        // Modest drift arriving immediately (below GESTURE_FLICK_DISTANCE) must
        // not commit before the hold gate.
        assert_eq!(acc.accumulate(GESTURE_SWIPE_THRESHOLD + 100, 0), None);
        // Once held long enough, the next delta commits.
        acc.backdate_hold_for_test();
        assert!(acc.accumulate(GESTURE_SWIPE_THRESHOLD + 100, 0).is_some());
    }

    #[test]
    fn accumulator_end_reports_click_only_when_no_swipe_fired() {
        // A hold with only tiny drift never commits → end() is a click.
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(acc.accumulate(2, -1), None);
        assert_eq!(
            acc.end(),
            Some(GestureDirection::Click),
            "a hold that never swiped is a click"
        );

        // A hold that committed a swipe → end() is not a click.
        acc.begin();
        acc.backdate_hold_for_test();
        assert!(acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0).is_some());
        assert_eq!(acc.end(), None, "a committed swipe must not also click");
    }

    #[test]
    fn accumulator_ignores_motion_when_not_holding() {
        let mut acc = SwipeAccumulator::default();
        assert!(!acc.is_holding());
        // Travel outside a hold is dropped, never committing a stray swipe.
        assert_eq!(acc.accumulate(GESTURE_SWIPE_THRESHOLD + 100, 0), None);
    }

    #[test]
    fn accumulator_sums_sub_threshold_deltas_until_they_commit() {
        // The whole reason for an accumulator (vs. detect_swipe on one delta):
        // several deltas each too small to commit on their own must sum across
        // the hold until the running total crosses the threshold, then commit.
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        // Just under half the threshold: one or two steps never reach it, three do.
        let step = GESTURE_SWIPE_THRESHOLD / 2 - 1;
        assert_eq!(acc.accumulate(step, 0), None, "one step is sub-threshold");
        assert_eq!(acc.accumulate(step, 0), None, "two steps still under");
        assert_eq!(
            acc.accumulate(step, 0),
            Some(GestureDirection::Right),
            "the running sum finally crosses the threshold"
        );
    }

    #[test]
    fn accumulator_saturates_instead_of_overflowing() {
        // The doc promises an arbitrarily long hold can't overflow. A perfect
        // diagonal never commits, so travel keeps summing; feed deltas that would
        // overflow both an i32 sum and a naive cross-band multiply — both must
        // saturate, not panic (debug builds panic on overflow).
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(i32::MAX, i32::MAX),
            None,
            "a diagonal never commits"
        );
        assert_eq!(
            acc.accumulate(i32::MAX, i32::MAX),
            None,
            "the saturating sum must not panic"
        );
        // A clean axis on a fresh hold still commits with a saturated magnitude.
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(acc.accumulate(i32::MAX, 0), Some(GestureDirection::Right));
    }

    #[test]
    fn accumulator_begin_recovers_a_stale_hold() {
        // A missed release (e.g. focus loss between press and release) can leave
        // a dangling hold that already fired with travel in some direction. A
        // fresh begin() must wipe both the committed phase and the travel, so
        // the next press isn't poisoned by the old one.
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        acc.backdate_hold_for_test();
        // Stale hold commits LEFT (negative dx).
        assert_eq!(
            acc.accumulate(-(GESTURE_SWIPE_THRESHOLD + 10), 0),
            Some(GestureDirection::Left)
        );
        // No end() — a dropped release, then a fresh press.
        acc.begin();
        acc.backdate_hold_for_test();
        // Had committed state leaked, end() would be None; had the negative
        // travel leaked, this would commit Left. Committing Right proves
        // begin() reset both.
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
    }

    #[test]
    fn accumulator_end_without_a_hold_is_not_a_click() {
        // end() in isolation (no begin) must not claim a click — there was no
        // hold — so a stray release can't be read as a press.
        let mut acc = SwipeAccumulator::default();
        assert_eq!(acc.end(), None, "a release with no hold is not a click");
        // A redundant second release after a real hold already ended is inert too.
        acc.begin();
        assert_eq!(
            acc.end(),
            Some(GestureDirection::Click),
            "the held release is a click"
        );
        assert_eq!(
            acc.end(),
            None,
            "the redundant second release is not a click"
        );
    }

    #[test]
    fn accumulator_commits_a_fast_flick_inside_the_hold_gate() {
        // Just below GESTURE_FLICK_DISTANCE holds back inside the 160 ms gate;
        // the next unit crosses it and commits immediately mid-motion.
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        assert_eq!(acc.accumulate(GESTURE_FLICK_DISTANCE - 1, 0), None);
        assert_eq!(acc.accumulate(1, 0), Some(GestureDirection::Right));
        assert_eq!(acc.end(), None);

        // Straightness still applies to fast flicks: a 45° diagonal at the
        // flick distance must not commit.
        acc.begin();
        assert_eq!(
            acc.accumulate(GESTURE_FLICK_DISTANCE, GESTURE_FLICK_DISTANCE),
            None
        );
        assert_eq!(acc.end(), Some(GestureDirection::Click));
    }

    #[test]
    fn accumulator_commits_fast_horizontal_swipes_from_user_traces() {
        // Five recorded fast horizontal swipes that previously fell through as
        // clicks because every sample arrived before 160 ms:
        // (total |dx|, whether release landed past 160 ms).
        let traces = [
            (822, false),
            (668, false),
            (602, true),
            (759, true),
            (928, false),
        ];
        for (total_dx, release_after_gate) in traces {
            for (sign, expected) in [(1, GestureDirection::Right), (-1, GestureDirection::Left)] {
                let mut acc = SwipeAccumulator::default();
                acc.begin();
                let mut fired = Vec::new();
                // Feed realistic ~12-sample burst summing to total_dx with
                // mild vertical drift well inside the cross-axis band.
                let samples = 12;
                let step = total_dx / samples;
                let rem = total_dx - step * samples;
                for i in 0..samples {
                    let mag = step + if i == samples - 1 { rem } else { 0 };
                    let dy = if i % 3 == 0 { 4 } else { -2 };
                    fired.extend(acc.accumulate(sign * mag, dy));
                }
                assert_eq!(
                    fired,
                    [expected],
                    "fast swipe |dx|={total_dx} must commit once mid-motion"
                );
                if release_after_gate {
                    acc.backdate_hold_for_test();
                }
                assert_eq!(
                    acc.end(),
                    None,
                    "fast swipe |dx|={total_dx} must not also fire on release"
                );
            }
        }
    }

    #[test]
    fn accumulator_flick_inside_the_hold_gate_fires_once() {
        // Large fast sweeps (950–2000 units) finishing inside the hold gate
        // commit once at GESTURE_FLICK_DISTANCE and suppress pre-gate repeat
        // accumulation so they never double-fire.
        for total in [950, 1000, 2000] {
            let mut acc = SwipeAccumulator::default();
            acc.begin();
            let mut fired = Vec::new();
            let step = 50;
            let mut sent = 0;
            while sent < total {
                let dx = step.min(total - sent);
                fired.extend(acc.accumulate(dx, 2));
                sent += dx;
            }
            assert_eq!(
                fired,
                [GestureDirection::Right],
                "pre-gate flick of {total} units must fire exactly once"
            );
            assert_eq!(acc.end(), None);
        }
    }

    #[test]
    fn accumulator_flick_repeats_once_past_the_hold_gate() {
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        assert_eq!(
            acc.accumulate(GESTURE_FLICK_DISTANCE, 0),
            Some(GestureDirection::Right)
        );
        // Almost a full repeat distance before 160 ms must accrue zero progress
        // into `repeat`.
        assert_eq!(acc.accumulate(GESTURE_REPEAT_DISTANCE - 50, 0), None);
        // Once past 160 ms, a full GESTURE_REPEAT_DISTANCE is still required:
        // 50 (would repeat immediately if pre-gate travel had accrued) and
        // GESTURE_REPEAT_DISTANCE - 51 stay None; the final +1 repeats.
        acc.backdate_hold_for_test();
        assert_eq!(acc.accumulate(50, 0), None);
        assert_eq!(acc.accumulate(GESTURE_REPEAT_DISTANCE - 51, 0), None);
        assert_eq!(acc.accumulate(1, 0), Some(GestureDirection::Right));
        assert_eq!(acc.end(), None);
    }

    #[test]
    fn accumulator_arc_at_the_end_of_a_swipe_does_not_turn() {
        // Fast-flick case: wrist arc tail with non-negative forward progress
        // and vertical deflection exceeding GESTURE_FLICK_DISTANCE must not
        // commit a perpendicular swipe pre-gate or bank travel for post-gate.
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        assert_eq!(
            acc.accumulate(GESTURE_FLICK_DISTANCE, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate(5, -180), None);
        assert_eq!(acc.accumulate(0, -180), None);
        assert_eq!(acc.accumulate(10, 360), None);
        acc.backdate_hold_for_test();
        assert_eq!(acc.accumulate(5, -80), None);
        assert_eq!(acc.end(), None);

        // Held-swipe case: same arc-tail protection, and resting re-arms so a
        // deliberate perpendicular stroke afterwards still works.
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.accumulate(5, -80), None);
        assert_eq!(acc.accumulate(0, -80), None);
        acc.rest_for_test();
        assert_eq!(
            acc.accumulate(0, -(GESTURE_SWIPE_THRESHOLD + 10)),
            Some(GestureDirection::Up)
        );
        assert_eq!(acc.end(), None);
    }

    #[test]
    fn accumulator_end_commits_moderate_swipe_once_hold_gate_passes() {
        // Moderate travel (50 <= dominant < 300) accumulated before 160 ms with
        // no further motion after 160 ms resolves to the swipe on release.
        let cases = [
            (120, 5, GestureDirection::Right),
            (-120, -5, GestureDirection::Left),
            (5, 120, GestureDirection::Down),
            (-5, -120, GestureDirection::Up),
        ];
        for (dx, dy, expected) in cases {
            let mut acc = SwipeAccumulator::default();
            acc.begin();
            assert_eq!(
                acc.accumulate(dx, dy),
                None,
                "below flick distance pre-gate"
            );
            acc.backdate_hold_for_test();
            assert_eq!(
                acc.end(),
                Some(expected),
                "gate-satisfied release must commit accumulated swipe"
            );
            assert!(!acc.is_holding());
        }
    }

    #[test]
    fn accumulator_end_clicks_when_released_before_hold_gate_with_modest_drift() {
        // Quick click (< 160 ms) whose cursor drifted below the flick distance
        // must still resolve to Click (preserving click-drift protection).
        for dx in [120, GESTURE_FLICK_DISTANCE - 1] {
            let mut acc = SwipeAccumulator::default();
            acc.begin();
            assert_eq!(acc.accumulate(dx, 5), None);
            assert_eq!(
                acc.end(),
                Some(GestureDirection::Click),
                "pre-gate release with dx={dx} must stay Click"
            );
        }
    }

    #[test]
    fn accumulator_end_clicks_on_sub_threshold_or_diagonal_after_hold_gate() {
        // Sub-threshold travel released past 160 ms -> Click.
        let mut acc = SwipeAccumulator::default();
        acc.begin();
        assert_eq!(acc.accumulate(GESTURE_SWIPE_THRESHOLD - 1, 0), None);
        acc.backdate_hold_for_test();
        assert_eq!(acc.end(), Some(GestureDirection::Click));

        // Diagonal travel released past 160 ms -> Click.
        acc.begin();
        assert_eq!(acc.accumulate(120, 120), None);
        acc.backdate_hold_for_test();
        assert_eq!(acc.end(), Some(GestureDirection::Click));
    }

    #[test]
    fn accumulator_refused_edges_stay_inert() {
        // Idle: motion, release, and test seams leave it idle.
        let mut acc = SwipeAccumulator::default();
        acc.backdate_hold_for_test();
        acc.rest_for_test();
        assert!(!acc.is_holding());
        assert_eq!(acc.accumulate(GESTURE_FLICK_DISTANCE, 0), None);
        assert_eq!(acc.end(), None);
        assert!(!acc.is_holding());

        // Committed -> end() returns None and transitions to Idle; subsequent
        // motion and duplicate release are ignored.
        acc.begin();
        assert_eq!(
            acc.accumulate(GESTURE_FLICK_DISTANCE, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.end(), None);
        assert!(!acc.is_holding());
        assert_eq!(acc.accumulate(GESTURE_FLICK_DISTANCE, 0), None);
        assert_eq!(acc.end(), None);

        // Rearmed (committed -> rest -> sub-threshold motion) -> end() still
        // returns None (a hold that already swiped never clicks on release).
        acc.begin();
        acc.backdate_hold_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        acc.rest_for_test();
        assert_eq!(acc.accumulate(10, 0), None);
        assert_eq!(
            acc.end(),
            None,
            "a rearmed hold after a prior swipe must not click on release"
        );
        assert!(!acc.is_holding());
        assert_eq!(acc.end(), None);

        // Fast flick followed by a rest (250 ms > 160 ms hold gate) re-arms a
        // normal-threshold swipe without needing backdate_hold_for_test().
        acc.begin();
        assert_eq!(
            acc.accumulate(GESTURE_FLICK_DISTANCE, 0),
            Some(GestureDirection::Right)
        );
        acc.rest_for_test();
        assert_eq!(
            acc.accumulate(GESTURE_SWIPE_THRESHOLD + 10, 0),
            Some(GestureDirection::Right)
        );
        assert_eq!(acc.end(), None);

        // Pending + rest ages the hold past 160 ms, so releasing commits the
        // accumulated swipe; opposed motion after the rest clears that partial
        // travel so releasing falls back to Click.
        acc.begin();
        assert_eq!(acc.accumulate(120, 0), None);
        acc.rest_for_test();
        assert_eq!(acc.end(), Some(GestureDirection::Right));

        acc.begin();
        assert_eq!(acc.accumulate(120, 0), None);
        acc.rest_for_test();
        assert_eq!(acc.accumulate(-10, 0), None);
        assert_eq!(acc.end(), Some(GestureDirection::Click));
    }
}

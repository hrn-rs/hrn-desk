//! Zen Browser / Firefox `msdPhysics` smooth wheel scrolling.
//!
//! Mouse wheels (`ScrollDelta::Lines`) drive a critically damped mass-spring-damper (MSD)
//! model integrated analytically from real wall-clock `dt`, producing identical, overshoot-free
//! motion at 60 Hz, 120 Hz, 180 Hz and variable refresh rates. Touchpad / precision deltas
//! (`ScrollDelta::Pixels`) cancel any active spring and pass straight through 1:1.

use std::rc::Rc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    App, DispatchPhase, HitboxBehavior, ListState, ScrollDelta, ScrollEvent, ScrollHandle, Window,
    canvas, point, px,
};

/// Natural angular frequency `omega = sqrt(k)` of the critically damped spring (rad/s).
/// `omega = 24.0` (`k = 576`) matches Zen Browser's snappy MSD feel: peak velocity at ~42 ms,
/// 90% settled at ~162 ms, 95% settled at ~198 ms, with mathematically guaranteed zero overshoot.
pub const DEFAULT_OMEGA: f32 = 24.0;

/// Pixels per discrete wheel line on the main transcript feed (`3 lines * 34 px = 102 px` per detent).
pub const FEED_PX_PER_LINE: f32 = 34.0;

/// Pixels per discrete wheel line on compact panels (fleet rail, settings, multi-line composer).
pub const PANEL_PX_PER_LINE: f32 = 28.0;

/// Upper bound on queued target distance so free-spinning wheels stay controllable.
const MAX_REMAINING_PX: f32 = 6000.0;

/// Rows measured past each edge of the feed viewport (`ListState` overdraw).
pub const FEED_OVERDRAW_PX: f32 = 300.0;

/// Longest feed move in one frame. Unmeasured rows count as zero height, so a step past the
/// overdraw would skip over them and land at the wrong end of the list.
const MAX_FEED_STEP_PX: f32 = FEED_OVERDRAW_PX - 20.0;

/// Upper clamp on wall-clock frame delta so wakes after a pause never teleport.
const MAX_DT_SECS: f32 = 0.05;

/// Snap-to-rest thresholds so the Wayland frame loop parks at 0 FPS once settled.
const STOP_REMAINING_PX: f32 = 0.25;
const STOP_VELOCITY_PX_S: f32 = 8.0;

/// Critically damped mass-spring-damper scroll animator for one vertical axis.
///
/// Sign convention: positive is DOWN (increasing `scroll_top`, moving toward newer messages /
/// the bottom of the container); negative is UP.
#[derive(Clone, Debug)]
pub struct SmoothScroll {
    /// Signed remaining distance to the target position (`+` down, `-` up), in pixels.
    remaining: f32,
    /// Current scroll velocity (`+` down, `-` up), in pixels per second.
    velocity: f32,
    /// Natural frequency `omega` (rad/s) for critical damping (`zeta = 1.0`).
    omega: f32,
    /// Conversion factor from `ScrollDelta::Lines.y` to target pixels.
    px_per_line: f32,
    /// Wall-clock timestamp of the most recent step (`None` when idle).
    last_tick: Option<Instant>,
}

impl SmoothScroll {
    pub fn new(px_per_line: f32) -> Self {
        Self {
            remaining: 0.0,
            velocity: 0.0,
            omega: DEFAULT_OMEGA,
            px_per_line,
            last_tick: None,
        }
    }

    pub fn feed() -> Self {
        Self::new(FEED_PX_PER_LINE)
    }

    pub fn panel() -> Self {
        Self::new(PANEL_PX_PER_LINE)
    }

    pub fn is_active(&self) -> bool {
        self.last_tick.is_some()
    }

    pub fn remaining(&self) -> f32 {
        self.remaining
    }

    pub fn velocity(&self) -> f32 {
        self.velocity
    }

    /// Stops animation immediately, dropping any queued target and velocity.
    pub fn cancel(&mut self) {
        self.remaining = 0.0;
        self.velocity = 0.0;
        self.last_tick = None;
    }

    /// Queues a wheel scroll delta in GPUI line units (`delta_lines_y < 0` scrolls down,
    /// `delta_lines_y > 0` scrolls up).
    ///
    /// Consecutive ticks in the same direction accumulate into the remaining target while
    /// preserving velocity; opposite ticks cancel residual opposite motion immediately.
    pub fn push_lines(&mut self, delta_lines_y: f32, now: Instant) -> bool {
        if !delta_lines_y.is_finite() || delta_lines_y == 0.0 {
            return false;
        }
        let impulse = -delta_lines_y * self.px_per_line;
        self.push_pixels(impulse, now)
    }

    /// Queues a signed pixel impulse (`+` down, `-` up) into the MSD spring.
    pub fn push_pixels(&mut self, impulse_down: f32, now: Instant) -> bool {
        if !impulse_down.is_finite() || impulse_down == 0.0 {
            return false;
        }
        let reversed = (self.remaining != 0.0 && self.remaining.signum() != impulse_down.signum())
            || (self.velocity != 0.0 && self.velocity.signum() != impulse_down.signum());
        if reversed {
            self.remaining = 0.0;
            self.velocity = 0.0;
            self.last_tick = Some(now);
        } else if self.last_tick.is_none() {
            self.last_tick = Some(now);
        }
        self.remaining = (self.remaining + impulse_down).clamp(-MAX_REMAINING_PX, MAX_REMAINING_PX);
        // Preserve the critically damped no-overshoot invariant `|v| <= omega * |r|` even if
        // `remaining` was clamped at `MAX_REMAINING_PX`.
        let max_v = self.omega * self.remaining.abs();
        self.velocity = self.velocity.clamp(-max_v, max_v);
        true
    }

    /// Retargets the spring to a newly measured remaining distance (`+` down, `-` up) while
    /// preserving velocity in the same direction and guaranteeing zero overshoot.
    pub fn retarget(&mut self, remaining_down: f32, now: Instant) -> bool {
        if !remaining_down.is_finite() {
            return false;
        }
        if remaining_down.abs() < STOP_REMAINING_PX && self.velocity.abs() < STOP_VELOCITY_PX_S {
            self.cancel();
            return false;
        }
        let clamped = remaining_down.clamp(-MAX_REMAINING_PX, MAX_REMAINING_PX);
        if self.velocity != 0.0 && self.velocity.signum() != clamped.signum() {
            self.velocity = 0.0;
            self.last_tick = Some(now);
        } else if self.last_tick.is_none() {
            self.last_tick = Some(now);
        }
        self.remaining = clamped;
        let max_v = self.omega * self.remaining.abs();
        self.velocity = self.velocity.clamp(-max_v, max_v);
        true
    }

    /// Queues one keyboard step (`+` down, `-` up). Held keys queue at most two steps, so the
    /// feed stops soon after release.
    pub fn push_step(&mut self, step_down: f32, now: Instant) -> bool {
        let queued = if self.remaining * step_down > 0.0 {
            self.remaining
        } else {
            0.0
        };
        let limit = step_down.abs() * 2.0;
        self.retarget((queued + step_down).clamp(-limit, limit), now)
    }

    /// [`Self::step`] moving at most `max` pixels; the rest stays queued.
    fn step_within(&mut self, max: f32, now: Instant) -> f32 {
        let delta = self.step(now);
        let capped = delta.clamp(-max, max);
        if capped != delta {
            self.remaining += delta - capped;
            self.last_tick = Some(now);
        }
        capped
    }

    /// Advances the spring to `now` and returns the signed pixel step (`+` down, `-` up).
    pub fn step(&mut self, now: Instant) -> f32 {
        let Some(prev) = self.last_tick else {
            return 0.0;
        };
        let dt = now.saturating_duration_since(prev).as_secs_f32();
        self.last_tick = Some(now);
        self.step_dt(dt)
    }

    /// Pure deterministic step by `dt` seconds using the closed-form analytical solution of
    /// `r'' + 2*omega*r' + omega^2*r = 0`.
    pub fn step_dt(&mut self, dt: f32) -> f32 {
        if self.last_tick.is_none() || !dt.is_finite() || dt <= 0.0 {
            return 0.0;
        }
        let dt = dt.min(MAX_DT_SECS);
        let r0 = self.remaining;
        let v0 = self.velocity;
        let w = self.omega;
        let decay = (-w * dt).exp();
        let c = w * r0 - v0;
        let r1 = (r0 + c * dt) * decay;
        let v1 = (v0 + w * c * dt) * decay;
        let mut delta = r0 - r1;
        self.remaining = r1;
        self.velocity = v1;

        if self.remaining.abs() < STOP_REMAINING_PX && self.velocity.abs() < STOP_VELOCITY_PX_S {
            delta += self.remaining;
            self.cancel();
        }
        delta
    }
}

/// Handles one `ScrollEvent` for a smooth-scrolled vertical zone.
///
/// - `ScrollDelta::Lines` (vertical) feeds the MSD spring and returns `true` so the caller
///   stops propagation before GPUI's built-in discrete jump runs.
/// - `ScrollDelta::Pixels` (touchpad / precision scroll) cancels any running wheel spring and
///   returns `false` so GPUI handles it 1:1 with zero latency.
pub fn handle_wheel_event(smooth: &mut SmoothScroll, event: &ScrollEvent, now: Instant) -> bool {
    match event.delta {
        ScrollDelta::Lines(delta) if delta.y != 0.0 => smooth.push_lines(delta.y, now),
        ScrollDelta::Pixels(delta) if delta.y != px(0.) => {
            smooth.cancel();
            false
        }
        _ => false,
    }
}

/// Transparent overlay painted AFTER a scroll container (`List` or `overflow_y_scroll` `Div`) so
/// its bubble-phase `ScrollEvent` listener runs ahead of GPUI's built-in discrete jump handler.
///
/// Uses `HitboxBehavior::Normal`, so clicks, hovers, cursors, links and text selection pass
/// through untouched, while `.occlude()` layers painted above (modals, menus, palette) block it.
pub fn scroll_wheel_layer(
    on_scroll: impl Fn(&ScrollEvent, &mut Window, &mut App) -> bool + 'static,
) -> impl IntoElement {
    let on_scroll = Rc::new(on_scroll);
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let on_scroll = Rc::clone(&on_scroll);
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && hitbox.should_handle_scroll(window)
                    && on_scroll(event, window, cx)
                {
                    cx.stop_propagation();
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

/// Advances `smooth` and applies the delta to a vertical `ScrollHandle`.
/// Returns `true` if another animation frame is needed.
pub fn apply_to_scroll_handle(
    smooth: &mut SmoothScroll,
    handle: &ScrollHandle,
    now: Instant,
) -> bool {
    if !smooth.is_active() {
        return false;
    }
    let max_y = f32::from(handle.max_offset().y).max(0.0);
    if max_y <= 0.5 {
        smooth.cancel();
        return false;
    }
    let step_down = smooth.step(now);
    if step_down != 0.0 {
        let cur_x = handle.offset().x;
        let cur_top = (-f32::from(handle.offset().y)).clamp(0.0, max_y);
        let next_top = (cur_top + step_down).clamp(0.0, max_y);
        handle.set_offset(point(cur_x, px(-next_top)));
        if (step_down < 0.0 && next_top <= 0.01) || (step_down > 0.0 && next_top >= max_y - 0.01) {
            smooth.cancel();
        }
    }
    smooth.is_active()
}

/// Advances `smooth` and applies the delta to a `ListAlignment::Bottom` `ListState` whose
/// element carries `pb(px(bottom_inset))`.
///
/// Preserves sticky-to-bottom auto-scroll during live streaming: scrolling up immediately
/// detaches `scroll_anchor` from the tail; gliding back to the bottom re-pins `scroll_anchor`
/// to `None` via `ListState::set_offset_from_scrollbar`.
pub fn apply_to_bottom_list(
    smooth: &mut SmoothScroll,
    list: &ListState,
    bottom_inset: f32,
    now: Instant,
) -> bool {
    if !smooth.is_active() {
        return false;
    }
    let count = list.item_count();
    let viewport_h = f32::from(list.viewport_bounds().size.height);
    if count == 0 || viewport_h <= 0.0 {
        smooth.cancel();
        return false;
    }

    let top = list.logical_scroll_top();
    let pinned_bottom = top.item_ix >= count;
    let max_no_pad = f32::from(list.max_offset_for_scrollbar().y).max(0.0);

    // Already pinned at bottom and scrolling further down -> stop immediately.
    if pinned_bottom && smooth.remaining() >= 0.0 && smooth.velocity() >= 0.0 {
        smooth.cancel();
        return false;
    }

    // All items fit inside the viewport (even including `bottom_inset`) -> nothing to scroll.
    if pinned_bottom && max_no_pad <= 0.0 && list.is_scrolled_to_end().is_none() {
        smooth.cancel();
        return false;
    }

    let step_down = smooth.step_within(MAX_FEED_STEP_PX, now);
    if step_down == 0.0 {
        return smooth.is_active();
    }

    if pinned_bottom {
        // When `max_no_pad > 0`, `scroll_max == max_no_pad + bottom_inset` matches
        // `ListState::set_offset_from_scrollbar` exactly, so the first upward frame detaches
        // by `|step_down|` pixels with zero jump.
        let start_y = max_no_pad + bottom_inset;
        let next_y = (start_y + step_down).max(0.0);
        list.set_offset_from_scrollbar(point(px(0.), px(-next_y)));
        if max_no_pad <= 0.0 && list.logical_scroll_top().item_ix >= count && next_y <= 0.01 {
            smooth.cancel();
        }
    } else {
        // Detached: `scroll_px_offset_for_scrollbar().y` is exact `-scroll_top`, automatically
        // incorporating any newly measured rows above the viewport.
        let cur_y = (-f32::from(list.scroll_px_offset_for_scrollbar().y)).max(0.0);
        let next_y = (cur_y + step_down).max(0.0);
        list.set_offset_from_scrollbar(point(px(0.), px(-next_y)));

        let after = list.logical_scroll_top();
        let hit_top = step_down < 0.0 && next_y <= 0.01 && after.item_ix == 0;
        let hit_bottom = step_down > 0.0 && after.item_ix >= count;
        if hit_top || hit_bottom {
            smooth.cancel();
        }
    }

    smooth.is_active()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_keys_queue_two_steps_and_reversal_drops_the_queue() {
        let now = Instant::now();
        let mut s = SmoothScroll::feed();
        for _ in 0..10 {
            s.push_step(-500.0, now);
        }
        assert_eq!(s.remaining(), -1000.0);
        s.push_step(500.0, now);
        assert_eq!(s.remaining(), 500.0);
    }

    #[test]
    fn capped_steps_still_cover_the_whole_distance() {
        let mut now = Instant::now();
        let mut s = SmoothScroll::feed();
        s.push_pixels(5000.0, now);
        let mut moved = 0.0;
        for _ in 0..200 {
            now += std::time::Duration::from_millis(50);
            let step = s.step_within(280.0, now);
            assert!(step <= 280.0);
            moved += step;
        }
        assert!(!s.is_active());
        assert!((moved - 5000.0).abs() < 0.5, "moved {moved}");
    }

    fn run_at_hz(hz: u32, impulse_lines: f32) -> (f32, f32, usize, f32) {
        let now = Instant::now();
        let mut s = SmoothScroll::feed();
        assert!(s.push_lines(impulse_lines, now));
        let dt = 1.0 / hz as f32;
        let expected = -impulse_lines * FEED_PX_PER_LINE;
        let mut traveled = 0.0;
        let mut max_overshoot: f32 = 0.0;
        let mut frames = 0;
        while s.is_active() && frames < 1000 {
            let step = s.step_dt(dt);
            traveled += step;
            let overshoot = if expected > 0.0 {
                (traveled - expected).max(0.0)
            } else {
                (expected - traveled).max(0.0)
            };
            max_overshoot = max_overshoot.max(overshoot);
            frames += 1;
        }
        (traveled, frames as f32 * dt * 1000.0, frames, max_overshoot)
    }

    #[test]
    fn single_detent_settles_smoothly_without_overshoot_across_refresh_rates() {
        let (d60, t60, _, over60) = run_at_hz(60, -3.0);
        let (d120, t120, _, over120) = run_at_hz(120, -3.0);
        let (d180, t180, f180, over180) = run_at_hz(180, -3.0);

        // Exact total distance = 3.0 * 34.0 = 102.0 px regardless of refresh rate.
        assert!((d60 - 102.0).abs() < 1e-3, "60Hz traveled {d60}");
        assert!((d120 - 102.0).abs() < 1e-3, "120Hz traveled {d120}");
        assert!((d180 - 102.0).abs() < 1e-3, "180Hz traveled {d180}");

        // Critically damped: zero overshoot.
        assert!(over60 < 1e-3, "60Hz overshoot {over60}");
        assert!(over120 < 1e-3, "120Hz overshoot {over120}");
        assert!(over180 < 1e-3, "180Hz overshoot {over180}");

        // Settle duration is identical across refresh rates (~220-310ms to <0.25px, 95% ~198ms).
        assert!((t60 - t180).abs() < 20.0, "60Hz={t60}ms vs 180Hz={t180}ms");
        assert!(
            (t120 - t180).abs() < 15.0,
            "120Hz={t120}ms vs 180Hz={t180}ms"
        );
        assert!(
            f180 >= 30,
            "expected >=30 smooth frames at 180Hz, got {f180}"
        );
    }

    #[test]
    fn analytical_semigroup_matches_60hz_and_180hz_at_same_timestamp() {
        let now = Instant::now();
        let mut s60 = SmoothScroll::feed();
        let mut s180 = SmoothScroll::feed();
        s60.push_lines(-3.0, now);
        s180.push_lines(-3.0, now);

        let mut p60 = 0.0;
        let mut p180 = 0.0;
        // Compare at 100ms (6 frames @60Hz vs 18 frames @180Hz).
        for _ in 0..6 {
            p60 += s60.step_dt(1.0 / 60.0);
        }
        for _ in 0..18 {
            p180 += s180.step_dt(1.0 / 180.0);
        }
        assert!(
            (p60 - p180).abs() < 1e-3,
            "position diverged between 60Hz ({p60}) and 180Hz ({p180})"
        );
        // At 165ms (~90% of travel): verify Zen/Firefox ~160-200ms settle profile.
        for _ in 0..12 {
            p180 += s180.step_dt(1.0 / 180.0);
        }
        assert!(
            p180 > 88.0 && p180 < 101.0,
            "expected ~90-95% of 102px by 167ms, got {p180}"
        );
    }

    #[test]
    fn consecutive_ticks_preserve_velocity_and_accumulate_distance() {
        let now = Instant::now();
        let mut s = SmoothScroll::feed();
        s.push_lines(-3.0, now);

        let dt = 1.0 / 180.0;
        let mut traveled = 0.0;
        // Advance 50ms (~9 frames at 180Hz) to build velocity.
        for _ in 0..9 {
            traveled += s.step_dt(dt);
        }
        let v_before = s.velocity();
        assert!(
            v_before > 500.0,
            "expected built-up velocity, got {v_before}"
        );

        // Second notch arrives in the same direction: velocity must NOT drop to zero.
        s.push_lines(-3.0, now);
        assert_eq!(s.velocity(), v_before);

        let mut prev_step = 0.0f32;
        for i in 0..5 {
            let step = s.step_dt(dt);
            assert!(step > 0.0, "step {i} must remain positive");
            if i == 0 {
                assert!(
                    step > 2.5,
                    "no stop between ticks: expected >2.5px step, got {step}"
                );
            }
            prev_step = step;
            traveled += step;
        }
        assert!(prev_step > 0.0);

        while s.is_active() {
            traveled += s.step_dt(dt);
        }
        assert!(
            (traveled - 204.0).abs() < 1e-2,
            "two detents should total 204px, got {traveled}"
        );
    }

    #[test]
    fn direction_reversal_cancels_immediately_without_lag() {
        let now = Instant::now();
        let mut s = SmoothScroll::feed();
        s.push_lines(-3.0, now); // down (+102)
        for _ in 0..8 {
            s.step_dt(1.0 / 180.0);
        }
        assert!(s.velocity() > 0.0 && s.remaining() > 0.0);

        // User flicks wheel UP (+3.0 lines -> -102 px): must reverse on the very first step.
        s.push_lines(3.0, now);
        assert_eq!(s.velocity(), 0.0);
        assert!((s.remaining() - (-102.0)).abs() < 1e-3);

        let first = s.step_dt(1.0 / 180.0);
        assert!(first < 0.0, "expected immediate upward motion, got {first}");

        let mut up_total = first;
        while s.is_active() {
            let step = s.step_dt(1.0 / 180.0);
            assert!(step <= 0.0, "must never move back down during reversal");
            up_total += step;
        }
        assert!(
            (up_total - (-102.0)).abs() < 1e-2,
            "expected -102px after reversal, got {up_total}"
        );
    }

    #[test]
    fn cancel_parks_immediately_and_dt_clamps_long_pauses() {
        let now = Instant::now();
        let mut s = SmoothScroll::panel();
        s.push_lines(-3.0, now);
        assert!(s.is_active());
        // Huge 5-second pause is clamped to MAX_DT_SECS (50ms), never teleporting the full distance.
        let step = s.step_dt(5.0);
        assert!(step > 0.0 && step < 40.0, "clamped 50ms step was {step}");
        assert!(s.is_active());

        s.cancel();
        assert!(!s.is_active());
        assert_eq!(s.step_dt(0.016), 0.0);
    }

    #[test]
    fn retarget_preserves_same_direction_velocity_without_overshoot() {
        let now = Instant::now();
        let mut s = SmoothScroll::feed();
        s.push_pixels(500.0, now);
        for _ in 0..8 {
            s.step_dt(1.0 / 180.0);
        }
        assert!(s.velocity() > 1000.0);

        // Target message enters the viewport 60px away: retarget smoothly without overshooting.
        assert!(s.retarget(60.0, now));
        let mut moved = 0.0;
        let mut max_moved = 0.0f32;
        while s.is_active() {
            moved += s.step_dt(1.0 / 180.0);
            max_moved = max_moved.max(moved);
        }
        assert!(
            (moved - 60.0).abs() < 1e-2,
            "expected exact 60px arrival, got {moved}"
        );
        assert!(
            max_moved <= 60.01,
            "retarget must never overshoot (max={max_moved})"
        );
    }
}

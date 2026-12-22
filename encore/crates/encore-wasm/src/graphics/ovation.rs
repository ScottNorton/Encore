//! Ovation Bloom — the now-playing centerpiece: the cover in the middle, and
//! around it an `aria-hidden` canvas with the gold progress arc and a burst of
//! audio-reactive "applause" rays. The reactive loop is energy-gated and
//! reduced-motion-gated and reads state per frame with zero String allocation
//! (see the perf budget).
//!
//! The rays start outside the cover and nothing lies on top of it. Spotify asks
//! for that, and for covers to be neither cropped nor animated.

use std::cell::Cell;
use std::f64::consts::{PI, TAU};
use wasm_bindgen::JsCast;
use web_sys::CanvasRenderingContext2d;

/// The whole picture, and the cover in it, in CSS pixels.
const SIZE: f64 = 280.0;
const COVER: f64 = 150.0;
/// The middle of the progress arc, and where the rays have to end to stay clear of it.
const ARC: f64 = SIZE / 2.0 - 14.0;
const TIPS: f64 = ARC - 9.0;

const NUM_RAYS_DEVICE: usize = 32;
#[allow(dead_code)] // desktop ray count is consumed by the P4 viewport-tiered loop
const NUM_RAYS_DESKTOP: usize = 56;

thread_local! {
    /// Epoch for the bloom rAF loop — bumped to park/cancel (the led_ring pattern).
    static OVATION_EPOCH: Cell<u32> = const { Cell::new(0) };
    static LEVELS: Cell<(f32, f32, f32, f32)> = const { Cell::new((0.0, 0.0, 0.0, 0.0)) };
    static SPECTRUM: Cell<Option<[f32; 32]>> = const { Cell::new(None) };
    /// Per-band display value eased toward SPECTRUM each frame, so the modest ~8 Hz
    /// device spectrum renders fluidly at the loop's framerate instead of snapping.
    static SMOOTHED_SPEC: Cell<[f32; 32]> = const { Cell::new([0.0; 32]) };
    static LAST_LEVEL_MS: Cell<f64> = const { Cell::new(0.0) };
    static RUNNING: Cell<bool> = const { Cell::new(false) };
    static ENV: Cell<f32> = const { Cell::new(0.0) };
    static LOW_SINCE_MS: Cell<f64> = const { Cell::new(0.0) };
    static LAST_PAINT_MS: Cell<f64> = const { Cell::new(0.0) };
    static LAST_FLASH_MS: Cell<f64> = const { Cell::new(0.0) };
    /// How far the arc goes when it shows something else than the song.
    static RING: Cell<Option<f64>> = const { Cell::new(None) };
}

/// Where a ray at this angle starts: around the square cover with a gap, but early enough at the
/// corners to leave something to see. Pure.
fn ray_start(angle: f64) -> f64 {
    let side = COVER / 2.0 + 8.0;
    let to_edge = side / angle.cos().abs().max(angle.sin().abs());
    to_edge.min(TIPS - 6.0)
}

/// How far around the arc a point is, as a fraction from 12 o'clock, clockwise. `x` and `y` are
/// from the center. `None` for points that aren't near the arc. Pure.
fn along_arc(x: f64, y: f64) -> Option<f64> {
    let near = (ARC - 18.0..=ARC + 14.0).contains(&x.hypot(y));
    near.then(|| (x.atan2(-y) + TAU) % TAU / TAU)
}

/// Attack/release smoothing toward a target, the vu_meter peak-decay idea: fast
/// attack (rising), slow release (falling). `attack`/`release` are 0..1 blend
/// factors. Pure.
pub fn smooth(cur: f32, target: f32, attack: f32, release: f32) -> f32 {
    let k = if target > cur { attack } else { release };
    cur + (target - cur) * k
}

/// Map a 0..1 shaped energy to a ray length, for a ray that has `room` pixels to
/// the arc: a calm-but-visible floor (a fifth) that blooms to all of it at full
/// energy, so the applause fills the space between the cover and the arc. Pure.
pub fn ray_length(room: f64, shaped: f32) -> f64 {
    let s = shaped.clamp(0.0, 1.0) as f64;
    room * (0.2 + 0.8 * s)
}

/// Quantize a 0..1 ray energy to one of 4 precomputed gold tiers. Returns a
/// `&'static str` so the frame loop does NOT allocate (no `format!`). The caller
/// sets `set_global_alpha` for continuous alpha; this picks the base RGB tier.
pub fn ray_tier(energy: f32, is_dark: bool) -> &'static str {
    if is_dark {
        if energy >= 0.85 {
            "rgb(255,206,106)" // glow peak (applause)
        } else if energy >= 0.55 {
            "rgb(240,194,103)" // accent-hover
        } else if energy >= 0.25 {
            "rgb(230,179,77)" // accent
        } else {
            "rgb(201,154,58)" // accent-active (dim)
        }
    } else {
        // Light "matinee": the rays sit on the cream stage, so louder reads as a
        // bolder, darker gold instead of the dark theme's brighter highlight.
        if energy >= 0.85 {
            "rgb(116,86,27)" // accent (AA on light)
        } else if energy >= 0.55 {
            "rgb(146,108,40)"
        } else if energy >= 0.25 {
            "rgb(176,134,58)"
        } else {
            "rgb(199,165,108)" // dim (recedes)
        }
    }
}

/// True when an applause flash may fire: env crossed the peak threshold AND the
/// refractory window (>=500ms since the last flash) has elapsed. Pure so the
/// refractory logic is unit-tested (Correction 9). `now`/`last_flash` are ms.
pub fn flash_armed(env: f32, now: f64, last_flash: f64) -> bool {
    env >= 0.85 && (now - last_flash) >= 500.0
}

/// Build the Ovation into `container`. `on_seek` gets the fraction of the arc that
/// was tapped. Paints one static frame; the reactive loop arms from `note_levels`.
pub fn render(container: &web_sys::Element, on_seek: impl Fn(f64) + 'static) {
    use crate::dom;

    let stack = dom::el("div", "ovation", None);

    // Decorative bloom canvas (arc + rays), below everything else.
    let (canvas, _) = super::create_canvas(SIZE as u32, SIZE as u32);
    canvas.set_id("ovation-canvas");
    let canvas: web_sys::Element = canvas.into();
    dom::set_attr(&canvas, "aria-hidden", "true");
    dom::append(&stack, &canvas);

    // Taps on the arc. Not reachable by keyboard, as the slider below does the same.
    let ring = dom::el("div", "ovation-ring", None);
    ring.set_id("ovation-ring");
    dom::set_attr(&ring, "aria-hidden", "true");
    {
        use wasm_bindgen::prelude::Closure;
        let target = ring.clone();
        let cb = Closure::<dyn FnMut(_)>::new(move |e: web_sys::MouseEvent| {
            let rect = target.get_bounding_client_rect();
            let scale = SIZE / rect.width().max(1.0);
            let x = (f64::from(e.client_x()) - rect.left() - rect.width() / 2.0) * scale;
            let y = (f64::from(e.client_y()) - rect.top() - rect.height() / 2.0) * scale;
            if let Some(part) = along_arc(x, y) {
                on_seek(part);
            }
        });
        ring.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())
            .ok();
        cb.forget();
    }
    dom::append(&stack, &ring);

    // A note in place of the cover while there is none.
    let disc = dom::el("div", "ovation-disc", None);
    dom::set_attr(&disc, "aria-hidden", "true");
    dom::append(&stack, &disc);

    // The cover, whole and on top. It leads to the song on Spotify.
    let link = dom::el("a", "ovation-art", None);
    link.set_id("sp-art-link");
    dom::set_attr(&link, "target", "_blank");
    dom::set_attr(&link, "rel", "noopener noreferrer");
    dom::set_style(&link, "display", "none");
    let img = dom::create_el("img");
    img.set_id("sp-art-img");
    dom::append(&link, &img);
    dom::append(&stack, &link);

    dom::append(container, &stack);
    refresh();
}

/// Let the arc show `part` (0..1) instead of how far the song has got.
pub fn set_ring(part: Option<f64>) {
    if RING.replace(part) != part {
        refresh();
    }
}

/// Paint the arc again, unless the reactive loop does that anyway.
pub fn refresh() {
    if !RUNNING.get() {
        if let Some(ctx) = canvas_ctx() {
            paint_static(&ctx);
        }
    }
}

/// Paint one static frame: faint full track + the progress arc, no rays. Used at
/// mount, under reduced motion, and when parked.
fn paint_static(ctx: &CanvasRenderingContext2d) {
    let is_dark = super::theme::is_dark();
    ctx.clear_rect(0.0, 0.0, SIZE, SIZE);
    let c = SIZE / 2.0;

    // Faint full track.
    let (ar, ag, ab) = super::theme::accent_rgb(is_dark);
    ctx.set_stroke_style_str(&super::rgba_str(ar, ag, ab, 0.14));
    ctx.set_line_width(6.0);
    ctx.set_line_cap("round");
    ctx.begin_path();
    ctx.arc(c, c, ARC, 0.0, TAU).ok();
    ctx.stroke();

    // Progress arc from 12 o'clock.
    let song = || {
        crate::state::with(|s| {
            s.spotify_status
                .as_ref()
                .filter(|st| st.duration_ms > 0)
                .map(|st| st.position_ms as f64 / st.duration_ms as f64)
                .unwrap_or(0.0)
        })
    };
    let frac = RING.get().unwrap_or_else(song).clamp(0.0, 1.0);
    if frac > 0.0 {
        let start = -PI / 2.0;
        ctx.set_stroke_style_str(&super::rgb_str(ar, ag, ab));
        ctx.begin_path();
        ctx.arc(c, c, ARC, start, start + frac * TAU).ok();
        ctx.stroke();
    }
}

/// Feed the latest audio levels (called from the WS dispatcher). Copies the four
/// primitives, then arms the reactive loop if the gate passes — the re-arm guard
/// lives HERE because the AudioLevels handler is page-agnostic.
pub fn note_levels(l_rms: f32, r_rms: f32, l_peak: f32, r_peak: f32) {
    LEVELS.with(|c| c.set((l_rms, r_rms, l_peak, r_peak)));
    LAST_LEVEL_MS.with(|c| c.set(now_ms()));

    let reduce = super::theme::reduce_motion();
    let on_stage = crate::state::with(|s| s.active_page == "home");
    let power_active = crate::state::with(|s| s.audio_power_state == "active");
    let hidden = crate::dom::document().hidden();
    if reduce || !on_stage || !power_active || hidden {
        return;
    }
    // Arm: start the loop, but only if not already running.
    if !RUNNING.with(|c| c.get()) {
        start_loop();
    }
}

/// Copy the spectrum once per arrival (never per frame).
pub fn note_spectrum(bins: &[f32; 32]) {
    SPECTRUM.with(|c| c.set(Some(*bins)));
}

/// Park the loop: stop the rAF and paint one static frame (called by `app.rs`
/// route teardown and by the idle gate).
pub fn park() {
    OVATION_EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
    RUNNING.with(|c| c.set(false));
    refresh();
}

fn now_ms() -> f64 {
    crate::dom::window()
        .performance()
        .map(|p| p.now())
        .unwrap_or(0.0)
}

fn canvas_ctx() -> Option<CanvasRenderingContext2d> {
    let canvas = crate::dom::get_el("ovation-canvas")?;
    let canvas = canvas.dyn_ref::<web_sys::HtmlCanvasElement>()?;
    // From the canvas itself: the screen's own density changes when someone zooms the page.
    let scale = f64::from(canvas.width()) / SIZE;
    let ctx = canvas.get_context("2d").ok()??;
    let ctx: CanvasRenderingContext2d = ctx.unchecked_into();
    ctx.set_transform(scale, 0.0, 0.0, scale, 0.0, 0.0).ok();
    Some(ctx)
}

fn start_loop() {
    let epoch = OVATION_EPOCH.with(|e| {
        let next = e.get().wrapping_add(1);
        e.set(next);
        next
    });
    RUNNING.with(|c| c.set(true));
    LOW_SINCE_MS.with(|c| c.set(now_ms()));
    frame(epoch);
}

fn frame(epoch: u32) {
    use wasm_bindgen::prelude::Closure;
    if OVATION_EPOCH.with(|e| e.get()) != epoch {
        RUNNING.with(|c| c.set(false));
        return;
    }

    let now = now_ms();
    // FPS cap (20fps device): bail the paint but keep the schedule via setTimeout.
    let interval = 50.0; // 20fps; desktop tuning is a P4 device check
    let do_paint = now - LAST_PAINT_MS.with(|c| c.get()) >= interval;

    // Idle gate: park if power not active, no levels >1.5s, or env<0.02 >800ms.
    let power_active = crate::state::with(|s| s.audio_power_state == "active");
    let on_stage = crate::state::with(|s| s.active_page == "home");
    let stale = now - LAST_LEVEL_MS.with(|c| c.get()) > 1500.0;
    let hidden = crate::dom::document().hidden();
    if !power_active || !on_stage || stale || hidden {
        park();
        return;
    }

    let (_l_rms, _r_rms, l_peak, r_peak) = LEVELS.with(|c| c.get());
    let target = l_peak.max(r_peak).clamp(0.0, 1.0);
    let env = smooth(ENV.with(|c| c.get()), target, 0.5, 0.12);
    ENV.with(|c| c.set(env));

    // Ease the per-band spectrum toward the latest target each frame (snappy up,
    // gentle down) so the ~8 Hz device feed reads as a fluid bloom, not a stutter.
    if let Some(target) = SPECTRUM.with(|c| c.get()) {
        SMOOTHED_SPEC.with(|c| {
            let mut s = c.get();
            for (cur, &t) in s.iter_mut().zip(target.iter()) {
                *cur = smooth(*cur, t, 0.6, 0.25);
            }
            c.set(s);
        });
    }

    if env < 0.02 {
        let low_since = LOW_SINCE_MS.with(|c| c.get());
        if now - low_since > 800.0 {
            park();
            return;
        }
    } else {
        LOW_SINCE_MS.with(|c| c.set(now));
    }

    if do_paint {
        LAST_PAINT_MS.with(|c| c.set(now));
        if let Some(ctx) = canvas_ctx() {
            paint_rays(&ctx, env, now);
        }
    }

    // Schedule next frame via setTimeout so the CPU is not woken at 60Hz to no-op.
    let cb = Closure::once(move || frame(epoch));
    crate::dom::window()
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            interval as i32,
        )
        .ok();
    cb.forget();
}

/// Paint the ray ring + progress arc for a smoothed envelope. Tier-batched,
/// zero String allocation: precompute sin/cos, set fill once per tier, one
/// stroke. `shadow_blur` is reserved for the transient applause flash with a
/// 500ms refractory (Correction 9).
fn paint_rays(ctx: &CanvasRenderingContext2d, env: f32, now: f64) {
    paint_static(ctx); // track + progress arc underneath
    let c = SIZE / 2.0;
    let n = NUM_RAYS_DEVICE;

    // Single tier for a scalar envelope (spectrum mapping mirrors 32 bins onto
    // rays); one stroke for the whole ring keeps it zero-alloc and batched.
    // Eased per-band values when a spectrum is present (smoothed in `frame`); falls
    // back to scalar-envelope wobble when no spectrum has arrived.
    let spectrum = SPECTRUM
        .with(|c| c.get())
        .map(|_| SMOOTHED_SPEC.with(|c| c.get()));
    let tier = ray_tier(env, super::theme::is_dark());
    ctx.set_stroke_style_str(tier);
    // Stronger, more readable ring: a higher alpha floor so even a moderate
    // level reads boldly, and a thicker stroke so the rays carry weight.
    ctx.set_global_alpha((0.5 + 0.5 * env as f64).clamp(0.0, 1.0));
    ctx.set_line_width(3.0);

    // Transient applause flash: shadow_blur on the whole ring stroke, but only on
    // a peak crossing and only once per 500ms refractory so it can't re-arm every
    // frame.
    let last_flash = LAST_FLASH_MS.with(|c| c.get());
    let flash = flash_armed(env, now, last_flash);
    if flash {
        LAST_FLASH_MS.with(|c| c.set(now));
        ctx.set_shadow_color(tier);
        ctx.set_shadow_blur(8.0);
    }

    ctx.begin_path();
    for i in 0..n {
        let ang = (i as f64 / n as f64) * TAU - PI / 2.0;
        // Scalar mode: one envelope + a small per-ray wobble so a flat signal
        // still shimmers. Spectrum mode (if present): mirror 32 bins onto rays.
        let shaped = match spectrum {
            Some(bins) => {
                let half = n / 2;
                let bi = if i < half { i } else { n - 1 - i } * 32 / half.max(1);
                bins[bi.min(31)]
            }
            None => env * (0.85 + 0.15 * ((i as f32) * 1.7).sin().abs()),
        };
        let base = ray_start(ang);
        let tip = base + ray_length(TIPS - base, shaped);
        let (x0, y0) = (c + base * ang.cos(), c + base * ang.sin());
        let (x1, y1) = (c + tip * ang.cos(), c + tip * ang.sin());
        ctx.move_to(x0, y0);
        ctx.line_to(x1, y1);
    }
    ctx.stroke();

    if flash {
        ctx.set_shadow_blur(0.0);
    }
    ctx.set_global_alpha(1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_attacks_faster_than_releases() {
        // Rising uses attack; from 0 toward 1 with attack 0.5 -> 0.5.
        assert!((smooth(0.0, 1.0, 0.5, 0.1) - 0.5).abs() < 1e-6);
        // Falling uses release; from 1 toward 0 with release 0.1 -> 0.9.
        assert!((smooth(1.0, 0.0, 0.5, 0.1) - 0.9).abs() < 1e-6);
    }

    #[test]
    fn smooth_converges_to_target() {
        let mut v = 0.0f32;
        for _ in 0..200 {
            v = smooth(v, 1.0, 0.5, 0.12);
        }
        assert!((v - 1.0).abs() < 1e-3, "got {}", v);
    }

    #[test]
    fn smooth_equal_when_already_there() {
        assert_eq!(smooth(0.42, 0.42, 0.5, 0.1), 0.42);
    }

    #[test]
    fn ray_length_floor_and_ceiling() {
        // shaped 0 -> a fifth of the room; shaped 1 -> all of it.
        assert!((ray_length(100.0, 0.0) - 20.0).abs() < 1e-9);
        assert!((ray_length(100.0, 1.0) - 100.0).abs() < 1e-9);
    }

    #[test]
    fn no_ray_touches_the_cover_or_the_arc() {
        for i in 0..3600 {
            let angle = i as f64 / 3600.0 * TAU;
            let start = ray_start(angle);
            // The furthest the cover reaches in this direction, sharp corners included.
            let cover = COVER / 2.0 / angle.cos().abs().max(angle.sin().abs());
            assert!(start - cover >= 4.0, "{:.0} degrees", angle.to_degrees());
            assert!(start < TIPS && TIPS < ARC - 3.0);
        }
    }

    #[test]
    fn the_arc_starts_at_twelve_and_goes_clockwise() {
        let at = |x, y, part: f64| {
            let found = along_arc(x, y).unwrap();
            assert!((found - part).abs() < 1e-9, "{found} instead of {part}");
        };
        at(0.0, -ARC, 0.0);
        at(ARC, 0.0, 0.25);
        at(0.0, ARC, 0.5);
        at(-ARC, 0.0, 0.75);
        assert_eq!(along_arc(0.0, 0.0), None, "the cover isn't part of it");
        assert_eq!(along_arc(COVER / 2.0, COVER / 2.0), None);
    }

    #[test]
    fn ray_length_clamps_out_of_range() {
        assert_eq!(ray_length(100.0, -1.0), ray_length(100.0, 0.0));
        assert_eq!(ray_length(100.0, 2.0), ray_length(100.0, 1.0));
    }

    #[test]
    fn ray_tier_is_static_and_monotone_in_brightness() {
        // Dark: four distinct tiers, brightest at the top.
        assert_eq!(ray_tier(0.9, true), "rgb(255,206,106)");
        assert_eq!(ray_tier(0.6, true), "rgb(240,194,103)");
        assert_eq!(ray_tier(0.3, true), "rgb(230,179,77)");
        assert_eq!(ray_tier(0.0, true), "rgb(201,154,58)");
        // Boundary checks.
        assert_eq!(ray_tier(0.85, true), "rgb(255,206,106)");
        assert_eq!(ray_tier(0.55, true), "rgb(240,194,103)");
        assert_eq!(ray_tier(0.25, true), "rgb(230,179,77)");
        // Light theme returns a distinct, darker palette (never the dark tiers).
        assert_ne!(ray_tier(0.9, false), ray_tier(0.9, true));
        assert_eq!(ray_tier(0.9, false), "rgb(116,86,27)");
    }

    #[test]
    fn flash_refractory_blocks_rapid_reflash() {
        // First loud frame at t=1000 arms (no prior flash).
        assert!(flash_armed(0.9, 1000.0, 0.0));
        // 100ms later, still loud, but inside the refractory -> blocked.
        assert!(!flash_armed(0.95, 1100.0, 1000.0));
        // 500ms later -> re-armed.
        assert!(flash_armed(0.95, 1500.0, 1000.0));
        // Below the peak threshold never arms regardless of time.
        assert!(!flash_armed(0.84, 5000.0, 0.0));
    }
}

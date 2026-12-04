//! Regions of the window drawn by their own cached views, so a frame that another region asked for reuses their last layout and paint.
//!
//! GPUI draws a frame from the root view down, and the root (`Backplane`) builds the whole window. A hover that changes a style, the
//! composer's caret blinking, a scroll, a cat's animation: each asks for a frame, and before this every such frame rebuilt and laid out
//! the sidebar and the thread's visible messages too (25 ms of CPU a frame on the person's real data, 2 such frames a second at idle).
//! A part is a view whose render is one of `Backplane`'s methods. GPUI reuses a cached view's previous frame unless that view was notified
//! (or the window refreshed), and a press, hover or animation inside a part notifies only that part (and re-renders the root's shell).
//! Every notify of `Backplane` (any change of what is shown) re-renders every part, exactly as before, so nothing can show stale state.
//! Check runs (`BACKPLANE_GPUI_RECTS`) draw parts uncached: their probes and control rectangles are recorded at paint, which a reused frame skips.
use crate::{script::CtlEntry, Backplane};
use gpui::{prelude::*, *};
use std::time::Duration;

pub type Draw = fn(&mut Backplane, &mut Window, &mut Context<Backplane>) -> AnyElement;

pub const MASK_SIDEBAR: u8 = 1 << 0;
pub const MASK_VIEWER: u8 = 1 << 1;
pub const MASK_SWARM: u8 = 1 << 2;

/// Returns a bitmask of cached parts whose backing hub data did not change between `old_data` (with `old_thread` taken) and `new_data`.
/// Conservative: if any non-thread top-level field or the active thread id changed, returns 0 so every part refreshes.
pub fn picture_skip_mask(old_data: &serde_json::Value, old_thread: &serde_json::Value, new_data: &serde_json::Value) -> u8 {
    let (Some(a), Some(b)) = (old_data.as_object(), new_data.as_object()) else { return 0 };
    let old_id = old_thread["id"].as_str().unwrap_or("");
    let new_id = new_data["thread"]["id"].as_str().unwrap_or("");
    if old_id.is_empty() || old_id != new_id { return 0 }
    if a.len() != b.len() { return 0 }
    for (k, v) in a {
        if k == "thread" { continue }
        if b.get(k) != Some(v) { return 0 }
    }
    let mut mask = MASK_SIDEBAR;
    let new_thread = &new_data["thread"];
    if old_thread["viewer"] == new_thread["viewer"] && old_thread["diff"] == new_thread["diff"] {
        mask |= MASK_VIEWER;
    }
    if old_thread["swarm"] == new_thread["swarm"] {
        mask |= MASK_SWARM;
    }
    mask
}

pub struct Part { root: WeakEntity<Backplane>, draw: Draw, mask_bit: u8, last_skip_epoch: u64 }
impl Render for Part {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let draw = self.draw;
        self.root.update(cx, |b, cx| draw(b, window, cx)).unwrap_or_else(|_| Empty.into_any_element())
    }
}

/// The window's parts, made on first use, and the controls each drew (the e2e inventory; the root's own are `Backplane::controls`).
#[derive(Default)]
pub struct Parts { views: Vec<(Draw, Entity<Part>)>, pub side_ctl: Vec<CtlEntry>, pub rows_ctl: Vec<CtlEntry>, ticking: Vec<usize>, pic_skip_mask: u8, pic_skip_epoch: u64 }
impl Parts {
    pub fn set_picture_skip(&mut self, epoch: u64, mask: u8) {
        self.pic_skip_epoch = if mask != 0 { epoch } else { 0 };
        self.pic_skip_mask = mask;
    }
    pub fn clear_picture_skip(&mut self) {
        self.pic_skip_mask = 0;
        self.pic_skip_epoch = 0;
    }
    /// Notify only `draw`'s cached part so region-local updates skip rebuilding the rest of the window. Returns false if `draw` has not been rendered yet.
    pub fn notify(&self, draw: Draw, cx: &mut Context<Backplane>) -> bool {
        if let Some((_, view)) = self.views.iter().find(|(d, _)| *d as usize == draw as usize) {
            view.update(cx, |_, cx| cx.notify());
            true
        } else {
            false
        }
    }

    /// The part drawing `draw`, as an element whose root is laid out with `style` (the part's own root element fills it).
    pub fn el(&mut self, draw: Draw, style: StyleRefinement, cx: &mut Context<Backplane>) -> AnyElement {
        self.el_masked(draw, 0, style, cx)
    }

    /// Like [`Self::el`], tagged with a `MASK_*` bit so unchanged parts can reuse their cached frame during streaming `Event::Picture` updates.
    pub fn el_masked(&mut self, draw: Draw, mask_bit: u8, style: StyleRefinement, cx: &mut Context<Backplane>) -> AnyElement {
        let view = match self.views.iter().find(|(d, _)| *d as usize == draw as usize) {
            Some((_, v)) => v.clone(),
            None => {
                let root = cx.entity();
                let v = cx.new(|cx: &mut Context<Part>| {
                    cx.observe(&root, |this: &mut Part, root, cx| {
                        let b = root.read(cx);
                        let skip = this.mask_bit != 0
                            && b.screens.parts.pic_skip_epoch != 0
                            && b.screens.parts.pic_skip_epoch == b.ui_epoch
                            && (b.screens.parts.pic_skip_mask & this.mask_bit) != 0
                            && this.last_skip_epoch != b.ui_epoch;
                        if skip {
                            this.last_skip_epoch = b.ui_epoch;
                        } else {
                            cx.notify();
                        }
                    }).detach();
                    Part { root: root.downgrade(), draw, mask_bit, last_skip_epoch: 0 }
                });
                self.views.push((draw, v.clone())); v
            }
        };
        let any = AnyView::from(view);
        if crate::art::rects_on() { let mut d = div(); d.style().refine(&style); d.child(any).into_any_element() } else { any.cached(style).into_any_element() }
    }
}

impl Parts {
    /// Draw `draw`'s part again in `after` (a low-rate animation: that part and the root's shell, not the window 60 times a second). One wait at a time.
    pub fn tick(&mut self, draw: Draw, after: Duration, cx: &mut Context<Backplane>) {
        let key = draw as usize;
        let Some(view) = self.views.iter().find(|(d, _)| *d as usize == key).map(|(_, v)| v.clone()) else { return };
        if self.ticking.contains(&key) { return }
        self.ticking.push(key);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            let _ = this.update(cx, |b, cx| { b.screens.parts.ticking.retain(|k| *k != key); view.update(cx, |_, cx| cx.notify()); });
        }).detach();
    }
}

/// The "Working..." row's rate: 12 steps a second.
pub const PULSE: Duration = Duration::from_millis(83);
/// The working square's breath (0..1, 1.1 s there and back, eased) and the dots' count (1..3, 1.8 s round) at `t`.
pub fn pulse(t: Duration) -> (f32, usize) {
    let ms = t.as_millis() as u64;
    let d = bounce(ease_in_out)((ms % 1100) as f32 / 1100.0);
    (d, 1 + (((ms % 1800) as f32 / 1800.0 * 3.0) as usize).min(2))
}

impl Backplane {
    /// Every control drawn (the e2e inventory, G4): the sidebar's, the root's, then the rows'.
    pub fn all_controls(&self) -> impl Iterator<Item = &CtlEntry> { self.screens.parts.side_ctl.iter().chain(&self.controls).chain(&self.screens.parts.rows_ctl) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    #[test] fn the_pulse_breathes_and_the_dots_count_up() {
        let at = |ms| pulse(Duration::from_millis(ms));
        assert_eq!(at(0), (0.0, 1)); assert!((at(550).0 - 1.0).abs() < 1e-3, "full at half the breath"); assert_eq!(at(1100).0, 0.0);
        assert_eq!((at(600).1, at(1200).1, at(1799).1, at(1800).1), (2, 3, 3, 1));
    }
    #[test] fn picture_skip_mask_only_skips_unchanged_sections() {
        use serde_json::json;
        let old_thread = json!({"id":"t1","entries":["a"],"viewer":{"open":"board"},"diff":null,"swarm":null});
        let old_data = json!({"projects":[{"id":"p1"}],"theme":"dark","thread":null});
        let new_stream = json!({"projects":[{"id":"p1"}],"theme":"dark","thread":{"id":"t1","entries":["a","b"],"viewer":{"open":"board"},"diff":null,"swarm":null}});
        assert_eq!(picture_skip_mask(&old_data, &old_thread, &new_stream), MASK_SIDEBAR | MASK_VIEWER | MASK_SWARM);

        let new_viewer = json!({"projects":[{"id":"p1"}],"theme":"dark","thread":{"id":"t1","entries":["a"],"viewer":{"open":"3d"},"diff":null,"swarm":null}});
        assert_eq!(picture_skip_mask(&old_data, &old_thread, &new_viewer), MASK_SIDEBAR | MASK_SWARM);

        let new_side = json!({"projects":[{"id":"p1"},{"id":"p2"}],"theme":"dark","thread":{"id":"t1","entries":["a"],"viewer":{"open":"board"},"diff":null,"swarm":null}});
        assert_eq!(picture_skip_mask(&old_data, &old_thread, &new_side), 0);

        let new_thread = json!({"projects":[{"id":"p1"}],"theme":"dark","thread":{"id":"t2","entries":[],"viewer":{"open":"board"},"diff":null,"swarm":null}});
        assert_eq!(picture_skip_mask(&old_data, &old_thread, &new_thread), 0);
    }
}

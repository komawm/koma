//! Workspace layout modes (`Dwindle`, `Scrolling`, `Deck`) and the Z-ordered `FloatingStack`
//! (`Hyprland` `CSpace` dual-layer `ITiledAlgorithm` + `IFloatingAlgorithm` architecture).

use std::collections::VecDeque;

use koma_proto::WindowId;
use serde::{Deserialize, Serialize};

use crate::{
    dwindle::ResizeCorner,
    geometry::{LogicalPoint, LogicalRect, LogicalViewport},
};

pub use crate::scrolling::{
    CenterFocusedColumn, EdgeAutoScrollConfig, EdgeScrollStep, GESTURE_DECELERATION_TOUCHPAD,
    PresetColumnWidth, SWIPE_HISTORY_WINDOW_MS, ScrollingColumn, ScrollingConfig,
    ScrollingDropTarget, ScrollingDropZone, ScrollingStrip, ScrollingTile, SwipeTracker,
    TileHeight, VIEW_GESTURE_WORKING_AREA_MOVEMENT,
};

/// Per-workspace primary tiled layout engine (`koma.workspace({ layout = "dwindle" | "scrolling" | "deck" })`).
///
/// - **`Dwindle` (Default for `Headed` human workspaces)**: Hyprland-style Fibonacci dwindling binary
///   tree (`general:layout = "dwindle"`, accepting `"bsp"` as a backwards-compatible alias).
/// - **`Scrolling` (Optional per-workspace)**: Niri / Hyprland 0.54+ infinite horizontal column strip.
/// - **`Deck` (Default for `Headless` Agent workspaces)**: 100% full-viewport active window + `Stash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    #[serde(alias = "bsp")]
    Dwindle,
    Scrolling,
    Deck,
}

impl LayoutMode {
    /// Whether a frame-edge drag can resize a window in this layout (`komawm/koma#42`).
    ///
    /// Floating windows are always resizable — they own their rectangle. Tiled windows resize the
    /// split ratio or the strip column, which `Dwindle` and `Scrolling` both model. `Deck` lays the
    /// active window out full-viewport, so there is no tile geometry to drag; a deck window has to be
    /// floated first. This is the single policy table the grab entry point consults, so no layout
    /// silently swallows a resize again.
    #[must_use]
    pub const fn supports_frame_edge_resize(self, is_floating: bool) -> bool {
        match self {
            Self::Dwindle | Self::Scrolling => true,
            Self::Deck => is_floating,
        }
    }
}

/// Z-ordered floating window entry managed by `FloatingStack` (`Hyprland` `CDefaultFloatingAlgorithm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatingEntry {
    pub win_id: WindowId,
    pub rect: LogicalRect,
}

/// Per-workspace floating layer rendered above tiled windows (`CSpace` dual-layer model).
#[derive(Debug, Clone, Default)]
pub struct FloatingStack {
    /// Ordered bottom-to-top (`entries.last()` is topmost / most recently raised).
    entries: Vec<FloatingEntry>,
}

impl FloatingStack {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn contains(&self, win_id: WindowId) -> bool {
        self.entries.iter().any(|e| e.win_id == win_id)
    }

    #[must_use]
    pub fn topmost(&self) -> Option<WindowId> {
        self.entries.last().map(|e| e.win_id)
    }

    #[must_use]
    pub fn rect_of(&self, win_id: WindowId) -> Option<LogicalRect> {
        self.entries
            .iter()
            .find(|e| e.win_id == win_id)
            .map(|e| e.rect)
    }

    /// Computes a centered cascade rectangle inside `viewport` when floating a window without an
    /// explicit rule position. Oversized `preferred_size` hints are scaled proportionally so
    /// media/screenshot viewers (e.g. `satty`) preserve their natural aspect ratio.
    #[must_use]
    pub fn default_centered_rect(
        &self,
        viewport: LogicalViewport,
        preferred_size: Option<(u32, u32)>,
    ) -> LogicalRect {
        let wa = viewport.work_area_rect();
        let max_w = wa.w.saturating_sub(32).max(120);
        let max_h = wa.h.saturating_sub(32).max(90);
        let (w, h) = match preferred_size {
            Some((pw, ph)) if pw > 0 && ph > 0 => {
                let scale = (f64::from(max_w) / f64::from(pw))
                    .min(f64::from(max_h) / f64::from(ph))
                    .min(1.0);
                let (min_w, min_h) = if scale < 1.0 {
                    (1, 1)
                } else {
                    (120_u32.min(max_w), 90_u32.min(max_h))
                };
                let scaled_w = ((f64::from(pw) * scale).round() as u32).clamp(min_w, max_w);
                let scaled_h = ((f64::from(ph) * scale).round() as u32).clamp(min_h, max_h);
                (scaled_w, scaled_h)
            }
            _ => {
                let pw = (wa.w * 3 / 5).max(320);
                let ph = (wa.h * 3 / 5).max(240);
                (pw.clamp(120, max_w), ph.clamp(90, max_h))
            }
        };
        let cascade = ((self.entries.len() % 5) as i32) * 24;
        let base_x = wa.x + ((wa.w.saturating_sub(w)) / 2) as i32;
        let base_y = wa.y + ((wa.h.saturating_sub(h)) / 2) as i32;
        let min_x = wa.x + 8;
        let min_y = wa.y + 8;
        let max_x = wa.x + (wa.w.saturating_sub(w + 8)) as i32;
        let max_y = wa.y + (wa.h.saturating_sub(h + 8)) as i32;
        LogicalRect::new(
            (base_x + cascade).clamp(min_x, max_x.max(min_x)),
            (base_y + cascade).clamp(min_y, max_y.max(min_y)),
            w,
            h,
        )
    }

    /// Computes an exact centered rectangle inside `viewport` without cascade offset, clamping
    /// `(w, h)` only to the full work area `(wa.w, wa.h)`, for rules with explicit dimensions.
    #[must_use]
    pub fn centered_exact_rect(viewport: LogicalViewport, size: (u32, u32)) -> LogicalRect {
        let wa = viewport.work_area_rect();
        let w = size.0.clamp(1, wa.w.max(1));
        let h = size.1.clamp(1, wa.h.max(1));
        let x = wa.x + ((wa.w.saturating_sub(w)) / 2) as i32;
        let y = wa.y + ((wa.h.saturating_sub(h)) / 2) as i32;
        LogicalRect::new(x, y, w, h)
    }

    /// Expands an existing floating window's outer frame so it is at least `(min_w, min_h)`
    /// (clamped to the work area) while keeping the window inside the work area.
    pub fn ensure_min_size(
        &mut self,
        win_id: WindowId,
        min_w: u32,
        min_h: u32,
        viewport: LogicalViewport,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.win_id == win_id) else {
            return false;
        };
        let wa = viewport.work_area_rect();
        let target_w = if min_w > 0 {
            entry.rect.w.max(min_w.min(wa.w.max(1)))
        } else {
            entry.rect.w
        };
        let target_h = if min_h > 0 {
            entry.rect.h.max(min_h.min(wa.h.max(1)))
        } else {
            entry.rect.h
        };
        if target_w == entry.rect.w && target_h == entry.rect.h {
            return false;
        }
        let max_x = wa.x.saturating_add(wa.w.saturating_sub(target_w) as i32);
        let max_y = wa.y.saturating_add(wa.h.saturating_sub(target_h) as i32);
        let next_x = entry.rect.x.clamp(wa.x, max_x.max(wa.x));
        let next_y = entry.rect.y.clamp(wa.y, max_y.max(wa.y));
        entry.rect = LogicalRect::new(next_x, next_y, target_w, target_h);
        true
    }

    /// Computes the detached floating drag card rectangle when untiling a `Dwindle`/`Scrolling`
    /// window during `Mod + MouseLeft` drag, preserving proportional grab hotspot (`MAPDRAGHOTSPOT`
    /// in `Hyprland/src/layout/supplementary/DragController.cpp` lines 97-111).
    #[must_use]
    pub fn detached_tile_drag_rect(
        old_tile_rect: LogicalRect,
        cursor: LogicalPoint,
        min_size: (u32, u32),
        scale_ratio: f64,
    ) -> (LogicalRect, LogicalPoint) {
        let ratio = scale_ratio.clamp(0.5, 1.0);
        let new_w = ((f64::from(old_tile_rect.w) * ratio).round() as u32).max(min_size.0.max(160));
        let new_h = ((f64::from(old_tile_rect.h) * ratio).round() as u32).max(min_size.1.max(120));
        let rel_x = ((cursor.x - f64::from(old_tile_rect.x)) / f64::from(old_tile_rect.w.max(1)))
            .clamp(0.0, 1.0);
        let rel_y = ((cursor.y - f64::from(old_tile_rect.y)) / f64::from(old_tile_rect.h.max(1)))
            .clamp(0.0, 1.0);
        let hotspot = LogicalPoint {
            x: rel_x * f64::from(new_w),
            y: rel_y * f64::from(new_h),
        };
        let rect = LogicalRect::new(
            (cursor.x - hotspot.x).round() as i32,
            (cursor.y - hotspot.y).round() as i32,
            new_w,
            new_h,
        );
        (rect, hotspot)
    }

    /// Computes drift-free anchored corner/edge resize geometry for a floating window from its
    /// grab-start `initial` box and cumulative `(total_dx, total_dy)` pointer delta.
    #[must_use]
    pub fn compute_corner_resize_rect(
        initial: LogicalRect,
        corner: ResizeCorner,
        total_dx: f64,
        total_dy: f64,
        min_size: (u32, u32),
        max_size: (u32, u32),
        viewport: LogicalViewport,
    ) -> LogicalRect {
        let wa = viewport.work_area_rect();
        let min_w = min_size.0.max(96) as i32;
        let min_h = min_size.1.max(72) as i32;
        let max_w = if max_size.0 > 0 {
            (max_size.0 as i32).max(min_w)
        } else {
            (wa.w.max(96) as i32).max(min_w)
        };
        let max_h = if max_size.1 > 0 {
            (max_size.1 as i32).max(min_h)
        } else {
            (wa.h.max(72) as i32).max(min_h)
        };

        let right_edge = initial.x + initial.w as i32;
        let bottom_edge = initial.y + initial.h as i32;
        let dx_i = total_dx.round() as i32;
        let dy_i = total_dy.round() as i32;

        let (new_x, new_w) = if corner.has_left() {
            let w = (initial.w as i32 - dx_i).clamp(min_w, max_w);
            (right_edge - w, w)
        } else if corner.has_right() {
            let w = (initial.w as i32 + dx_i).clamp(min_w, max_w);
            (initial.x, w)
        } else {
            (initial.x, initial.w as i32)
        };

        let (new_y, new_h) = if corner.has_top() {
            let h = (initial.h as i32 - dy_i).clamp(min_h, max_h);
            (bottom_edge - h, h)
        } else if corner.has_bottom() {
            let h = (initial.h as i32 + dy_i).clamp(min_h, max_h);
            (initial.y, h)
        } else {
            (initial.y, initial.h as i32)
        };

        LogicalRect::new(new_x, new_y, new_w as u32, new_h as u32)
    }

    pub fn push_top(&mut self, win_id: WindowId, rect: LogicalRect) {
        self.remove(win_id);
        self.entries.push(FloatingEntry { win_id, rect });
    }

    pub fn raise_to_top(&mut self, win_id: WindowId) -> bool {
        let Some(pos) = self.entries.iter().position(|e| e.win_id == win_id) else {
            return false;
        };
        if pos + 1 < self.entries.len() {
            let entry = self.entries.remove(pos);
            self.entries.push(entry);
        }
        true
    }

    pub fn set_rect(&mut self, win_id: WindowId, rect: LogicalRect) -> bool {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.win_id == win_id) {
            entry.rect = rect;
            return true;
        }
        false
    }

    pub fn move_to_clamped(
        &mut self,
        win_id: WindowId,
        x: i32,
        y: i32,
        viewport: LogicalViewport,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.win_id == win_id) else {
            return false;
        };
        let wa = viewport.work_area_rect();
        let max_x = (wa.x + wa.w as i32 - 48).max(wa.x);
        let max_y = (wa.y + wa.h as i32 - 48).max(wa.y);
        let min_x = wa.x - (entry.rect.w as i32 - 48);
        let min_y = wa.y - (entry.rect.h as i32 - 48).min(0);
        entry.rect.x = x.clamp(min_x, max_x);
        entry.rect.y = y.clamp(min_y, max_y);
        true
    }

    pub fn move_by(
        &mut self,
        win_id: WindowId,
        dx: i32,
        dy: i32,
        viewport: LogicalViewport,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.win_id == win_id) else {
            return false;
        };
        let wa = viewport.work_area_rect();
        let max_x = (wa.x + wa.w as i32 - 48).max(wa.x);
        let max_y = (wa.y + wa.h as i32 - 48).max(wa.y);
        let min_x = wa.x - (entry.rect.w as i32 - 48);
        entry.rect.x = (entry.rect.x + dx).clamp(min_x, max_x);
        entry.rect.y = (entry.rect.y + dy).clamp(wa.y, max_y);
        true
    }

    pub fn resize_by(
        &mut self,
        win_id: WindowId,
        dw: i32,
        dh: i32,
        viewport: LogicalViewport,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.win_id == win_id) else {
            return false;
        };
        let wa = viewport.work_area_rect();
        entry.rect.w = (entry.rect.w as i32 + dw).clamp(96, wa.w.max(96) as i32) as u32;
        entry.rect.h = (entry.rect.h as i32 + dh).clamp(72, wa.h.max(72) as i32) as u32;
        true
    }

    pub fn clamp_to_viewport(&mut self, viewport: LogicalViewport) {
        let wa = viewport.work_area_rect();
        for entry in &mut self.entries {
            entry.rect.w = entry.rect.w.min(wa.w.max(96));
            entry.rect.h = entry.rect.h.min(wa.h.max(72));
            let max_x = wa.x + wa.w.saturating_sub(entry.rect.w) as i32;
            let max_y = wa.y + wa.h.saturating_sub(entry.rect.h) as i32;
            entry.rect.x = entry.rect.x.clamp(wa.x, max_x.max(wa.x));
            entry.rect.y = entry.rect.y.clamp(wa.y, max_y.max(wa.y));
        }
    }

    pub fn remove(&mut self, win_id: WindowId) -> Option<FloatingEntry> {
        let pos = self.entries.iter().position(|e| e.win_id == win_id)?;
        Some(self.entries.remove(pos))
    }

    pub fn iter_bottom_to_top(&self) -> impl DoubleEndedIterator<Item = &FloatingEntry> {
        self.entries.iter()
    }
}

/// Single-window active `Deck` + background `Stash` container (`ARCHITECTURE.md` §3.2).
#[derive(Debug, Clone, Default)]
pub struct DeckStashStack {
    active_deck: Option<WindowId>,
    stash: VecDeque<WindowId>,
}

impl DeckStashStack {
    #[must_use]
    pub const fn active(&self) -> Option<WindowId> {
        self.active_deck
    }

    #[must_use]
    pub fn stash_windows(&self) -> &VecDeque<WindowId> {
        self.stash_slice()
    }

    const fn stash_slice(&self) -> &VecDeque<WindowId> {
        &self.stash
    }

    pub fn push_deck_top(&mut self, win_id: WindowId) {
        self.remove(win_id);
        if let Some(prev) = self.active_deck.replace(win_id) {
            self.stash.push_front(prev);
        }
    }

    pub fn push_stash_background(&mut self, win_id: WindowId) {
        self.remove(win_id);
        if self.active_deck.is_none() {
            self.active_deck = Some(win_id);
        } else {
            self.stash.push_back(win_id);
        }
    }

    pub fn activate(&mut self, win_id: WindowId) -> bool {
        if self.active_deck == Some(win_id) {
            return true;
        }
        if let Some(pos) = self.stash.iter().position(|&w| w == win_id) {
            self.stash.remove(pos);
            if let Some(prev) = self.active_deck.replace(win_id) {
                self.stash.push_front(prev);
            }
            return true;
        }
        false
    }

    pub fn cycle_next(&mut self) -> Option<WindowId> {
        let next = self.stash.pop_front()?;
        if let Some(prev) = self.active_deck.replace(next) {
            self.stash.push_back(prev);
        }
        self.active_deck
    }

    pub fn cycle_prev(&mut self) -> Option<WindowId> {
        let prev_back = self.stash.pop_back()?;
        if let Some(prev) = self.active_deck.replace(prev_back) {
            self.stash.push_front(prev);
        }
        self.active_deck
    }

    pub fn remove(&mut self, win_id: WindowId) -> bool {
        if self.active_deck == Some(win_id) {
            self.active_deck = self.stash.pop_front();
            return true;
        }
        if let Some(pos) = self.stash.iter().position(|&w| w == win_id) {
            self.stash.remove(pos);
            return true;
        }
        false
    }

    #[must_use]
    pub fn active_geometry(&self, viewport: LogicalViewport) -> Option<(WindowId, LogicalRect)> {
        self.active_deck
            .map(|win_id| (win_id, viewport.work_area_rect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_corner_resize_rect_never_panics_when_work_area_smaller_than_min_size() {
        let tiny_vp = LogicalViewport::new(64, 48, 1.0).with_work_area_zone(0, 0, 64, 48);
        let initial = LogicalRect::new(0, 0, 200, 150);
        let resized = FloatingStack::compute_corner_resize_rect(
            initial,
            ResizeCorner::BottomRight,
            -32.0,
            -24.0,
            (200, 150),
            (0, 0),
            tiny_vp,
        );
        assert_eq!(resized.w, 200);
        assert_eq!(resized.h, 150);

        let grown = FloatingStack::compute_corner_resize_rect(
            initial,
            ResizeCorner::TopLeft,
            -40.0,
            -30.0,
            (240, 180),
            (0, 0),
            tiny_vp,
        );
        assert!(grown.w >= 240);
        assert!(grown.h >= 180);
    }

    #[test]
    fn frame_edge_resize_policy_covers_every_layout_instead_of_a_silent_no_op() {
        // Tiled resizing means "split ratio" (Dwindle) or "column width" (Scrolling): both defined.
        assert!(LayoutMode::Dwindle.supports_frame_edge_resize(false));
        assert!(LayoutMode::Scrolling.supports_frame_edge_resize(false));
        // Deck lays the active window out full-viewport, so only a floating deck window resizes.
        assert!(!LayoutMode::Deck.supports_frame_edge_resize(false));
        assert!(LayoutMode::Deck.supports_frame_edge_resize(true));
        // Floating windows own their rectangle in any layout.
        for mode in [LayoutMode::Dwindle, LayoutMode::Scrolling, LayoutMode::Deck] {
            assert!(mode.supports_frame_edge_resize(true), "{mode:?}");
        }
    }

    #[test]
    fn default_centered_rect_scales_oversized_preferred_size_proportionally() {
        let vp = LogicalViewport::new(1920, 1080, 1.0).with_work_area_zone(0, 0, 1920, 1080);
        let stack = FloatingStack::default();

        // 4K 16:9 image (3840x2160) must scale proportionally to fit 1888x1048 (wa - 32),
        // giving height = 1048 and width = round(3840 * 1048 / 2160) = 1863.
        let scaled_16_9 = stack.default_centered_rect(vp, Some((3840, 2160)));
        assert_eq!(scaled_16_9.h, 1048);
        assert_eq!(scaled_16_9.w, 1863);

        // Tall portrait image (1000x3000) scales by height: 1048 tall, round(1000 * 1048 / 3000) = 349 wide.
        let scaled_portrait = stack.default_centered_rect(vp, Some((1000, 3000)));
        assert_eq!(scaled_portrait.h, 1048);
        assert_eq!(scaled_portrait.w, 349);

        // Fits comfortably within work area - 32 -> exact size preserved.
        let exact_fit = stack.default_centered_rect(vp, Some((800, 600)));
        assert_eq!(exact_fit.w, 800);
        assert_eq!(exact_fit.h, 600);

        // Extreme wide aspect ratio (6400x200) scales down proportionally without min-height inflation:
        // scale = 1888 / 6400 = 0.295 -> width = 1888, height = round(200 * 1888 / 6400) = 59.
        let ultra_wide = stack.default_centered_rect(vp, Some((6400, 200)));
        assert_eq!(ultra_wide.w, 1888);
        assert_eq!(ultra_wide.h, 59);
    }

    #[test]
    fn centered_exact_rect_centers_without_cascade_and_clamps_only_to_work_area() {
        let vp = LogicalViewport::new(1920, 1080, 1.0).with_work_area_zone(0, 40, 1920, 1040);
        // Size equal to work area is NOT shrunk by 32 px.
        let full_wa = FloatingStack::centered_exact_rect(vp, (1920, 1040));
        assert_eq!(full_wa, LogicalRect::new(0, 40, 1920, 1040));

        // Oversized clamps to wa, centered cleanly.
        let clamped = FloatingStack::centered_exact_rect(vp, (2500, 1500));
        assert_eq!(clamped, LogicalRect::new(0, 40, 1920, 1040));

        // Explicit 1000x700 centers cleanly at ((1920-1000)/2, 40 + (1040-700)/2) = (460, 210).
        let centered = FloatingStack::centered_exact_rect(vp, (1000, 700));
        assert_eq!(centered, LogicalRect::new(460, 210, 1000, 700));
    }
}

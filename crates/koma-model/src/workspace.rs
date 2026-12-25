//! Symmetrical first-class workspace container implementing Hyprland's `CSpace` dual-layer
//! (`Tiled`: `Dwindle` | `Scrolling` | `Deck` + `Floating`: `FloatingStack`) architecture
//! and `special:<name>` Scratchpad overlay semantics.

use std::collections::BTreeMap;

use koma_proto::{OutputId, SeatId, WindowId, WorkspaceId};

use crate::{
    clock::{AdaptiveFrameClock, FrameClockConfig},
    dwindle::{CardinalDir, DwindleConfig, DwindleInsertOutcome, DwindleTree},
    geometry::{LogicalPoint, LogicalRect, LogicalViewport, SizeHints},
    layout::{DeckStashStack, FloatingStack, LayoutMode},
    lease::WorkspaceLease,
    scrolling::{PresetColumnWidth, ScrollingConfig, ScrollingStrip},
};

pub const SPECIAL_WORKSPACE_PREFIX: &str = "special:";
pub const DEFAULT_SCRATCHPAD_NAME: &str = "special:magic";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresentationTarget {
    Physical(OutputId),
    Offscreen { lazy_fbo_slot: u32 },
}

/// Per-window presentation override owned by a `WorkspaceState`.
///
/// This is the single source of truth for both special window modes: it decides the geometry of
/// the window and every consumer (xdg `Maximized`/`Fullscreen` state bits, foreign-toplevel and IPC
/// surfaces, the layer-shell visibility policy) derives its answer from it. The two modes are
/// mutually exclusive by construction because only one window can hold at most one mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowPresentation {
    /// Covers `viewport.full_rect()` (gaps and exclusive zones included) and hides the
    /// `Top`/`Overlay` layer tiers on the hosting output.
    Fullscreen,
    /// Covers `viewport.work_area_rect()` inset by the active layout's outer gap; panels stay.
    Maximized,
}

/// Symmetrical workspace container owning both a tiled layout engine (`DwindleTree`,
/// `ScrollingStrip`, or `DeckStashStack`) and a Z-ordered `FloatingStack` (`CSpace`).
#[derive(Debug)]
pub struct WorkspaceState {
    pub id: WorkspaceId,
    pub name: String,
    /// `true` for Scratchpad overlay workspaces (`name` prefixed with `"special:"`).
    pub is_special: bool,
    pub vseat_id: SeatId,
    pub viewport: LogicalViewport,
    pub presentation: PresentationTarget,
    /// Configured home monitor (`koma.workspace({ preferred_output = "..." })` or an explicit
    /// `ws.move_to_output` rebind). Kept distinct from `presentation` so temporarily showing the
    /// workspace on another output (e.g. while its bound monitor is unplugged or pulled via
    /// `focus_on_current_monitor`) does not erase the user's configured binding.
    pub bound_output: Option<OutputId>,
    pub layout_mode: LayoutMode,
    pub dwindle: DwindleTree,
    pub deck: DeckStashStack,
    pub scrolling: ScrollingStrip,
    pub floating: FloatingStack,
    pub focused_window: Option<WindowId>,
    /// Single source of truth for `Fullscreen` / `Maximized` presentation of at most one window.
    pub window_presentation: Option<(WindowId, WindowPresentation)>,
    pub lease: WorkspaceLease,
    pub frame_clock: AdaptiveFrameClock,
    /// Keeps this workspace visible in `ext-workspace-v1` status bars while it holds no window
    /// (`koma.workspace({ persistent = true })`). Empty workspaces are hidden by default so a bar
    /// lists only the workspaces actually in use instead of the whole configured strip.
    pub persistent: bool,
    /// Whether a pointer click on a window outside this `special:` overlay dismisses it
    /// (`Hyprland` semantics) or leaves it drawn and only moves keyboard focus
    /// (`koma.workspace({ dismiss_on_click = false })`). Always `true` for normal workspaces,
    /// which no overlay consults.
    pub dismiss_on_click: bool,
    /// Per-window `xdg_toplevel` min/max size constraints, applied to every tiled geometry this
    /// workspace reports (see [`SizeHints`]). Floating windows keep their own placement.
    size_hints: BTreeMap<WindowId, SizeHints>,
}

impl WorkspaceState {
    /// Normalizes a Scratchpad identifier (`"magic"` or `"special:magic"`) into `"special:magic"`.
    #[must_use]
    pub fn normalize_special_name(raw: Option<&str>) -> String {
        let trimmed = raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("magic");
        if trimmed.starts_with(SPECIAL_WORKSPACE_PREFIX) {
            trimmed.to_owned()
        } else {
            format!("{SPECIAL_WORKSPACE_PREFIX}{trimmed}")
        }
    }

    #[must_use]
    pub fn new(
        id: WorkspaceId,
        name: impl Into<String>,
        vseat_id: SeatId,
        viewport: LogicalViewport,
        presentation: PresentationTarget,
        layout_mode: LayoutMode,
        now_ms: u64,
    ) -> Self {
        let name_str = name.into();
        let is_special = name_str.starts_with(SPECIAL_WORKSPACE_PREFIX);
        let is_headed = matches!(presentation, PresentationTarget::Physical(_));

        let mut dwindle_cfg = DwindleConfig::default();
        let mut scrolling_cfg = ScrollingConfig::default();
        if is_special {
            // Frame Scratchpad overlay workspaces with generous outer margins (`Hyprland` `special:magic`)
            dwindle_cfg.outer_gap = 48;
            dwindle_cfg.inner_gap = 10;
            scrolling_cfg.outer_gap = 48;
            scrolling_cfg.inner_gap = 10;
        }

        Self {
            id,
            name: name_str,
            is_special,
            vseat_id,
            viewport,
            presentation,
            bound_output: None,
            layout_mode,
            dwindle: DwindleTree::new(dwindle_cfg),
            deck: DeckStashStack::default(),
            scrolling: ScrollingStrip::new(scrolling_cfg, !is_headed),
            floating: FloatingStack::default(),
            focused_window: None,
            window_presentation: None,
            lease: WorkspaceLease::default(),
            frame_clock: AdaptiveFrameClock::new(is_headed, FrameClockConfig::default(), now_ms),
            persistent: false,
            dismiss_on_click: true,
            size_hints: BTreeMap::new(),
        }
    }

    /// Records (or clears) the `xdg_toplevel` size constraints advertised by `win_id`.
    ///
    /// Returns `true` when the stored hints changed, so callers can re-run
    /// `sync_workspace_geometries` and re-configure a client that updated its minimum size after a
    /// configure (Chromium does this on every settled resize).
    pub fn set_size_hints(&mut self, win_id: WindowId, hints: SizeHints) -> bool {
        let changed = if hints.is_unconstrained() {
            self.size_hints.remove(&win_id).is_some()
        } else {
            match self.size_hints.get(&win_id) {
                Some(existing) if *existing == hints => false,
                _ => {
                    self.size_hints.insert(win_id, hints);
                    true
                }
            }
        };
        if changed {
            let min_changed = self
                .dwindle
                .set_window_min_size(win_id, hints.min_w, hints.min_h);
            if self.dwindle.config.size_limits_tiled && min_changed && self.dwindle.contains(win_id)
            {
                self.dwindle.recalculate(self.viewport);
            }
        }
        changed
    }

    #[must_use]
    pub fn size_hints(&self, win_id: WindowId) -> Option<SizeHints> {
        self.size_hints.get(&win_id).copied()
    }

    /// Predicts the exact `LogicalRect` a newly tiled window will receive in this workspace's
    /// active layout without mutating layout state.
    #[must_use]
    pub fn predict_initial_tiled_rect(
        &self,
        cursor_pos: Option<LogicalPoint>,
        default_column_width: Option<PresetColumnWidth>,
    ) -> LogicalRect {
        match self.layout_mode {
            LayoutMode::Dwindle => {
                self.dwindle
                    .predict_insert_rect(self.viewport, self.focused_window, cursor_pos)
            }
            LayoutMode::Scrolling => self
                .scrolling
                .predict_new_column_rect(default_column_width, self.viewport),
            LayoutMode::Deck => self.maximized_rect(),
        }
    }

    /// Ensures a floating window's outer frame is at least `(min_outer_w, min_outer_h)` (clamped
    /// to the workspace work area) so clients with a minimum width/height fit cleanly when floated.
    pub fn ensure_floating_min_outer_size(
        &mut self,
        win_id: WindowId,
        min_outer_w: u32,
        min_outer_h: u32,
    ) -> bool {
        self.floating
            .ensure_min_size(win_id, min_outer_w, min_outer_h, self.viewport)
    }

    /// Currently active/focused window in this workspace (across both `FloatingStack` and Tiled).
    #[must_use]
    pub fn active_window(&self) -> Option<WindowId> {
        self.focused_window
            .or_else(|| self.floating.topmost())
            .or_else(|| match self.layout_mode {
                LayoutMode::Dwindle => self.dwindle.first_window(),
                LayoutMode::Scrolling => self.scrolling.active_window(),
                LayoutMode::Deck => self.deck.active(),
            })
    }

    /// Inserts a newly mapped window into this workspace (`CSpace::add`), automatically applying
    /// `Dwindle`'s `max_size` auto-float downgrade check and returning `is_floating`.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_window(
        &mut self,
        win_id: WindowId,
        want_floating: bool,
        explicit_float_rect: Option<LogicalRect>,
        max_size: Option<(u32, u32)>,
        preferred_size: Option<(u32, u32)>,
        cursor_pos: Option<LogicalPoint>,
        open_in_stash: bool,
        focus_new: bool,
        now_ms: u64,
    ) -> bool {
        self.insert_window_with_column_width(
            win_id,
            want_floating,
            explicit_float_rect,
            max_size,
            preferred_size,
            cursor_pos,
            open_in_stash,
            focus_new,
            None,
            now_ms,
        )
    }

    /// Inserts a newly mapped window with an optional explicit `Scrolling` column width override.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_window_with_column_width(
        &mut self,
        win_id: WindowId,
        want_floating: bool,
        explicit_float_rect: Option<LogicalRect>,
        max_size: Option<(u32, u32)>,
        preferred_size: Option<(u32, u32)>,
        cursor_pos: Option<LogicalPoint>,
        open_in_stash: bool,
        focus_new: bool,
        default_column_width: Option<PresetColumnWidth>,
        now_ms: u64,
    ) -> bool {
        if want_floating {
            let rect = explicit_float_rect.unwrap_or_else(|| {
                self.floating
                    .default_centered_rect(self.viewport, preferred_size.or(max_size))
            });
            self.floating.push_top(win_id, rect);
            if focus_new || self.focused_window.is_none() {
                self.focused_window = Some(win_id);
            }
            return true;
        }

        match self.layout_mode {
            LayoutMode::Dwindle => {
                match self.dwindle.insert(
                    win_id,
                    self.viewport,
                    self.focused_window,
                    cursor_pos,
                    max_size,
                    None,
                ) {
                    DwindleInsertOutcome::Tiled(_) => {
                        self.deck.push_deck_top(win_id);
                        if focus_new || self.focused_window.is_none() {
                            self.focused_window = Some(win_id);
                        }
                        false
                    }
                    DwindleInsertOutcome::DowngradeToFloating { centered_rect } => {
                        self.floating.push_top(win_id, centered_rect);
                        if focus_new || self.focused_window.is_none() {
                            self.focused_window = Some(win_id);
                        }
                        true
                    }
                }
            }
            LayoutMode::Scrolling => {
                self.scrolling
                    .insert_column(win_id, default_column_width, self.viewport, now_ms);
                self.deck.push_deck_top(win_id);
                if focus_new || self.focused_window.is_none() {
                    self.focused_window = Some(win_id);
                }
                false
            }
            LayoutMode::Deck => {
                if open_in_stash {
                    self.deck.push_stash_background(win_id);
                } else {
                    self.deck.push_deck_top(win_id);
                }
                if (focus_new && !open_in_stash) || self.focused_window.is_none() {
                    self.focused_window = self.deck.active();
                }
                false
            }
        }
    }

    /// Switches `layout_mode` and migrates existing non-floating windows into the target layout
    /// container so windows opened in Dwindle, Scrolling, or Deck stay present after switching.
    pub fn set_layout(&mut self, layout: LayoutMode, now_ms: u64) {
        if self.layout_mode == layout {
            self.recalculate(now_ms);
            return;
        }
        let mut tiled_ids: Vec<WindowId> = match self.layout_mode {
            LayoutMode::Dwindle => self
                .dwindle
                .tiled_geometries()
                .into_iter()
                .map(|(id, _)| id)
                .collect(),
            LayoutMode::Scrolling => self
                .scrolling
                .visible_geometries(self.viewport)
                .into_iter()
                .map(|(id, _)| id)
                .collect(),
            LayoutMode::Deck => self
                .deck
                .active()
                .into_iter()
                .chain(self.deck.stash_windows().iter().copied())
                .collect(),
        };
        if tiled_ids.is_empty() {
            tiled_ids = self
                .deck
                .active()
                .into_iter()
                .chain(self.deck.stash_windows().iter().copied())
                .collect();
        }

        for id in tiled_ids {
            if self.floating.contains(id) {
                continue;
            }
            match layout {
                LayoutMode::Dwindle => {
                    if !self.dwindle.contains(id) {
                        let max_sz = self.size_hints.get(&id).and_then(|h| {
                            (h.max_w > 0 && h.max_h > 0).then_some((h.max_w, h.max_h))
                        });
                        let _ = self.dwindle.insert(
                            id,
                            self.viewport,
                            self.focused_window,
                            None,
                            max_sz,
                            None,
                        );
                    }
                }
                LayoutMode::Scrolling => {
                    if !self.scrolling.contains(id) {
                        self.scrolling
                            .insert_column(id, None, self.viewport, now_ms);
                    }
                }
                LayoutMode::Deck => {
                    if self.deck.active() != Some(id) && !self.deck.stash_windows().contains(&id) {
                        self.deck.push_deck_top(id);
                    }
                }
            }
        }

        self.layout_mode = layout;
        if let Some(focused) = self.focused_window {
            match layout {
                LayoutMode::Scrolling => {
                    let _ = self.scrolling.activate(focused, self.viewport, now_ms);
                }
                LayoutMode::Deck => {
                    let _ = self.deck.activate(focused);
                }
                LayoutMode::Dwindle => {}
            }
        }
        self.recalculate(now_ms);
    }

    /// Removes `win_id` from whichever layer (`FloatingStack` or Tiled) owns it and updates focus.
    pub fn remove_window(&mut self, win_id: WindowId, now_ms: u64) -> Option<WindowId> {
        if self.presented_window_id() == Some(win_id) {
            self.window_presentation = None;
        }
        let _ = self.deck.remove(win_id);
        self.size_hints.remove(&win_id);
        let _ = self.dwindle.set_window_min_size(win_id, 0, 0);
        let was_floating = self.floating.remove(win_id).is_some();
        let next_tiled = if !was_floating {
            let d_next = self.dwindle.remove(win_id, self.viewport);
            let s_next = self.scrolling.remove(win_id, self.viewport, now_ms);
            match self.layout_mode {
                LayoutMode::Dwindle => d_next,
                LayoutMode::Scrolling => s_next,
                LayoutMode::Deck => self.deck.active(),
            }
        } else {
            None
        };

        if self.focused_window == Some(win_id) {
            self.focused_window = if was_floating {
                self.floating.topmost().or_else(|| match self.layout_mode {
                    LayoutMode::Dwindle => self.dwindle.first_window(),
                    LayoutMode::Scrolling => self.scrolling.active_window(),
                    LayoutMode::Deck => self.deck.active(),
                })
            } else {
                next_tiled.or_else(|| self.floating.topmost())
            };
        }
        self.focused_window
    }

    /// Toggles `win_id` between `FloatingStack` and the active Tiled layout (`CSpace::toggleTargetFloating`).
    pub fn toggle_floating(
        &mut self,
        win_id: WindowId,
        preferred_size: Option<(u32, u32)>,
        cursor_pos: Option<LogicalPoint>,
        now_ms: u64,
    ) -> Option<bool> {
        if self.presented_window_id() == Some(win_id) {
            self.window_presentation = None;
        }
        if self.floating.remove(win_id).is_some() {
            let is_float = self.insert_window(
                win_id,
                false,
                None,
                None,
                preferred_size,
                cursor_pos,
                false,
                true,
                now_ms,
            );
            Some(is_float)
        } else if self.dwindle.contains(win_id)
            || self.scrolling.contains(win_id)
            || self.deck.active() == Some(win_id)
            || self.deck.stash_windows().contains(&win_id)
        {
            let _ = self.dwindle.remove(win_id, self.viewport);
            let _ = self.scrolling.remove(win_id, self.viewport, now_ms);
            let _ = self.deck.remove(win_id);
            let effective_pref = match (preferred_size, self.size_hints.get(&win_id)) {
                (Some((pw, ph)), Some(h)) => Some((pw.max(h.min_w), ph.max(h.min_h))),
                (None, Some(h)) if h.min_w > 0 || h.min_h > 0 => Some((h.min_w, h.min_h)),
                (pref, _) => pref,
            };
            let rect = self
                .floating
                .default_centered_rect(self.viewport, effective_pref);
            self.floating.push_top(win_id, rect);
            if let Some(h) = self.size_hints.get(&win_id).copied()
                && (h.min_w > 0 || h.min_h > 0)
            {
                let _ = self
                    .floating
                    .ensure_min_size(win_id, h.min_w, h.min_h, self.viewport);
            }
            self.focused_window = Some(win_id);
            Some(true)
        } else {
            None
        }
    }

    /// `WindowId` currently presented `Fullscreen` or `Maximized` on this workspace.
    #[must_use]
    pub fn presented_window_id(&self) -> Option<WindowId> {
        self.window_presentation.map(|(win_id, _)| win_id)
    }

    /// Presentation mode currently applied to `win_id`, if any.
    #[must_use]
    pub fn presentation_of(&self, win_id: WindowId) -> Option<WindowPresentation> {
        self.window_presentation
            .filter(|(presented, _)| *presented == win_id)
            .map(|(_, mode)| mode)
    }

    /// `WindowId` currently presented `Fullscreen` on this workspace, if any.
    #[must_use]
    pub fn fullscreen_window(&self) -> Option<WindowId> {
        self.window_presentation
            .filter(|(_, mode)| *mode == WindowPresentation::Fullscreen)
            .map(|(win_id, _)| win_id)
    }

    /// `WindowId` currently presented `Maximized` on this workspace, if any.
    #[must_use]
    pub fn maximized_window(&self) -> Option<WindowId> {
        self.window_presentation
            .filter(|(_, mode)| *mode == WindowPresentation::Maximized)
            .map(|(win_id, _)| win_id)
    }

    /// Whether `win_id` is the workspace's `Fullscreen` window.
    #[must_use]
    pub fn is_fullscreen(&self, win_id: WindowId) -> bool {
        self.presentation_of(win_id) == Some(WindowPresentation::Fullscreen)
    }

    /// Whether `win_id` is the workspace's `Maximized` window.
    #[must_use]
    pub fn is_maximized(&self, win_id: WindowId) -> bool {
        self.presentation_of(win_id) == Some(WindowPresentation::Maximized)
    }

    /// Sets or clears `Fullscreen` on `win_id`, clearing any other presentation mode on this
    /// workspace (the two modes are mutually exclusive). Returns the resulting state.
    pub fn set_fullscreen(&mut self, win_id: WindowId, fullscreen: bool) -> bool {
        if self.is_fullscreen(win_id) == fullscreen {
            return fullscreen;
        }
        if fullscreen {
            self.window_presentation = Some((win_id, WindowPresentation::Fullscreen));
            self.focused_window = Some(win_id);
        } else {
            self.window_presentation = None;
        }
        fullscreen
    }

    /// Sets or clears `Maximized` on `win_id`, clearing any other presentation mode on this
    /// workspace. Returns the resulting state.
    pub fn set_maximized(&mut self, win_id: WindowId, maximized: bool) -> bool {
        if self.is_maximized(win_id) == maximized {
            return maximized;
        }
        if maximized {
            self.window_presentation = Some((win_id, WindowPresentation::Maximized));
            self.focused_window = Some(win_id);
        } else {
            self.window_presentation = None;
        }
        maximized
    }

    /// Toggles workspace fullscreen state for `win_id`, preserving underlying tiled/floating rects.
    /// An active `Maximized` state on any window is cleared.
    pub fn toggle_fullscreen(&mut self, win_id: WindowId) -> bool {
        self.set_fullscreen(win_id, !self.is_fullscreen(win_id))
    }

    /// Toggles workspace maximize state for `win_id`. An active `Fullscreen` state is cleared.
    pub fn toggle_maximized(&mut self, win_id: WindowId) -> bool {
        self.set_maximized(win_id, !self.is_maximized(win_id))
    }

    /// The active layout's outer gap, used by `maximized_rect`.
    #[must_use]
    pub fn outer_gap(&self) -> u32 {
        match self.layout_mode {
            LayoutMode::Dwindle | LayoutMode::Deck => self.dwindle.config.outer_gap,
            LayoutMode::Scrolling => self.scrolling.config.outer_gap,
        }
    }

    /// Rect used by `WindowPresentation::Maximized`: the non-exclusive work area inset by the
    /// active layout's outer gap, so the bar stays visible while tiling gaps stay uniform.
    #[must_use]
    pub fn maximized_rect(&self) -> LogicalRect {
        let wa = self.viewport.work_area_rect();
        let gap = self.outer_gap();
        let w = wa.w.saturating_sub(gap.saturating_mul(2)).max(1);
        let h = wa.h.saturating_sub(gap.saturating_mul(2)).max(1);
        LogicalRect::new(
            wa.x.saturating_add(gap as i32),
            wa.y.saturating_add(gap as i32),
            w,
            h,
        )
    }

    /// Geometry of the presenting window (`Fullscreen` or `Maximized`), if any.
    #[must_use]
    pub fn presentation_geometry(&self) -> Option<(WindowId, LogicalRect)> {
        self.window_presentation.map(|(win_id, mode)| {
            let rect = match mode {
                WindowPresentation::Fullscreen => self.viewport.full_rect(),
                WindowPresentation::Maximized => self.maximized_rect(),
            };
            (win_id, rect)
        })
    }

    /// Toggles `pseudotile` on `win_id` inside `DwindleTree`.
    pub fn toggle_pseudotile(&mut self, win_id: WindowId, preferred_size: (u32, u32)) -> bool {
        if self.dwindle.is_pseudotiled(win_id) {
            let _ = self.dwindle.set_pseudotile(win_id, None, self.viewport);
            false
        } else {
            self.dwindle
                .set_pseudotile(win_id, Some(preferred_size), self.viewport)
        }
    }

    /// Focuses `win_id` (raising it to top if in `FloatingStack`, or scrolling/activating in Tiled).
    pub fn activate_window(&mut self, win_id: WindowId, now_ms: u64) -> bool {
        if self.floating.raise_to_top(win_id) {
            // Keep underlying `Fullscreen` / `Maximized` presentation intact so interacting with
            // a floating window above it does not un-maximize or un-fullscreen the presented tile.
            self.focused_window = Some(win_id);
            return true;
        }
        let mut found = false;
        if self.dwindle.contains(win_id) {
            found = true;
        }
        if self.scrolling.activate(win_id, self.viewport, now_ms) {
            found = true;
        }
        if self.deck.activate(win_id) {
            found = true;
        }
        if found {
            if self.presented_window_id().is_some_and(|p| p != win_id) {
                self.window_presentation = None;
            }
            self.focused_window = Some(win_id);
        }
        found
    }

    /// Directional focus navigation (`movefocus l/r/u/d`).
    ///
    /// Moving focus away from a fullscreen or maximized window (or calling directional focus on a
    /// fullscreen/maximized floating window) clears `window_presentation` so the destination
    /// window becomes visible and interactive (`komawm/koma#108`).
    pub fn focus_direction(&mut self, dir: CardinalDir, now_ms: u64) -> Option<WindowId> {
        let cur = self.active_window()?;
        if self.floating.contains(cur) {
            if self.window_presentation.take().is_some() {
                let target = match self.layout_mode {
                    LayoutMode::Dwindle => self.dwindle.first_window().filter(|w| *w != cur),
                    LayoutMode::Scrolling => self.scrolling.active_window().filter(|w| *w != cur),
                    LayoutMode::Deck => self.deck.active().filter(|w| *w != cur),
                };
                if let Some(target) = target {
                    if self.layout_mode == LayoutMode::Scrolling {
                        let _ = self.scrolling.activate(target, self.viewport, now_ms);
                    }
                    self.focused_window = Some(target);
                    let _ = self.deck.activate(target);
                    return self.focused_window;
                }
            }
            return Some(cur);
        }
        let next = match self.layout_mode {
            LayoutMode::Dwindle => self.dwindle.focus_in_direction(cur, dir),
            LayoutMode::Scrolling => match dir {
                CardinalDir::Left => self.scrolling.focus_prev(self.viewport, now_ms),
                CardinalDir::Right => self.scrolling.focus_next(self.viewport, now_ms),
                CardinalDir::Up => self.scrolling.focus_up(),
                CardinalDir::Down => self.scrolling.focus_down(),
            },
            LayoutMode::Deck => match dir {
                CardinalDir::Left | CardinalDir::Up => self.deck.cycle_prev(),
                CardinalDir::Right | CardinalDir::Down => self.deck.cycle_next(),
            },
        };
        if let Some(target) = next {
            if target != cur {
                self.window_presentation = None;
            }
            self.focused_window = Some(target);
            let _ = self.deck.activate(target);
        }
        self.focused_window
    }

    /// Directional window move (`movewindow l/r/u/d` & `move_column_left/right` in `Scrolling`).
    pub fn move_window_direction(&mut self, dir: CardinalDir, now_ms: u64) -> bool {
        let Some(cur) = self.active_window() else {
            return false;
        };
        if self.floating.contains(cur) {
            let step = 48;
            let (dx, dy) = match dir {
                CardinalDir::Left => (-step, 0),
                CardinalDir::Right => (step, 0),
                CardinalDir::Up => (0, -step),
                CardinalDir::Down => (0, step),
            };
            return self.floating.move_by(cur, dx, dy, self.viewport);
        }
        match self.layout_mode {
            LayoutMode::Dwindle => self.dwindle.move_in_direction(cur, dir, self.viewport),
            LayoutMode::Scrolling => match dir {
                CardinalDir::Left => self.scrolling.move_column_left(self.viewport, now_ms),
                CardinalDir::Right => self.scrolling.move_column_right(self.viewport, now_ms),
                CardinalDir::Up => self.scrolling.move_tile_up(),
                CardinalDir::Down => self.scrolling.move_tile_down(),
            },
            LayoutMode::Deck => false,
        }
    }

    /// Switches `layout_mode` dynamically, migrating existing tiled windows losslessly!
    pub fn set_layout_mode(&mut self, next_mode: LayoutMode, now_ms: u64) {
        if self.layout_mode == next_mode {
            self.recalculate(now_ms);
            return;
        }
        let mut tiled_ids: Vec<WindowId> = Vec::new();
        for (w, _) in self.dwindle.tiled_geometries() {
            if !tiled_ids.contains(&w) {
                tiled_ids.push(w);
            }
        }
        for wid in self.scrolling.all_window_ids() {
            if !tiled_ids.contains(&wid) {
                tiled_ids.push(wid);
            }
        }
        if let Some(active_d) = self.deck.active()
            && !tiled_ids.contains(&active_d)
            && !self.floating.contains(active_d)
        {
            tiled_ids.push(active_d);
        }
        for &w in self.deck.stash_windows() {
            if !tiled_ids.contains(&w) && !self.floating.contains(w) {
                tiled_ids.push(w);
            }
        }

        self.layout_mode = next_mode;
        match next_mode {
            LayoutMode::Dwindle => {
                for wid in tiled_ids {
                    if !self.dwindle.contains(wid) {
                        let _ = self.dwindle.insert(
                            wid,
                            self.viewport,
                            self.focused_window,
                            None,
                            None,
                            None,
                        );
                    }
                }
            }
            LayoutMode::Scrolling => {
                for wid in tiled_ids {
                    if !self.scrolling.contains(wid) {
                        self.scrolling
                            .insert_column(wid, None, self.viewport, now_ms);
                    }
                }
            }
            LayoutMode::Deck => {
                for wid in tiled_ids {
                    if self.deck.active() != Some(wid) && !self.deck.stash_windows().contains(&wid)
                    {
                        self.deck.push_stash_background(wid);
                    }
                }
            }
        }
        self.recalculate(now_ms);
    }

    /// Recomputes all tiled & floating geometries after a monitor mode or gap update.
    pub fn recalculate(&mut self, now_ms: u64) {
        self.dwindle.recalculate(self.viewport);
        self.scrolling.ensure_active_visible(self.viewport, now_ms);
        self.floating.clamp_to_viewport(self.viewport);
    }

    fn presentation_with_floating(
        &self,
        win_id: WindowId,
        rect: LogicalRect,
    ) -> Vec<(WindowId, LogicalRect, bool)> {
        let mut out = Vec::with_capacity(1 + self.floating.len());
        out.push((win_id, rect, false));
        out.extend(
            self.floating
                .iter_bottom_to_top()
                .filter(|entry| entry.win_id != win_id)
                .map(|entry| (entry.win_id, entry.rect, true)),
        );
        out
    }

    /// Returns layout-space target geometries (`(WindowId, LogicalRect, is_floating)`) for
    /// synchronizing `WindowAnimationTable` and `xdg_toplevel.configure` sizes.
    ///
    /// Note: For `LayoutMode::Scrolling`, tiled columns are returned in **strip space** (`x` before
    /// subtracting `camera_x`) so column width/swap animations stay orthogonal to `camera_spring`!
    #[must_use]
    pub fn compute_animation_target_geometries(&self) -> Vec<(WindowId, LogicalRect, bool)> {
        if let Some((win_id, rect)) = self.presentation_geometry() {
            return self.presentation_with_floating(win_id, rect);
        }

        let mut out: Vec<(WindowId, LogicalRect, bool)> = match self.layout_mode {
            LayoutMode::Dwindle => self
                .dwindle
                .tiled_geometries()
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
            LayoutMode::Scrolling => self
                .scrolling
                .strip_geometries(self.viewport)
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
            LayoutMode::Deck => self
                .deck
                .active_geometry(self.viewport)
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
        };

        for entry in self.floating.iter_bottom_to_top() {
            out.push((entry.win_id, entry.rect, true));
        }

        out
    }

    /// Returns all currently visible `(WindowId, LogicalRect, is_floating)` items in **bottom-to-top**
    /// Z-order at `now_ms` (`Scrolling` columns shifted by the live `camera_spring` position!).
    #[must_use]
    pub fn compute_visible_geometries_at(&self, now_ms: u64) -> Vec<(WindowId, LogicalRect, bool)> {
        if let Some((win_id, rect)) = self.presentation_geometry() {
            return self.presentation_with_floating(win_id, rect);
        }

        let mut out: Vec<(WindowId, LogicalRect, bool)> = match self.layout_mode {
            LayoutMode::Dwindle => self
                .dwindle
                .tiled_geometries()
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
            LayoutMode::Scrolling => {
                let cam_x = self.scrolling.peek_camera_x(now_ms);
                self.scrolling
                    .visible_geometries_at(self.viewport, cam_x)
                    .into_iter()
                    .map(|(w, r)| (w, r, false))
                    .collect()
            }
            LayoutMode::Deck => self
                .deck
                .active_geometry(self.viewport)
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
        };

        for entry in self.floating.iter_bottom_to_top() {
            out.push((entry.win_id, entry.rect, true));
        }

        out
    }

    /// Returns visible `(WindowId, LogicalRect, is_floating)` items at the settled target camera.
    #[must_use]
    pub fn compute_visible_geometries(&self) -> Vec<(WindowId, LogicalRect, bool)> {
        if let Some((win_id, rect)) = self.presentation_geometry() {
            return self.presentation_with_floating(win_id, rect);
        }

        let mut out: Vec<(WindowId, LogicalRect, bool)> = match self.layout_mode {
            LayoutMode::Dwindle => self
                .dwindle
                .tiled_geometries()
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
            LayoutMode::Scrolling => self
                .scrolling
                .visible_geometries(self.viewport)
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
            LayoutMode::Deck => self
                .deck
                .active_geometry(self.viewport)
                .into_iter()
                .map(|(w, r)| (w, r, false))
                .collect(),
        };

        for entry in self.floating.iter_bottom_to_top() {
            out.push((entry.win_id, entry.rect, true));
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use koma_proto::OutputId;

    use super::*;

    #[test]
    fn exclusive_zone_shrinks_dwindle_scrolling_and_deck_while_fullscreen_uses_full_output() {
        let base_vp = LogicalViewport::new(1920, 1080, 1.0);
        let wa = base_vp.work_area_from_edges(36, 44, 60, 40);
        let vp_with_bars = base_vp.with_work_area_zone(wa.x, wa.y, wa.w as i32, wa.h as i32);

        let mut ws = WorkspaceState::new(
            WorkspaceId::new("main"),
            "main",
            SeatId::new("seat0"),
            vp_with_bars,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ws.dwindle.config.outer_gap = 0;
        ws.dwindle.config.inner_gap = 0;
        let w1 = WindowId::new(1, 1);
        ws.insert_window(w1, false, None, None, None, None, false, true, 0);

        let tiled = ws.compute_visible_geometries();
        assert_eq!(
            tiled,
            vec![(w1, LogicalRect::new(60, 36, 1820, 1000), false)]
        );

        ws.set_layout_mode(LayoutMode::Deck, 1);
        let deck_geos = ws.compute_visible_geometries();
        assert_eq!(
            deck_geos,
            vec![(w1, LogicalRect::new(60, 36, 1820, 1000), false)]
        );

        ws.set_layout_mode(LayoutMode::Scrolling, 2);
        let mut s_cfg = ws.scrolling.config.clone();
        s_cfg.outer_gap = 0;
        ws.scrolling.update_config(s_cfg, vp_with_bars, 2);
        let scroll_geos = ws.compute_visible_geometries();
        assert_eq!(scroll_geos[0].1.y, 36);
        assert_eq!(scroll_geos[0].1.h, 1000);
        assert!(scroll_geos[0].1.x >= 60);
        assert!(scroll_geos[0].1.x + scroll_geos[0].1.w as i32 <= 60 + 1820);

        // Fullscreen spans full physical output bounds regardless of panels
        ws.set_fullscreen(w1, true);
        assert_eq!(
            ws.compute_visible_geometries(),
            vec![(w1, LogicalRect::new(0, 0, 1920, 1080), false)]
        );
    }

    #[test]
    fn fullscreen_keeps_floating_windows_visible_only_in_its_workspace() {
        let primary_output = OutputId::new("DP-1");
        let secondary_output = OutputId::new("HDMI-A-1");
        let viewport = LogicalViewport::new(1920, 1080, 1.0);
        let mut primary = WorkspaceState::new(
            WorkspaceId::new("primary"),
            "primary",
            SeatId::new("seat0"),
            viewport,
            PresentationTarget::Physical(primary_output),
            LayoutMode::Dwindle,
            0,
        );
        let mut secondary = WorkspaceState::new(
            WorkspaceId::new("secondary"),
            "secondary",
            SeatId::new("seat0"),
            viewport,
            PresentationTarget::Physical(secondary_output),
            LayoutMode::Dwindle,
            0,
        );

        let fullscreen = WindowId::new(1, 1);
        let tiled_sibling = WindowId::new(2, 1);
        let dialog = WindowId::new(3, 1);
        let other_output_window = WindowId::new(4, 1);
        primary.insert_window(fullscreen, false, None, None, None, None, false, true, 0);
        primary.insert_window(tiled_sibling, false, None, None, None, None, false, true, 1);
        primary.set_fullscreen(fullscreen, true);
        primary.insert_window(
            dialog,
            true,
            None,
            None,
            Some((480, 320)),
            None,
            false,
            true,
            2,
        );
        secondary.insert_window(
            other_output_window,
            false,
            None,
            None,
            None,
            None,
            false,
            true,
            0,
        );

        let expected = vec![
            (fullscreen, LogicalRect::new(0, 0, 1920, 1080), false),
            (
                dialog,
                primary.floating.rect_of(dialog).expect("dialog geometry"),
                true,
            ),
        ];
        assert_eq!(primary.compute_visible_geometries(), expected);
        assert_eq!(primary.compute_visible_geometries_at(3), expected);
        assert_eq!(primary.compute_animation_target_geometries(), expected);
        assert!(primary.activate_window(dialog, 4));
        assert_eq!(
            primary.fullscreen_window(),
            Some(fullscreen),
            "activating a floating window above fullscreen must preserve the fullscreen scene",
        );
        assert_eq!(primary.compute_visible_geometries(), expected);
        let mut floating_fullscreen = WorkspaceState::new(
            WorkspaceId::new("floating-fullscreen"),
            "floating-fullscreen",
            SeatId::new("seat0"),
            viewport,
            PresentationTarget::Physical(OutputId::new("DP-2")),
            LayoutMode::Dwindle,
            0,
        );
        floating_fullscreen.insert_window(
            fullscreen,
            true,
            None,
            None,
            Some((480, 320)),
            None,
            false,
            true,
            0,
        );
        floating_fullscreen.set_fullscreen(fullscreen, true);
        assert_eq!(
            floating_fullscreen.compute_visible_geometries(),
            vec![(fullscreen, LogicalRect::new(0, 0, 1920, 1080), false)],
            "a floating window promoted to fullscreen must not be drawn twice",
        );
        assert_eq!(
            secondary.compute_visible_geometries(),
            vec![(
                other_output_window,
                secondary
                    .dwindle
                    .rect_of(other_output_window)
                    .expect("secondary output geometry"),
                false,
            )],
            "fullscreen and floating presentation are scoped to their own output workspace",
        );
    }

    /// `komawm/koma#33`: when `dwindle.size_limits_tiled` is opted in, a dwindle split yields
    /// unconstrained sibling slack so a client does not get a tile narrower than its advertised
    /// `xdg_toplevel.set_min_size`. By default (`size_limits_tiled = false`, matching Hyprland)
    /// Dwindle partitions strictly by `split_ratio` (`komawm/koma#113`).
    #[test]
    fn size_hints_clamp_tiled_geometry_to_the_client_minimum() {
        let vp = LogicalViewport::new(800, 600, 1.0);
        let mut ws = WorkspaceState::new(
            WorkspaceId::new("main"),
            "main",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ws.dwindle.config.outer_gap = 0;
        ws.dwindle.config.inner_gap = 0;
        ws.dwindle.config.smart_split = false;
        ws.dwindle.config.split_width_multiplier = 0.1;
        ws.dwindle.config.size_limits_tiled = true;

        let browser = WindowId::new(1, 1);
        let terminal = WindowId::new(2, 1);
        ws.insert_window(browser, false, None, None, None, None, false, true, 0);
        assert!(ws.set_size_hints(browser, SizeHints::new(500, 87, 0, 0)));
        assert!(!ws.set_size_hints(browser, SizeHints::new(500, 87, 0, 0)));
        ws.insert_window(terminal, false, None, None, None, None, false, true, 1);

        // Dwindle split propagation yields sibling slack so `browser` gets 500 px cleanly without
        // overlapping `terminal` (300 px), and both visible/animation paths agree.
        let targets = ws.compute_animation_target_geometries();
        let (_, browser_rect, browser_float) = targets
            .iter()
            .find(|(w, _, _)| *w == browser)
            .copied()
            .expect("browser geometry");
        assert!(!browser_float);
        assert_eq!(browser_rect.w, 500);
        assert_eq!(browser_rect.h, 600);
        assert_eq!(ws.dwindle.rect_of(browser).map(|r| r.w), Some(500));

        // The visible-geometry, settled and animated sampling paths must agree, otherwise the
        // renderer would draw the client back into the too-small box.
        for (w, rect, _) in ws.compute_visible_geometries() {
            if w == browser {
                assert_eq!(rect.w, 500);
            }
        }
        for (w, rect, _) in ws.compute_visible_geometries_at(2) {
            if w == browser {
                assert_eq!(rect.w, 500);
            }
        }

        // Unconstrained sibling yields its excess slack so the two windows do not overlap.
        let (_, terminal_rect, _) = targets
            .iter()
            .find(|(w, _, _)| *w == terminal)
            .copied()
            .expect("terminal geometry");
        assert_eq!(terminal_rect.w, 300);

        // Closing the browser drops its hints.
        let _ = ws.remove_window(browser, 3);
        assert!(ws.size_hints(browser).is_none());

        // Floating windows are placed by the floating stack and never clamped by tiled hints.
        let dialog = WindowId::new(3, 1);
        ws.insert_window(dialog, true, None, None, None, None, false, true, 4);
        assert!(ws.set_size_hints(dialog, SizeHints::new(900, 700, 0, 0)));
        let (_, float_rect, float) = ws
            .compute_visible_geometries()
            .into_iter()
            .find(|(w, _, _)| *w == dialog)
            .expect("dialog geometry");
        assert!(float);
        assert!(float_rect.w < 900, "floating rect keeps its own size");
    }

    #[test]
    fn maximized_window_uses_gapped_work_area_and_excludes_siblings_from_the_frame() {
        let base_vp = LogicalViewport::new(1920, 1080, 1.0);
        // 1820x1000 work area at (60, 36): 60 px left, 36 px top, 60 px right, 44 px bottom edges.
        let wa = base_vp.work_area_from_edges(36, 44, 60, 40);
        let vp_with_bars = base_vp.with_work_area_zone(wa.x, wa.y, wa.w as i32, wa.h as i32);

        let mut ws = WorkspaceState::new(
            WorkspaceId::new("main"),
            "main",
            SeatId::new("seat0"),
            vp_with_bars,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ws.dwindle.config.outer_gap = 10;
        ws.dwindle.config.inner_gap = 6;
        let w1 = WindowId::new(1, 1);
        let w2 = WindowId::new(2, 1);
        ws.insert_window(w1, false, None, None, None, None, false, true, 0);
        ws.insert_window(w2, false, None, None, None, None, false, true, 0);
        assert_eq!(ws.compute_animation_target_geometries().len(), 2);

        assert!(ws.toggle_maximized(w1));
        assert_eq!(ws.presentation_of(w1), Some(WindowPresentation::Maximized));
        assert!(ws.is_maximized(w1));
        assert!(!ws.is_maximized(w2));
        assert!(ws.fullscreen_window().is_none());

        let maximized = ws.maximized_rect();
        // 1820x1000 work area inset by the 10 px outer gap on every side.
        assert_eq!(maximized, LogicalRect::new(70, 46, 1800, 980));
        assert_eq!(
            ws.compute_animation_target_geometries(),
            vec![(w1, maximized, false)],
            "maximize presents only the maximized window, front-most, with no siblings",
        );

        // Maximize is not fullscreen: the bar inset and gaps stay reserved.
        let fullscreen = ws.viewport.full_rect();
        assert_eq!(fullscreen, LogicalRect::new(0, 0, 1920, 1080));
        assert_ne!(maximized, fullscreen);
        assert_eq!(maximized.y - fullscreen.y, 46);
        assert_eq!(fullscreen.h - maximized.h, 100);
        assert_eq!(maximized.x, 70);
        assert_eq!(maximized.w + 120, 1920);

        // Fullscreen supersedes maximize; toggling maximize off restores the dwindle tiles.
        assert!(ws.toggle_fullscreen(w1));
        assert_eq!(
            ws.compute_animation_target_geometries(),
            vec![(w1, fullscreen, false)]
        );
        assert!(!ws.is_maximized(w1));
        assert!(!ws.toggle_fullscreen(w1));
        assert_eq!(ws.window_presentation, None);
        let restored = ws.compute_animation_target_geometries();
        assert_eq!(restored.len(), 2, "both dwindle tiles return after exiting");
        assert!(
            restored
                .iter()
                .any(|(id, rect, _)| *id == w1 && *rect != maximized)
        );
    }

    #[test]
    fn issue_105_dwindle_propagates_min_size_for_three_chromes_and_unity_hub_and_clamps_overflow() {
        let base_vp = LogicalViewport::new(1600, 1000, 1.0);
        let wa = base_vp.work_area_from_edges(35, 0, 0, 0);
        let vp = base_vp.with_work_area_zone(wa.x, wa.y, wa.w as i32, wa.h as i32);

        // 1. Three Chrome windows (min_w = 500) side-by-side in 1600x965 with outer=15, inner=5
        let mut ws = WorkspaceState::new(
            WorkspaceId::new("ws_04"),
            "4",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ws.dwindle.config.outer_gap = 15;
        ws.dwindle.config.inner_gap = 5;
        ws.dwindle.config.force_split = 2;
        ws.dwindle.config.smart_split = false;
        ws.dwindle.config.split_width_multiplier = 0.1;
        ws.dwindle.config.size_limits_tiled = true;

        let c1 = WindowId::new(1, 1);
        let c2 = WindowId::new(2, 1);
        let c3 = WindowId::new(3, 1);
        for (i, &w) in [c1, c2, c3].iter().enumerate() {
            ws.insert_window(w, false, None, None, None, None, false, true, i as u64);
            assert!(ws.set_size_hints(w, SizeHints::new(500, 200, 0, 0)));
        }

        let mut rects: Vec<LogicalRect> = ws
            .compute_visible_geometries()
            .into_iter()
            .map(|(_, r, _)| r)
            .collect();
        rects.sort_by_key(|r| r.x);
        assert_eq!(rects.len(), 3);
        for (idx, r) in rects.iter().enumerate() {
            assert!(r.w >= 500, "chrome {idx} shrank below min_w: {r:?}");
            assert!(
                r.x >= wa.x && r.x + r.w as i32 <= wa.x + wa.w as i32,
                "chrome {idx} clipped outside work_area: {r:?}"
            );
        }
        assert!(
            rects[0].x + rects[0].w as i32 <= rects[1].x
                && rects[1].x + rects[1].w as i32 <= rects[2].x,
            "3 Chromes overlapped: {rects:?}"
        );

        // 2. Terminal (unconstrained) + Unity Hub (min_w = 1000) side-by-side
        let mut ws_unity = WorkspaceState::new(
            WorkspaceId::new("ws_03"),
            "3",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ws_unity.dwindle.config = ws.dwindle.config;
        let term = WindowId::new(10, 1);
        let unity = WindowId::new(11, 1);
        ws_unity.insert_window(term, false, None, None, None, None, false, true, 0);
        ws_unity.insert_window(unity, false, None, None, None, None, false, true, 1);
        ws_unity.set_size_hints(unity, SizeHints::new(1000, 600, 0, 0));

        let u_geos = ws_unity.compute_visible_geometries();
        let tr = u_geos.iter().find(|(w, _, _)| *w == term).unwrap().1;
        let ur = u_geos.iter().find(|(w, _, _)| *w == unity).unwrap().1;
        assert_eq!(ur.w, 1000);
        assert!(
            ur.x + ur.w as i32 <= wa.x + wa.w as i32,
            "Unity Hub clipped right edge: {ur:?}"
        );
        assert!(
            tr.x + tr.w as i32 <= ur.x,
            "Terminal overlapped Unity Hub: {tr:?} vs {ur:?}"
        );

        // 3. Overflowing minimums (two 1000 px windows in 1600 px) must keep disjoint tiles
        //    inside work_area instead of stacking/overlapping siblings (`komawm/koma#113`).
        ws_unity.set_size_hints(term, SizeHints::new(1000, 600, 0, 0));
        let overflow_rects: Vec<LogicalRect> = ws_unity
            .compute_visible_geometries()
            .into_iter()
            .map(|(_, r, _)| r)
            .collect();
        assert_eq!(overflow_rects.len(), 2);
        for r in &overflow_rects {
            assert!(
                r.x >= wa.x && r.x + r.w as i32 <= wa.x + wa.w as i32,
                "overflowing tile must stay within work_area: {r:?}"
            );
        }
        let mut sorted = overflow_rects;
        sorted.sort_by_key(|r| r.x);
        assert!(
            sorted[0].x + sorted[0].w as i32 <= sorted[1].x,
            "overflowing tiles must never overlap siblings: {sorted:?}"
        );
    }

    /// `komawm/koma#113`: by default (`size_limits_tiled = false`, matching Hyprland):
    /// 1) 6 Firefox windows advertising large `min_size` never overlap or stack on `1600x1000`.
    /// 2) Side-by-side QQ (`min_w=800`) + WeChat (`min_w=720`) resize freely left and right.
    #[test]
    fn issue_113_default_dwindle_never_stacks_browsers_and_resizes_qq_wechat_freely() {
        let base_vp = LogicalViewport::new(1600, 1000, 1.0);
        let wa = base_vp.work_area_from_edges(35, 0, 0, 0);
        let vp = base_vp.with_work_area_zone(wa.x, wa.y, wa.w as i32, wa.h as i32);

        // 1. Six Firefox instances with `min_size = (615, 495)` in Dwindle (`outer=15, inner=5`).
        let mut ff_ws = WorkspaceState::new(
            WorkspaceId::new("ws_03"),
            "3",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ff_ws.dwindle.config.outer_gap = 15;
        ff_ws.dwindle.config.inner_gap = 5;
        ff_ws.dwindle.config.preserve_split = true;
        assert!(!ff_ws.dwindle.config.size_limits_tiled);

        for i in 1..=6u64 {
            let wid = WindowId::new(i, 1);
            let cursor = ff_ws
                .compute_visible_geometries()
                .last()
                .map(|(_, r, _)| LogicalPoint {
                    x: f64::from(r.x) + f64::from(r.w) * 0.5,
                    y: f64::from(r.y) + f64::from(r.h) * 0.5,
                });
            ff_ws.insert_window(wid, false, None, None, None, cursor, false, true, i);
            ff_ws.set_size_hints(wid, SizeHints::new(615, 495, 0, 0));
        }

        let ff_rects: Vec<LogicalRect> = ff_ws
            .compute_visible_geometries()
            .into_iter()
            .map(|(_, r, _)| r)
            .collect();
        assert_eq!(ff_rects.len(), 6);
        for (i, a) in ff_rects.iter().enumerate() {
            assert!(
                a.x >= wa.x
                    && a.y >= wa.y
                    && a.x + a.w as i32 <= wa.x + wa.w as i32
                    && a.y + a.h as i32 <= wa.y + wa.h as i32,
                "tile {i} escaped work_area: {a:?}"
            );
            for (j, b) in ff_rects.iter().enumerate().skip(i + 1) {
                let overlap_x = a.x < b.x + b.w as i32 && b.x < a.x + a.w as i32;
                let overlap_y = a.y < b.y + b.h as i32 && b.y < a.y + a.h as i32;
                assert!(
                    !(overlap_x && overlap_y),
                    "tiles {i} and {j} overlapped/stacked: {a:?} vs {b:?}"
                );
            }
        }

        // 2. QQ (left, `min_w = 800`) + WeChat (right, `min_w = 720`) in `1570 px` work area.
        let mut chat_ws = WorkspaceState::new(
            WorkspaceId::new("ws_02"),
            "2",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        chat_ws.dwindle.config.outer_gap = 15;
        chat_ws.dwindle.config.inner_gap = 5;
        chat_ws.dwindle.config.preserve_split = true;

        let qq = WindowId::new(20, 1);
        let wechat = WindowId::new(21, 1);
        chat_ws.insert_window(qq, false, None, None, None, None, false, true, 0);
        chat_ws.set_size_hints(qq, SizeHints::new(800, 600, 0, 0));
        chat_ws.insert_window(wechat, false, None, None, None, None, false, true, 1);
        chat_ws.set_size_hints(wechat, SizeHints::new(720, 560, 0, 0));

        let rect_of = |ws: &WorkspaceState, id: WindowId| {
            ws.compute_visible_geometries()
                .into_iter()
                .find(|(w, _, _)| *w == id)
                .unwrap()
                .1
        };
        let init_qq = rect_of(&chat_ws, qq);
        let init_wc = rect_of(&chat_ws, wechat);
        assert!(init_qq.x + init_qq.w as i32 <= init_wc.x);
        assert!((init_qq.w as i32 - init_wc.w as i32).abs() <= 4);

        // Shrink QQ left (`Mod + Shift + H` equivalent): must freely narrow below `min_w = 800`.
        for _ in 0..6 {
            assert!(chat_ws.dwindle.resize_target(qq, -30.0, 0.0, vp));
        }
        let shrunk_qq = rect_of(&chat_ws, qq);
        let grown_wc = rect_of(&chat_ws, wechat);
        assert!(
            shrunk_qq.w <= init_qq.w - 150,
            "QQ must shrink leftward freely below 800 px: {shrunk_qq:?} vs {init_qq:?}"
        );
        assert!(shrunk_qq.x + shrunk_qq.w as i32 <= grown_wc.x);

        // Grow QQ right (`Mod + Shift + L` equivalent): must freely pass `1570 - 720`.
        for _ in 0..14 {
            assert!(chat_ws.dwindle.resize_target(qq, 30.0, 0.0, vp));
        }
        let grown_qq = rect_of(&chat_ws, qq);
        let shrunk_wc = rect_of(&chat_ws, wechat);
        assert!(
            grown_qq.w >= 950,
            "QQ must grow rightward freely past WeChat min_w: {grown_qq:?}"
        );
        assert!(grown_qq.x + grown_qq.w as i32 <= shrunk_wc.x);
    }

    #[test]
    fn issue_108_focus_direction_clears_fullscreen_and_maximized_presentation() {
        let vp = LogicalViewport::new(1600, 1000, 1.0);
        let mut ws = WorkspaceState::new(
            WorkspaceId::new("ws_01"),
            "1",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("eDP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ws.dwindle.config.outer_gap = 0;
        ws.dwindle.config.inner_gap = 0;
        let left = WindowId::new(1, 1);
        let right = WindowId::new(2, 1);
        ws.insert_window(left, false, None, None, None, None, false, true, 0);
        ws.insert_window(
            right,
            false,
            None,
            None,
            None,
            Some(LogicalPoint {
                x: 1400.0,
                y: 500.0,
            }),
            false,
            true,
            1,
        );

        assert!(ws.toggle_fullscreen(left));
        assert_eq!(ws.fullscreen_window(), Some(left));
        assert_eq!(ws.focus_direction(CardinalDir::Right, 2), Some(right));
        assert_eq!(ws.fullscreen_window(), None);
        assert_eq!(ws.active_window(), Some(right));
        assert_eq!(ws.compute_visible_geometries().len(), 2);

        assert!(ws.toggle_maximized(right));
        assert_eq!(ws.maximized_window(), Some(right));
        assert_eq!(ws.focus_direction(CardinalDir::Left, 3), Some(left));
        assert_eq!(ws.maximized_window(), None);
        assert_eq!(ws.active_window(), Some(left));

        // Floating window in fullscreen exits presentation on directional focus toward tiled window
        let float_win = WindowId::new(3, 1);
        ws.insert_window(
            float_win,
            true,
            None,
            None,
            Some((400, 300)),
            None,
            false,
            true,
            4,
        );
        assert!(ws.toggle_fullscreen(float_win));
        assert_eq!(ws.fullscreen_window(), Some(float_win));
        let next = ws.focus_direction(CardinalDir::Left, 5);
        assert_eq!(ws.fullscreen_window(), None);
        assert!(next.is_some_and(|w| w != float_win));
    }

    #[test]
    fn floating_windows_stay_visible_and_interactive_above_maximized_window() {
        let vp = LogicalViewport::new(1920, 1080, 1.0).with_work_area_zone(0, 40, 1920, 1040);
        let mut ws = WorkspaceState::new(
            WorkspaceId::new("ws_01"),
            "1",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("DP-1")),
            LayoutMode::Dwindle,
            0,
        );
        ws.dwindle.config.outer_gap = 8;

        let tiled1 = WindowId::new(1, 1);
        let tiled2 = WindowId::new(2, 1);
        let float_existing = WindowId::new(3, 1);
        ws.insert_window(tiled1, false, None, None, None, None, false, true, 0);
        ws.insert_window(tiled2, false, None, None, None, None, false, true, 1);
        let existing_rect = LogicalRect::new(200, 200, 500, 400);
        ws.insert_window(
            float_existing,
            true,
            Some(existing_rect),
            None,
            None,
            None,
            false,
            true,
            2,
        );

        assert!(ws.toggle_maximized(tiled1));
        assert!(ws.is_maximized(tiled1));
        let max_rect = ws.maximized_rect();

        let expected = vec![
            (tiled1, max_rect, false),
            (float_existing, existing_rect, true),
        ];
        assert_eq!(ws.compute_animation_target_geometries(), expected);
        assert_eq!(ws.compute_visible_geometries(), expected);
        assert_eq!(ws.compute_visible_geometries_at(10), expected);

        // Opening a new floating window while `tiled1` is maximized keeps it visible on top.
        let float_new = WindowId::new(4, 1);
        let new_rect = LogicalRect::new(400, 300, 600, 360);
        ws.insert_window(
            float_new,
            true,
            Some(new_rect),
            None,
            None,
            None,
            false,
            true,
            11,
        );
        assert!(ws.is_maximized(tiled1));
        assert_eq!(
            ws.compute_visible_geometries(),
            vec![
                (tiled1, max_rect, false),
                (float_existing, existing_rect, true),
                (float_new, new_rect, true),
            ]
        );

        // Activating/clicking the lower floating window raises it and preserves `Maximized` underneath.
        assert!(ws.activate_window(float_existing, 12));
        assert_eq!(ws.active_window(), Some(float_existing));
        assert!(ws.is_maximized(tiled1));
        assert_eq!(
            ws.compute_visible_geometries(),
            vec![
                (tiled1, max_rect, false),
                (float_new, new_rect, true),
                (float_existing, existing_rect, true),
            ]
        );

        // Activating a tiled sibling clears `Maximized`.
        assert!(ws.activate_window(tiled2, 13));
        assert!(!ws.is_maximized(tiled1));
        assert_eq!(ws.maximized_window(), None);
        assert_eq!(ws.active_window(), Some(tiled2));
    }

    #[test]
    fn scrolling_insert_window_with_column_width_honors_default_width() {
        let vp = LogicalViewport::new(1600, 900, 1.0).with_work_area_zone(0, 0, 1600, 900);
        let mut ws = WorkspaceState::new(
            WorkspaceId::new("ws_01"),
            "1",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("DP-1")),
            LayoutMode::Scrolling,
            0,
        );
        ws.scrolling.config.outer_gap = 0;
        ws.scrolling.config.inner_gap = 0;

        let win = WindowId::new(1, 1);
        let floated = ws.insert_window_with_column_width(
            win,
            false,
            None,
            None,
            None,
            None,
            false,
            true,
            Some(PresetColumnWidth::Fixed(720)),
            0,
        );
        assert!(!floated);
        let targets = ws.compute_animation_target_geometries();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].1.w, 720);
    }

    #[test]
    fn issue_143_floating_min_size_expansion_and_toggle_floating_fit_within_work_area() {
        let vp = LogicalViewport::new(1440, 900, 1.0).with_work_area_zone(0, 32, 1440, 868);
        let mut ws = WorkspaceState::new(
            WorkspaceId::new("ws_01"),
            "1",
            SeatId::new("seat0"),
            vp,
            PresentationTarget::Physical(OutputId::new("DP-1")),
            LayoutMode::Dwindle,
            0,
        );

        let w1 = WindowId::new(1, 1);
        let qq = WindowId::new(2, 1);
        ws.insert_window(w1, false, None, None, None, None, false, true, 0);
        ws.insert_window(qq, false, None, None, None, None, false, true, 1);
        assert!(ws.set_size_hints(qq, SizeHints::new(1100, 650, 0, 0)));

        // Toggling QQ to floating with a smaller initial preferred size must still open at least
        // `min_size` (1100x650) inside the work area.
        assert_eq!(
            ws.toggle_floating(qq, Some((700, 500)), None, 2),
            Some(true)
        );
        let float_rect = ws.floating.rect_of(qq).expect("qq floating rect");
        assert!(
            float_rect.w >= 1100 && float_rect.h >= 650,
            "rect={float_rect:?}"
        );
        assert!(ws.ensure_floating_min_outer_size(qq, 1104, 654));
        let outer = ws.floating.rect_of(qq).expect("expanded qq rect");
        assert!(outer.w >= 1104 && outer.h >= 654);
        assert!(outer.x >= 0 && outer.x + outer.w as i32 <= 1440);
        assert!(outer.y >= 32 && outer.y + outer.h as i32 <= 900);
    }
}

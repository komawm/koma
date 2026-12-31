//! Drawing tablet (`zwp_tablet_manager_v2`) device lifecycle, output mapping,
//! native tool event dispatch, and pointer fallback for non-tablet clients.

use std::collections::{BTreeSet, HashMap};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, ButtonState, Event as InputEventTrait, InputBackend, InputTime,
        TabletToolButtonEvent, TabletToolDescriptor, TabletToolEvent, TabletToolProximityEvent,
        TabletToolTipEvent, TabletToolTipState,
    },
    input::tablet::{
        Tablet, TabletDescriptor, TabletSeatTrait as _,
        tool::{self, TabletToolHandle},
    },
    output::Output,
    reexports::wayland_server::{Resource as _, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, SERIAL_COUNTER},
};

use crate::pointer_grabs::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE};
use crate::state::KomaState;

/// Linux `input-event-codes.h` barrel button codes for stylus tools.
pub(crate) const BTN_STYLUS3: u32 = 0x149;
pub(crate) const BTN_STYLUS: u32 = 0x14b;
pub(crate) const BTN_STYLUS2: u32 = 0x14c;

/// Per-tool fallback pointer button ownership, tagged with the tablet device that initiated it.
#[derive(Debug, Default, Clone)]
pub struct TabletToolFallback {
    pub tablet: Option<TabletDescriptor>,
    pub tip_button_down: bool,
    pub emulated_buttons: BTreeSet<u32>,
}

/// Tracks emulated `wl_pointer` buttons pressed as a fallback for non-tablet clients per tool so
/// releases are scoped to the owning device/tool and shared buttons are not released prematurely.
#[derive(Debug, Default, Clone)]
pub struct TabletPointerFallbackState {
    pub tools: HashMap<TabletToolDescriptor, TabletToolFallback>,
}

impl TabletPointerFallbackState {
    #[must_use]
    pub fn tool_has_fallback_tip_down(&self, tool_desc: &TabletToolDescriptor) -> bool {
        self.tools.get(tool_desc).is_some_and(|t| t.tip_button_down)
    }

    #[must_use]
    fn any_tool_holds_button(&self, button: u32) -> bool {
        self.tools.values().any(|t| {
            (button == BTN_LEFT && t.tip_button_down) || t.emulated_buttons.contains(&button)
        })
    }
}

/// Maps a Linux stylus barrel button code to a fallback `wl_pointer` button code.
#[must_use]
fn map_stylus_button_to_pointer(button: u32) -> Option<u32> {
    match button {
        BTN_STYLUS => Some(BTN_RIGHT),
        BTN_STYLUS2 => Some(BTN_MIDDLE),
        BTN_STYLUS3 => Some(BTN_SIDE),
        _ => None,
    }
}

/// Extracts a Smithay [`tool::AxisFrame`] containing only axes updated by `event`.
fn tablet_axis_frame<B, E>(event: &E) -> tool::AxisFrame
where
    B: InputBackend,
    E: TabletToolEvent<B>,
{
    tool::AxisFrame {
        pressure: event.pressure_has_changed().then(|| event.pressure()),
        distance: event.distance_has_changed().then(|| event.distance()),
        tilt: event.tilt_has_changed().then(|| event.tilt()),
        rotation: event.rotation_has_changed().then(|| event.rotation()),
        slider: event.slider_has_changed().then(|| event.slider_position()),
        wheel: event
            .wheel_has_changed()
            .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
    }
}

impl KomaState {
    /// Resolves the target enabled output for a drawing tablet or absolute pointer device:
    /// 1. Per-device `koma.device({ name = ..., map_to_output = ... })` (exact or ASCII-icase).
    /// 2. Global `koma.input({ tablet = { map_to_output = ... } })`.
    /// 3. Fallback to enabled focused output, primary output, or first connected enabled output.
    #[must_use]
    pub fn resolve_tablet_output(&self, dev_name: &str) -> Option<Output> {
        let reg = self.lua_sandbox.config_snapshot();
        let mapped_output_id = reg
            .devices
            .iter()
            .find(|d| !d.name.is_empty() && d.name == dev_name)
            .or_else(|| {
                reg.devices
                    .iter()
                    .find(|d| !d.name.is_empty() && d.name.eq_ignore_ascii_case(dev_name))
            })
            .and_then(|d| d.map_to_output.as_ref())
            .or(reg.input.tablet.map_to_output.as_ref());

        mapped_output_id
            .and_then(|out_id| self.available_output(out_id.as_str()))
            .or_else(|| {
                self.focused_output()
                    .filter(|o| self.available_output(&o.name()).is_some())
            })
            .or_else(|| {
                self.primary_output()
                    .filter(|o| self.available_output(&o.name()).is_some())
            })
            .or_else(|| {
                self.all_outputs()
                    .into_iter()
                    .find(|o| self.available_output(&o.name()).is_some())
            })
    }

    /// Maps an absolute position event (drawing tablet or absolute pointer) into global logical
    /// compositor coordinates on the output chosen by [`Self::resolve_tablet_output`].
    #[must_use]
    pub fn resolve_tablet_position<B, E>(&self, event: &E) -> Option<Point<f64, Logical>>
    where
        B: InputBackend,
        B::Device: smithay::backend::input::Device,
        E: InputEventTrait<B> + AbsolutePositionEvent<B>,
    {
        let dev_name = smithay::backend::input::Device::name(&event.device());
        let target_output = self.resolve_tablet_output(&dev_name)?;
        let out_geo = self.output_logical_rect(&target_output);
        let pos = event.position_transformed(out_geo.size) + out_geo.loc.to_f64();
        Some(pos)
    }

    /// Registers a graphics tablet device on the host seat and advertises it via `zwp_tablet_v2`.
    pub fn handle_tablet_device_added(&mut self, desc: &TabletDescriptor) {
        self.seat
            .tablet_seat()
            .add_wp_tablet(&self.display_handle, desc);
    }

    /// Releases fallback pointer buttons owned by `desc` and removes the tablet from the host seat.
    /// Clears all tools when the last tablet is removed.
    pub fn handle_tablet_device_removed(
        &mut self,
        desc: &TabletDescriptor,
        time: InputTime,
        is_bare_metal_tty: bool,
    ) {
        self.release_tablet_pointer_fallback_for_device(desc, time, is_bare_metal_tty);
        let tablet_seat = self.seat.tablet_seat();
        tablet_seat.remove_tablet(desc);
        if tablet_seat.count_tablets() == 0 {
            tablet_seat.clear_tools();
        }
    }

    /// Terminates active native tablet grabs and drops fallback bookkeeping on session lock so
    /// pre-lock clients never keep receiving pen motion/axis data after locking.
    pub fn clear_tablet_inputs_for_lock(&mut self, time: InputTime) {
        self.tablet_pointer_fallback.tools.clear();
        let tools: Vec<TabletToolHandle<Self>> =
            self.seat.tablet_seat().get_tools().into_values().collect();
        for tool in tools {
            if tool.current_tablet().is_some() {
                tool.proximity_out(
                    self,
                    &tool::ProximityOutEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );
                tool.frame(self, time);
            }
        }
    }

    /// Returns `true` when the surface's client has bound at least one `zwp_tablet_tool_v2`
    /// instance for `tool`.
    fn surface_supports_tablet_tool(
        &self,
        under: &Option<(WlSurface, Point<f64, Logical>)>,
        tool: &TabletToolHandle<Self>,
    ) -> bool {
        under
            .as_ref()
            .and_then(|(surface, _)| self.display_handle.get_client(surface.id()).ok())
            .is_some_and(|client| tool.client_tools(&client).next().is_some())
    }

    /// Releases a single fallback pointer button on `tool_desc`, emitting `Released` to the
    /// pointer only when no other tool still holds that same button.
    fn release_fallback_button_for_tool(
        &mut self,
        tool_desc: &TabletToolDescriptor,
        button: u32,
        time: InputTime,
        is_bare_metal_tty: bool,
    ) {
        let removed = if let Some(entry) = self.tablet_pointer_fallback.tools.get_mut(tool_desc) {
            let was_held = if button == BTN_LEFT {
                std::mem::take(&mut entry.tip_button_down)
            } else {
                entry.emulated_buttons.remove(&button)
            };
            if !entry.tip_button_down && entry.emulated_buttons.is_empty() {
                self.tablet_pointer_fallback.tools.remove(tool_desc);
            }
            was_held
        } else {
            false
        };

        if removed && !self.tablet_pointer_fallback.any_tool_holds_button(button) {
            crate::keybind_dispatcher::process_pointer_button_event(
                self,
                button,
                ButtonState::Released,
                time,
                is_bare_metal_tty,
            );
        }
    }

    /// Releases all emulated `wl_pointer` buttons owned by `tool_desc`.
    pub fn release_tablet_pointer_fallback_for_tool(
        &mut self,
        tool_desc: &TabletToolDescriptor,
        time: InputTime,
        is_bare_metal_tty: bool,
    ) {
        let Some(entry) = self.tablet_pointer_fallback.tools.remove(tool_desc) else {
            return;
        };
        if entry.tip_button_down && !self.tablet_pointer_fallback.any_tool_holds_button(BTN_LEFT) {
            crate::keybind_dispatcher::process_pointer_button_event(
                self,
                BTN_LEFT,
                ButtonState::Released,
                time,
                is_bare_metal_tty,
            );
        }
        for btn in entry.emulated_buttons {
            if !self.tablet_pointer_fallback.any_tool_holds_button(btn) {
                crate::keybind_dispatcher::process_pointer_button_event(
                    self,
                    btn,
                    ButtonState::Released,
                    time,
                    is_bare_metal_tty,
                );
            }
        }
    }

    /// Releases all emulated `wl_pointer` buttons owned by tools on `tablet_desc`.
    pub fn release_tablet_pointer_fallback_for_device(
        &mut self,
        tablet_desc: &TabletDescriptor,
        time: InputTime,
        is_bare_metal_tty: bool,
    ) {
        let owned_tools: Vec<TabletToolDescriptor> = self
            .tablet_pointer_fallback
            .tools
            .iter()
            .filter(|(_, entry)| entry.tablet.as_ref() == Some(tablet_desc))
            .map(|(tool_desc, _)| tool_desc.clone())
            .collect();
        for tool_desc in owned_tools {
            self.release_tablet_pointer_fallback_for_tool(&tool_desc, time, is_bare_metal_tty);
        }
    }

    /// Releases all emulated `wl_pointer` buttons across all tablet tools (e.g. before opening
    /// the keybind overlay scrim so releases still reach clients).
    pub fn release_all_tablet_pointer_fallback_buttons(
        &mut self,
        time: InputTime,
        is_bare_metal_tty: bool,
    ) {
        let all_tools: Vec<TabletToolDescriptor> =
            self.tablet_pointer_fallback.tools.keys().cloned().collect();
        for tool_desc in all_tools {
            self.release_tablet_pointer_fallback_for_tool(&tool_desc, time, is_bare_metal_tty);
        }
    }

    fn ensure_tablet_and_tool<B, E>(&mut self, event: &E) -> (Tablet, TabletToolHandle<Self>)
    where
        B: InputBackend,
        B::Device: smithay::backend::input::Device,
        E: InputEventTrait<B> + TabletToolEvent<B>,
    {
        let display_handle = self.display_handle.clone();
        let tablet_seat = self.seat.tablet_seat();
        let tablet_desc = TabletDescriptor::from(&event.device());
        let tablet = tablet_seat
            .get_tablet(&tablet_desc)
            .unwrap_or_else(|| tablet_seat.add_wp_tablet(&display_handle, &tablet_desc));
        let tool_desc = event.tool();
        let tool = tablet_seat
            .get_tool(&tool_desc)
            .unwrap_or_else(|| tablet_seat.add_wp_tool(self, &display_handle, &tool_desc));
        (tablet, tool)
    }

    /// Keeps the compositor cursor, `wl_pointer` fallback, and `follow_mouse` policy synchronized
    /// with tablet tool position.
    fn sync_tablet_cursor_and_pointer(
        &mut self,
        pos: Point<f64, Logical>,
        under: &Option<(WlSurface, Point<f64, Logical>)>,
        tool: &TabletToolHandle<Self>,
        time: InputTime,
    ) {
        // 1. Active fallback tip drag always routes to `wl_pointer`.
        if self
            .tablet_pointer_fallback
            .tool_has_fallback_tip_down(tool.descriptor())
        {
            self.handle_pointer_absolute_motion(pos, time);
            return;
        }

        // 2. Active native tablet grab (`DownGrab`): move cursor only; do not steal hover focus
        //    or route motion through `wl_pointer` while the stroke is grabbed on its target.
        if tool.is_grabbed() {
            self.pointer_location = self.clamp_pointer_to_outputs(pos);
            self.queue_redraw();
            return;
        }

        // 3. Hovering over a non-tablet surface falls back to `wl_pointer`.
        if !self.surface_supports_tablet_tool(under, tool) {
            self.handle_pointer_absolute_motion(pos, time);
            return;
        }

        // 4. Ungrabbed hover over a tablet-aware surface.
        let clamped = self.clamp_pointer_to_outputs(pos);
        self.pointer_location = clamped;

        if !self.is_locked_or_abandoned() {
            if let Some(new_output) = self.output_at_point(clamped) {
                let new_name = new_output.name();
                if self.focused_output_name.as_deref() != Some(new_name.as_str()) {
                    self.focused_output_name = Some(new_name.clone());
                    self.active_ws_id = self.active_workspace_for_output(&new_name);
                }
            }

            let needs_pointer_clear = self
                .pointer_handle()
                .is_some_and(|p| p.current_focus().is_some() && !p.is_grabbed());
            if needs_pointer_clear {
                let serial = SERIAL_COUNTER.next_serial();
                self.with_pointer_dispatch(|state, pointer| {
                    pointer.motion(
                        state,
                        None,
                        &smithay::input::pointer::MotionEvent {
                            location: clamped,
                            serial,
                            time,
                        },
                    );
                    pointer.frame(state);
                });
            }
            let hit = self.hit_test_target(clamped);
            self.follow_pointer_focus(hit.as_ref(), clamped);
        }

        self.queue_redraw();
    }

    fn update_tablet_tool<B, E>(&mut self, event: &E, send_frame: bool, _is_bare_metal_tty: bool)
    where
        B: InputBackend,
        B::Device: smithay::backend::input::Device,
        E: InputEventTrait<B> + TabletToolEvent<B>,
    {
        self.reconcile_session_lock();
        self.notify_user_activity();
        let Some(pos) = self.resolve_tablet_position::<B, _>(event) else {
            return;
        };

        if self.keybind_overlay_is_open() && !self.is_locked_or_abandoned() {
            self.pointer_location = self.clamp_pointer_to_outputs(pos);
            self.queue_redraw();
            return;
        }

        let (tablet, tool) = self.ensure_tablet_and_tool::<B, _>(event);
        let under = self.surface_under(pos);
        let serial = SERIAL_COUNTER.next_serial();
        let time = event.time();
        let frame = tablet_axis_frame::<B, _>(event);

        // Defensively enter proximity if we received axis/tip before a proximity_in event
        // (e.g. startup or VT switch with the pen already hovering).
        if tool.current_tablet().is_none() {
            tool.proximity_in(
                self,
                under.clone(),
                tablet,
                &tool::ProximityInEvent {
                    location: pos,
                    axis: Some(frame.clone()),
                    serial,
                    time,
                },
            );
        } else {
            tool.motion(
                self,
                under.clone(),
                &tool::MotionEvent {
                    location: pos,
                    serial,
                    time,
                },
            );
            tool.axis(self, frame);
        }

        if send_frame {
            tool.frame(self, time);
        }

        self.sync_tablet_cursor_and_pointer(pos, &under, &tool, time);
    }

    /// Handles a `TabletToolProximity` event.
    pub fn handle_tablet_tool_proximity<B>(
        &mut self,
        event: B::TabletToolProximityEvent,
        is_bare_metal_tty: bool,
    ) where
        B: InputBackend,
        B::Device: smithay::backend::input::Device,
    {
        self.reconcile_session_lock();
        self.notify_user_activity();
        let time = event.time();
        let serial = SERIAL_COUNTER.next_serial();

        if self.keybind_overlay_is_open() && !self.is_locked_or_abandoned() {
            if let Some(pos) = self.resolve_tablet_position::<B, _>(&event) {
                self.pointer_location = self.clamp_pointer_to_outputs(pos);
            }
            if matches!(event.state(), smithay::backend::input::ProximityState::Out) {
                let tool_desc = event.tool();
                if let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc)
                    && tool.current_tablet().is_some()
                {
                    tool.proximity_out(self, &tool::ProximityOutEvent { serial, time });
                    tool.frame(self, time);
                }
            }
            self.queue_redraw();
            return;
        }

        match event.state() {
            smithay::backend::input::ProximityState::In => {
                let Some(pos) = self.resolve_tablet_position::<B, _>(&event) else {
                    return;
                };
                let (tablet, tool) = self.ensure_tablet_and_tool::<B, _>(&event);
                let under = self.surface_under(pos);
                let frame = tablet_axis_frame::<B, _>(&event);
                tool.proximity_in(
                    self,
                    under.clone(),
                    tablet,
                    &tool::ProximityInEvent {
                        location: pos,
                        axis: Some(frame),
                        serial,
                        time,
                    },
                );
                tool.frame(self, time);
                self.sync_tablet_cursor_and_pointer(pos, &under, &tool, time);
            }
            smithay::backend::input::ProximityState::Out => {
                let tool_desc = event.tool();
                self.release_tablet_pointer_fallback_for_tool(&tool_desc, time, is_bare_metal_tty);
                if let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc)
                    && tool.current_tablet().is_some()
                {
                    tool.proximity_out(self, &tool::ProximityOutEvent { serial, time });
                    tool.frame(self, time);
                }
                self.queue_redraw();
            }
        }
    }

    /// Handles a `TabletToolAxis` event.
    pub fn handle_tablet_tool_axis<B>(
        &mut self,
        event: B::TabletToolAxisEvent,
        is_bare_metal_tty: bool,
    ) where
        B: InputBackend,
        B::Device: smithay::backend::input::Device,
    {
        self.update_tablet_tool::<B, _>(&event, true, is_bare_metal_tty);
    }

    /// Handles a `TabletToolTip` event (down / up).
    pub fn handle_tablet_tool_tip<B>(
        &mut self,
        event: B::TabletToolTipEvent,
        is_bare_metal_tty: bool,
    ) where
        B: InputBackend,
        B::Device: smithay::backend::input::Device,
    {
        self.reconcile_session_lock();
        self.notify_user_activity();
        let time = event.time();
        let serial = SERIAL_COUNTER.next_serial();
        let tool_desc = event.tool();

        if self.keybind_overlay_is_open() && !self.is_locked_or_abandoned() {
            if event.tip_state() == TabletToolTipState::Down {
                self.dismiss_keybind_overlay();
            } else if let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc)
                && tool.current_tablet().is_some()
                && tool.is_grabbed()
            {
                tool.up(self, &tool::UpEvent { serial, time });
                tool.frame(self, time);
            }
            return;
        }

        match event.tip_state() {
            TabletToolTipState::Down => {
                // Deliver updated coordinates/pressure/tilt before `down`.
                self.update_tablet_tool::<B, _>(&event, false, is_bare_metal_tty);
                let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc) else {
                    return;
                };
                let pos = self
                    .resolve_tablet_position::<B, _>(&event)
                    .unwrap_or(self.pointer_location);
                let under = self.surface_under(pos);
                if self.surface_supports_tablet_tool(&under, &tool) {
                    if !self.is_locked_or_abandoned() && !tool.is_grabbed() {
                        self.handle_pointer_button_focus(pos);
                    }
                    tool.down(self, &tool::DownEvent { serial, time });
                    tool.frame(self, time);
                } else {
                    tool.down(self, &tool::DownEvent { serial, time });
                    tool.frame(self, time);
                    let entry = self
                        .tablet_pointer_fallback
                        .tools
                        .entry(tool_desc)
                        .or_default();
                    entry.tablet = Some(TabletDescriptor::from(&event.device()));
                    entry.tip_button_down = true;
                    crate::keybind_dispatcher::process_pointer_button_event(
                        self,
                        BTN_LEFT,
                        ButtonState::Pressed,
                        time,
                        is_bare_metal_tty,
                    );
                }
                self.queue_redraw();
            }
            TabletToolTipState::Up => {
                if let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc)
                    && tool.current_tablet().is_some()
                    && tool.is_grabbed()
                {
                    tool.up(self, &tool::UpEvent { serial, time });
                }
                self.release_fallback_button_for_tool(
                    &tool_desc,
                    BTN_LEFT,
                    time,
                    is_bare_metal_tty,
                );
                self.update_tablet_tool::<B, _>(&event, false, is_bare_metal_tty);
                if let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc) {
                    tool.frame(self, time);
                }
                self.queue_redraw();
            }
        }
    }

    /// Handles a `TabletToolButton` event (barrel buttons).
    pub fn handle_tablet_tool_button<B>(
        &mut self,
        event: B::TabletToolButtonEvent,
        is_bare_metal_tty: bool,
    ) where
        B: InputBackend,
        B::Device: smithay::backend::input::Device,
    {
        self.reconcile_session_lock();
        self.notify_user_activity();
        let button = event.button();
        let btn_state = event.button_state();
        let time = event.time();
        let tool_desc = event.tool();
        let fallback_btn = map_stylus_button_to_pointer(button);

        if self.keybind_overlay_is_open() && !self.is_locked_or_abandoned() {
            if btn_state == ButtonState::Released
                && let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc)
                && tool.current_tablet().is_some()
            {
                let serial = SERIAL_COUNTER.next_serial();
                tool.button(
                    self,
                    &tool::ButtonEvent {
                        serial,
                        button,
                        state: btn_state,
                        time,
                    },
                );
                tool.frame(self, time);
            }
            return;
        }

        if let Some(tool) = self.seat.tablet_seat().get_tool(&tool_desc) {
            let serial = SERIAL_COUNTER.next_serial();
            tool.button(
                self,
                &tool::ButtonEvent {
                    serial,
                    button,
                    state: btn_state,
                    time,
                },
            );
            tool.frame(self, time);

            match btn_state {
                ButtonState::Pressed => {
                    let target = if tool.is_grabbed() {
                        tool.grab_start_data().and_then(|d| d.focus)
                    } else {
                        tool.current_location()
                            .and_then(|loc| self.surface_under(loc))
                    };
                    if !self.surface_supports_tablet_tool(&target, &tool)
                        && let Some(ptr_btn) = fallback_btn
                    {
                        let entry = self
                            .tablet_pointer_fallback
                            .tools
                            .entry(tool_desc)
                            .or_default();
                        entry.tablet = Some(TabletDescriptor::from(&event.device()));
                        entry.emulated_buttons.insert(ptr_btn);
                        crate::keybind_dispatcher::process_pointer_button_event(
                            self,
                            ptr_btn,
                            ButtonState::Pressed,
                            time,
                            is_bare_metal_tty,
                        );
                    }
                }
                ButtonState::Released => {
                    if let Some(ptr_btn) = fallback_btn {
                        self.release_fallback_button_for_tool(
                            &tool_desc,
                            ptr_btn,
                            time,
                            is_bare_metal_tty,
                        );
                    }
                }
            }
        }
        self.queue_redraw();
    }
}

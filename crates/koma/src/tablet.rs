//! Drawing tablet (`zwp_tablet_manager_v2`) device lifecycle, output mapping,
//! native tool event dispatch, and pointer fallback for non-tablet clients.

use std::collections::BTreeSet;

use smithay::{
    backend::input::{
        AbsolutePositionEvent, ButtonState, Event as InputEventTrait, InputBackend, InputTime,
        TabletToolButtonEvent, TabletToolEvent, TabletToolProximityEvent, TabletToolTipEvent,
        TabletToolTipState,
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

/// Tracks emulated `wl_pointer` buttons pressed as a fallback for non-tablet clients so they
/// are always released on tip up, button release, proximity out, or device removal.
#[derive(Debug, Default, Clone)]
pub struct TabletPointerFallbackState {
    pub tip_button_down: bool,
    pub emulated_buttons: BTreeSet<u32>,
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
    /// Resolves the target output for a drawing tablet or absolute pointer device:
    /// 1. Per-device `koma.device({ name = ..., map_to_output = ... })` (exact or ASCII-icase).
    /// 2. Global `koma.input({ tablet = { map_to_output = ... } })`.
    /// 3. Fallback to focused output, primary output, or first connected output.
    #[must_use]
    pub fn resolve_tablet_output(&self, dev_name: &str) -> Option<Output> {
        let reg = self.lua_sandbox.config_snapshot();
        let outputs = self.all_outputs();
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
            .and_then(|out_id| {
                outputs
                    .iter()
                    .find(|o| o.name() == out_id.as_str())
                    .cloned()
            })
            .or_else(|| self.focused_output())
            .or_else(|| self.primary_output())
            .or_else(|| outputs.into_iter().next())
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

    /// Releases any held fallback pointer buttons and removes a graphics tablet from the host seat.
    /// Clears all tools when the last tablet is removed.
    pub fn handle_tablet_device_removed(
        &mut self,
        desc: &TabletDescriptor,
        time: InputTime,
        is_bare_metal_tty: bool,
    ) {
        self.release_tablet_pointer_fallback_buttons(time, is_bare_metal_tty);
        let tablet_seat = self.seat.tablet_seat();
        tablet_seat.remove_tablet(desc);
        if tablet_seat.count_tablets() == 0 {
            tablet_seat.clear_tools();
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

    /// Releases all emulated `wl_pointer` buttons currently held by the tablet fallback state.
    pub fn release_tablet_pointer_fallback_buttons(
        &mut self,
        time: InputTime,
        is_bare_metal_tty: bool,
    ) {
        if std::mem::take(&mut self.tablet_pointer_fallback.tip_button_down) {
            crate::keybind_dispatcher::process_pointer_button_event(
                self,
                BTN_LEFT,
                ButtonState::Released,
                time,
                is_bare_metal_tty,
            );
        }
        let buttons: Vec<u32> = std::mem::take(&mut self.tablet_pointer_fallback.emulated_buttons)
            .into_iter()
            .collect();
        for btn in buttons {
            crate::keybind_dispatcher::process_pointer_button_event(
                self,
                btn,
                ButtonState::Released,
                time,
                is_bare_metal_tty,
            );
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
        if self.tablet_pointer_fallback.tip_button_down
            || !self.surface_supports_tablet_tool(under, tool)
        {
            self.handle_pointer_absolute_motion(pos, time);
            return;
        }

        let clamped = self.clamp_pointer_to_outputs(pos);
        self.pointer_location = clamped;

        if !self.is_locked_or_abandoned() && !tool.is_grabbed() {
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
                self.release_tablet_pointer_fallback_buttons(time, is_bare_metal_tty);
                if let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool())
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
                self.release_tablet_pointer_fallback_buttons(time, is_bare_metal_tty);
                if let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool())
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

        if self.keybind_overlay_is_open() && !self.is_locked_or_abandoned() {
            if event.tip_state() == TabletToolTipState::Down {
                self.dismiss_keybind_overlay();
            } else {
                self.release_tablet_pointer_fallback_buttons(time, is_bare_metal_tty);
            }
            return;
        }

        match event.tip_state() {
            TabletToolTipState::Down => {
                // Deliver updated coordinates/pressure/tilt before `down`.
                self.update_tablet_tool::<B, _>(&event, false, is_bare_metal_tty);
                let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool()) else {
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
                    self.tablet_pointer_fallback.tip_button_down = true;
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
                let tool = self.seat.tablet_seat().get_tool(&event.tool());
                if let Some(tool) = tool.as_ref()
                    && tool.current_tablet().is_some()
                {
                    tool.up(self, &tool::UpEvent { serial, time });
                }
                if std::mem::take(&mut self.tablet_pointer_fallback.tip_button_down) {
                    crate::keybind_dispatcher::process_pointer_button_event(
                        self,
                        BTN_LEFT,
                        ButtonState::Released,
                        time,
                        is_bare_metal_tty,
                    );
                }
                self.update_tablet_tool::<B, _>(&event, false, is_bare_metal_tty);
                if let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool()) {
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
        let fallback_btn = map_stylus_button_to_pointer(button);

        if self.keybind_overlay_is_open() && !self.is_locked_or_abandoned() {
            if btn_state == ButtonState::Released
                && let Some(ptr_btn) = fallback_btn
                && self
                    .tablet_pointer_fallback
                    .emulated_buttons
                    .remove(&ptr_btn)
            {
                crate::keybind_dispatcher::process_pointer_button_event(
                    self,
                    ptr_btn,
                    ButtonState::Released,
                    time,
                    is_bare_metal_tty,
                );
            }
            return;
        }

        if let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool()) {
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
                    let under = self.surface_under(self.pointer_location);
                    if !self.surface_supports_tablet_tool(&under, &tool)
                        && let Some(ptr_btn) = fallback_btn
                    {
                        self.tablet_pointer_fallback
                            .emulated_buttons
                            .insert(ptr_btn);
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
                    if let Some(ptr_btn) = fallback_btn
                        && self
                            .tablet_pointer_fallback
                            .emulated_buttons
                            .remove(&ptr_btn)
                    {
                        crate::keybind_dispatcher::process_pointer_button_event(
                            self,
                            ptr_btn,
                            ButtonState::Released,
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

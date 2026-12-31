//! Integration tests for `zwp_tablet_manager_v2`, pointer fallback, and `input.tablet` mapping.

use std::os::unix::net::UnixStream;
use std::sync::Arc;

use smithay::backend::input::{
    AbsolutePositionEvent, ButtonState, Device, DeviceCapability, Event as InputEventTrait,
    InputBackend, InputTime, PointerMotionAbsoluteEvent, ProximityState, TabletToolAxisEvent,
    TabletToolButtonEvent, TabletToolCapabilities, TabletToolDescriptor, TabletToolEvent,
    TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState, TabletToolType, UnusedEvent,
};
use smithay::input::tablet::TabletDescriptor;
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2, zwp_tablet_v2,
};
use smithay::reexports::wayland_server::Display;
use smithay::utils::Transform;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
};

use super::*;
use crate::pointer_grabs::{BTN_LEFT, BTN_RIGHT};
use crate::tablet::BTN_STYLUS;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TestTabletDevice {
    name: String,
    usb_id: Option<(u32, u32)>,
}

impl Default for TestTabletDevice {
    fn default() -> Self {
        Self {
            name: "Test Tablet".to_owned(),
            usb_id: Some((0x056a, 0x037a)),
        }
    }
}

impl Device for TestTabletDevice {
    fn id(&self) -> String {
        self.name.clone()
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn has_capability(&self, capability: DeviceCapability) -> bool {
        capability == DeviceCapability::TabletTool
    }

    fn usb_id(&self) -> Option<(u32, u32)> {
        self.usb_id
    }

    fn syspath(&self) -> Option<std::path::PathBuf> {
        Some(std::path::PathBuf::from("/sys/devices/virtual/input/test"))
    }
}

fn default_tool_desc() -> TabletToolDescriptor {
    TabletToolDescriptor {
        tool_type: TabletToolType::Pen,
        hardware_serial: 0x1234_5678,
        hardware_id_wacom: 0x037a,
        capabilities: TabletToolCapabilities::PRESSURE | TabletToolCapabilities::TILT,
    }
}

#[derive(Clone, Debug)]
struct TestTabletEvent {
    device: TestTabletDevice,
    tool: TabletToolDescriptor,
    x: f64,
    y: f64,
    pressure: Option<f64>,
    tilt: Option<(f64, f64)>,
    proximity: ProximityState,
    tip: TabletToolTipState,
    button: u32,
    button_state: ButtonState,
    time_ms: u32,
}

impl TestTabletEvent {
    fn new(device: TestTabletDevice, x: f64, y: f64, time_ms: u32) -> Self {
        Self {
            device,
            tool: default_tool_desc(),
            x,
            y,
            pressure: None,
            tilt: None,
            proximity: ProximityState::In,
            tip: TabletToolTipState::Up,
            button: 0,
            button_state: ButtonState::Released,
            time_ms,
        }
    }
}

impl InputEventTrait<TestTabletBackend> for TestTabletEvent {
    fn time(&self) -> InputTime {
        InputTime::from_millis(self.time_ms)
    }

    fn device(&self) -> TestTabletDevice {
        self.device.clone()
    }
}

impl AbsolutePositionEvent<TestTabletBackend> for TestTabletEvent {
    fn x(&self) -> f64 {
        self.x
    }

    fn y(&self) -> f64 {
        self.y
    }

    fn x_transformed(&self, width: i32) -> f64 {
        self.x * f64::from(width)
    }

    fn y_transformed(&self, height: i32) -> f64 {
        self.y * f64::from(height)
    }
}

impl TabletToolEvent<TestTabletBackend> for TestTabletEvent {
    fn tool(&self) -> TabletToolDescriptor {
        self.tool.clone()
    }

    fn delta_x(&self) -> f64 {
        0.0
    }

    fn delta_y(&self) -> f64 {
        0.0
    }

    fn distance(&self) -> f64 {
        0.0
    }

    fn distance_has_changed(&self) -> bool {
        false
    }

    fn pressure(&self) -> f64 {
        self.pressure.unwrap_or(0.0)
    }

    fn pressure_has_changed(&self) -> bool {
        self.pressure.is_some()
    }

    fn slider_position(&self) -> f64 {
        0.0
    }

    fn slider_has_changed(&self) -> bool {
        false
    }

    fn tilt_x(&self) -> f64 {
        self.tilt.map_or(0.0, |t| t.0)
    }

    fn tilt_x_has_changed(&self) -> bool {
        self.tilt.is_some()
    }

    fn tilt_y(&self) -> f64 {
        self.tilt.map_or(0.0, |t| t.1)
    }

    fn tilt_y_has_changed(&self) -> bool {
        self.tilt.is_some()
    }

    fn rotation(&self) -> f64 {
        0.0
    }

    fn rotation_has_changed(&self) -> bool {
        false
    }

    fn wheel_delta(&self) -> f64 {
        0.0
    }

    fn wheel_delta_discrete(&self) -> i32 {
        0
    }

    fn wheel_has_changed(&self) -> bool {
        false
    }
}

impl TabletToolAxisEvent<TestTabletBackend> for TestTabletEvent {}

impl TabletToolProximityEvent<TestTabletBackend> for TestTabletEvent {
    fn state(&self) -> ProximityState {
        self.proximity
    }
}

impl TabletToolTipEvent<TestTabletBackend> for TestTabletEvent {
    fn tip_state(&self) -> TabletToolTipState {
        self.tip
    }
}

impl TabletToolButtonEvent<TestTabletBackend> for TestTabletEvent {
    fn button(&self) -> u32 {
        self.button
    }

    fn button_state(&self) -> ButtonState {
        self.button_state
    }

    fn seat_button_count(&self) -> u32 {
        u32::from(self.button_state == ButtonState::Pressed)
    }
}

impl PointerMotionAbsoluteEvent<TestTabletBackend> for TestTabletEvent {}

struct TestTabletBackend;

impl InputBackend for TestTabletBackend {
    type Device = TestTabletDevice;
    type KeyboardKeyEvent = UnusedEvent;
    type PointerAxisEvent = UnusedEvent;
    type PointerButtonEvent = UnusedEvent;
    type PointerMotionEvent = UnusedEvent;
    type PointerMotionAbsoluteEvent = TestTabletEvent;
    type TouchDownEvent = UnusedEvent;
    type TouchUpEvent = UnusedEvent;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = UnusedEvent;
    type TabletToolAxisEvent = TestTabletEvent;
    type TabletToolProximityEvent = TestTabletEvent;
    type TabletToolTipEvent = TestTabletEvent;
    type TabletToolButtonEvent = TestTabletEvent;
    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;
    type SwitchToggleEvent = UnusedEvent;
    type SpecialEvent = UnusedEvent;
}

#[derive(Default)]
struct TabletClient {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    xdg_wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    tablet_manager: Option<zwp_tablet_manager_v2::ZwpTabletManagerV2>,
    tablet_seat: Option<zwp_tablet_seat_v2::ZwpTabletSeatV2>,
    tablets: Vec<zwp_tablet_v2::ZwpTabletV2>,
    tablet_names: Vec<String>,
    tablet_removed: u32,
    tools: Vec<zwp_tablet_tool_v2::ZwpTabletToolV2>,
    proximity_in: u32,
    proximity_out: u32,
    tool_motion: Vec<(f64, f64)>,
    tool_pressure: Vec<u32>,
    tool_tilt: Vec<(f64, f64)>,
    tool_down: u32,
    tool_up: u32,
    tool_buttons: Vec<(u32, u32)>,
    tool_frames: u32,
    pointer_motions: Vec<(f64, f64)>,
    pointer_buttons: Vec<(u32, u32)>,
    bind_tablet: bool,
    sync_done: bool,
}

impl Dispatch<wl_callback::WlCallback, ()> for TabletClient {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.sync_done = true;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for TabletClient {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.xdg_wm_base = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(registry.bind(name, version.min(9), qh, ()));
                }
                "zwp_tablet_manager_v2" if state.bind_tablet => {
                    state.tablet_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for TabletClient {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Pointer)
            && state.pointer.is_none()
        {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for TabletClient {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_motions.push((surface_x, surface_y));
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                let raw = match btn_state {
                    wl_pointer::ButtonState::Pressed => 1,
                    wl_pointer::ButtonState::Released => 0,
                    _ => u32::MAX,
                };
                state.pointer_buttons.push((button, raw));
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_tablet_seat_v2::ZwpTabletSeatV2, ()> for TabletClient {
    event_created_child!(TabletClient, zwp_tablet_seat_v2::ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (zwp_tablet_v2::ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (zwp_tablet_tool_v2::ZwpTabletToolV2, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &zwp_tablet_seat_v2::ZwpTabletSeatV2,
        event: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_seat_v2::Event::TabletAdded { id } => {
                state.tablets.push(id);
            }
            zwp_tablet_seat_v2::Event::ToolAdded { id } => {
                state.tools.push(id);
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_tablet_v2::ZwpTabletV2, ()> for TabletClient {
    fn event(
        state: &mut Self,
        _: &zwp_tablet_v2::ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_v2::Event::Name { name } => {
                state.tablet_names.push(name);
            }
            zwp_tablet_v2::Event::Removed => {
                state.tablet_removed += 1;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_tablet_tool_v2::ZwpTabletToolV2, ()> for TabletClient {
    fn event(
        state: &mut Self,
        _: &zwp_tablet_tool_v2::ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_tool_v2::Event::ProximityIn { .. } => {
                state.proximity_in += 1;
            }
            zwp_tablet_tool_v2::Event::ProximityOut => {
                state.proximity_out += 1;
            }
            zwp_tablet_tool_v2::Event::Motion { x, y } => {
                state.tool_motion.push((x, y));
            }
            zwp_tablet_tool_v2::Event::Pressure { pressure } => {
                state.tool_pressure.push(pressure);
            }
            zwp_tablet_tool_v2::Event::Tilt { tilt_x, tilt_y } => {
                state.tool_tilt.push((tilt_x, tilt_y));
            }
            zwp_tablet_tool_v2::Event::Down { .. } => {
                state.tool_down += 1;
            }
            zwp_tablet_tool_v2::Event::Up => {
                state.tool_up += 1;
            }
            zwp_tablet_tool_v2::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                let raw = match btn_state {
                    zwp_tablet_tool_v2::ButtonState::Pressed => 1,
                    zwp_tablet_tool_v2::ButtonState::Released => 0,
                    _ => u32::MAX,
                };
                state.tool_buttons.push((button, raw));
            }
            zwp_tablet_tool_v2::Event::Frame { .. } => {
                state.tool_frames += 1;
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for TabletClient {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for TabletClient {
    fn event(
        _: &mut Self,
        xs: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xs.ack_configure(serial);
        }
    }
}

delegate_noop!(TabletClient: ignore wl_compositor::WlCompositor);
delegate_noop!(TabletClient: ignore wl_surface::WlSurface);
delegate_noop!(TabletClient: ignore wl_shm::WlShm);
delegate_noop!(TabletClient: ignore wl_shm_pool::WlShmPool);
delegate_noop!(TabletClient: ignore wl_buffer::WlBuffer);
delegate_noop!(TabletClient: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(TabletClient: ignore zwp_tablet_manager_v2::ZwpTabletManagerV2);

struct TabletEnv {
    display: Display<KomaState>,
    state: KomaState,
    event_loop: EventLoop<'static, KomaState>,
    _output_globals: Vec<smithay::reexports::wayland_server::backend::GlobalId>,
    conn: Connection,
    client: TabletClient,
    queue: EventQueue<TabletClient>,
    qh: QueueHandle<TabletClient>,
}

impl TabletEnv {
    fn new(bind_tablet: bool) -> Self {
        let (event_loop, display, mut state) = make_headless_test_state();
        let mut dh = display.handle();
        let output = Output::new(
            "eDP-1".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Test".to_owned(),
                model: "Panel".to_owned(),
                serial_number: "TEST-EDP-1".to_owned(),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let output_global = output.create_global::<KomaState>(&dh);
        state.test_outputs.push(output);

        let (server_sock, client_sock) = UnixStream::pair().expect("socketpair");
        dh.insert_client(server_sock, Arc::new(ClientState::default()))
            .expect("insert client");

        let conn = Connection::from_socket(client_sock).expect("client connection");
        let queue = conn.new_event_queue::<TabletClient>();
        let qh = queue.handle();
        let client = TabletClient {
            bind_tablet,
            ..TabletClient::default()
        };
        let _reg = conn.display().get_registry(&qh, ());

        let mut env = Self {
            display,
            state,
            event_loop,
            _output_globals: vec![output_global],
            conn,
            client,
            queue,
            qh,
        };
        env.pump();
        env.pump();
        env
    }

    fn pump(&mut self) {
        self.client.sync_done = false;
        let _cb = self.conn.display().sync(&self.qh, ());
        self.conn.flush().expect("flush client");
        for _ in 0..16 {
            self.display
                .dispatch_clients(&mut self.state)
                .expect("dispatch server clients");
            self.event_loop
                .dispatch(Some(std::time::Duration::ZERO), &mut self.state)
                .expect("dispatch calloop");
            self.display.flush_clients().expect("flush server clients");
            if let Some(guard) = self.queue.prepare_read() {
                let _ = guard.read();
            }
            self.queue
                .dispatch_pending(&mut self.client)
                .expect("dispatch client pending");
            self.conn.flush().expect("flush client post-dispatch");
            if self.client.sync_done {
                break;
            }
        }
        assert!(
            self.client.sync_done,
            "tablet Wayland pump failed to observe wl_callback.done"
        );
    }

    fn spawn_fullscreen_window(
        &mut self,
        app_id: &str,
    ) -> (
        wl_surface::WlSurface,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
    ) {
        let comp = self.client.compositor.as_ref().unwrap().clone();
        let wm = self.client.xdg_wm_base.as_ref().unwrap().clone();
        let shm = self.client.shm.as_ref().unwrap().clone();
        let surface = comp.create_surface(&self.qh, ());
        let xs = wm.get_xdg_surface(&surface, &self.qh, ());
        let tl = xs.get_toplevel(&self.qh, ());
        tl.set_app_id(app_id.to_owned());
        tl.set_title(app_id.to_owned());
        surface.commit();
        self.pump();

        let len: i32 = 1920 * 1080 * 4;
        let file = create_portable_shm_fd(len as usize, None);
        let pool = shm.create_pool(file.as_fd(), len, &self.qh, ());
        let buf = pool.create_buffer(
            0,
            1920,
            1080,
            1920 * 4,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );
        surface.attach(Some(&buf), 0, 0);
        surface.damage_buffer(0, 0, 1920, 1080);
        surface.commit();
        self.pump();
        (surface, pool, buf)
    }
}

#[test]
fn tablet_manager_v2_advertised_and_delivers_native_tool_events() {
    let mut env = TabletEnv::new(true);
    assert!(
        env.client.tablet_manager.is_some(),
        "zwp_tablet_manager_v2 must be advertised"
    );

    let mgr = env.client.tablet_manager.as_ref().unwrap().clone();
    let seat = env.client.seat.as_ref().unwrap().clone();
    env.client.tablet_seat = Some(mgr.get_tablet_seat(&seat, &env.qh, ()));
    env.pump();

    let (_surf, pool, buf) = env.spawn_fullscreen_window("krita");

    let dev = TestTabletDevice::default();
    let desc = TabletDescriptor::from(&dev);
    env.state.handle_tablet_device_added(&desc);
    env.pump();
    assert_eq!(env.client.tablet_names, vec!["Test Tablet"]);

    let mut prox_in = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 10);
    prox_in.proximity = ProximityState::In;
    env.state
        .handle_tablet_tool_proximity::<TestTabletBackend>(prox_in, true);
    env.pump();
    assert_eq!(env.client.tools.len(), 1);
    assert_eq!(env.client.proximity_in, 1);
    assert!((env.state.pointer_location.x - 960.0).abs() < 1.0);
    assert!((env.state.pointer_location.y - 540.0).abs() < 1.0);

    let mut axis = TestTabletEvent::new(dev.clone(), 0.6, 0.4, 20);
    axis.pressure = Some(0.5);
    axis.tilt = Some((12.5, -7.5));
    env.state
        .handle_tablet_tool_axis::<TestTabletBackend>(axis, true);
    env.pump();
    assert!(
        env.client
            .tool_pressure
            .iter()
            .any(|&p| (32700..=32800).contains(&p)),
        "expected pressure ~32767, got {:?}",
        env.client.tool_pressure
    );
    assert!(
        env.client
            .tool_tilt
            .iter()
            .any(|&(tx, ty)| (tx - 12.5).abs() < 0.01 && (ty + 7.5).abs() < 0.01),
        "expected tilt (12.5, -7.5), got {:?}",
        env.client.tool_tilt
    );

    let mut tip_down = TestTabletEvent::new(dev.clone(), 0.6, 0.4, 30);
    tip_down.tip = TabletToolTipState::Down;
    tip_down.pressure = Some(0.8);
    env.state
        .handle_tablet_tool_tip::<TestTabletBackend>(tip_down, true);
    let mut tip_up = TestTabletEvent::new(dev.clone(), 0.6, 0.4, 40);
    tip_up.tip = TabletToolTipState::Up;
    env.state
        .handle_tablet_tool_tip::<TestTabletBackend>(tip_up, true);
    env.pump();
    assert_eq!(env.client.tool_down, 1);
    assert_eq!(env.client.tool_up, 1);
    assert!(
        env.client.pointer_buttons.is_empty(),
        "tablet-aware client must not receive duplicate wl_pointer.button events"
    );

    let mut btn_down = TestTabletEvent::new(dev.clone(), 0.6, 0.4, 50);
    btn_down.button = BTN_STYLUS;
    btn_down.button_state = ButtonState::Pressed;
    env.state
        .handle_tablet_tool_button::<TestTabletBackend>(btn_down, true);
    let mut btn_up = TestTabletEvent::new(dev.clone(), 0.6, 0.4, 60);
    btn_up.button = BTN_STYLUS;
    btn_up.button_state = ButtonState::Released;
    env.state
        .handle_tablet_tool_button::<TestTabletBackend>(btn_up, true);
    env.pump();
    assert_eq!(
        env.client.tool_buttons,
        vec![(BTN_STYLUS, 1), (BTN_STYLUS, 0)]
    );
    assert!(env.client.pointer_buttons.is_empty());

    let mut prox_out = TestTabletEvent::new(dev.clone(), 0.6, 0.4, 70);
    prox_out.proximity = ProximityState::Out;
    env.state
        .handle_tablet_tool_proximity::<TestTabletBackend>(prox_out, true);
    env.pump();
    assert_eq!(env.client.proximity_out, 1);

    env.state
        .handle_tablet_device_removed(&desc, InputTime::from_millis(80), true);
    env.pump();
    assert_eq!(env.client.tablet_removed, 1);

    buf.destroy();
    pool.destroy();
}

#[test]
fn tablet_tool_falls_back_to_pointer_for_non_tablet_client_and_releases_on_proximity_out() {
    let mut env = TabletEnv::new(false);
    let (_surf, pool, buf) = env.spawn_fullscreen_window("non-tablet-app");

    let dev = TestTabletDevice::default();
    let desc = TabletDescriptor::from(&dev);
    env.state.handle_tablet_device_added(&desc);

    let mut prox_in = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 10);
    prox_in.proximity = ProximityState::In;
    env.state
        .handle_tablet_tool_proximity::<TestTabletBackend>(prox_in, true);
    let axis = TestTabletEvent::new(dev.clone(), 0.52, 0.52, 20);
    env.state
        .handle_tablet_tool_axis::<TestTabletBackend>(axis, true);
    env.pump();
    assert!(
        !env.client.pointer_motions.is_empty(),
        "non-tablet client must receive fallback wl_pointer.motion"
    );

    let mut tip_down = TestTabletEvent::new(dev.clone(), 0.52, 0.52, 30);
    tip_down.tip = TabletToolTipState::Down;
    env.state
        .handle_tablet_tool_tip::<TestTabletBackend>(tip_down, true);

    let mut btn_down = TestTabletEvent::new(dev.clone(), 0.52, 0.52, 40);
    btn_down.button = BTN_STYLUS;
    btn_down.button_state = ButtonState::Pressed;
    env.state
        .handle_tablet_tool_button::<TestTabletBackend>(btn_down, true);
    env.pump();

    assert!(env.client.pointer_buttons.contains(&(BTN_LEFT, 1)));
    assert!(env.client.pointer_buttons.contains(&(BTN_RIGHT, 1)));

    // Proximity out while tip and barrel button are still held must release both.
    let mut prox_out = TestTabletEvent::new(dev.clone(), 0.52, 0.52, 50);
    prox_out.proximity = ProximityState::Out;
    env.state
        .handle_tablet_tool_proximity::<TestTabletBackend>(prox_out, true);
    env.pump();

    assert!(
        env.client.pointer_buttons.contains(&(BTN_LEFT, 0)),
        "tip fallback BTN_LEFT must be released on proximity_out, got {:?}",
        env.client.pointer_buttons
    );
    assert!(
        env.client.pointer_buttons.contains(&(BTN_RIGHT, 0)),
        "stylus fallback BTN_RIGHT must be released on proximity_out, got {:?}",
        env.client.pointer_buttons
    );

    buf.destroy();
    pool.destroy();
}

#[test]
fn tablet_map_to_output_and_device_override_map_coordinates_to_target_output() {
    let mut env = TabletEnv::new(true);
    let hdmi = Output::new(
        "HDMI-A-1".to_owned(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Test".to_owned(),
            model: "External".to_owned(),
            serial_number: "TEST-HDMI-A-1".to_owned(),
        },
    );
    let hdmi_mode = Mode {
        size: (1920, 1080).into(),
        refresh: 60_000,
    };
    hdmi.change_current_state(
        Some(hdmi_mode),
        Some(Transform::Normal),
        None,
        Some((1920, 0).into()),
    );
    hdmi.set_preferred(hdmi_mode);
    let _hdmi_global = hdmi.create_global::<KomaState>(&env.state.display_handle);
    env.state.test_outputs.push(hdmi);

    let lua_global = r#"
        koma.input({
            tablet = {
                map_to_output = "HDMI-A-1",
            },
        })
    "#;
    crate::config_watcher::reload_from_lua_source(
        &mut env.state,
        std::path::Path::new("/tmp/init.lua"),
        std::path::Path::new("/tmp"),
        lua_global,
        false,
    )
    .expect("apply tablet.map_to_output");

    let dev = TestTabletDevice::default();
    let ev = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 10);
    let pos = env
        .state
        .resolve_tablet_position::<TestTabletBackend, _>(&ev)
        .expect("resolved position on HDMI-A-1");
    assert!((pos.x - (1920.0 + 960.0)).abs() < 0.01, "pos={pos:?}");
    assert!((pos.y - 540.0).abs() < 0.01, "pos={pos:?}");

    let lua_override = r#"
        koma.input({
            tablet = {
                map_to_output = "HDMI-A-1",
            },
        })
        koma.device({
            name = "Test Tablet",
            map_to_output = "eDP-1",
        })
    "#;
    crate::config_watcher::reload_from_lua_source(
        &mut env.state,
        std::path::Path::new("/tmp/init.lua"),
        std::path::Path::new("/tmp"),
        lua_override,
        false,
    )
    .expect("apply device map_to_output override");

    let pos_override = env
        .state
        .resolve_tablet_position::<TestTabletBackend, _>(&ev)
        .expect("resolved position on eDP-1");
    assert!(
        (pos_override.x - 960.0).abs() < 0.01,
        "pos={pos_override:?}"
    );
    assert!(
        (pos_override.y - 540.0).abs() < 0.01,
        "pos={pos_override:?}"
    );

    // Disconnecting the mapped output falls back cleanly instead of returning None.
    env.state.test_outputs.retain(|o| o.name() != "HDMI-A-1");
    let lua_disconnected = r#"
        koma.input({
            tablet = {
                map_to_output = "HDMI-A-1",
            },
        })
    "#;
    crate::config_watcher::reload_from_lua_source(
        &mut env.state,
        std::path::Path::new("/tmp/init.lua"),
        std::path::Path::new("/tmp"),
        lua_disconnected,
        false,
    )
    .expect("apply disconnected map_to_output");

    let pos_fallback = env
        .state
        .resolve_tablet_position::<TestTabletBackend, _>(&ev)
        .expect("fallback position when mapped output disconnected");
    assert!(
        (pos_fallback.x - 960.0).abs() < 0.01,
        "pos={pos_fallback:?}"
    );
    assert!(
        (pos_fallback.y - 540.0).abs() < 0.01,
        "pos={pos_fallback:?}"
    );
}

#[test]
fn resolve_tablet_output_skips_disabled_outputs() {
    let mut env = TabletEnv::new(true);
    let hdmi = Output::new(
        "HDMI-A-1".to_owned(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Test".to_owned(),
            model: "External".to_owned(),
            serial_number: "TEST-HDMI-DISABLED".to_owned(),
        },
    );
    let hdmi_mode = Mode {
        size: (1920, 1080).into(),
        refresh: 60_000,
    };
    hdmi.change_current_state(
        Some(hdmi_mode),
        Some(Transform::Normal),
        None,
        Some((1920, 0).into()),
    );
    hdmi.set_preferred(hdmi_mode);
    let _hdmi_global = hdmi.create_global::<KomaState>(&env.state.display_handle);
    env.state.test_outputs.push(hdmi);

    let lua_src = r#"
        koma.input({
            tablet = { map_to_output = "HDMI-A-1" },
        })
    "#;
    crate::config_watcher::reload_from_lua_source(
        &mut env.state,
        std::path::Path::new("/tmp/init.lua"),
        std::path::Path::new("/tmp"),
        lua_src,
        false,
    )
    .expect("apply tablet mapping");

    // Disable HDMI-A-1 in output_layout while keeping the Output object connected.
    env.state.output_layout.upsert_output(
        "HDMI-A-1",
        koma_model::OutputLayoutSpec {
            logical_w: 1920,
            logical_h: 1080,
            scale: 1.0,
            transform: koma_model::OutputTransform::Normal,
            explicit_pos: Some((1920, 0)),
            enabled: false,
        },
    );
    let resolved = env
        .state
        .resolve_tablet_output("Test Tablet")
        .expect("fallback enabled output");
    assert_eq!(resolved.name(), "eDP-1");
}

#[test]
fn clear_inputs_for_lock_ends_active_native_tablet_stroke() {
    let mut env = TabletEnv::new(true);
    let mgr = env.client.tablet_manager.as_ref().unwrap().clone();
    let seat = env.client.seat.as_ref().unwrap().clone();
    env.client.tablet_seat = Some(mgr.get_tablet_seat(&seat, &env.qh, ()));
    env.pump();

    let (_surf, pool, buf) = env.spawn_fullscreen_window("krita");
    let dev = TestTabletDevice::default();
    let desc = TabletDescriptor::from(&dev);
    env.state.handle_tablet_device_added(&desc);

    let mut prox_in = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 10);
    prox_in.proximity = ProximityState::In;
    env.state
        .handle_tablet_tool_proximity::<TestTabletBackend>(prox_in, true);
    let mut tip_down = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 20);
    tip_down.tip = TabletToolTipState::Down;
    env.state
        .handle_tablet_tool_tip::<TestTabletBackend>(tip_down, true);
    env.pump();
    assert_eq!(env.client.proximity_out, 0);

    env.state.clear_inputs_for_lock();
    env.pump();
    assert_eq!(
        env.client.proximity_out, 1,
        "clear_inputs_for_lock must send proximity_out to end active native stroke"
    );

    buf.destroy();
    pool.destroy();
}

#[test]
fn removing_idle_tablet_does_not_release_another_tablets_fallback_button() {
    let mut env = TabletEnv::new(false);
    let (_surf, pool, buf) = env.spawn_fullscreen_window("non-tablet-app");

    let dev_a = TestTabletDevice {
        name: "Tablet A".to_owned(),
        usb_id: Some((0x056a, 0x037a)),
    };
    let dev_b = TestTabletDevice {
        name: "Tablet B".to_owned(),
        usb_id: Some((0x056a, 0x037b)),
    };
    let desc_a = TabletDescriptor::from(&dev_a);
    let desc_b = TabletDescriptor::from(&dev_b);
    env.state.handle_tablet_device_added(&desc_a);
    env.state.handle_tablet_device_added(&desc_b);

    let mut prox_a = TestTabletEvent::new(dev_a.clone(), 0.5, 0.5, 10);
    prox_a.proximity = ProximityState::In;
    env.state
        .handle_tablet_tool_proximity::<TestTabletBackend>(prox_a, true);
    let mut tip_a = TestTabletEvent::new(dev_a.clone(), 0.5, 0.5, 20);
    tip_a.tip = TabletToolTipState::Down;
    env.state
        .handle_tablet_tool_tip::<TestTabletBackend>(tip_a, true);
    env.pump();
    assert!(env.client.pointer_buttons.contains(&(BTN_LEFT, 1)));

    // Remove idle tablet B — tablet A's fallback BTN_LEFT must stay pressed.
    env.state
        .handle_tablet_device_removed(&desc_b, InputTime::from_millis(30), true);
    env.pump();
    assert!(
        !env.client.pointer_buttons.contains(&(BTN_LEFT, 0)),
        "removing idle tablet B must not release tablet A's BTN_LEFT"
    );

    // Removing tablet A must now release BTN_LEFT.
    env.state
        .handle_tablet_device_removed(&desc_a, InputTime::from_millis(40), true);
    env.pump();
    assert!(
        env.client.pointer_buttons.contains(&(BTN_LEFT, 0)),
        "removing owning tablet A must release BTN_LEFT"
    );

    buf.destroy();
    pool.destroy();
}

#[test]
fn native_grabbed_stroke_keeps_barrel_button_out_of_pointer_fallback() {
    let mut env = TabletEnv::new(true);
    let mgr = env.client.tablet_manager.as_ref().unwrap().clone();
    let seat = env.client.seat.as_ref().unwrap().clone();
    env.client.tablet_seat = Some(mgr.get_tablet_seat(&seat, &env.qh, ()));
    env.pump();

    let (_surf, pool, buf) = env.spawn_fullscreen_window("krita");
    let dev = TestTabletDevice::default();
    let desc = TabletDescriptor::from(&dev);
    env.state.handle_tablet_device_added(&desc);

    let mut prox_in = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 10);
    prox_in.proximity = ProximityState::In;
    env.state
        .handle_tablet_tool_proximity::<TestTabletBackend>(prox_in, true);
    let mut tip_down = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 20);
    tip_down.tip = TabletToolTipState::Down;
    env.state
        .handle_tablet_tool_tip::<TestTabletBackend>(tip_down, true);

    // Move shared pointer_location elsewhere (e.g. a physical mouse moved onto empty desktop).
    env.state.pointer_location = smithay::utils::Point::from((1.0, 1.0));

    let mut btn_down = TestTabletEvent::new(dev.clone(), 0.5, 0.5, 30);
    btn_down.button = BTN_STYLUS;
    btn_down.button_state = ButtonState::Pressed;
    env.state
        .handle_tablet_tool_button::<TestTabletBackend>(btn_down, true);
    env.pump();

    assert_eq!(env.client.tool_buttons, vec![(BTN_STYLUS, 1)]);
    assert!(
        env.client.pointer_buttons.is_empty(),
        "grabbed native stroke must not emit fallback wl_pointer.button even if shared pointer_location moved"
    );

    buf.destroy();
    pool.destroy();
}

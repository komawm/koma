//! [`ext-workspace-v1`](https://wayland.app/protocols/ext-workspace-v1) (staging) implementation.
//!
//! Status and task bars (`waybar` `ext/workspaces`, `niri`-style docks) need a workspace list with
//! per-workspace click targets. This module advertises `ext_workspace_manager_v1` and publishes
//! Koma's workspace model through it:
//!
//! - one `ext_workspace_group_handle_v1` holding **every** output, because Koma workspaces are
//!   global objects that are assigned to an output on demand instead of belonging to a fixed
//!   per-output set;
//! - one `ext_workspace_handle_v1` per live workspace, carrying its door id ([`WorkspaceId`]) as
//!   the protocol `id`, its human name, 1D coordinates in strip order, and the `active` /
//!   `hidden` state bits;
//! - the `activate` request queued per manager and applied on
//!   `ext_workspace_manager_v1.commit` (protocol v1 treats the requests preceding a commit as one
//!   atomic batch, so two activations before a commit activate only the last one), then routed
//!   through [`KomaState::focus_workspace`], the same single switch path used by keybinds,
//!   `ws.focus` and followed window moves.
//!
//! State bits and the deliberate, documented subset (see the `komawm/docs` `IPC_SPEC.md` follow-up):
//!
//! - `active` means "currently displayed": the workspace is assigned to an output, is the open
//!   `special:` overlay, or is the active workspace.
//! - `hidden` marks workspaces a bar is expected to drop from its strip: workspaces with no
//!   on-screen representation at all (headless/agent workspaces: an offscreen FBO entry or an
//!   `Offscreen` presentation target) and empty workspaces. `ext-workspace-v1` has no "occupied"
//!   state, so this compositor-side rule is the only way to express it: marking an empty
//!   workspace `hidden` makes a spec-compliant bar with `ignore-hidden: true` list only the
//!   workspaces in use instead of all ten configured ones. A workspace that holds a mapped,
//!   non-minimized window stays visible with an empty state bitset, so it keeps its click target.
//!   `koma.workspace({ persistent = true })` restores the old "always visible" behaviour for one
//!   workspace.
//! - `urgent` is never set: Koma has no window urgency notion yet, so no workspace can be urgent.
//! - `deactivate`, `assign`, `remove`, `create_workspace` and the matching capabilities are not
//!   advertised and are ignored when a client still sends them. Koma has no workspace destruction,
//!   no output reassignment and no group re-parenting; a request that cannot be honoured must not
//!   be advertised as supported.
//! - Group output membership is refreshed when a manager binds, when a `wl_output` is bound and on
//!   every workspace state change, so a bar that binds outputs after the manager converges on the
//!   next workspace event. The exact `wl_output` resources reported to a client are retained, so a
//!   later `output_leave` still reaches a client whose output was hot-unplugged and two bindings of
//!   one physical output are tracked separately.
//! - The snapshot is re-published on every occupancy change (window map, unmap, destroy, move
//!   between workspaces, minimize/restore), workspace switch, workspace creation and config
//!   reload, so the visible strip never lags behind the compositor's real state.

use std::collections::HashMap;

use koma_model::PresentationTarget;
use koma_proto::WorkspaceId;
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::workspace::v1::server::{
            ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1, GroupCapabilities},
            ext_workspace_handle_v1::{
                self, ExtWorkspaceHandleV1, State as WorkspaceStateBit, WorkspaceCapabilities,
            },
            ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource, backend::ClientId,
            protocol::wl_output::WlOutput,
        },
    },
    wayland::{Dispatch2, GlobalDispatch2},
};

use crate::{security_context::client_is_unrestricted, state::KomaState};

const EXT_WORKSPACE_MANAGER_VERSION: u32 = 1;

#[derive(Debug)]
pub struct ExtWorkspaceGlobalData;

#[derive(Debug)]
pub struct ExtWorkspaceManagerUserData;

#[derive(Debug)]
pub struct ExtWorkspaceGroupUserData;

#[derive(Debug)]
pub struct ExtWorkspaceHandleUserData {
    pub ws_id: WorkspaceId,
    /// Manager instance that owns this handle. A handle is destroyed only from its own
    /// manager's bookkeeping, never from another client's manager.
    pub manager: ExtWorkspaceManagerV1,
}

/// Property snapshot last sent to one client handle, so sync only emits changed properties.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SentWorkspaceProperties {
    name: String,
    coordinates: Vec<u32>,
    state: WorkspaceStateBit,
}

#[derive(Debug)]
struct WorkspaceRecord {
    handle: ExtWorkspaceHandleV1,
    sent: Option<SentWorkspaceProperties>,
    /// Output group name this workspace handle is currently entered into, if any.
    group_output: Option<String>,
}

#[derive(Debug)]
struct GroupRecord {
    handle: ExtWorkspaceGroupHandleV1,
    capabilities_sent: bool,
    /// Exact `wl_output` resources reported through `output_enter`, keyed by protocol id.
    ///
    /// Keeping the resources (instead of resolving outputs from `all_outputs()` later) lets
    /// `output_leave` reach a client after the output was hot-unplugged, and keeps two bindings of
    /// one physical output distinct.
    outputs: HashMap<u32, WlOutput>,
}

#[derive(Debug)]
struct ManagerRecord {
    manager: ExtWorkspaceManagerV1,
    /// One `ext_workspace_group_handle_v1` per live output name.
    groups: HashMap<String, GroupRecord>,
    workspaces: HashMap<WorkspaceId, WorkspaceRecord>,
    /// Last `activate` requested since this manager's previous `commit`, applied on commit.
    ///
    /// `ext_workspace_manager_v1` defines the requests preceding a commit as one atomic batch, so
    /// an activation that is never committed has no effect and two activations in one batch land
    /// on the last workspace only.
    pending_activation: Option<WorkspaceId>,
}

/// Per-client `ext-workspace-v1` object bookkeeping.
#[derive(Debug, Default)]
pub struct ExtWorkspaceState {
    managers: Vec<ManagerRecord>,
}

impl ExtWorkspaceState {
    #[must_use]
    pub fn new(display_handle: &DisplayHandle) -> Self {
        display_handle.create_global::<KomaState, ExtWorkspaceManagerV1, _>(
            EXT_WORKSPACE_MANAGER_VERSION,
            ExtWorkspaceGlobalData,
        );
        Self::default()
    }

    #[must_use]
    pub fn has_clients(&self) -> bool {
        !self.managers.is_empty()
    }

    fn remove_manager(&mut self, manager: &ExtWorkspaceManagerV1) {
        self.managers
            .retain(|record| record.manager.id() != manager.id());
    }

    fn manager_mut(&mut self, manager: &ExtWorkspaceManagerV1) -> Option<&mut ManagerRecord> {
        self.managers
            .iter_mut()
            .find(|record| record.manager.id() == manager.id())
    }
}

/// Protocol state bits for one workspace.
///
/// `active` is the displayed workspace and wins over every other bit. `hidden` means "a bar must
/// not list this workspace": headless/agent workspaces have no on-screen representation, and an
/// empty workspace is hidden so the bar strip shows only the workspaces actually in use (the
/// bar-noise problem: a fixed ten-workspace strip where at most three are used). A workspace that
/// holds windows stays visible with no state bits so its click target survives `ignore-hidden`, and
/// `persistent` keeps an empty workspace visible for owners who want the full strip back.
fn workspace_state_bits(
    displayed: bool,
    headless: bool,
    occupied: bool,
    persistent: bool,
) -> WorkspaceStateBit {
    if displayed {
        WorkspaceStateBit::Active
    } else if headless || (!occupied && !persistent) {
        WorkspaceStateBit::Hidden
    } else {
        WorkspaceStateBit::empty()
    }
}

/// Whether `ws_id` holds at least one mapped, non-minimized window.
///
/// A minimized window is mapped but not on screen, so it does not keep a workspace in the bar. A
/// stashed (`Deck` background) window does count: it is a live, reachable window of that workspace,
/// and hiding the workspace would remove the only bar entry that can bring it back.
fn workspace_is_occupied(state: &KomaState, ws_id: &WorkspaceId) -> bool {
    state
        .mapped_windows
        .iter()
        .any(|mapped| &mapped.ws_id == ws_id && !mapped.is_minimized)
}

/// One entry of the authoritative workspace snapshot pushed to clients.
#[derive(Debug, Clone)]
struct WorkspaceSnapshot {
    ws_id: WorkspaceId,
    name: String,
    coordinates: Vec<u32>,
    state: WorkspaceStateBit,
    /// Live output name whose `ext_workspace_group_handle_v1` should contain this workspace.
    group_output: Option<String>,
}

/// Resolves which live output group owns `ws_id`.
///
/// Priority: (1) output currently displaying `ws_id`, (2) live `bound_output`, (3) live
/// `presentation` output, (4) focused/first live output fallback so unplugged monitors'
/// workspaces remain reachable.
fn resolve_workspace_group_output(
    state: &KomaState,
    ws_id: &WorkspaceId,
    live_outputs: &[Output],
    fallback_output: Option<&str>,
) -> Option<String> {
    if let Some((out_name, _)) = state.output_workspaces.iter().find(|(name, assigned)| {
        *assigned == ws_id && live_outputs.iter().any(|o| o.name() == **name)
    }) {
        return Some(out_name.clone());
    }
    if let Some(ws) = state.workspaces.get(ws_id)
        && !ws.is_special
    {
        if let Some(ref bound) = ws.bound_output
            && live_outputs.iter().any(|o| o.name() == bound.as_str())
        {
            return Some(bound.as_str().to_owned());
        }
        if let PresentationTarget::Physical(ref out_id) = ws.presentation
            && live_outputs.iter().any(|o| o.name() == out_id.as_str())
        {
            return Some(out_id.as_str().to_owned());
        }
    }
    fallback_output.map(str::to_owned)
}

/// Workspaces in strip order: numeric names first (by value), then the remaining names.
fn ordered_workspace_ids(state: &KomaState) -> Vec<WorkspaceId> {
    // One definition of canonical order, shared with startup workspace assignment.
    state.ordered_workspace_ids()
}

fn capture_snapshot(state: &KomaState) -> Vec<WorkspaceSnapshot> {
    let live_outputs = state.all_outputs();
    let fallback_output = state
        .focused_output_name
        .as_deref()
        .filter(|name| live_outputs.iter().any(|o| o.name() == *name))
        .map(str::to_owned)
        .or_else(|| live_outputs.first().map(Output::name));
    let visible_special = state.active_special_ws_id.as_ref();
    ordered_workspace_ids(state)
        .into_iter()
        .enumerate()
        .filter_map(|(index, ws_id)| {
            let ws = state.workspaces.get(&ws_id)?;
            let displayed = state.output_workspaces.values().any(|id| *id == ws_id)
                || visible_special == Some(&ws_id)
                || ws_id == state.active_ws_id;
            // Headless/agent workspaces have no on-screen representation. A focused headless
            // workspace keeps its offscreen FBO entry, but `displayed` wins so the bar still
            // marks the workspace the human is actually looking at as active.
            let headless = state.offscreen_surfaces.contains_key(&ws_id)
                || matches!(ws.presentation, PresentationTarget::Offscreen { .. });
            let occupied = workspace_is_occupied(state, &ws_id);
            let group_output = resolve_workspace_group_output(
                state,
                &ws_id,
                &live_outputs,
                fallback_output.as_deref(),
            );
            Some(WorkspaceSnapshot {
                ws_id,
                name: ws.name.clone(),
                coordinates: vec![u32::try_from(index).unwrap_or(u32::MAX)],
                state: workspace_state_bits(displayed, headless, occupied, ws.persistent),
                group_output,
            })
        })
        .collect()
}

fn encode_coordinates(coordinates: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(coordinates));
    for value in coordinates {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    bytes
}

/// Pushes the current workspace model to every bound `ext_workspace_manager_v1` client.
///
/// Returns immediately while no status bar is connected, so the workspace switch path stays free
/// for agent-only sessions.
pub fn sync_ext_workspaces(state: &mut KomaState) {
    if !state.ext_workspace_state.has_clients() {
        return;
    }
    let snapshot = capture_snapshot(state);
    let outputs: Vec<Output> = state.all_outputs();

    let mut managers = std::mem::take(&mut state.ext_workspace_state.managers);
    managers.retain(|record| record.manager.is_alive());

    for record in &mut managers {
        let Some(client) = record.manager.client() else {
            continue;
        };
        let version = record.manager.version().min(EXT_WORKSPACE_MANAGER_VERSION);

        // Create one group per live output and keep each group's `wl_output` bindings in sync.
        for output in &outputs {
            let out_name = output.name();
            if !record.groups.contains_key(&out_name) {
                let Ok(group) = client.create_resource::<ExtWorkspaceGroupHandleV1, _, KomaState>(
                    &state.display_handle,
                    version,
                    ExtWorkspaceGroupUserData,
                ) else {
                    continue;
                };
                record.manager.workspace_group(&group);
                record.groups.insert(
                    out_name.clone(),
                    GroupRecord {
                        handle: group,
                        capabilities_sent: false,
                        outputs: HashMap::new(),
                    },
                );
            }
            if let Some(group) = record.groups.get_mut(&out_name) {
                if !group.capabilities_sent {
                    group.handle.capabilities(GroupCapabilities::empty());
                    group.capabilities_sent = true;
                }
                sync_group_outputs(group, &client, std::slice::from_ref(output));
            }
        }

        // Handles for workspaces that no longer exist must leave their group before removal.
        let live: Vec<WorkspaceId> = snapshot.iter().map(|entry| entry.ws_id.clone()).collect();
        let dead: Vec<WorkspaceId> = record
            .workspaces
            .keys()
            .filter(|id| !live.contains(id))
            .cloned()
            .collect();
        for ws_id in dead {
            if let Some(ws_record) = record.workspaces.remove(&ws_id)
                && ws_record.handle.is_alive()
            {
                if let Some(ref prev_out) = ws_record.group_output
                    && let Some(group) = record.groups.get(prev_out)
                {
                    group.handle.workspace_leave(&ws_record.handle);
                }
                ws_record.handle.removed();
            }
        }

        // Create new handles, emit property deltas, and move workspaces between output groups.
        for entry in &snapshot {
            if !record.workspaces.contains_key(&entry.ws_id) {
                let Ok(handle) = client.create_resource::<ExtWorkspaceHandleV1, _, KomaState>(
                    &state.display_handle,
                    version,
                    ExtWorkspaceHandleUserData {
                        ws_id: entry.ws_id.clone(),
                        manager: record.manager.clone(),
                    },
                ) else {
                    continue;
                };
                record.manager.workspace(&handle);
                handle.id(entry.ws_id.as_str().to_owned());
                handle.capabilities(WorkspaceCapabilities::Activate);
                record.workspaces.insert(
                    entry.ws_id.clone(),
                    WorkspaceRecord {
                        handle,
                        sent: None,
                        group_output: None,
                    },
                );
            }

            let Some(ws_record) = record.workspaces.get_mut(&entry.ws_id) else {
                continue;
            };
            let changed = ws_record.sent.as_ref().is_none_or(|sent| {
                sent.name != entry.name
                    || sent.coordinates != entry.coordinates
                    || sent.state != entry.state
            });
            if changed {
                let name_changed = ws_record
                    .sent
                    .as_ref()
                    .is_none_or(|sent| sent.name != entry.name);
                let coordinates_changed = ws_record
                    .sent
                    .as_ref()
                    .is_none_or(|sent| sent.coordinates != entry.coordinates);
                let state_changed = ws_record
                    .sent
                    .as_ref()
                    .is_none_or(|sent| sent.state != entry.state);
                if name_changed {
                    ws_record.handle.name(entry.name.clone());
                }
                if coordinates_changed {
                    ws_record
                        .handle
                        .coordinates(encode_coordinates(&entry.coordinates));
                }
                if state_changed {
                    ws_record.handle.state(entry.state);
                }
                ws_record.sent = Some(SentWorkspaceProperties {
                    name: entry.name.clone(),
                    coordinates: entry.coordinates.clone(),
                    state: entry.state,
                });
            }

            if ws_record.group_output != entry.group_output {
                if let Some(ref prev_out) = ws_record.group_output
                    && let Some(prev_group) = record.groups.get(prev_out)
                {
                    prev_group.handle.workspace_leave(&ws_record.handle);
                }
                if let Some(ref next_out) = entry.group_output
                    && let Some(next_group) = record.groups.get(next_out)
                {
                    next_group.handle.workspace_enter(&ws_record.handle);
                }
                ws_record.group_output.clone_from(&entry.group_output);
            }
        }

        // Remove groups for outputs that were hot-unplugged after emitting `output_leave` for
        // their retained `wl_output` bindings.
        let live_output_names: Vec<String> = outputs.iter().map(Output::name).collect();
        let stale_outputs: Vec<String> = record
            .groups
            .keys()
            .filter(|name| !live_output_names.contains(name))
            .cloned()
            .collect();
        for out_name in stale_outputs {
            if let Some(mut group) = record.groups.remove(&out_name) {
                sync_group_outputs(&mut group, &client, &[]);
                group.handle.removed();
            }
        }

        record.manager.done();
    }

    state.ext_workspace_state.managers = managers;
}

/// Emits `output_enter` / `output_leave` so the single group tracks the client's live outputs.
///
/// The `wl_output` resources are retained per group so a leave can still be delivered after the
/// compositor dropped the output, and so multiple bindings of one physical output stay distinct.
fn sync_group_outputs(group: &mut GroupRecord, client: &Client, outputs: &[Output]) {
    let mut desired: HashMap<u32, WlOutput> = HashMap::new();
    for output in outputs {
        for wl_output in output.client_outputs(client) {
            desired.insert(wl_output.id().protocol_id(), wl_output);
        }
    }

    let stale: Vec<u32> = group
        .outputs
        .keys()
        .filter(|id| !desired.contains_key(id))
        .copied()
        .collect();
    for protocol_id in stale {
        let Some(wl_output) = group.outputs.remove(&protocol_id) else {
            continue;
        };
        if wl_output.is_alive() {
            group.handle.output_leave(&wl_output);
        }
    }

    for (protocol_id, wl_output) in desired {
        if group.outputs.contains_key(&protocol_id) {
            continue;
        }
        group.handle.output_enter(&wl_output);
        group.outputs.insert(protocol_id, wl_output);
    }
}

impl GlobalDispatch2<ExtWorkspaceManagerV1, KomaState> for ExtWorkspaceGlobalData {
    fn can_view(&self, client: &Client) -> bool {
        client_is_unrestricted(client)
    }

    fn bind(
        &self,
        state: &mut KomaState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ExtWorkspaceManagerV1>,
        data_init: &mut DataInit<'_, KomaState>,
    ) {
        let manager = data_init.init(resource, ExtWorkspaceManagerUserData);
        state.ext_workspace_state.managers.push(ManagerRecord {
            manager,
            groups: HashMap::new(),
            workspaces: HashMap::new(),
            pending_activation: None,
        });
        // Child objects must not be created from inside a `bind` dispatch: `DataInit` still
        // holds the client's object-map borrow, so `Client::create_resource` would self-deadlock.
        // Flushing the initial snapshot from a calloop idle callback keeps `bind` allocation-free.
        if let Some(handle) = state.loop_handle.clone() {
            handle.insert_idle(sync_ext_workspaces);
        }
    }
}

impl Dispatch2<ExtWorkspaceManagerV1, KomaState> for ExtWorkspaceManagerUserData {
    fn request(
        &self,
        state: &mut KomaState,
        _client: &Client,
        manager: &ExtWorkspaceManagerV1,
        request: ext_workspace_manager_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, KomaState>,
    ) {
        match request {
            ext_workspace_manager_v1::Request::Commit => {
                // Protocol v1: the requests preceding a commit form one atomic batch. Apply the
                // last activation only, so intermediate workspaces never become visible or reach
                // `workspace.focused` hooks.
                let pending = state
                    .ext_workspace_state
                    .manager_mut(manager)
                    .and_then(|record| record.pending_activation.take());
                let Some(ws_id) = pending else {
                    return;
                };
                if state.is_locked_or_abandoned() || !state.workspaces.contains_key(&ws_id) {
                    return;
                }
                state.focus_workspace(&ws_id);
            }
            ext_workspace_manager_v1::Request::Stop => {
                manager.finished();
                state.ext_workspace_state.remove_manager(manager);
            }
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut KomaState, _client: ClientId, manager: &ExtWorkspaceManagerV1) {
        state.ext_workspace_state.remove_manager(manager);
    }
}

impl Dispatch2<ExtWorkspaceGroupHandleV1, KomaState> for ExtWorkspaceGroupUserData {
    fn request(
        &self,
        _state: &mut KomaState,
        _client: &Client,
        _group: &ExtWorkspaceGroupHandleV1,
        request: ext_workspace_group_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, KomaState>,
    ) {
        // `create_workspace` is not advertised: Koma workspaces are created by config, keybinds
        // and `ws.create`, never by a status bar. `destroy` is handled by `Dispatch2::destroyed`.
        if matches!(
            request,
            ext_workspace_group_handle_v1::Request::CreateWorkspace { .. }
        ) {}
    }
}

impl Dispatch2<ExtWorkspaceHandleV1, KomaState> for ExtWorkspaceHandleUserData {
    fn request(
        &self,
        state: &mut KomaState,
        _client: &Client,
        _handle: &ExtWorkspaceHandleV1,
        request: ext_workspace_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, KomaState>,
    ) {
        match request {
            ext_workspace_handle_v1::Request::Activate => {
                // Queued until the owning manager commits; the commit applies it atomically and
                // re-checks the lock gate, so an uncommitted or locked request never switches.
                if let Some(record) = state.ext_workspace_state.manager_mut(&self.manager) {
                    record.pending_activation = Some(self.ws_id.clone());
                }
            }
            // Unadvertised capabilities: the protocol requires the compositor to ignore them.
            ext_workspace_handle_v1::Request::Deactivate
            | ext_workspace_handle_v1::Request::Assign { .. }
            | ext_workspace_handle_v1::Request::Remove
            | ext_workspace_handle_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut KomaState, _client: ClientId, _handle: &ExtWorkspaceHandleV1) {
        // Remove only this manager instance's handle: another attached manager (or another
        // client) keeps its own object for the same workspace.
        if let Some(record) = state.ext_workspace_state.manager_mut(&self.manager) {
            record.workspaces.remove(&self.ws_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::tests::make_headless_test_state;
    use koma_render::offscreen_fbo::LazyOffscreenSurface;

    #[test]
    fn workspace_state_bits_prefer_active_and_hide_only_headless_or_empty_workspaces() {
        assert_eq!(
            workspace_state_bits(true, false, false, false),
            WorkspaceStateBit::Active,
            "a displayed workspace is active, even while it holds no window"
        );
        assert_eq!(
            workspace_state_bits(true, true, true, true),
            WorkspaceStateBit::Active,
            "displaying a formerly headless workspace wins over hiding it"
        );
        assert!(
            workspace_state_bits(false, false, true, false).is_empty(),
            "an occupied inactive workspace must carry no state bits, so bars keep its click target"
        );
        assert_eq!(
            workspace_state_bits(false, false, false, false),
            WorkspaceStateBit::Hidden,
            "an empty inactive workspace is hidden so bars list only workspaces in use"
        );
        assert!(
            workspace_state_bits(false, false, false, true).is_empty(),
            "`persistent = true` keeps an empty workspace visible"
        );
        assert_eq!(
            workspace_state_bits(false, true, true, true),
            WorkspaceStateBit::Hidden,
            "a headless/agent workspace has no on-screen representation, persistent or not"
        );
    }

    #[test]
    fn snapshot_hides_empty_and_headless_workspaces_and_keeps_persistent_ones_visible() {
        let (_event_loop, _display, mut state) = make_headless_test_state();
        let ws1 = state.active_ws_id.clone();
        let ws2 = state.ensure_workspace_by_name_or_id("2");
        let ws3 = state.ensure_workspace_by_name_or_id("3");
        let ws4 = state.ensure_workspace_by_name_or_id("4");
        let ws5 = state.ensure_workspace_by_name_or_id("5");

        // Two independent headless markers: an offscreen presentation and an offscreen FBO entry.
        state.workspaces.get_mut(&ws3).expect("ws3").presentation =
            PresentationTarget::Offscreen { lazy_fbo_slot: 0 };
        state
            .offscreen_surfaces
            .insert(ws4.clone(), LazyOffscreenSurface::new(1920, 1080, 1.0));
        state.workspaces.get_mut(&ws5).expect("ws5").persistent = true;

        let state_of = |snapshot: &[WorkspaceSnapshot], ws_id: &WorkspaceId| {
            snapshot
                .iter()
                .find(|entry| &entry.ws_id == ws_id)
                .map(|entry| entry.state)
                .expect("workspace in snapshot")
        };

        let snapshot = capture_snapshot(&state);
        assert_eq!(state_of(&snapshot, &ws1), WorkspaceStateBit::Active);
        assert_eq!(
            state_of(&snapshot, &ws2),
            WorkspaceStateBit::Hidden,
            "an empty inactive workspace is hidden so a bar stops listing it"
        );
        assert_eq!(
            state_of(&snapshot, &ws3),
            WorkspaceStateBit::Hidden,
            "an offscreen presentation marks a headless workspace"
        );
        assert_eq!(
            state_of(&snapshot, &ws4),
            WorkspaceStateBit::Hidden,
            "an offscreen FBO entry marks an agent/headless workspace"
        );
        assert!(
            state_of(&snapshot, &ws5).is_empty(),
            "`persistent = true` keeps an empty workspace visible in the bar"
        );

        // Displayed headless workspaces become active instead of hidden.
        state
            .output_workspaces
            .insert("DP-1".to_owned(), ws4.clone());
        let snapshot = capture_snapshot(&state);
        assert_eq!(
            state_of(&snapshot, &ws4),
            WorkspaceStateBit::Active,
            "display wins over the headless marker"
        );
    }

    #[test]
    fn snapshot_orders_numeric_workspaces_before_named_ones_and_marks_one_active() {
        let (_event_loop, _display, mut state) = make_headless_test_state();
        state.ensure_workspace_by_name_or_id("2");
        state.ensure_workspace_by_name_or_id("scratch");

        let snapshot = capture_snapshot(&state);
        assert_eq!(
            snapshot
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2", "scratch"],
            "numeric names must sort by value before named workspaces"
        );
        assert_eq!(
            snapshot
                .iter()
                .filter(|entry| entry.state.contains(WorkspaceStateBit::Active))
                .count(),
            1,
            "exactly one workspace is displayed on the only output"
        );
        assert_eq!(
            snapshot
                .iter()
                .map(|entry| entry.coordinates.clone())
                .collect::<Vec<_>>(),
            vec![vec![0], vec![1], vec![2]],
            "coordinates must stay unique inside the single group"
        );
    }

    #[test]
    fn capture_frame_slot_key_never_marks_physical_workspace_hidden() {
        let (_event_loop, _display, mut state) = make_headless_test_state();
        let ws2 = state.ensure_workspace_by_name_or_id("2");
        state.workspaces.get_mut(&ws2).expect("ws2").persistent = true;

        // Inserting under `capture_surface_slot_key` (as `capture.frame` / `Mod+Tab` overview does)
        // must not flip `ws2` into a headless `Hidden` workspace.
        let slot_key = crate::ipc_server::capture_surface_slot_key(&ws2);
        assert_ne!(slot_key, ws2);
        state
            .offscreen_surfaces
            .insert(slot_key, LazyOffscreenSurface::new(1920, 1080, 1.0));

        let snapshot = capture_snapshot(&state);
        let ws2_state = snapshot
            .iter()
            .find(|entry| entry.ws_id == ws2)
            .map(|entry| entry.state)
            .expect("ws2 present in snapshot");
        assert!(
            !ws2_state.contains(WorkspaceStateBit::Hidden),
            "capture.frame FBO slot must not hide a physical workspace in ext-workspace-v1"
        );
    }

    #[test]
    fn encode_coordinates_uses_native_u32_words() {
        assert_eq!(
            encode_coordinates(&[3, 7]),
            [3_u32.to_ne_bytes(), 7_u32.to_ne_bytes()].concat()
        );
    }
}

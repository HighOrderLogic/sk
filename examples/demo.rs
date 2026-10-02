use std::time::Duration;

use sk::{
  AppState, LayerShell, LayerShellApp, Margins, UserState,
  reexports::{
    dioxus_hooks::{use_future, use_signal},
    dioxus_html::{
      GlobalAttributesExtension,
      elements::{html, prelude::*},
      extensions::*,
    },
    dioxus_vdom::Element,
    dioxus_vdom_macro::rsx,
    sctk::{
      dispatch2::Dispatch2,
      reexports::{
        client::{
          Connection, QueueHandle, WEnum, event_created_child, globals::registry_queue_init,
          protocol::wl_output::WlOutput,
        },
        protocols::ext::workspace::v1::client::{
          ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
          ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
          ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
        },
      },
      shell::wlr_layer::{Anchor, Layer},
    },
    tokio::time::sleep,
  },
  use_output, use_outputs, use_user_state,
};

struct Workspace {
  handle: ExtWorkspaceHandleV1,
  y: u32,
  id: Option<String>,
  active: bool,
}

struct WorkspaceGroup {
  handle: ExtWorkspaceGroupHandleV1,
  output: Option<WlOutput>,
  workspaces: Vec<Workspace>,
}

#[derive(Default)]
struct UserData {
  workspace_groups: Vec<WorkspaceGroup>,
  ungrouped: Vec<Workspace>,
}

struct DispatchData;

impl Dispatch2<ExtWorkspaceManagerV1, AppState<UserData>> for DispatchData {
  fn event(
    &self,
    state: &mut AppState<UserData>,
    _: &ExtWorkspaceManagerV1,
    event: ext_workspace_manager_v1::Event,
    _: &Connection,
    _: &QueueHandle<AppState<UserData>>,
  ) {
    let mut data = state.user_mut();
    match event {
      ext_workspace_manager_v1::Event::WorkspaceGroup { workspace_group } => {
        data.workspace_groups.push(WorkspaceGroup {
          handle: workspace_group,
          output: None,
          workspaces: Default::default(),
        })
      }
      ext_workspace_manager_v1::Event::Done => {
        for g in data.workspace_groups.iter_mut() {
          g.workspaces.sort_unstable_by_key(|w| w.y);
        }
      }
      ext_workspace_manager_v1::Event::Workspace { workspace } => data.ungrouped.push(Workspace {
        handle: workspace,
        y: 0,
        id: None,
        active: false,
      }),
      ext_workspace_manager_v1::Event::Finished => {}
      _ => {}
    }
  }

  event_created_child!(AppState<UserData>, ExtWorkspaceManagerV1, [
    0 => (ExtWorkspaceGroupHandleV1, DispatchData),
    1 => (ExtWorkspaceHandleV1, DispatchData),
  ]);
}

impl Dispatch2<ExtWorkspaceGroupHandleV1, AppState<UserData>> for DispatchData {
  fn event(
    &self,
    state: &mut AppState<UserData>,
    proxy: &ExtWorkspaceGroupHandleV1,
    event: ext_workspace_group_handle_v1::Event,
    _: &Connection,
    _: &QueueHandle<AppState<UserData>>,
  ) {
    let mut data = state.user_mut();
    let UserData {
      workspace_groups,
      ungrouped,
    } = &mut *data;
    let Some(group) = workspace_groups.iter_mut().find(|g| &g.handle == proxy) else {
      return;
    };
    match event {
      ext_workspace_group_handle_v1::Event::Capabilities { .. } => {}
      ext_workspace_group_handle_v1::Event::OutputEnter { output } => group.output = output.into(),
      ext_workspace_group_handle_v1::Event::OutputLeave { output } => {
        if group.output.as_ref().is_some_and(|o| o == &output) {
          group.output = None;
        }
      }
      ext_workspace_group_handle_v1::Event::WorkspaceEnter { workspace } => {
        if let Some(i) = ungrouped.iter().position(|w| w.handle == workspace) {
          group.workspaces.push(ungrouped.remove(i));
        }
      }
      ext_workspace_group_handle_v1::Event::WorkspaceLeave { workspace } => {
        if let Some(i) = group.workspaces.iter().position(|w| w.handle == workspace) {
          ungrouped.push(group.workspaces.remove(i));
        }
      }
      ext_workspace_group_handle_v1::Event::Removed => workspace_groups.retain(|g| &g.handle != proxy),
      _ => {}
    }
  }
}

impl Dispatch2<ExtWorkspaceHandleV1, AppState<UserData>> for DispatchData {
  fn event(
    &self,
    state: &mut AppState<UserData>,
    proxy: &ExtWorkspaceHandleV1,
    event: ext_workspace_handle_v1::Event,
    _: &Connection,
    _: &QueueHandle<AppState<UserData>>,
  ) {
    let mut data = state.user_mut();
    let UserData {
      workspace_groups,
      ungrouped,
    } = &mut *data;
    let Some(workspace) = workspace_groups
      .iter_mut()
      .flat_map(|g| g.workspaces.iter_mut())
      .find(|w| &w.handle == proxy)
      .or_else(|| ungrouped.iter_mut().find(|w| &w.handle == proxy))
    else {
      return;
    };
    match event {
      ext_workspace_handle_v1::Event::Id { id } => workspace.id = id.into(),
      ext_workspace_handle_v1::Event::Name { name } => workspace.id = name.into(),
      ext_workspace_handle_v1::Event::State { state } => {
        workspace.active = if let WEnum::Value(s) = state {
          s.contains(ext_workspace_handle_v1::State::Active)
        } else {
          false
        }
      }
      ext_workspace_handle_v1::Event::Removed => {
        for g in data.workspace_groups.iter_mut() {
          g.workspaces.retain(|w| &w.handle != proxy);
        }
        data.ungrouped.retain(|w| &w.handle != proxy);
      }
      ext_workspace_handle_v1::Event::Coordinates { coordinates } => {
        workspace.y = coordinates
          .as_chunks()
          .0
          .get(1)
          .copied()
          .map_or_default(u32::from_ne_bytes)
      }
      ext_workspace_handle_v1::Event::Capabilities { .. } => {}
      _ => todo!(),
    }
  }
}

fn workspace(id: Option<&String>, active: bool) -> Element {
  let (bg, color) = if active {
    ("#4488cc", "#ffffff")
  } else {
    ("#2a2a2a", "#a0a0a0")
  };
  let id_ = id.as_ref().map_or("?", |i| i.as_str());
  rsx! {
    div {
      width: "auto",
      height: "100%",
      aspect_ratio: "1 / 1",
      border_radius: "6px",
      display: "flex",
      align_items: "center",
      justify_content: "center",
      background: "{bg}",
      color: "{color}",
      font_size: "13px",
      font_weight: "700",
      "{id_}"
    }
  }
}

fn workspaces() -> Element {
  let state: UserState<UserData> = use_user_state();
  let output = use_output().map(|o| o.proxy().clone());
  let state_read = state.read();
  let list = state_read
    .workspace_groups
    .iter()
    .find(|g| g.output.is_some() && g.output == output)
    .into_iter()
    .flat_map(|g| g.workspaces.iter().map(|w| (w.id.as_ref(), w.active)));
  rsx! {
    div {
      display: "flex",
      align_items: "stretch",
      gap: "4px",
      height: "100%",
      for (id, active) in list {
        {workspace(id, active)}
      }
    }
  }
}

fn monitor() -> Element {
  let name = use_output()
    .and_then(|o| o.info().map(|i| format!("{} {}", i.make, i.model)))
    .unwrap_or_else(|| "Unknown monitor".into());
  rsx! {
    div { color: "#e0e0e0", "{name}" }
  }
}

fn clock() -> Element {
  let mut time = use_signal(|| 0);
  let hour = time() / 60 / 60;
  let min = (time() / 60) % 60;
  let sec = time() % 60;

  use_future(move || async move {
    loop {
      time += 1;
      sleep(Duration::from_secs(1)).await;
    }
  });
  rsx! {
    div { color: "#e0e0e0", font_variant_numeric: "tabular-nums", "{hour:02}:{min:02}:{sec:02}" }
  }
}

fn bar() -> Element {
  rsx! {
    div {
      width: "100%",
      height: "100%",
      display: "flex",
      align_items: "center",
      justify_content: "space-between",
      padding: "4px",
      background: "#1a1a1a",
      color: "#e0e0e0",
      font_family: "system-ui",
      font_size: "14px",
      border_radius: "8px",
      {workspaces()}
      {monitor()}
      {clock()}
    }
  }
}

fn host() -> Element {
  let outputs = use_outputs();
  rsx! {
    for o in outputs {
      LayerShell {
        content: bar,
        output: o,
        layer: Layer::Top,
        anchor: Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
        margins: Margins::default().top(4).left(4).right(4),
        height: 36,
        exclusive_zone: 36,
      }
    }
  }
}

fn main() {
  let conn = Connection::connect_to_env().unwrap();
  let (globals, event_queue) = registry_queue_init(&conn).unwrap();
  let qh = event_queue.handle();
  let _: Option<ExtWorkspaceManagerV1> = globals.bind(&qh, 1..=1, DispatchData).ok();

  LayerShellApp::new(host)
    .with_state(UserData::default())
    .run_with(conn, globals, event_queue);
}

use std::{
  cell::{Cell, Ref, RefCell, RefMut},
  rc::Rc,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  task::{Context as TaskContext, Wake, Waker},
};

use blitz_dom::Document;
use blitz_traits::shell::Viewport;
use dioxus_hooks::use_signal;
use dioxus_native_dom::{DioxusDocument, DocumentConfig};
use dioxus_signals::{ReadableExt, Signal, WritableExt};
use dioxus_vdom::{
  Element, Runtime, ScopeId, VirtualDom, consume_context, current_scope_id, schedule_update_any, use_drop, use_hook,
};
use dioxus_vdom_macro::{Props, component, rsx};
use sctk::{
  compositor::{CompositorHandler, CompositorState},
  delegate_dispatch2, delegate_registry,
  dispatch2::Dispatch2,
  globals::GlobalData,
  output::{OutputHandler, OutputInfo, OutputState},
  reexports::{
    calloop::{
      EventLoop,
      channel::{self, Sender},
      ping::{Ping, make_ping},
    },
    calloop_wayland_source::WaylandSource,
    client::{
      Connection, EventQueue, Proxy, QueueHandle, delegate_noop,
      globals::{GlobalList, registry_queue_init},
      protocol::{
        wl_output::{self, WlOutput},
        wl_surface::WlSurface,
      },
    },
    protocols::wp::{
      fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
      },
      viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
  },
  registry::{ProvidesRegistryState, RegistryState},
  registry_handlers,
  shell::{
    WaylandSurface,
    wlr_layer::{Anchor, Layer, LayerShell as WlrLayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
  },
};

use crate::view::{LayerAttributes, LayerView};

pub struct LayerShellApp<U> {
  root: fn() -> Element,
  user: U,
}

impl LayerShellApp<()> {
  pub fn new(root: fn() -> Element) -> Self {
    Self { root, user: () }
  }
}

impl<U: 'static> LayerShellApp<U> {
  pub fn with_state<U2: 'static>(self, user: U2) -> LayerShellApp<U2> {
    LayerShellApp { root: self.root, user }
  }

  pub fn run(self) {
    let conn = Connection::connect_to_env().unwrap();
    let (globals, event_queue) = registry_queue_init(&conn).unwrap();
    self.run_with(conn, globals, event_queue);
  }

  pub fn run_with(self, conn: Connection, globals: GlobalList, event_queue: EventQueue<AppState<U>>) {
    #[cfg(feature = "tokio-rt")]
    let rt = tokio::runtime::Builder::new_multi_thread()
      .enable_all()
      .build()
      .unwrap();
    #[cfg(feature = "tokio-rt")]
    let _rt_guard = rt.enter();

    let qh = event_queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).unwrap();
    let layer_shell = WlrLayerShell::bind(&globals, &qh).unwrap();
    let fractional_scale_manager = globals.bind(&qh, 1..=1, ()).ok();
    let viewporter = globals.bind(&qh, 1..=1, ()).ok();
    let mut event_loop = EventLoop::<AppState<U>>::try_new().unwrap();
    let loop_handle = event_loop.handle();

    let (ping, ping_source) = make_ping().unwrap();
    loop_handle
      .insert_source(ping_source, |_, _, state| state.poll_layers())
      .unwrap();

    WaylandSource::new(conn.clone(), event_queue)
      .insert(loop_handle.clone())
      .unwrap();

    let (sender, shell_channel) = channel::channel();
    loop_handle
      .insert_source(shell_channel, |event, _, state| match event {
        channel::Event::Msg(m) => match m {
          ShellMsg::Add(id, component, attrs) => {
            state.create_layer(id, component, attrs);
            state.poll_layers();
          }
          ShellMsg::Remove(id) => state.destroy_layer(id),
        },
        channel::Event::Closed => unreachable!(),
      })
      .unwrap();

    let shell_handle = LayerShellHandle {
      sender,
      next_id: AtomicU64::new(1).into(),
    };
    let user_state = UserState::new(self.user);
    let root_vdom = VirtualDom::new(self.root);
    let outputs = root_vdom.in_scope(ScopeId::ROOT, || Signal::new_in_scope(Vec::new(), ScopeId::ROOT));

    root_vdom.provide_root_context(shell_handle.clone());
    root_vdom.provide_root_context(user_state.clone());
    root_vdom.provide_root_context(outputs);

    let mut host = DioxusDocument::new(
      root_vdom,
      DocumentConfig {
        viewport: Some(Viewport::new(1, 1, 1., Default::default())),
        ..Default::default()
      },
    );
    host.initial_build();

    let mut state = AppState {
      conn,
      registry_state: RegistryState::new(&globals),
      output_state: OutputState::new(&globals, &qh),
      compositor,
      layer_shell,
      fractional_scale_manager,
      viewporter,
      shell_handle,
      user_state,
      outputs,
      host,
      layers: Vec::new(),
      qh,
      waker: Arc::new(LoopWaker(ping)).into(),
    };

    loop {
      event_loop.dispatch(None, &mut state).unwrap();
      state.poll_layers();
    }
  }
}

pub struct UserState<U> {
  inner: Rc<UserInner<U>>,
}

struct UserInner<U> {
  data: RefCell<U>,
  dirty: Cell<bool>,
  readers: RefCell<Vec<Rc<ReaderEntry>>>,
}

struct ReaderEntry {
  runtime: Rc<Runtime>,
  bump: Arc<dyn Fn(ScopeId) + Send + Sync>,
  scope: ScopeId,
  reads: Cell<bool>,
}

impl<U> Clone for UserState<U> {
  fn clone(&self) -> Self {
    Self {
      inner: Rc::clone(&self.inner),
    }
  }
}

impl<U> UserState<U> {
  fn new(value: U) -> Self {
    Self {
      inner: UserInner {
        data: value.into(),
        dirty: false.into(),
        readers: Vec::new().into(),
      }
      .into(),
    }
  }

  pub fn read(&self) -> Ref<'_, U> {
    if let Some(runtime) = Runtime::try_current()
      && let Some(scope) = runtime.try_current_scope_id()
    {
      let readers = self.inner.readers.borrow();
      for entry in readers.iter() {
        if !entry.reads.get() && entry.scope == scope && Rc::ptr_eq(&entry.runtime, &runtime) {
          entry.reads.set(true);
        }
      }
    }
    self.inner.data.borrow()
  }

  pub fn write(&self) -> RefMut<'_, U> {
    self.inner.dirty.set(true);
    self.inner.data.borrow_mut()
  }

  fn take_dirty(&self) -> bool {
    self.inner.dirty.replace(false)
  }

  fn notify_readers(&self) {
    for entry in self.inner.readers.borrow().iter() {
      if entry.reads.replace(false) {
        (entry.bump)(entry.scope);
      }
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayerId(u64);

enum ShellMsg {
  Add(LayerId, fn() -> Element, LayerAttributes),
  Remove(LayerId),
}

#[derive(Clone)]
pub struct LayerShellHandle {
  sender: Sender<ShellMsg>,
  next_id: Arc<AtomicU64>,
}

impl LayerShellHandle {
  pub fn add(&self, component: fn() -> Element, attrs: LayerAttributes) -> LayerId {
    let id = LayerId(self.next_id.fetch_add(1, Ordering::SeqCst));
    let _ = self.sender.send(ShellMsg::Add(id, component, attrs));
    id
  }

  pub fn remove(&self, id: LayerId) {
    let _ = self.sender.send(ShellMsg::Remove(id));
  }
}

pub struct AppState<U: 'static> {
  conn: Connection,
  registry_state: RegistryState,
  output_state: OutputState,
  compositor: CompositorState,
  layer_shell: WlrLayerShell,
  fractional_scale_manager: Option<WpFractionalScaleManagerV1>,
  viewporter: Option<WpViewporter>,
  shell_handle: LayerShellHandle,
  user_state: UserState<U>,
  outputs: Signal<Vec<Output>>,
  host: DioxusDocument,
  layers: Vec<LayerView>,
  qh: QueueHandle<AppState<U>>,
  waker: Waker,
}

impl<U: 'static> AppState<U> {
  pub fn user(&self) -> Ref<'_, U> {
    self.user_state.read()
  }

  pub fn user_mut(&self) -> RefMut<'_, U> {
    self.user_state.write()
  }

  fn create_layer(&mut self, id: LayerId, component: fn() -> Element, attrs: LayerAttributes) {
    let initial_output = attrs
      .output
      .as_ref()
      .and_then(|w| self.outputs.read().iter().find(|o| &o.proxy == w).cloned());
    self.layers.push(LayerView::new(
      &self.conn,
      &self.compositor,
      &self.layer_shell,
      &self.qh,
      id,
      component,
      attrs,
      &self.shell_handle,
      &self.user_state,
      self.outputs,
      initial_output,
      self.fractional_scale_manager.as_ref(),
      self.viewporter.as_ref(),
    ));
  }

  fn destroy_layer(&mut self, id: LayerId) {
    if let Some(pos) = self.layers.iter().position(|l| l.id == id) {
      self.layers.remove(pos);
    }
  }

  fn poll_layers(&mut self) {
    let waker = self.waker.clone();
    let qh = self.qh.clone();
    self.poll_all(&waker, &qh);

    if self.user_state.take_dirty() {
      self.user_state.notify_readers();
      self.poll_all(&waker, &qh);
    }
  }

  fn poll_all(&mut self, waker: &Waker, qh: &QueueHandle<AppState<U>>) {
    let cx = TaskContext::from_waker(waker);
    _ = self.host.poll(Some(cx));
    for layer in self.layers.iter_mut() {
      layer.poll(waker, qh);
    }
  }

  fn layer_mut(&mut self, surface: &WlSurface) -> Option<&mut LayerView> {
    self.layers.iter_mut().find(|l| l.layer.wl_surface() == surface)
  }

  fn qh(&self) -> QueueHandle<AppState<U>> {
    self.qh.clone()
  }

  fn closed_internal(&mut self, surface: &WlSurface) {
    let id = surface.id();
    self.layers.retain(|l| l.layer.wl_surface().id() != id);
  }
}

struct LoopWaker(Ping);

impl Wake for LoopWaker {
  fn wake(self: Arc<Self>) {
    self.0.ping();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    self.0.ping();
  }
}

impl<U: 'static> CompositorHandler for AppState<U> {
  fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, new_factor: i32) {
    if self.fractional_scale_manager.is_some() {
      return;
    }
    let qh = self.qh();
    if let Some(layer) = self.layer_mut(surface) {
      layer.scale_changed(new_factor as f64, &qh);
    }
  }

  fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: wl_output::Transform) {}

  fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
    let qh = self.qh();
    if let Some(layer) = self.layer_mut(surface) {
      layer.frame_done(&qh);
    }
  }

  fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, wl_output: &WlOutput) {
    let Some(found) = self.outputs.read().iter().find(|o| &o.proxy == wl_output).cloned() else {
      return;
    };
    if let Some(layer) = self.layer_mut(surface) {
      layer.output.set(Some(found));
    }
  }

  fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, wl_output: &WlOutput) {
    if let Some(layer) = self.layer_mut(surface)
      && layer.output.read().as_ref().is_some_and(|o| &o.proxy == wl_output)
    {
      layer.output.set(None);
    }
  }
}

impl<U: 'static> LayerShellHandler for AppState<U> {
  fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
    self.closed_internal(layer.wl_surface());
  }

  fn configure(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    layer: &LayerSurface,
    configure: LayerSurfaceConfigure,
    _: u32,
  ) {
    let qh = self.qh();
    if let Some(view) = self.layer_mut(layer.wl_surface()) {
      view.configure(configure.new_size.0, configure.new_size.1, &qh);
    }
  }
}

delegate_registry!(@<U: 'static> AppState<U>);
delegate_dispatch2!(@<U: 'static> AppState<U>);
delegate_noop!(@<U: 'static> AppState<U>: ignore WpFractionalScaleManagerV1);
delegate_noop!(@<U: 'static> AppState<U>: ignore WpViewporter);
delegate_noop!(@<U: 'static> AppState<U>: ignore WpViewport);

impl<U: 'static> Dispatch2<WpFractionalScaleV1, AppState<U>> for GlobalData {
  fn event(
    &self,
    state: &mut AppState<U>,
    proxy: &WpFractionalScaleV1,
    event: wp_fractional_scale_v1::Event,
    _: &Connection,
    _: &QueueHandle<AppState<U>>,
  ) {
    if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
      let qh = state.qh();
      if let Some(l) = state
        .layers
        .iter_mut()
        .find(|l| l.fractional_scale.as_ref().is_some_and(|p| p == proxy))
      {
        l.scale_changed(scale as f64 / 120., &qh);
      }
    }
  }
}

impl<U: 'static> ProvidesRegistryState for AppState<U> {
  fn registry(&mut self) -> &mut RegistryState {
    &mut self.registry_state
  }

  registry_handlers![OutputState];
}

impl<U: 'static> OutputHandler for AppState<U> {
  fn output_state(&mut self) -> &mut OutputState {
    &mut self.output_state
  }

  fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, proxy: WlOutput) {
    let mut outputs = self.outputs.write();
    let info = self.output_state.info(&proxy);
    outputs.push(Output { proxy, info });
  }

  fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
    let mut outputs = self.outputs.write();
    let Some(o) = outputs.iter_mut().find(|o| o.proxy == output) else {
      return;
    };
    o.info = self.output_state.info(&output);
  }

  fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
    let mut outputs = self.outputs.write();
    outputs.retain(|o| o.proxy != output);
  }
}

pub fn use_user_state<U: 'static>() -> UserState<U> {
  use_hook(|| {
    let state: UserState<U> = consume_context();
    let bump = schedule_update_any();
    let scope = current_scope_id();
    let runtime = Runtime::current();

    state.inner.readers.borrow_mut().push(
      ReaderEntry {
        runtime,
        bump,
        scope,
        reads: false.into(),
      }
      .into(),
    );

    state
  })
}

pub fn use_outputs() -> Vec<Output> {
  consume_context::<Signal<Vec<Output>>>().read().clone()
}

pub fn use_output() -> Option<Output> {
  consume_context::<Signal<Option<Output>>>().read().clone()
}

#[derive(Default, Debug, PartialEq, Clone, Copy)]
pub struct Margins {
  pub top: i32,
  pub left: i32,
  pub bottom: i32,
  pub right: i32,
}

impl Margins {
  pub fn top(mut self, margin: i32) -> Self {
    self.top = margin;
    self
  }

  pub fn left(mut self, margin: i32) -> Self {
    self.left = margin;
    self
  }

  pub fn bottom(mut self, margin: i32) -> Self {
    self.bottom = margin;
    self
  }

  pub fn right(mut self, margin: i32) -> Self {
    self.right = margin;
    self
  }
}

#[derive(Clone)]
pub struct Output {
  proxy: WlOutput,
  info: Option<OutputInfo>,
}

impl Output {
  pub fn proxy(&self) -> &WlOutput {
    &self.proxy
  }

  pub fn info(&self) -> Option<&OutputInfo> {
    self.info.as_ref()
  }
}

impl PartialEq for Output {
  fn eq(&self, other: &Self) -> bool {
    self.proxy == other.proxy
  }
}

#[allow(unpredictable_function_pointer_comparisons)]
#[derive(Props, Clone, PartialEq)]
pub struct LayerShellProps {
  pub content: fn() -> Element,
  #[props(default)]
  pub output: Option<Output>,
  #[props(default)]
  pub name: Option<String>,
  #[props(default = Layer::Top)]
  pub layer: Layer,
  #[props(default = Anchor::empty())]
  pub anchor: Anchor,
  #[props(default)]
  pub width: Option<u32>,
  #[props(default)]
  pub height: Option<u32>,
  #[props(default)]
  pub margins: Margins,
  #[props(default)]
  pub exclusive_zone: i32,
  #[props(default = true)]
  pub visible: bool,
}

#[component]
pub fn LayerShell(props: LayerShellProps) -> Element {
  let shell: LayerShellHandle = use_hook(consume_context);
  let mut current = use_signal(|| None);
  let attrs = LayerAttributes {
    namespace: props.name.clone(),
    layer: props.layer,
    anchor: props.anchor,
    width: props.width.unwrap_or_else(|| {
      if props.anchor.contains(Anchor::LEFT | Anchor::RIGHT) {
        0
      } else {
        100
      }
    }),
    height: props.height.unwrap_or_else(|| {
      if props.anchor.contains(Anchor::TOP | Anchor::BOTTOM) {
        0
      } else {
        100
      }
    }),
    margins: props.margins,
    exclusive_zone: props.exclusive_zone,
    output: props.output.map(|o| o.proxy.clone()),
  };

  let shell_clone = shell.clone();
  use_drop(move || {
    if let Ok(c) = current.try_read()
      && let Some(id) = *c
    {
      shell_clone.remove(id);
    }
  });

  let current_state = *current.read();
  if props.visible {
    if current_state.is_none() {
      current.set(shell.add(props.content, attrs).into());
    }
  } else {
    if let Some(id) = current_state {
      shell.remove(id);
      current.set(None);
    }
  }

  rsx! {}
}

pub fn launch(app: fn() -> Element) {
  LayerShellApp::new(app).run();
}

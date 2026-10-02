use std::{
  ffi::c_void,
  ptr::NonNull,
  sync::Arc,
  task::{Context as TaskContext, Waker},
  time::Instant,
};

use anyrender::{CompositeAlphaMode, RendererConfig, WindowRenderer};
use anyrender_vello_gpu::VelloGpuWindowRenderer;
use blitz_dom::{Document, UserAgentStylesheet};
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use dioxus_native_dom::{DioxusDocument, DocumentConfig};
use dioxus_signals::Signal;
use dioxus_vdom::{Element, ScopeId, VirtualDom};
use peniko::Color;
use raw_window_handle::{
  DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
  WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
};
use sctk::{
  compositor::{CompositorState, FrameCallbackData},
  globals::GlobalData,
  reexports::{
    client::{
      Connection, Proxy, QueueHandle,
      protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    protocols::wp::{
      fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, wp_fractional_scale_v1::WpFractionalScaleV1,
      },
      viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
  },
  shell::{
    WaylandSurface,
    wlr_layer::{Anchor, Layer, LayerShell, LayerSurface},
  },
};

use crate::app::{AppState, LayerId, LayerShellHandle, Margins, Output, UserState};

pub struct LayerWindowHandle {
  display: NonNull<c_void>,
  surface: NonNull<c_void>,
}

impl LayerWindowHandle {
  pub fn new(connection: &Connection, surface: &WlSurface) -> Self {
    Self {
      display: NonNull::new(connection.backend().display_ptr().cast()).unwrap(),
      surface: NonNull::new(surface.id().as_ptr().cast()).unwrap(),
    }
  }
}

unsafe impl Send for LayerWindowHandle {}
unsafe impl Sync for LayerWindowHandle {}

impl HasWindowHandle for LayerWindowHandle {
  fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
    let raw = RawWindowHandle::Wayland(WaylandWindowHandle::new(self.surface));
    Ok(unsafe { WindowHandle::borrow_raw(raw) })
  }
}

impl HasDisplayHandle for LayerWindowHandle {
  fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
    let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(self.display));
    Ok(unsafe { DisplayHandle::borrow_raw(raw) })
  }
}

#[derive(Debug, Clone)]
pub struct LayerAttributes {
  pub namespace: Option<String>,
  pub layer: Layer,
  pub anchor: Anchor,
  pub width: u32,
  pub height: u32,
  pub margins: Margins,
  pub exclusive_zone: i32,
  pub output: Option<WlOutput>,
}

pub struct LayerView {
  pub id: LayerId,
  pub layer: LayerSurface,
  pub doc: DioxusDocument,
  pub renderer: VelloGpuWindowRenderer,
  handle: Arc<LayerWindowHandle>,
  width: u32,
  height: u32,
  scale: f64,
  pub(crate) fractional_scale: Option<WpFractionalScaleV1>,
  viewport: Option<WpViewport>,
  animation_timer: Option<Instant>,
  first_configure: bool,
  frame_pending: bool,
  pub(crate) output: Signal<Option<Output>>,
}

impl LayerView {
  #[allow(clippy::too_many_arguments)]
  pub fn new<U: 'static>(
    connection: &Connection,
    compositor: &CompositorState,
    layer_shell: &LayerShell,
    qh: &QueueHandle<AppState<U>>,
    id: LayerId,
    component: fn() -> Element,
    attrs: LayerAttributes,
    shell_handle: &LayerShellHandle,
    user_state: &UserState<U>,
    outputs: Signal<Vec<Output>>,
    initial_output: Option<Output>,
    fractional_scale_manager: Option<&WpFractionalScaleManagerV1>,
    viewporter: Option<&WpViewporter>,
  ) -> Self {
    let surface = compositor.create_surface(qh);
    let (fractional_scale, viewport) = if let Some(fsm) = fractional_scale_manager
      && let Some(v) = viewporter
    {
      (
        Some(fsm.get_fractional_scale(&surface, qh, GlobalData)),
        Some(v.get_viewport(&surface, qh, ())),
      )
    } else {
      (None, None)
    };
    let layer = layer_shell.create_layer_surface(qh, surface, attrs.layer, attrs.namespace, attrs.output.as_ref());
    layer.set_anchor(attrs.anchor);
    layer.set_size(attrs.width, attrs.height);
    layer.set_margin(
      attrs.margins.top,
      attrs.margins.right,
      attrs.margins.bottom,
      attrs.margins.left,
    );
    layer.set_exclusive_zone(attrs.exclusive_zone);
    layer.commit();

    let handle = LayerWindowHandle::new(connection, layer.wl_surface()).into();
    let vdom = VirtualDom::new(component);

    vdom.provide_root_context(shell_handle.clone());
    vdom.provide_root_context(user_state.clone());
    vdom.provide_root_context(outputs);
    let output = vdom.in_scope(ScopeId::ROOT, || Signal::new_in_scope(initial_output, ScopeId::ROOT));
    vdom.provide_root_context(output);

    let mut doc = DioxusDocument::new(
      vdom,
      DocumentConfig {
        viewport: Some(Viewport::new(
          attrs.width.max(1),
          attrs.height.max(1),
          1.,
          ColorScheme::Light,
        )),
        ua_stylesheets: vec![
          UserAgentStylesheet::default_sheet(),
          UserAgentStylesheet::parse("* { box-sizing: border-box; } html, body, main { height: 100%; margin: 0; }"),
        ],
        ..Default::default()
      },
    );
    doc.initial_build();

    Self {
      id,
      layer,
      doc,
      renderer: VelloGpuWindowRenderer::with_options(
        RendererConfig::new()
          .base_color(Color::TRANSPARENT)
          .composite_alpha_mode(CompositeAlphaMode::Transparent),
      ),
      handle,
      width: attrs.width,
      height: attrs.height,
      scale: 1.,
      fractional_scale,
      viewport,
      animation_timer: None,
      first_configure: true,
      frame_pending: false,
      output,
    }
  }

  pub fn configure<U: 'static>(&mut self, width: u32, height: u32, qh: &QueueHandle<AppState<U>>) {
    self.width = width.max(1);
    self.height = height.max(1);
    self.sync_viewport();

    if self.first_configure {
      self.first_configure = false;
      let (w, h) = self.buffer_size();
      let handle = self.handle.clone();
      // TODO: use shared WGPU context
      self.renderer.resume(handle, w, h, || {});
      self.renderer.complete_resume();
    }

    self.draw(qh);
  }

  pub fn scale_changed<U: 'static>(&mut self, scale: f64, qh: &QueueHandle<AppState<U>>) {
    self.scale = scale;
    if self.fractional_scale.is_none() {
      self.layer.wl_surface().set_buffer_scale(scale as i32);
    }
    if !self.first_configure {
      self.sync_viewport();
      self.draw(qh);
    }
  }

  pub fn poll<U: 'static>(&mut self, waker: &Waker, qh: &QueueHandle<AppState<U>>) {
    let cx = TaskContext::from_waker(waker);
    if self.doc.poll(Some(cx)) && !self.first_configure {
      self.draw(qh);
    }
  }

  fn buffer_size(&self) -> (u32, u32) {
    (
      (self.width as f64 * self.scale).ceil() as u32,
      (self.height as f64 * self.scale).ceil() as u32,
    )
  }

  fn sync_viewport(&mut self) {
    let (w, h) = self.buffer_size();
    let scale = self.scale as f32;
    {
      let mut inner = self.doc.inner_mut();
      let mut viewport = inner.viewport_mut();
      viewport.window_size = (w, h);
      viewport.set_hidpi_scale(scale);
    }
    self.renderer.set_size(w, h);
    if let Some(viewport) = self.viewport.as_ref() {
      viewport.set_destination(self.width as i32, self.height as i32);
    }
  }

  pub fn draw<U: 'static>(&mut self, qh: &QueueHandle<AppState<U>>) {
    let time = if let Some(s) = self.animation_timer {
      Instant::now().duration_since(s).as_secs_f64()
    } else {
      self.animation_timer = Some(Instant::now());
      0.
    };
    let mut inner = self.doc.inner_mut();
    inner.resolve(time);

    let (w, h) = inner.viewport().window_size;
    let scale = inner.viewport().scale_f64();
    let blocked = inner.has_pending_critical_resources();
    let animating = inner.is_animating();

    if !blocked {
      self.renderer.render(|scene| {
        paint_scene(scene, &mut inner, scale, w, h, 0, 0);
      });
    }
    drop(inner);

    if animating && !self.frame_pending {
      self.frame_pending = true;
      self
        .layer
        .wl_surface()
        .frame(qh, FrameCallbackData(self.layer.wl_surface().clone()));
    }
  }

  pub fn frame_done<U: 'static>(&mut self, qh: &QueueHandle<AppState<U>>) {
    self.frame_pending = false;
    self.draw(qh);
  }
}

impl Drop for LayerView {
  fn drop(&mut self) {
    self.renderer.suspend();
    if let Some(fs) = self.fractional_scale.take() {
      fs.destroy();
    }
    if let Some(viewport) = self.viewport.take() {
      viewport.destroy();
    }
  }
}

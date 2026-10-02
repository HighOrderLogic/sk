use sk::{
  LayerShell, LayerShellApp, Margins,
  reexports::{
    dioxus_html::{
      GlobalAttributesExtension,
      elements::{html, prelude::*},
      extensions::*,
    },
    dioxus_vdom::Element,
    dioxus_vdom_macro::rsx,
    sctk::shell::wlr_layer::{Anchor, Layer},
  },
  use_output, use_outputs,
};

fn bar() -> Element {
  let output_name = use_output().and_then(|o| o.info().map(|i| format!("{} {}", i.make, i.model)));

  rsx! {
    div {
      width: "100%",
      height: "100%",
      display: "flex",
      align_items: "center",
      justify_content: "center",
      background: "#1a1a1a",
      color: "#e0e0e0",
      font_family: "system-ui",
      font_size: "15px",
      border_radius: "8px",
      if let Some(n) = output_name {
        "Hello world from {n}"
      } else {
        "Hello wolrd"
      }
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
  LayerShellApp::new(host).run();
}

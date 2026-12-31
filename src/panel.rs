// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! The Layers panel, as data that Hadal draws (hadal ADR-062): a document's layers and groups from the top
//! down with their masks, and the blend mode, opacity and mask of the selected one.

use crate::commands::{blend_label, blend_modes};
use crate::layers::{self, Entry, Layers, MASK};
use abyss_hadal_app::panel::{Blank, Button, Control, Fill, List, MoreArgs, Picture, Role, Shows, Switch};
use abyss_hadal_app::{Choice, Invocation, Panel, Shown, Target, Value};
use abyss_hadal_port_raster::{Content, Plane};

pub(crate) fn show(layers: &Layers) -> Shown {
    let summary = format!("layers={}", layers.entries().len());
    Shown { summary, panels: vec![Panel::new(Panel::LAYERS, controls(layers))] }
}

fn int(id: u64) -> Value {
    Value::Int(i64::try_from(id).expect("ids count up from 1"))
}

fn on_layer(id: &str, e: &Entry) -> Invocation {
    Invocation::new(id).arg("layer", int(e.layer.id.0))
}

fn args(list: &[(&str, Value)]) -> MoreArgs {
    list.iter().map(|(name, v)| (name.to_string(), v.clone())).collect()
}

/// A new layer or group goes into the selected group, else above the selected layer.
fn add(id: &str, selected: Option<&Entry>) -> Invocation {
    let inv = Invocation::new(id);
    match selected {
        Some(e) if e.is_group() => inv.arg("group", int(e.layer.id.0)),
        Some(e) => inv.arg("above", int(e.layer.id.0)),
        None => inv,
    }
}

fn controls(layers: &Layers) -> Vec<Control> {
    let selected = layers.selected();
    // Always the same controls, or the rows would jump when another layer is selected, and a double click
    // would miss.
    let of_selected = |id: &str| selected.map_or_else(|| Invocation::new(id), |e| on_layer(id, e));
    let has_mask = selected.is_some_and(Entry::has_mask);
    let mask_is_on = selected.is_some_and(Entry::is_masked);
    let layer_buttons = vec![
        Button::new("Add layer", add("tyrian.add_layer", selected)),
        Button::new("Add group", add("tyrian.add_group", selected)),
        Button::new("Delete", of_selected("tyrian.remove_layer")).on(selected.is_some()),
    ];
    let toggle = of_selected("tyrian.set_mask_enabled").arg("enabled", Value::Bool(!mask_is_on));
    let mask_buttons = vec![
        Button::new("Add mask", of_selected("tyrian.add_mask")).on(selected.is_some() && !has_mask),
        Button::new("Remove", of_selected("tyrian.remove_mask")).on(has_mask),
        Button::new("Invert", of_selected("tyrian.invert_mask")).on(has_mask),
        Button::new("On/off", toggle).on(has_mask),
    ];
    let mode = |m: &str| Choice { value: Value::Text(m.into()), label: blend_label(m) };
    let blend = Shows::Pick {
        options: selected.into_iter().flat_map(|e| blend_modes(e.is_group())).map(mode).collect(),
        picked: selected.map(|e| Value::Text(e.blend_name().into())),
        empty: "No layer".into(),
        fill: Fill::new(of_selected("tyrian.set_layer_blend"), "mode"),
    };
    let opacity = Shows::Slider {
        value: selected.map_or(1.0, |e| e.layer.opacity.into()),
        on: selected.is_some(),
        fill: Fill::new(of_selected("tyrian.set_layer_opacity"), "opacity"),
    };
    let target = match selected {
        Some(_) if layers.is_on_mask() => "Painting on the mask",
        Some(_) => "Painting on the layer",
        None => "No layer selected",
    };
    let list = List {
        rows: layers.rows().into_iter().map(|r| row(layers, r)).collect(),
        empty: "No layers.".into(),
        bottom: Some(args(&[("above", Value::Int(0)), ("group", Value::Int(0))])),
    };
    vec![
        Control::buttons("Layer actions", layer_buttons),
        Control::new("Look", Shows::Row { controls: vec![Control::new("Blend mode", blend), Control::new("Opacity", opacity)] }),
        Control::buttons("Mask actions", mask_buttons),
        Control::text("Painting on", Role::Status, target),
        Control::new("Layers", Shows::List(list)),
    ]
}

fn row(layers: &Layers, r: layers::Row<'_>) -> abyss_hadal_app::panel::Row {
    let e = r.entry;
    let id = e.layer.id.0;
    let selected = layers.selected().is_some_and(|s| s.layer.id.0 == id);
    let visible = e.layer.visible;
    let mut notes = vec![];
    if e.layer.clip {
        notes.push("Clipped".to_string());
    }
    if !matches!(e.blend_name(), "normal" | "pass-through") {
        notes.push(blend_label(e.blend_name()));
    }
    let percent = (e.layer.opacity * 100.0).round();
    if percent != 100.0 {
        notes.push(format!("{percent}%"));
    }
    abyss_hadal_app::panel::Row {
        id,
        depth: r.depth as u32,
        name: e.name.clone(),
        selected,
        select: Some(on_layer("tyrian.select_layer", e)),
        visible: Some(Switch { on: visible, run: on_layer("tyrian.set_layer_visible", e).arg("visible", Value::Bool(!visible)) }),
        pictures: pictures(e, selected.then(|| layers.is_on_mask())),
        notes,
        rename: Some(Fill::new(on_layer("tyrian.rename_layer", e), "name")),
        moves: Some(on_layer("tyrian.move_layer", e)),
        above: args(&[("above", int(id))]),
        bottom: e.is_group().then(|| args(&[("above", Value::Int(0)), ("group", int(id))])),
    }
}

/// The layer and, if it has one, its mask: white where it shows, black where it hides. Then a click picks
/// the one to paint on. `on_mask` is there for the selected layer: which it is now.
fn pictures(e: &Entry, on_mask: Option<bool>) -> Vec<Picture> {
    let layer = e.layer.id.0;
    let blank = match e.layer.content {
        Content::Group { .. } => Blank::Group,
        Content::Fill(rgba) => Blank::Colour { rgba },
        _ => Blank::Nothing,
    };
    // A fill or a group is always as it is here.
    let of = (blank == Blank::Nothing).then_some(Target { layer, mask: None });
    let mut own = Picture { of, blank, ..Picture::default() };
    if !e.has_mask() {
        return vec![own];
    }
    let pick = |mask| Some(on_layer("tyrian.select_layer", e).arg("mask", Value::Bool(mask)));
    (own.pick, own.picked) = (pick(false), on_mask == Some(false));
    // What it is without strokes.
    let v = if e.is_mask_inverted() { 0.0 } else { 1.0 };
    let Plane::Mask(shape) = MASK else { unreachable!("it is the plane of a mask") };
    let mask = Picture {
        of: Some(Target { layer, mask: Some(shape) }),
        blank: Blank::Colour { rgba: [v, v, v, 1.0] },
        off: !e.is_masked(),
        pick: pick(true),
        picked: on_mask == Some(true),
    };
    vec![own, mask]
}

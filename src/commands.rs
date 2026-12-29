// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! The command set `tyrian` (`docs/commands/tyrian.md`). Every edit names its layer by id, so a recipe
//! needs no selection. `tyrian.select_layer` picks the one a person works on, for the window.

use crate::layers::{Entry, Layers};
use abyss_hadal_core::{AppCommands, Args, Choice, Choices, CommandError, CommandSpec, Context, Effect, Kind, ParamKind, ParamSpec, Value};
use abyss_hadal_port_image::{Channels, Colour, Depth, EncodeFormat, EncodeSpec, MAX_PIXELS};
use abyss_hadal_port_image_host::ImageHost;
use abyss_hadal_port_raster::{BlendMode, Content, MaskStep};
use design_tokens::Rgba;
use std::collections::HashMap;
use std::sync::Arc;

fn edit(id: &'static str, title: &'static str, help: &'static str) -> CommandSpec {
    CommandSpec::new(id, title, Kind::Edit).needs_document().menu("Image").help(help)
}

fn layer() -> ParamSpec {
    ParamSpec::required("layer", ParamKind::Int { min: Some(1), max: None }, "The layer's id: 1 is the opened image").choices(LAYERS)
}

/// Lists for the forms of our commands ([`choices`]). A document's layers and groups by name:
const LAYERS: &str = "tyrian.layers";
/// What `above` takes: the top, the bottom, and the layers.
const PLACES: &str = "tyrian.places";
/// What `group` takes: outside every group, and the groups.
const GROUPS: &str = "tyrian.groups";
const BLEND_MODES: &str = "tyrian.blend_modes";

/// The values of the list named `source`.
pub(crate) fn choices(layers: &Layers, source: &str) -> Choices {
    let fixed = |value, label: &str| Choice { value: Value::Int(value), label: label.into() };
    let mut picked = None;
    let list = match source {
        LAYERS => {
            picked = layers.selected().map(id_value);
            named(layers, |_| true)
        }
        PLACES => [fixed(-1, "At the top"), fixed(0, "At the bottom")].into_iter().chain(named(layers, |_| true)).collect(),
        GROUPS => [fixed(0, "Outside every group")].into_iter().chain(named(layers, Entry::is_group)).collect(),
        BLEND_MODES => {
            // Whichever layer the form names, so with the mode for groups if there is one.
            let mode = |m: &str| Choice { value: Value::Text(m.into()), label: blend_label(m) };
            blend_modes(layers.entries().iter().any(Entry::is_group)).map(mode).collect()
        }
        _ => vec![],
    };
    Choices { list, picked }
}

fn id_value(e: &Entry) -> Value {
    Value::Int(i64::try_from(e.layer.id.0).expect("ids count up from 1"))
}

/// The layers that `keep` takes, by name, in the order of the Layers panel.
fn named(layers: &Layers, keep: fn(&Entry) -> bool) -> Vec<Choice> {
    let rows = layers.rows();
    let mut names = HashMap::<&str, usize>::new();
    for r in &rows {
        *names.entry(&r.entry.name).or_default() += 1;
    }
    // A name that is there twice says where it is in the panel, whose rows these are.
    let label = |i: usize, name: &str| if names[name] > 1 { format!("{name} (row {})", i + 1) } else { name.into() };
    let kept = rows.iter().enumerate().filter(|(_, r)| keep(r.entry));
    kept.map(|(i, r)| Choice { value: id_value(r.entry), label: label(i, &r.entry.name) }).collect()
}

/// Without a layer there is none to name.
fn has_layers(ctx: &Context) -> Result<(), CommandError> {
    match ctx.active_doc().and_then(|d| d.state_as::<Layers>()) {
        Some(l) if l.entries().is_empty() => Err(CommandError::Failed("this document has no layers".into())),
        _ => Ok(()),
    }
}

fn name() -> ParamSpec {
    ParamSpec::optional("name", ParamKind::Text, Value::Text(String::new()), "Its name; empty for one made from its id")
}

fn above() -> ParamSpec {
    let kind = ParamKind::Int { min: Some(-1), max: None };
    ParamSpec::optional("above", kind, Value::Int(-1), "The layer it goes on top of; 0 for the bottom, -1 for the top").choices(PLACES)
}

fn group() -> ParamSpec {
    let kind = ParamKind::Int { min: Some(0), max: None };
    let help = "The group whose bottom or top `above` means; 0 for outside every group. Above a layer, it goes in that layer's group";
    ParamSpec::optional("group", kind, Value::Int(0), help).choices(GROUPS)
}

/// Edits the active document, which is one of ours. A refused edit leaves it alone.
fn change(ctx: &mut Context, f: impl FnOnce(&mut Layers) -> Result<(), String>) -> Result<Effect<Context>, String> {
    let mut refused = None;
    let effect = ctx.edit_active(|layers: &mut Layers| {
        let before = layers.clone();
        refused = f(layers).err();
        Box::new(move |layers: &mut Layers| *layers = before)
    })?;
    refused.map_or(Ok(effect), Err)
}

/// A new document starts from a transparent sRGB image, so it opens, saves and recovers like a picture.
fn new_canvas(ctx: &mut Context, a: &Args, images: Arc<ImageHost>) -> Result<Effect<Context>, String> {
    let side = |name| u32::try_from(a.int(name)).map_err(|_| format!("the {name} is too large"));
    let (width, height) = (side("width")?, side("height")?);
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(format!("{width} x {height} is too large: a canvas has at most {} megapixels", MAX_PIXELS / 1_000_000));
    }
    let depth = match a.int("depth") {
        8 => Depth::U8,
        16 => Depth::U16,
        other => return Err(format!("a canvas has 8 or 16 bits per channel, not {other}")),
    };
    let colour = Colour { srgb_intent: Some(0), ..Colour::default() };
    let spec = EncodeSpec { format: EncodeFormat::Png, width, height, depth, channels: Channels::Rgba, colour };
    // The tiles come zeroed, which is transparent.
    ctx.create(crate::ID, "Untitled", "png", move |path| images.write(path, spec, |_, _, _| Ok(())).map(drop))
}

pub fn register(r: &mut AppCommands<'_>, images: &Arc<ImageHost>) {
    let images = images.clone();
    let side = |name, help| ParamSpec::required(name, ParamKind::Int { min: Some(1), max: None }, help);
    r.register(
        CommandSpec::new("tyrian.new", "New canvas", Kind::App)
            .menu("File")
            .param(side("width", "Pixels across"))
            .param(side("height", "Pixels down"))
            .param(ParamSpec::optional("depth", ParamKind::Int { min: Some(8), max: Some(16) }, Value::Int(8), "Bits per channel: 8 or 16"))
            .help("Starts a transparent sRGB document with one empty layer"),
        move |ctx, a| new_canvas(ctx, a, images.clone()),
    );
    r.register(edit("tyrian.add_layer", "Add layer", "Adds an empty layer").param(name()).param(above()).param(group()), |ctx, a| {
        change(ctx, |l| l.add(Content::pixels([0, 0]), a.text("name"), a.int("above"), a.int("group")).map(drop))
    });
    r.register(
        edit("tyrian.add_group", "Add group", "Adds an empty group for layers").param(name()).param(above()).param(group()),
        |ctx, a| change(ctx, |l| l.add(Content::Group { isolated: false }, a.text("name"), a.int("above"), a.int("group")).map(drop)),
    );
    r.register(
        edit("tyrian.add_fill_layer", "Add fill layer", "Adds a layer of one colour")
            .param(ParamSpec::required("color", ParamKind::Color, "sRGB RRGGBB or RRGGBBAA, with or without #"))
            .param(name())
            .param(above())
            .param(group()),
        |ctx, a| {
            let c = Rgba::parse(a.text("color")).ok_or("bad colour")?;
            let fill = Content::Fill([c.r, c.g, c.b, c.a].map(|v| f32::from(v) / 255.0));
            change(ctx, |l| l.add(fill, a.text("name"), a.int("above"), a.int("group")).map(drop))
        },
    );
    r.register_when(
        edit("tyrian.remove_layer", "Delete layer", "Deletes a layer, or a group with everything in it").param(layer()),
        has_layers,
        |ctx, a| change(ctx, |l| l.remove(a.int("layer"))),
    );
    r.register_when(
        edit("tyrian.move_layer", "Move layer", "Moves a layer up or down, or into or out of a group")
            .param(layer())
            .param(above())
            .param(group()),
        has_layers,
        |ctx, a| change(ctx, |l| l.reorder(a.int("layer"), a.int("above"), a.int("group"))),
    );
    r.register_when(
        CommandSpec::new("tyrian.select_layer", "Select layer", Kind::View)
            .needs_document()
            .param(layer())
            .param(ParamSpec::optional("mask", ParamKind::Bool, Value::Bool(false), "Paint on the layer's mask instead of its pixels"))
            .help("Picks the layer to work on in the window. Edits name their layer, so this is not part of the history"),
        has_layers,
        |ctx, a| {
            let mut done = Ok(());
            // Not recorded, so there is nothing to take back.
            ctx.edit_active(|l: &mut Layers| {
                done = l.select(a.int("layer"), a.bool("mask"));
                Box::new(|_| {})
            })?;
            done.map(|()| Effect::Done)
        },
    );
    r.register_when(
        edit("tyrian.rename_layer", "Rename layer", "Renames a layer").param(layer()).param(ParamSpec::required(
            "name",
            ParamKind::Text,
            "Its new name",
        )),
        has_layers,
        |ctx, a| {
            let name = a.text("name").trim();
            if name.is_empty() {
                return Err("a layer needs a name".into());
            }
            change(ctx, |l| l.set(a.int("layer"), |e| e.name = name.into()))
        },
    );
    r.register_when(
        edit("tyrian.set_layer_visible", "Show or hide layer", "Shows or hides a layer").param(layer()).param(ParamSpec::required(
            "visible",
            ParamKind::Bool,
            "Whether it shows",
        )),
        has_layers,
        |ctx, a| change(ctx, |l| l.set(a.int("layer"), |e| e.layer.visible = a.bool("visible"))),
    );
    r.register_when(
        edit("tyrian.set_layer_opacity", "Set layer opacity", "Sets how much of a layer shows").param(layer()).param(ParamSpec::required(
            "opacity",
            ParamKind::Float { min: Some(0.0), max: Some(1.0) },
            "0 to 1",
        )),
        has_layers,
        |ctx, a| change(ctx, |l| l.set(a.int("layer"), |e| e.layer.opacity = a.float("opacity") as f32)),
    );
    r.register_when(
        edit("tyrian.set_layer_blend", "Set blend mode", "Sets how a layer mixes with what is below it").param(layer()).param(
            ParamSpec::required("mode", ParamKind::Text, "For example normal, multiply or soft-light; for a group also pass-through")
                .choices(BLEND_MODES),
        ),
        has_layers,
        |ctx, a| {
            let mut known = Ok(());
            change(ctx, |l| {
                l.set(a.int("layer"), |e| known = set_blend(e, a.text("mode")))?;
                known
            })
        },
    );
    r.register_when(
        edit("tyrian.set_layer_clip", "Clip layer", "Shows a layer only where the one it is clipped to has pixels")
            .param(layer())
            .param(ParamSpec::required("clip", ParamKind::Bool, "Whether it is clipped to the layer below")),
        has_layers,
        |ctx, a| change(ctx, |l| l.set(a.int("layer"), |e| e.layer.clip = a.bool("clip"))),
    );
    let mask = |id, title, help| edit(id, title, help).param(layer());
    r.register_when(
        mask("tyrian.add_mask", "Add layer mask", "Adds a mask to a layer or a group. Black paint on it hides, white shows again"),
        has_layers,
        |ctx, a| change(ctx, |l| l.add_mask(a.int("layer"))),
    );
    r.register_when(
        mask("tyrian.remove_mask", "Delete layer mask", "Deletes a layer's mask, so that the whole layer shows"),
        has_layers,
        |ctx, a| change(ctx, |l| l.remove_mask(a.int("layer"))),
    );
    r.register_when(
        mask("tyrian.invert_mask", "Invert layer mask", "Shows what a layer's mask hides, and hides what it shows"),
        has_layers,
        |ctx, a| {
            change(ctx, |l| {
                l.set_mask(a.int("layer"), |m| {
                    for step in &mut m.steps {
                        if let MaskStep::Shape(s) = step {
                            s.invert = !s.invert;
                        }
                    }
                })
            })
        },
    );
    r.register_when(
        mask(
            "tyrian.set_mask_enabled",
            "Switch layer mask on or off",
            "Switches a layer's mask on or off, and keeps what is painted on it",
        )
        .param(ParamSpec::required("enabled", ParamKind::Bool, "Whether it hides anything")),
        has_layers,
        |ctx, a| change(ctx, |l| l.set_mask(a.int("layer"), |m| m.enabled = a.bool("enabled"))),
    );
}

fn set_blend(e: &mut Entry, wanted: &str) -> Result<(), String> {
    if e.is_group() && wanted == PASS_THROUGH {
        (e.layer.content, e.layer.blend) = (Content::Group { isolated: false }, BlendMode::Normal);
        return Ok(());
    }
    let mode = BlendMode::ALL.into_iter().find(|m| blend_name(*m) == wanted);
    e.layer.blend = mode.ok_or_else(|| {
        let names: Vec<_> = blend_modes(e.is_group()).collect();
        format!("no blend mode `{wanted}`; there are {}", names.join(", "))
    })?;
    if e.is_group() {
        e.layer.content = Content::Group { isolated: true };
    }
    Ok(())
}

/// The layers of a group with this mode mix with what is below the group, as if they were not in one.
/// With any other mode they mix on their own first.
pub(crate) const PASS_THROUGH: &str = "pass-through";

/// The modes `tyrian.set_layer_blend` takes, for a group or for any other layer.
pub fn blend_modes(group: bool) -> impl Iterator<Item = &'static str> {
    group.then_some(PASS_THROUGH).into_iter().chain(BlendMode::ALL.into_iter().map(blend_name))
}

/// A blend mode of [`blend_modes`] as the window shows it, for example "Soft light".
pub fn blend_label(mode: &str) -> String {
    let words = mode.replace('-', " ");
    let first = words.chars().next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(words.chars().skip(1)).collect()
}

/// A blend mode in commands: the last part of its name in the port.
pub(crate) fn blend_name(mode: BlendMode) -> &'static str {
    mode.capability().map_or("normal", |c| c.rsplit('.').next().unwrap_or(c))
}

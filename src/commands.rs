// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! The command set `tyrian` (`docs/commands/tyrian.md`). Every edit names its layer by id, so a recipe
//! needs no selection. `tyrian.select_layer` picks the one a person works on, for the window.

use crate::layers::{Entry, How, Layers};
use crate::moving::Change;
use crate::selecting;
use abyss_hadal_app::{Args, Choice, Choices, CommandSpec, Commands, Images, Kind, NewFile, ParamKind, ParamSpec, Value};
use abyss_hadal_port_image::{Channels, Colour, Depth, EncodeFormat, EncodeSpec, MAX_PIXELS};
use abyss_hadal_port_raster::{BlendMode, Content, MaskStep, Sampling};
use design_tokens::Rgba;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

pub(crate) fn edit(id: &'static str, title: &'static str, help: &'static str) -> CommandSpec {
    CommandSpec::new(id, title, Kind::Edit).needs_document().menu("Image").help(help)
}

pub(crate) fn layer() -> ParamSpec {
    ParamSpec::required("layer", ParamKind::Int { min: Some(1), max: None }, "The layer's id: 1 is the opened image").choices(LAYERS)
}

/// The layers a command works on together, as one step of the history.
fn these() -> ParamSpec {
    ParamSpec::required("layers", ParamKind::Text, "Ids of layers and groups with commas between them, for example 2,5").choices(SELECTION)
}

fn ids(a: &Args) -> Result<Vec<i64>, String> {
    let ids = a.text("layers").split(',').map(|id| id.trim().parse().map_err(|_| format!("`{}` is not a layer's id", id.trim())));
    ids.collect()
}

/// Layers as [`these`] takes them.
pub(crate) fn ids_value(layers: &[&Entry]) -> Value {
    Value::Text(layers.iter().map(|e| e.layer.id.0.to_string()).collect::<Vec<_>>().join(","))
}

/// Lists for the forms of our commands ([`choices`]). A document's layers and groups by name:
const LAYERS: &str = "tyrian.layers";
/// What `above` takes: the top, the bottom, and the layers.
const PLACES: &str = "tyrian.places";
/// What `group` takes: outside every group, and the groups.
const GROUPS: &str = "tyrian.groups";
/// Only the groups.
const ONLY_GROUPS: &str = "tyrian.only_groups";
/// What is selected, as one value.
const SELECTION: &str = "tyrian.selection";
const HOW: &str = "tyrian.how";
const BLEND_MODES: &str = "tyrian.blend_modes";
const SAMPLINGS: &str = "tyrian.samplings";
const DIRECTIONS: &str = "tyrian.directions";
const ANCHORS: &str = "tyrian.anchors";

/// The command that crops, which Hadal's crop tool runs.
pub(crate) const CROP: &str = "tyrian.crop";

/// The command that adds a picture as a layer, which Hadal runs for a file that is dropped on the canvas.
pub(crate) const PLACE: &str = "tyrian.place_image";

/// What of the picture stays in place when the canvas changes size: its name, how the form shows it, and
/// how much of the new space goes to its left and above it, in halves.
const SIDES: [(&str, &str, [i64; 2]); 9] = [
    ("center", "Middle", [1, 1]),
    ("top-left", "Top left", [0, 0]),
    ("top", "Top", [1, 0]),
    ("top-right", "Top right", [2, 0]),
    ("left", "Left", [0, 1]),
    ("right", "Right", [2, 1]),
    ("bottom-left", "Bottom left", [0, 2]),
    ("bottom", "Bottom", [1, 2]),
    ("bottom-right", "Bottom right", [2, 2]),
];

/// The values of the list named `source`.
pub(crate) fn choices(layers: &Layers, source: &str) -> Choices {
    let fixed = |value, label: &str| Choice { value: Value::Int(value), label: label.into() };
    let word = |value: &str, label: &str| Choice { value: Value::Text(value.into()), label: label.into() };
    let mut picked = None;
    let list = match source {
        LAYERS => {
            picked = layers.selected().map(id_value);
            named(layers, |_| true)
        }
        PLACES => [fixed(-1, "At the top"), fixed(0, "At the bottom")].into_iter().chain(named(layers, |_| true)).collect(),
        GROUPS => [fixed(0, "Outside every group")].into_iter().chain(named(layers, Entry::is_group)).collect(),
        ONLY_GROUPS => {
            picked = layers.selected().filter(|e| e.is_group()).map(id_value);
            named(layers, Entry::is_group)
        }
        SELECTION => {
            let all = layers.selection();
            let label = match &all[..] {
                [] => return Choices::default(),
                [a] => a.name.clone(),
                [a, b] => format!("{}, {}", a.name, b.name),
                [a, more @ ..] => format!("{} and {} more", a.name, more.len()),
            };
            picked = Some(ids_value(&all));
            vec![Choice { value: ids_value(&all), label }]
        }
        HOW => vec![word("only", "Only this one"), word("also", "This one too, or no longer"), word("through", "All up to this one")],
        BLEND_MODES => {
            // Whichever layer the form names, so with the mode for groups if there is one.
            let mode = |m: &str| Choice { value: Value::Text(m.into()), label: blend_label(m) };
            blend_modes(layers.entries().iter().any(Entry::is_group)).map(mode).collect()
        }
        SAMPLINGS => vec![word("cubic", "Cubic: sharp"), word("linear", "Linear: soft"), word("nearest", "Nearest: hard pixels")],
        ANCHORS => SIDES.iter().map(|(name, label, _)| word(name, label)).collect(),
        DIRECTIONS => vec![word("horizontal", "Left and right"), word("vertical", "Top and bottom")],
        selecting::JOINS => return selecting::joins(),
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
pub(crate) fn has_layers(l: &Layers) -> Result<(), String> {
    if l.entries().is_empty() { Err("this document has no layers".into()) } else { Ok(()) }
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

/// A new document starts from a transparent sRGB image, so it opens, saves and recovers like a picture.
fn new_canvas(a: &Args, images: Arc<dyn Images>) -> Result<NewFile, String> {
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
    let make = move |path: &Path| images.write(path, spec, &mut |_, _, _| Ok(())).map(drop);
    Ok(NewFile { name: "Untitled".into(), make: Box::new(make) })
}

pub fn register(r: &mut Commands<Layers>, images: &Arc<dyn Images>) {
    let (images, images_too) = (images.clone(), images);
    let side = |name, help| ParamSpec::required(name, ParamKind::Int { min: Some(1), max: None }, help);
    r.create(
        CommandSpec::new("tyrian.new", "New canvas", Kind::App)
            .menu("File")
            .param(side("width", "Pixels across"))
            .param(side("height", "Pixels down"))
            .param(ParamSpec::optional("depth", ParamKind::Int { min: Some(8), max: Some(16) }, Value::Int(8), "Bits per channel: 8 or 16"))
            .help("Starts a transparent sRGB document with one empty layer"),
        "png",
        move |a| new_canvas(a, images.clone()),
    );
    r.register(edit("tyrian.add_layer", "Add layer", "Adds an empty layer").param(name()).param(above()).param(group()), |l, a| {
        l.add(Content::pixels([0, 0]), a.text("name"), a.int("above"), a.int("group")).map(drop)
    });
    r.register(
        edit("tyrian.add_group", "Add group", "Adds an empty group for layers").param(name()).param(above()).param(group()),
        |l, a| l.add(Content::Group { isolated: false }, a.text("name"), a.int("above"), a.int("group")).map(drop),
    );
    r.register(
        edit("tyrian.add_fill_layer", "Add fill layer", "Adds a layer of one colour, with a mask of what is selected if something is")
            .param(ParamSpec::required("color", ParamKind::Color, "sRGB RRGGBB or RRGGBBAA, with or without #"))
            .param(name())
            .param(above())
            .param(group()),
        |l, a| {
            let c = Rgba::parse(a.text("color")).ok_or("bad colour")?;
            let fill = Content::Fill([c.r, c.g, c.b, c.a].map(|v| f32::from(v) / 255.0));
            let id = l.add(fill, a.text("name"), a.int("above"), a.int("group"))?;
            let Some(region) = l.region.clone() else { return Ok(()) };
            l.set(id as i64, |e| (e.layer.mask, e.mask_strokes) = selecting::selected_mask(region))
        },
    );
    r.register_when(
        edit("tyrian.fill", "Fill", "Puts a colour on a layer, or on its mask: on all of the canvas, or on what is selected")
            .param(layer())
            .param(ParamSpec::required("color", ParamKind::Color, "sRGB RRGGBB or RRGGBBAA, with or without #"))
            .param(ParamSpec::optional("mask", ParamKind::Bool, Value::Bool(false), "Fill the layer's mask instead of its pixels")),
        has_layers,
        |l, a| l.fill(a.int("layer"), a.bool("mask"), Rgba::parse(a.text("color")).ok_or("bad colour")?),
    );
    r.register_when(
        edit("tyrian.remove_layer", "Delete layer", "Deletes a layer, or a group with everything in it").param(layer()),
        has_layers,
        |l, a| l.remove(&[a.int("layer")]),
    );
    r.register_when(
        edit("tyrian.move_layer", "Move layer", "Moves a layer up or down, or into or out of a group")
            .param(layer())
            .param(above())
            .param(group()),
        has_layers,
        |l, a| l.reorder(&[a.int("layer")], a.int("above"), a.int("group")),
    );
    r.register_when(
        CommandSpec::new("tyrian.select_layer", "Select layer", Kind::View)
            .needs_document()
            .param(layer())
            .param(ParamSpec::optional("mask", ParamKind::Bool, Value::Bool(false), "Paint on the layer's mask instead of its pixels"))
            .param(
                ParamSpec::optional("how", ParamKind::Text, Value::Text("only".into()), "only, also (adds it, or takes it out) or through")
                    .choices(HOW),
            )
            .help("Picks the layer to work on in the window. Edits name their layer, so this is not part of the history"),
        has_layers,
        |l, a| {
            let how = match a.text("how") {
                "only" => How::Only,
                "also" => How::Also,
                "through" => How::Through,
                other => return Err(format!("no way to select called `{other}`; there are only, also and through")),
            };
            l.select(a.int("layer"), a.bool("mask"), how)
        },
    );
    r.register_when(
        edit("tyrian.rename_layer", "Rename layer", "Renames a layer").param(layer()).param(ParamSpec::required(
            "name",
            ParamKind::Text,
            "Its new name",
        )),
        has_layers,
        |l, a| {
            let name = a.text("name").trim();
            if name.is_empty() {
                return Err("a layer needs a name".into());
            }
            l.set(a.int("layer"), |e| e.name = name.into())
        },
    );
    r.register_when(
        edit("tyrian.set_layer_visible", "Show or hide layer", "Shows or hides a layer").param(layer()).param(ParamSpec::required(
            "visible",
            ParamKind::Bool,
            "Whether it shows",
        )),
        has_layers,
        |l, a| l.set(a.int("layer"), |e| e.layer.visible = a.bool("visible")),
    );
    r.register_when(
        edit("tyrian.set_layer_opacity", "Set layer opacity", "Sets how much of a layer shows").param(layer()).param(ParamSpec::required(
            "opacity",
            ParamKind::Float { min: Some(0.0), max: Some(1.0) },
            "0 to 1",
        )),
        has_layers,
        |l, a| l.look(a.int("layer"), |e| e.layer.opacity = a.float("opacity") as f32),
    );
    r.register_when(
        edit("tyrian.set_layer_blend", "Set blend mode", "Sets how a layer mixes with what is below it").param(layer()).param(
            ParamSpec::required("mode", ParamKind::Text, "For example normal, multiply or soft-light; for a group also pass-through")
                .choices(BLEND_MODES),
        ),
        has_layers,
        |l, a| {
            let mut known = Ok(());
            l.look(a.int("layer"), |e| known = set_blend(e, a.text("mode")))?;
            known
        },
    );
    r.register_when(
        edit("tyrian.set_layer_clip", "Clip layer", "Shows a layer only where the one it is clipped to has pixels")
            .param(layer())
            .param(ParamSpec::required("clip", ParamKind::Bool, "Whether it is clipped to the layer below")),
        has_layers,
        |l, a| l.look(a.int("layer"), |e| e.layer.clip = a.bool("clip")),
    );
    register_together(r);
    selecting::register(r);
    register_places(r);
    register_place(r, images_too);
    register_image(r, images_too);
    let mask = |id, title, help| edit(id, title, help).param(layer());
    r.register_when(
        mask("tyrian.add_mask", "Add layer mask", "Adds a mask to a layer or a group. Black paint on it hides, white shows again"),
        has_layers,
        |l, a| l.add_mask(a.int("layer")),
    );
    r.register_when(
        mask("tyrian.remove_mask", "Delete layer mask", "Deletes a layer's mask, so that the whole layer shows"),
        has_layers,
        |l, a| l.remove_mask(a.int("layer")),
    );
    r.register_when(
        mask("tyrian.invert_mask", "Invert layer mask", "Shows what a layer's mask hides, and hides what it shows"),
        has_layers,
        |l, a| {
            l.set_mask(a.int("layer"), |m| {
                for step in &mut m.steps {
                    if let MaskStep::Shape(s) = step {
                        s.invert = !s.invert;
                    }
                }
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
        |l, a| l.set_mask(a.int("layer"), |m| m.enabled = a.bool("enabled")),
    );
}

/// Copying, merging and locking, and what works on several layers.
fn register_together(r: &mut Commands<Layers>) {
    r.register_when(
        edit("tyrian.duplicate_layer", "Duplicate layer", "Copies a layer, or a group with everything in it, with masks and strokes")
            .param(layer())
            .param(ParamSpec::optional(
                "name",
                ParamKind::Text,
                Value::Text(String::new()),
                "The copy's name; empty for one after the layer's",
            )),
        has_layers,
        |l, a| l.duplicate(a.int("layer"), a.text("name").trim()),
    );
    r.register_when(
        edit("tyrian.merge_down", "Merge down", "Makes one layer of a layer and the one right below it").param(layer()),
        has_layers,
        |l, a| l.merge_down(a.int("layer")),
    );
    r.register_when(
        edit("tyrian.merge_layers", "Merge layers", "Makes one layer of several that lie on each other").param(these()),
        has_layers,
        |l, a| l.merge(&ids(a)?),
    );
    let which = ParamSpec::required("group", ParamKind::Int { min: Some(1), max: None }, "The group's id").choices(ONLY_GROUPS);
    r.register_when(
        edit("tyrian.merge_group", "Merge group", "Makes one layer of a group. What is hidden in it is deleted").param(which),
        |l| if l.entries().iter().any(Entry::is_group) { Ok(()) } else { Err("this document has no groups".into()) },
        |l, a| l.merge_group(a.int("group")),
    );
    r.register_when(
        edit("tyrian.flatten", "Flatten image", "Makes one layer of all that shows. Hidden layers are deleted"),
        has_layers,
        |l, _| l.flatten(),
    );
    let locked = |help| ParamSpec::required("locked", ParamKind::Bool, help);
    r.register_when(
        edit("tyrian.set_layer_locked", "Lock or unlock layer", "Protects a layer, or a group with everything in it, from changes")
            .param(layer())
            .param(locked("Whether it is protected")),
        has_layers,
        |l, a| l.set(a.int("layer"), |e| e.locked = a.bool("locked")),
    );
    r.register_when(
        edit(
            "tyrian.set_transparency_locked",
            "Lock or unlock transparency",
            "Keeps paint on what is there: no pixel gets more or less see-through",
        )
        .param(layer())
        .param(locked("Whether its transparency stays")),
        has_layers,
        |l, a| l.lock_alpha(a.int("layer"), a.bool("locked")),
    );
    r.register_when(
        edit("tyrian.group_layers", "Group layers", "Puts layers in a new group").param(these()).param(name()),
        has_layers,
        |l, a| l.group(&ids(a)?, a.text("name").trim()),
    );
    r.register_when(
        edit("tyrian.remove_layers", "Delete layers", "Deletes several layers and groups with everything in them").param(these()),
        has_layers,
        |l, a| l.remove(&ids(a)?),
    );
    r.register_when(
        edit("tyrian.move_layers", "Move layers", "Moves several layers up or down, or into or out of a group. They stay in order")
            .param(these())
            .param(above())
            .param(group()),
        has_layers,
        |l, a| l.reorder(&ids(a)?, a.int("above"), a.int("group")),
    );
    let whole = |name, help| ParamSpec::required(name, ParamKind::Int { min: None, max: None }, help);
    r.register_when(
        edit("tyrian.move_layers_by", "Move layers on the canvas", "Moves several layers and their masks")
            .param(these())
            .param(whole("x", "Pixels to the right; negative for the left"))
            .param(whole("y", "Pixels down; negative for up")),
        has_layers,
        |l, a| l.transform(&ids(a)?, Change::Move([a.int("x"), a.int("y")])),
    );
    r.register_when(
        edit("tyrian.set_layers_visible", "Show or hide layers", "Shows or hides several layers")
            .param(these())
            .param(ParamSpec::required("visible", ParamKind::Bool, "Whether they show")),
        has_layers,
        |l, a| l.show(&ids(a)?, a.bool("visible")),
    );
}

/// The commands that change where a layer is on the canvas.
fn register_places(r: &mut Commands<Layers>) {
    let whole = |name, help| ParamSpec::required(name, ParamKind::Int { min: None, max: None }, help);
    let point = |name, help| ParamSpec::required(name, ParamKind::Float { min: None, max: None }, help);
    let around = |c: CommandSpec| {
        c.param(point("x", "The point that stays in place: canvas pixels from the left"))
            .param(point("y", "The point that stays in place: canvas pixels from the top"))
            .param(sampling())
    };
    r.register_when(
        edit("tyrian.move_layer_by", "Move layer on the canvas", "Moves a layer and its mask, or everything in a group")
            .param(layer())
            .param(whole("x", "Pixels to the right; negative for the left"))
            .param(whole("y", "Pixels down; negative for up")),
        has_layers,
        |l, a| l.transform(&[a.int("layer")], Change::Move([a.int("x"), a.int("y")])),
    );
    let factor = |min| ParamKind::Float { min: Some(min), max: Some(1000.0) };
    r.register_when(
        around(
            edit("tyrian.scale_layer", "Scale layer", "Makes a layer and its mask, or everything in a group, larger or smaller")
                .param(layer())
                .param(ParamSpec::required("width", factor(0.001), "Times its width: 0.5 for half, 2 for double"))
                .param(ParamSpec::optional("height", factor(0.0), Value::Float(0.0), "Times its height; 0 for the same as `width`")),
        ),
        has_layers,
        |l, a| {
            let (width, height) = (a.float("width"), a.float("height"));
            let height = match height {
                0.0 => width,
                h if h < 0.001 => return Err("the height is 0, or at least 0.001".into()),
                h => h,
            };
            l.transform(&[a.int("layer")], Change::scale([width, height], [a.float("x"), a.float("y")], sampling_of(a)?))
        },
    );
    r.register_when(
        around(
            edit("tyrian.rotate_layer", "Rotate layer", "Turns a layer and its mask, or everything in a group")
                .param(layer())
                .param(point("degrees", "Clockwise; negative for the other way")),
        ),
        has_layers,
        |l, a| l.transform(&[a.int("layer")], Change::rotate(a.float("degrees"), [a.float("x"), a.float("y")], sampling_of(a)?)),
    );
    r.register_when(
        edit("tyrian.flip_layer", "Flip layer", "Mirrors a layer and its mask, or everything in a group")
            .param(layer())
            .param(direction())
            .param(point("at", "Where the mirror is: canvas pixels from the left, or from the top for vertical")),
        has_layers,
        |l, a| l.transform(&[a.int("layer")], Change::flip(is_horizontal(a)?, a.float("at"))),
    );
    r.register_when(
        edit(
            "tyrian.reset_layer",
            "Reset layer size and rotation",
            "Undoes all scaling, turning and flipping of a layer. It keeps its moves",
        )
        .param(layer()),
        has_layers,
        |l, a| l.transform(&[a.int("layer")], Change::Reset),
    );
}

/// How large the canvas is. It only looks into the file while the engine has not read it, as when a saved document
/// opens.
fn size_of(images: &Arc<dyn Images>) -> impl Fn(&Layers) -> Result<[u32; 2], String> + Clone + Send + Sync + 'static {
    let images = images.clone();
    move |l| l.size(|path| images.size(path).map(|(w, h)| [w, h]))
}

fn register_place(r: &mut Commands<Layers>, images: &Arc<dyn Images>) {
    let (canvas, images) = (size_of(images), images.clone());
    let help = "Adds a picture as a layer in the middle of the canvas, at its own size. The document keeps a copy of the file";
    r.register(
        edit(PLACE, "Place image", help)
            .param(ParamSpec::required("path", ParamKind::Path, "A PNG, JPEG, TIFF or WebP file").kept("name"))
            .param(ParamSpec::optional("name", ParamKind::Text, Value::Text(String::new()), "Its name; empty for the file's"))
            .param(above())
            .param(group()),
        move |l, a| {
            let (path, name) = (Path::new(a.text("path")), a.text("name"));
            let (w, h) = images.size(path).map_err(|e| format!("cannot place `{name}`: {e}"))?;
            l.place(path, [w, h], canvas(l)?, name, [a.int("above"), a.int("group")])
        },
    );
}

/// The commands that change the whole image: the canvas and everything on it.
fn register_image(r: &mut Commands<Layers>, images: &Arc<dyn Images>) {
    let size = size_of(images);
    let whole = |name, help| ParamSpec::required(name, ParamKind::Int { min: None, max: None }, help);
    let side = |name, help| ParamSpec::required(name, ParamKind::Int { min: Some(1), max: None }, help);
    let look = size.clone();
    r.register(
        edit(CROP, "Crop image", "Cuts the canvas to a rectangle. What is cut off is kept, and shows again on a larger canvas")
            .param(whole("x", "Its left edge: canvas pixels from the left"))
            .param(whole("y", "Its top edge: canvas pixels from the top"))
            .param(side("width", "Pixels across"))
            .param(side("height", "Pixels down")),
        move |l, a| {
            let at = [a.int("x"), a.int("y")];
            let to = [a.int("width"), a.int("height")];
            let had = look(l)?;
            // It may reach past the canvas, but not miss it.
            if (0..2).any(|i| at[i] >= i64::from(had[i]) || at[i].saturating_add(to[i]) <= 0) {
                return Err(format!("that rectangle is off the canvas, which is {} x {}", had[0], had[1]));
            }
            l.change_image(to.map(|v| v as f64), Change::Move(at.map(|v| -v)))
        },
    );
    let look = size.clone();
    let anchor = "What of the picture stays in place: center, top, bottom, left, right, or a corner such as top-left";
    r.register(
        edit("tyrian.resize_canvas", "Canvas size", "Adds space around the picture or cuts it off. Nothing is scaled")
            .param(side("width", "Pixels across"))
            .param(side("height", "Pixels down"))
            .param(ParamSpec::optional("anchor", ParamKind::Text, Value::Text("center".into()), anchor).choices(ANCHORS)),
        move |l, a| {
            let wanted = a.text("anchor");
            let (_, _, halves) = SIDES.iter().find(|(name, ..)| *name == wanted).ok_or_else(|| {
                let names: Vec<_> = SIDES.iter().map(|(name, ..)| *name).collect();
                format!("no anchor `{wanted}`; there are {}", names.join(", "))
            })?;
            let (had, to) = (look(l)?, [a.int("width"), a.int("height")]);
            let by = [0, 1].map(|i| (to[i].saturating_sub(i64::from(had[i])).saturating_mul(halves[i])).div_euclid(2));
            l.change_image(to.map(|v| v as f64), Change::Move(by))
        },
    );
    let look = size.clone();
    let either = |name, help| ParamSpec::optional(name, ParamKind::Int { min: Some(0), max: None }, Value::Int(0), help);
    r.register(
        edit("tyrian.resize_image", "Image size", "Makes the canvas and everything on it larger or smaller")
            .param(either("width", "Pixels across; 0 to follow the height and keep the proportions"))
            .param(either("height", "Pixels down; 0 to follow the width and keep the proportions"))
            .param(sampling()),
        move |l, a| {
            let had = look(l)?.map(f64::from);
            let follow = |by: f64, i: usize| (had[i] * by).round().max(1.0);
            let to = match [a.int("width") as f64, a.int("height") as f64] {
                [0.0, 0.0] => return Err("give a width, a height or both".into()),
                [w, 0.0] => [w, follow(w / had[0], 1)],
                [0.0, h] => [follow(h / had[1], 0), h],
                both => both,
            };
            l.change_image(to, Change::scale([to[0] / had[0], to[1] / had[1]], [0.0, 0.0], sampling_of(a)?))
        },
    );
    let look = size.clone();
    r.register(
        edit("tyrian.rotate_image", "Rotate image", "Turns everything, on a canvas that just holds it")
            .param(ParamSpec::required("degrees", ParamKind::Float { min: None, max: None }, "Clockwise; negative for the other way"))
            .param(sampling()),
        move |l, a| {
            let (change, to) = Change::rotate_canvas(look(l)?, a.float("degrees"), sampling_of(a)?);
            l.change_image(to, change)
        },
    );
    r.register(edit("tyrian.flip_image", "Flip image", "Mirrors everything").param(direction()), move |l, a| {
        let (had, horizontal) = (size(l)?.map(f64::from), is_horizontal(a)?);
        l.change_image(had, Change::flip(horizontal, had[usize::from(!horizontal)] / 2.0))
    });
}

fn sampling() -> ParamSpec {
    let help = "How its pixels are made: cubic (sharp), linear (soft) or nearest (hard pixels). It counts for all changes so far";
    ParamSpec::optional("sampling", ParamKind::Text, Value::Text("cubic".into()), help).choices(SAMPLINGS)
}

fn direction() -> ParamSpec {
    ParamSpec::required("direction", ParamKind::Text, "What changes sides: horizontal (left and right) or vertical").choices(DIRECTIONS)
}

fn is_horizontal(a: &Args) -> Result<bool, String> {
    match a.text("direction") {
        "horizontal" => Ok(true),
        "vertical" => Ok(false),
        other => Err(format!("no direction `{other}`; there are horizontal and vertical")),
    }
}

fn sampling_of(a: &Args) -> Result<Sampling, String> {
    match a.text("sampling") {
        "cubic" => Ok(Sampling::Cubic),
        "linear" => Ok(Sampling::Linear),
        "nearest" => Ok(Sampling::Nearest),
        other => Err(format!("no sampling `{other}`; there are cubic, linear and nearest")),
    }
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

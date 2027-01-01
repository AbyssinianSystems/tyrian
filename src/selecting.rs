// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! What part of the canvas is selected, and the commands that change it. A document holds the steps that led
//! there, as it does for paint, and the engine makes the pixels (hadal ADR-069). Paint stays inside what is
//! selected when it is painted.
//!
//! Which layers are selected is something else: that is in `layers.rs`.

use crate::commands::{edit, has_layers, layer};
use crate::layers::{Entry, Layers, MASK};
use crate::painting::Strokes;
use abyss_hadal_app::{Args, Choice, Choices, CommandSpec, Commands, ParamKind, ParamSpec, Selects, Value};
use abyss_hadal_port_raster::{
    Area, Combine, Content, Graph, Layer, LayerId, MAX_CORNERS, MAX_SELECT_RADIUS, Mask, Plane, SelectStep, SelectionTiles,
};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

/// The commands that Hadal's selection tools run.
pub(crate) const SELECTS: Selects = Selects {
    rectangle: "tyrian.select_rectangle",
    ellipse: "tyrian.select_ellipse",
    lasso: "tyrian.select_lasso",
    none: "tyrian.select_none",
};

const _: () = assert!(Selects::MAX_CORNERS <= MAX_CORNERS);

/// What the parameter `how` takes.
pub(crate) const JOINS: &str = "tyrian.joins";

/// What is selected. A clone is cheap, and so is comparing it with one: two that came from the same step are the
/// same one.
#[derive(Clone, Debug)]
pub(crate) struct Region(Arc<Made>);

/// The last step, and what was selected before it.
#[derive(Debug)]
pub(crate) struct Made {
    /// `None`: no selection, so that all could be painted.
    pub before: Option<Region>,
    pub step: Step,
    /// How large the canvas was. `None`: as large as the opened image.
    pub canvas: Option<[u32; 2]>,
    /// For `kept.rs`.
    pub digest: OnceLock<String>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    Do(SelectStep),
    /// What a mask shows, in place of what was selected.
    Mask(Shown),
}

/// A layer's mask as it was: white seen through it.
#[derive(Debug, PartialEq)]
pub(crate) struct Shown {
    layer: Layer,
    pub strokes: Strokes,
}

impl Shown {
    fn of(e: &Entry) -> Shown {
        let mask = e.layer.mask.clone().map(|m| Mask { enabled: true, ..m });
        Shown { layer: Layer { mask, ..Layer::new(e.layer.id, Content::Fill([1.0; 4])) }, strokes: e.mask_strokes.clone() }
    }

    pub(crate) fn graph(&self) -> Graph {
        Graph { layers: vec![self.layer.clone()] }
    }

    pub(crate) fn place(&self) -> (LayerId, Plane) {
        (self.layer.id, MASK)
    }
}

impl std::ops::Deref for Region {
    type Target = Made;
    fn deref(&self) -> &Made {
        &self.0
    }
}

impl PartialEq for Region {
    fn eq(&self, o: &Region) -> bool {
        // Step by step and not by calling itself: there can be thousands.
        let (mut a, mut b) = (self, o);
        loop {
            if Arc::ptr_eq(&a.0, &b.0) {
                return true;
            }
            if a.step != b.step || a.canvas != b.canvas {
                return false;
            }
            match (&a.before, &b.before) {
                (Some(x), Some(y)) => (a, b) = (x, y),
                (None, None) => return true,
                _ => return false,
            }
        }
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        // For the same reason.
        let mut next = self.before.take();
        while let Some(Region(made)) = next {
            next = Arc::into_inner(made).and_then(|mut made| made.before.take());
        }
    }
}

impl Region {
    /// This step and those before it, the last one first.
    pub(crate) fn steps(&self) -> impl Iterator<Item = &Region> {
        std::iter::successors(Some(self), |r| r.before.as_ref())
    }

    /// How large the canvas was, in a document whose file's image is `file` large.
    pub(crate) fn canvas_or(&self, file: [u32; 2]) -> (u32, u32) {
        self.canvas.unwrap_or(file).into()
    }
}

/// The pixels of the latest selections of a document, so that undo and redo work none out again.
#[derive(Default)]
pub(crate) struct Regions(VecDeque<(Region, SelectionTiles)>);

/// How much they may hold, and how many always stay, whatever their size.
const MAX_REGIONS: usize = 256 << 20;
const MIN_REGIONS: usize = 2;

impl Regions {
    pub(crate) fn get(&self, region: &Region) -> Option<SelectionTiles> {
        self.0.iter().rev().find(|(r, _)| r == region).map(|(_, tiles)| tiles.clone())
    }

    pub(crate) fn add(&mut self, region: Region, tiles: SelectionTiles) {
        self.0.push_back((region, tiles));
        let bytes = |tiles: &SelectionTiles| tiles.values().map(|t| t.len()).sum::<usize>();
        let mut all: usize = self.0.iter().map(|(_, t)| bytes(t)).sum();
        while all > MAX_REGIONS && self.0.len() > MIN_REGIONS {
            all -= self.0.pop_front().map_or(0, |(_, t)| bytes(&t));
        }
    }
}

impl Layers {
    /// Takes a step from what is selected now, or with `anew` from nothing that it depends on.
    fn select_area(&mut self, step: Step, anew: bool) -> Result<(), String> {
        if let Step::Do(step) = &step {
            step.validate().map_err(|e| e.to_string())?;
        }
        let before = self.region.clone().filter(|_| !anew);
        self.region = Some(Region(Arc::new(Made { before, step, canvas: self.canvas, digest: OnceLock::new() })));
        Ok(())
    }

    fn select_shape(&mut self, area: Area, how: &str) -> Result<(), String> {
        let combine = match how {
            Selects::REPLACE => None,
            // To and with no selection there is only the shape.
            Selects::ADD => self.region.as_ref().map(|_| Combine::Add),
            Selects::INTERSECT => self.region.as_ref().map(|_| Combine::Intersect),
            Selects::SUBTRACT => Some(Combine::Subtract),
            other => return Err(format!("no way to select called `{other}`; there are replace, add, subtract and intersect")),
        };
        self.select_area(Step::Do(SelectStep::Area { area, combine }), combine.is_none())
    }

    /// Gives a layer a mask that shows what is selected, and picks it to paint on.
    fn mask_from_selection(&mut self, id: i64) -> Result<(), String> {
        let region = self.region.clone().ok_or(NO_REGION)?;
        self.add_mask(id)?;
        self.set(id, |e| (e.layer.mask, e.mask_strokes) = selected_mask(region))
    }

    fn selection_from_mask(&mut self, id: i64) -> Result<(), String> {
        let e = &self.entries()[self.position(id)?];
        if !e.has_mask() {
            return Err(format!("layer {id} (`{}`) has no mask", e.name));
        }
        self.select_area(Step::Mask(Shown::of(e)), true)
    }
}

/// The mask that shows what is selected.
pub(crate) fn selected_mask(region: Region) -> (Option<Mask>, Strokes) {
    (Some(Mask::plain([0, 0], 0.0)), Strokes::selected(region))
}

const NO_REGION: &str = "nothing is selected on the canvas";

fn has_region(l: &Layers) -> Result<(), String> {
    if l.region.is_some() { Ok(()) } else { Err(NO_REGION.into()) }
}

fn has_mask(l: &Layers) -> Result<(), String> {
    if l.entries().iter().any(Entry::has_mask) { Ok(()) } else { Err("no layer has a mask".into()) }
}

pub(crate) fn joins() -> Choices {
    let word = |value: &str, label: &str| Choice { value: Value::Text(value.into()), label: label.into() };
    let list = vec![
        word(Selects::REPLACE, "In place of what is selected"),
        word(Selects::ADD, "Add to it"),
        word(Selects::SUBTRACT, "Take away from it"),
        word(Selects::INTERSECT, "Only what is in both"),
    ];
    Choices { list, picked: None }
}

pub(crate) fn register(r: &mut Commands<Layers>) {
    let select = |id, title, help| edit(id, title, help).menu("Select");
    let how = || {
        let help = "replace what is selected, add to it, subtract from it, or intersect: only what is in both";
        ParamSpec::optional("how", ParamKind::Text, Value::Text(Selects::REPLACE.into()), help).choices(JOINS)
    };
    let number = |name, help| ParamSpec::required(name, ParamKind::Float { min: None, max: None }, help);
    let shape = |c: CommandSpec| {
        c.param(number("x", "Its left edge: canvas pixels from the left"))
            .param(number("y", "Its top edge: canvas pixels from the top"))
            .param(number("width", "Pixels across"))
            .param(number("height", "Pixels down"))
            .param(how())
    };
    fn bounds(a: &Args) -> ([f32; 2], [f32; 2]) {
        let [x, y, width, height] = ["x", "y", "width", "height"].map(|name| a.float(name) as f32);
        ([x, y], [width, height])
    }
    let all = select("tyrian.select_all", "Select all", "Selects the whole canvas. Paint and fills stay inside what is selected");
    r.register(all.shortcut("Mod+A"), |l, _| l.select_area(Step::Do(SelectStep::All), true));
    let none = select(SELECTS.none, "Select none", "Drops the selection, so that the whole canvas can be painted again");
    r.register_when(none.shortcut("Mod+D"), has_region, |l, _| {
        l.region = None;
        Ok(())
    });
    let invert = select("tyrian.invert_selection", "Invert selection", "Selects what was not selected, and the other way round");
    r.register_when(invert.shortcut("Mod+Shift+I"), has_region, |l, _| l.select_area(Step::Do(SelectStep::Invert), false));
    r.register(shape(select(SELECTS.rectangle, "Select rectangle", "Selects a rectangle of the canvas")), |l, a| {
        let (at, size) = bounds(a);
        l.select_shape(Area::Rectangle { at, size }, a.text("how"))
    });
    r.register(shape(select(SELECTS.ellipse, "Select ellipse", "Selects the ellipse that fits in a rectangle")), |l, a| {
        let (at, size) = bounds(a);
        l.select_shape(Area::Ellipse { at, size }, a.text("how"))
    });
    let points = ParamSpec::required("points", ParamKind::Text, "Its corners in canvas pixels, for example 10,10 90,10 50,80");
    r.register(select(SELECTS.lasso, "Select lasso", "Selects a shape by its corners").param(points).param(how()), |l, a| {
        l.select_shape(Area::Polygon(corners(a.text("points"))?), a.text("how"))
    });
    let radius =
        || ParamSpec::required("radius", ParamKind::Int { min: Some(1), max: Some(MAX_SELECT_RADIUS.into()) }, "How far, in pixels");
    type Move = fn(u32) -> SelectStep;
    let steps: [(_, _, _, Move); 3] = [
        ("tyrian.feather_selection", "Feather selection", "Makes the edge of what is selected soft", SelectStep::Feather),
        ("tyrian.grow_selection", "Grow selection", "Moves the edge of what is selected outwards", SelectStep::Grow),
        ("tyrian.shrink_selection", "Shrink selection", "Moves the edge of what is selected inwards", SelectStep::Shrink),
    ];
    for (id, title, help, step) in steps {
        r.register_when(select(id, title, help).param(radius()), has_region, move |l, a| {
            let radius = u32::try_from(a.int("radius")).map_err(|e| e.to_string())?;
            l.select_area(Step::Do(step(radius)), false)
        });
    }
    let from = select("tyrian.select_mask", "Selection from mask", "Selects what a layer's mask shows, as much as it shows it");
    r.register_when(from.param(layer()), has_mask, |l, a| l.selection_from_mask(a.int("layer")));
    let to =
        select("tyrian.mask_from_selection", "Mask from selection", "Adds a mask to a layer or a group that shows only what is selected");
    let ready = |l: &Layers| has_layers(l).and_then(|()| has_region(l));
    r.register_when(to.param(layer()), ready, |l, a| l.mask_from_selection(a.int("layer")));
}

/// Reads corners as [`Selects::lasso`] has them.
fn corners(text: &str) -> Result<Vec<[f32; 2]>, String> {
    let corner = |c: &str| {
        let (x, y) = c.split_once(',')?;
        Some([x.parse().ok()?, y.parse().ok()?])
    };
    text.split_whitespace().map(|c| corner(c).ok_or_else(|| format!("`{c}` is not a corner: write x,y"))).collect()
}

/// Says in text what is selected, for `kept.rs` to take a digest of. `strokes` does so for a mask's.
pub(crate) fn describe(region: &Region, strokes: impl Fn(LayerId, &Strokes) -> String) -> String {
    let mut out = String::new();
    for r in region.steps() {
        let _ = match &r.step {
            Step::Do(step) => writeln!(out, "{step:?} {:?}", r.canvas),
            Step::Mask(m) => writeln!(out, "{:?} {} {:?}", m.layer, strokes(m.layer.id, &m.strokes), r.canvas),
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rectangle(l: &mut Layers, x: f32, how: &str) -> Result<(), String> {
        l.select_shape(Area::Rectangle { at: [x, 0.0], size: [5.0, 5.0] }, how)
    }

    #[test]
    fn a_shape_in_place_of_others_forgets_them() {
        let mut l = Layers::of_image("a.png");
        let steps = |l: &Layers| l.region.as_ref().map_or(0, |r| r.steps().count());
        rectangle(&mut l, 1.0, "add").unwrap();
        assert_eq!(
            l.region.as_ref().unwrap().step,
            Step::Do(SelectStep::Area { area: Area::Rectangle { at: [1.0, 0.0], size: [5.0, 5.0] }, combine: None })
        );
        rectangle(&mut l, 2.0, "subtract").unwrap();
        rectangle(&mut l, 3.0, "intersect").unwrap();
        assert_eq!(steps(&l), 3);
        rectangle(&mut l, 3.0, "replace").unwrap();
        assert_eq!(steps(&l), 1);
        let before = l.clone();
        assert!(rectangle(&mut l, f32::NAN, "add").is_err() && rectangle(&mut l, 1.0, "xor").unwrap_err().contains("`xor`"));
        assert_eq!(l, before);
    }

    #[test]
    fn a_long_way_to_a_selection_is_compared_and_let_go() {
        let long = || {
            let mut l = Layers::of_image("a.png");
            (0..200_000u32).for_each(|i| rectangle(&mut l, (i % 7) as f32, "add").unwrap());
            l.region.unwrap()
        };
        let (a, b) = (long(), long());
        assert!(a == b && a != *b.before.as_ref().unwrap());
    }

    #[test]
    fn corners_are_read_as_the_tools_write_them() {
        assert_eq!(corners("1,2 3.5,-4  5,6").unwrap(), [[1.0, 2.0], [3.5, -4.0], [5.0, 6.0]]);
        assert_eq!(corners("1,2 3").unwrap_err(), "`3` is not a corner: write x,y");
    }
}

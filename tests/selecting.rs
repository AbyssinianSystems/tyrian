// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Selecting a part of the canvas: what paint does inside it, masks, and that it is kept. With the real engines in
//! process, and compared by pixels.

use abyss_hadal_adapter_image::ImageEngine;
use abyss_hadal_adapter_raster::RasterEngine as Adapter;
use abyss_hadal_app::{Peek, link_and_peek};
use abyss_hadal_core::{Config, Invocation, Job, Shell, Value};
use abyss_hadal_port_image::ImagePort;
use abyss_hadal_port_image_host::ImageHost;
use abyss_hadal_port_raster::{RasterPort, Reply, Request, SelectStep};
use abyss_hadal_tyrian::{EngineLaunch, Layers, Tyrian};
use brush_model::Point;
use brush_model::text::write_points;
use port_harness::adapter::{Handler, RequestCtx};
use port_harness::supervisor::Launch;
use port_harness::{Hello, PortError};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How often the adapter worked out a selection, painted or filled.
struct Counted(Adapter, Arc<AtomicUsize>);

impl Handler<RasterPort> for Counted {
    fn hello(&self) -> Hello {
        self.0.hello()
    }
    fn handle(&self, req: Request, ctx: &RequestCtx<'_, RasterPort>) -> Result<Reply, PortError> {
        // Tiles that are kept are put back after one of these two.
        let cheap = matches!(req, Request::Select { step: SelectStep::Drop | SelectStep::Nothing, .. });
        if !cheap && matches!(req, Request::StrokeBegin { .. } | Request::Fill { .. } | Request::Select { .. }) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
        self.0.handle(req, ctx)
    }
}

struct Test {
    s: Shell,
    docs: Peek<Layers>,
    worked: Arc<AtomicUsize>,
}

const W: u32 = 300;
const H: u32 = 270;
const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const NONE: [u8; 4] = [0; 4];

fn text(v: impl Into<String>) -> Value {
    Value::Text(v.into())
}

fn cmd(id: &str, args: &[(&str, Value)]) -> Invocation {
    args.iter().fold(Invocation::new(format!("tyrian.{id}")), |i, (k, v)| i.arg(k, v.clone()))
}

fn shape(id: &str, [x, y, w, h]: [f64; 4], how: &str) -> Invocation {
    cmd(id, &[("x", Value::Float(x)), ("y", Value::Float(y)), ("width", Value::Float(w)), ("height", Value::Float(h)), ("how", text(how))])
}

fn rectangle(at: [f64; 4], how: &str) -> Invocation {
    shape("select_rectangle", at, how)
}

fn on(id: &str, layer: i64) -> Invocation {
    cmd(id, &[("layer", Value::Int(layer))])
}

fn by(id: &str, radius: i64) -> Invocation {
    cmd(id, &[("radius", Value::Int(radius))])
}

fn fill(layer: i64, color: &str) -> Invocation {
    on("fill", layer).arg("color", text(color))
}

/// Over the seam between the tiles, across most of the canvas.
fn line(y: f32) -> Vec<Point> {
    (0..30u16).map(|i| Point::new(20.0 + f32::from(i) * 9.0, y, f32::from(i) * 8.0)).collect()
}

fn stroke(layer: i64, mask: i64, brush: &str, y: f32) -> Invocation {
    let inv = Invocation::new("brush.stroke").arg("layer", text(layer.to_string())).arg("mask", Value::Int(mask));
    inv.arg("brush", text(brush)).arg("points", text(write_points(&line(y))))
}

const ROUND: &str = "size=60 hardness=1 color=0,0,1";

impl Test {
    fn new(dir: &Path) -> Test {
        let worked = Arc::new(AtomicUsize::new(0));
        let count = worked.clone();
        let raster = EngineLaunch::Custom(Arc::new(move || {
            let count = count.clone();
            let adapter = move || Box::new(Counted(Adapter::new(false, None), count.clone())) as Box<dyn Handler<RasterPort>>;
            Launch::InProcess(Arc::new(adapter))
        }));
        let image = || Launch::InProcess(Arc::new(|| Box::new(ImageEngine::new(false, None)) as Box<dyn Handler<ImagePort>>));
        let images = Arc::new(ImageHost::new(move || Ok(image())));
        let config = Config { documents_dir: Some(dir.join("state")), journal: true, ..Config::default() };
        let (app, docs) = link_and_peek(Tyrian::new(raster, images));
        let (s, warning) = Shell::new(config, vec![app]);
        assert_eq!(warning, None);
        Test { s, docs, worked }
    }

    /// An empty canvas of two tiles each way, with layer 1 on it.
    fn canvas(dir: &Path) -> Test {
        let mut t = Test::new(dir);
        t.run(&cmd("new", &[("width", Value::Int(W.into())), ("height", Value::Int(H.into()))]));
        t
    }

    fn run(&mut self, inv: &Invocation) -> String {
        self.s.run(inv).unwrap_or_else(|e| panic!("{inv:?}: {e}"))
    }

    fn refused(&mut self, inv: &Invocation) -> String {
        let before = self.layers();
        let why = self.s.run(inv).unwrap_err().to_string();
        assert_eq!(self.layers(), before);
        why
    }

    fn path(&mut self, id: &str, path: &Path) {
        self.run(&Invocation::new(id).arg("path", text(path.to_str().unwrap())));
    }

    fn layers(&self) -> Arc<Layers> {
        self.docs.state(self.s.active_doc().unwrap().id()).unwrap()
    }

    fn at(&self, x: u32, y: u32) -> [u8; 4] {
        self.s.active_doc().unwrap().image().unwrap().pyramid.pixel(0, x.into(), y.into())
    }

    fn shown(&self) -> Vec<[u8; 4]> {
        (0..H).flat_map(|y| (0..W).map(move |x| (x, y))).map(|(x, y)| self.at(x, y)).collect()
    }

    fn outline(&self) -> Vec<Vec<[i32; 2]>> {
        self.s.active_doc().unwrap().outline().loops().to_vec()
    }

    /// How much is selected of each pixel, seen by what a fill does to an empty layer.
    fn selected(&mut self) -> Vec<u8> {
        self.run(&cmd("add_layer", &[]));
        let id = self.layers().selected().unwrap().layer.id.0 as i64;
        let others: Vec<String> =
            self.layers().entries().iter().map(|e| e.layer.id.0.to_string()).filter(|o| *o != id.to_string()).collect();
        self.run(&cmd("set_layers_visible", &[("layers", text(others.join(","))), ("visible", Value::Bool(false))]));
        self.run(&fill(id, "FF0000"));
        let out = self.shown().iter().map(|px| px[3]).collect();
        (0..3).for_each(|_| drop(self.run(&Invocation::new("history.undo"))));
        out
    }

    fn worked(&self) -> usize {
        self.worked.swap(0, Ordering::SeqCst)
    }
}

/// How many pixels are selected, counting parts.
fn area(selected: &[u8]) -> f64 {
    selected.iter().map(|v| f64::from(*v)).sum::<f64>() / 255.0
}

fn of(selected: &[u8], x: u32, y: u32) -> u8 {
    selected[(y * W + x) as usize]
}

#[test]
fn shapes_are_selected_joined_and_changed() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    let all = f64::from(W * H);
    let mut expect = |inv: Invocation, want: f64| {
        t.run(&inv);
        let got = area(&t.selected());
        assert!((got - want).abs() <= want * 0.002 + 0.01, "{inv:?}: {got} instead of {want}");
    };
    let rect = |how| rectangle([200.0, 200.0, 50.0, 60.0], how);
    expect(rect("add"), 3000.0);
    expect(rectangle([225.0, 200.0, 50.0, 60.0], "add"), 4500.0);
    expect(rect("subtract"), 1500.0);
    expect(Invocation::new("tyrian.invert_selection"), all - 1500.0);
    expect(rect("intersect"), 3000.0);
    expect(by("grow_selection", 5), 3000.0 + 110.0 * 10.0 + std::f64::consts::PI * 25.0);
    expect(by("shrink_selection", 5), 3000.0);
    expect(by("feather_selection", 8), 3000.0);
    expect(cmd("select_all", &[]), all);
    expect(rect("subtract"), all - 3000.0);
    expect(shape("select_ellipse", [100.0, 100.0, 120.0, 100.0], "replace"), std::f64::consts::PI * 60.0 * 50.0);
    let lasso = cmd("select_lasso", &[("points", text("10,10 210,10 10,210")), ("how", text("replace"))]);
    expect(lasso, 20000.0);
    t.run(&cmd("select_none", &[]));
    assert_eq!(area(&t.selected()), all, "without a selection everything can be painted");
    t.run(&rect("subtract"));
    assert_eq!(area(&t.selected()), all - 3000.0, "so what is taken away is taken from all");
    t.run(&by("feather_selection", 8));
    let soft = t.selected();
    assert!(of(&soft, 191, 230) == 255 && of(&soft, 208, 230) == 0 && (100..155).contains(&of(&soft, 199, 230)));
}

#[test]
fn paint_stays_inside_the_selection() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    t.run(&rectangle([100.0, 20.0, 180.0, 200.0], "replace"));
    t.run(&fill(1, "FF0000"));
    assert_eq!([t.at(99, 50), t.at(100, 50), t.at(279, 219), t.at(280, 219), t.at(150, 220)], [NONE, RED, RED, NONE, NONE]);
    t.run(&rectangle([0.0, 0.0, 150.0, 270.0], "replace"));
    t.run(&stroke(1, -1, ROUND, 100.0));
    assert_eq!([t.at(60, 100), t.at(149, 100), t.at(150, 100), t.at(200, 100)], [BLUE, BLUE, RED, RED]);
    t.run(&stroke(1, -1, "size=60 hardness=1 mode=erase", 180.0));
    assert_eq!([t.at(120, 180), t.at(149, 180), t.at(150, 180)], [NONE, NONE, RED]);
    // A later selection does not change what was painted in an earlier one.
    let before = t.shown();
    t.run(&cmd("select_none", &[]));
    assert!(t.shown() == before);
    t.run(&stroke(1, -1, ROUND, 50.0));
    assert_eq!(t.at(200, 50), BLUE);
    // Soft: half red where half is selected.
    t.run(&cmd("select_all", &[]));
    t.run(&fill(1, "00FF0080"));
    assert_eq!(t.at(200, 180), [127, 128, 0, 255]);
}

#[test]
fn a_fill_keeps_to_the_same_rules_as_a_stroke() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    t.run(&stroke(1, -1, ROUND, 100.0));
    t.run(&cmd("set_transparency_locked", &[("layer", Value::Int(1)), ("locked", Value::Bool(true))]));
    t.run(&fill(1, "FF0000"));
    assert_eq!([t.at(100, 100), t.at(100, 200)], [RED, NONE]);
    t.run(&on("add_mask", 1));
    t.run(&rectangle([0.0, 0.0, 120.0, 270.0], "replace"));
    t.run(&fill(1, "000000").arg("mask", Value::Bool(true)));
    assert_eq!([t.at(100, 100), t.at(120, 100)], [NONE, RED]);
    t.run(&on("invert_mask", 1));
    assert_eq!([t.at(100, 100), t.at(120, 100)], [RED, NONE]);
    t.run(&fill(1, "000000").arg("mask", Value::Bool(true)));
    assert_eq!(t.at(100, 100), NONE, "black hides on an inverted mask too");
    assert!(t.refused(&fill(1, "FF000000")).contains("see-through"));
    t.run(&cmd("add_group", &[]));
    assert!(t.refused(&fill(2, "FF0000")).contains("is a group"));
    assert!(t.refused(&fill(2, "FF0000").arg("mask", Value::Bool(true))).contains("has no mask"));
    t.run(&cmd("set_layer_locked", &[("layer", Value::Int(1)), ("locked", Value::Bool(true))]));
    assert!(t.refused(&fill(1, "FF0000")).contains("is locked"));
}

#[test]
fn a_selection_becomes_a_mask_and_a_mask_a_selection() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    t.run(&fill(1, "FF0000"));
    t.run(&shape("select_ellipse", [60.0, 50.0, 200.0, 180.0], "replace"));
    t.run(&by("feather_selection", 20));
    let soft = t.selected();
    t.run(&on("mask_from_selection", 1));
    t.run(&cmd("select_none", &[]));
    let alpha = |t: &Test| t.shown().iter().map(|px| px[3]).collect::<Vec<_>>();
    assert!(alpha(&t) == soft, "the layer shows where it was selected");
    assert!(t.layers().is_on_mask());
    // Also while it is off, and painted on.
    t.run(&stroke(1, 0, "size=40 hardness=1 color=0,0,0", 140.0));
    let holed = alpha(&t);
    assert!(holed != soft && of(&holed, 150, 140) == 0);
    t.run(&cmd("set_mask_enabled", &[("layer", Value::Int(1)), ("enabled", Value::Bool(false))]));
    t.run(&on("select_mask", 1));
    assert!(t.selected() == holed);
    t.run(&on("invert_mask", 1));
    t.run(&on("select_mask", 1));
    assert!(t.selected().iter().zip(&holed).all(|(a, b)| a + b == 255));
    // Later changes of the mask do not change the selection.
    t.run(&on("remove_mask", 1));
    assert!(t.selected().iter().zip(&holed).all(|(a, b)| a + b == 255));
    // A fill layer gets the selection as its mask.
    t.run(&rectangle([10.0, 10.0, 50.0, 50.0], "replace"));
    t.run(&cmd("add_fill_layer", &[("color", text("0000FF"))]));
    assert_eq!([t.at(9, 9), t.at(10, 10), t.at(59, 59), t.at(60, 60)], [RED, BLUE, BLUE, RED]);
    t.run(&cmd("move_layer_by", &[("layer", Value::Int(2)), ("x", Value::Int(100)), ("y", Value::Int(0))]));
    assert_eq!([t.at(10, 10), t.at(110, 10), t.at(159, 59)], [RED, BLUE, BLUE], "and it moves with the layer");
}

/// Every command of selecting, with paint, a fill and masks under different selections.
fn edits() -> Vec<Invocation> {
    vec![
        rectangle([100.5, 20.0, 150.0, 200.0], "replace"),
        fill(1, "FF8000"),
        by("feather_selection", 12),
        stroke(1, -1, ROUND, 100.0),
        shape("select_ellipse", [20.0, 90.0, 260.0, 170.0], "subtract"),
        cmd("add_layer", &[]),
        stroke(2, -1, "size=90 color=0,0.6,0 opacity=0.7", 80.0),
        cmd("invert_selection", &[]),
        on("mask_from_selection", 2),
        by("grow_selection", 9),
        stroke(2, 0, "size=50 color=0,0,0 hardness=0.4", 130.0),
        cmd("select_lasso", &[("points", text("20,20 280,60 150,250 120,90")), ("how", text("add"))]),
        fill(2, "8000FFC0"),
        by("shrink_selection", 4),
        on("select_mask", 2),
        stroke(1, -1, "size=70 mode=erase opacity=0.8", 200.0),
        cmd("add_fill_layer", &[("color", text("00808080"))]),
        cmd("crop", &[("x", Value::Int(10)), ("y", Value::Int(5)), ("width", Value::Int(W.into())), ("height", Value::Int(H.into()))]),
        cmd("select_all", &[]),
        rectangle([0.0, 0.0, 99.0, 99.0], "intersect"),
        fill(1, "FFFFFF"),
        cmd("merge_down", &[("layer", Value::Int(3))]),
        cmd("select_none", &[]),
        cmd("flatten", &[]),
    ]
}

#[test]
fn selections_undo_and_are_kept_by_saving_and_recipes() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    let state = |t: &Test| (t.shown(), t.outline());
    let mut states = vec![state(&t)];
    for edit in edits() {
        t.run(&edit);
        states.push(state(&t));
    }
    let want = t.layers();
    let last = states.len() - 1;
    let back_and_forth = |t: &mut Test| {
        for n in (0..last).rev() {
            t.run(&Invocation::new("history.undo"));
            assert!(state(t) == states[n], "undo to {n}");
        }
        for (n, want) in states.iter().enumerate().skip(1) {
            t.run(&Invocation::new("history.redo"));
            assert!(state(t) == *want, "redo to {n}");
        }
    };
    t.worked();
    back_and_forth(&mut t);
    assert_eq!(t.worked(), 0, "everything that was made before is kept");
    let recipe = d.path().join("edits.recipe.hcl");
    t.path("history.export_recipe", &recipe);
    // After a crash, in another document, and saved with a selection.
    drop(t);
    let mut t = Test::new(d.path());
    t.run(&Invocation::new("doc.recover"));
    assert_eq!(t.layers(), want);
    assert!(state(&t) == states[last]);
    t.run(&Invocation::new("history.undo"));
    t.run(&Invocation::new("history.undo"));
    t.path("file.save_as", &d.path().join("one"));
    t.run(&Invocation::new("app.quit"));
    drop(t);
    let mut t = Test::new(d.path());
    t.path("file.open", &d.path().join("one.tyr"));
    assert!(state(&t) == states[last - 2] && !t.outline().is_empty());
    assert_eq!(t.worked(), 2, "only what is selected now is worked out");
    t.run(&Invocation::new("history.redo"));
    t.run(&Invocation::new("history.redo"));
    back_and_forth(&mut t);
    drop(t);
    let other = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(other.path());
    t.path("recipe.apply", &recipe);
    assert!(state(&t) == states[last]);
}

#[test]
fn the_outline_goes_round_what_is_selected() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    assert!(t.outline().is_empty());
    let corners = |t: &Test| {
        let mut all: Vec<_> = t.outline().into_iter().flatten().collect();
        all.sort();
        all
    };
    t.run(&rectangle([30.0, 40.0, 240.0, 220.0], "replace"));
    assert_eq!(corners(&t), [[30, 40], [30, 260], [270, 40], [270, 260]]);
    t.run(&Invocation::new("history.undo"));
    assert!(t.outline().is_empty());
    t.run(&Invocation::new("history.redo"));
    assert_eq!(t.outline().len(), 1);
    t.run(&cmd("invert_selection", &[]));
    assert_eq!(t.outline().len(), 2, "the canvas has an edge too");
    t.run(&cmd("select_none", &[]));
    assert!(t.outline().is_empty());
}

#[test]
fn a_change_of_the_canvas_drops_the_selection() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    let flip = cmd("flip_image", &[("direction", text("horizontal"))]);
    let larger = cmd("resize_canvas", &[("width", Value::Int(500)), ("height", Value::Int(400))]);
    for change in [flip, larger] {
        t.run(&rectangle([10.0, 10.0, 50.0, 50.0], "replace"));
        t.run(&change);
        assert!(t.outline().is_empty(), "{change:?}");
        assert!(t.refused(&cmd("select_none", &[])).contains("nothing is selected"));
    }
}

#[test]
fn what_makes_no_sense_says_why() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    for id in ["select_none", "invert_selection"] {
        assert!(t.refused(&cmd(id, &[])).contains("nothing is selected on the canvas"), "{id}");
    }
    for id in ["feather_selection", "grow_selection", "shrink_selection"] {
        assert!(t.refused(&by(id, 3)).contains("nothing is selected on the canvas"), "{id}");
    }
    assert!(t.refused(&on("mask_from_selection", 1)).contains("nothing is selected on the canvas"));
    assert!(t.refused(&on("select_mask", 1)).contains("no layer has a mask"));
    t.refused(&rectangle([0.0, 0.0, 0.0, 9.0], "replace"));
    assert!(t.refused(&rectangle([0.0, 0.0, 9.0, 9.0], "xor")).contains("`xor`"));
    let lasso = |points: &str| cmd("select_lasso", &[("points", text(points))]);
    assert!(t.refused(&lasso("1,1 2")).contains("`2` is not a corner"));
    t.refused(&lasso("1,1 2,2"));
    t.run(&rectangle([10.0, 10.0, 9.0, 9.0], "replace"));
    t.refused(&by("grow_selection", 501));
    t.run(&on("add_mask", 1));
    assert!(t.refused(&on("mask_from_selection", 1)).contains("has a mask already"));
    // One of nothing is allowed, and said.
    let said = t.run(&by("shrink_selection", 20));
    assert!(t.outline().is_empty() && said.contains("No pixel is selected"), "{said}");
}

/// Does what the window does with the jobs of a stroke.
fn finish(s: &mut Shell, mut jobs: Vec<Job>) {
    while let Some(job) = jobs.pop() {
        let (r, more) = s.finish(job.run());
        r.unwrap();
        jobs.extend(more);
    }
}

#[test]
fn the_pointer_paints_inside_the_selection() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::canvas(d.path());
    t.run(&shape("select_ellipse", [60.0, 50.0, 200.0, 100.0], "replace"));
    t.run(&Invocation::new("brush.use").arg("brush", text(ROUND)));
    t.worked();
    let points = line(100.0);
    let jobs = t.s.begin_stroke(points[0], 0).unwrap();
    finish(&mut t.s, jobs);
    for some in points[1..].chunks(9) {
        let jobs = t.s.add_to_stroke(some);
        finish(&mut t.s, jobs);
        assert!(t.at(45, 100) == NONE, "not outside on the way either");
    }
    let (r, jobs) = t.s.end_stroke().unwrap();
    r.unwrap();
    finish(&mut t.s, jobs);
    assert_eq!(t.worked(), 1, "it is not painted again");
    let painted = t.shown();
    assert_eq!([t.at(45, 100), t.at(160, 100), t.at(270, 100)], [NONE, BLUE, NONE]);
    let recorded = t.s.history().0.last().unwrap().invocation.clone();
    t.run(&Invocation::new("history.undo"));
    t.run(&recorded);
    assert!(t.shown() == painted, "the same as its command");
}

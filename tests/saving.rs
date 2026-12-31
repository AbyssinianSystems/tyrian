// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tyrian documents saved, opened again and recovered after a crash, with the real engines in process.

use abyss_hadal_adapter_image::ImageEngine;
use abyss_hadal_adapter_raster::RasterEngine as Adapter;
use abyss_hadal_app::{Peek, link_and_peek};
use abyss_hadal_core::{Config, Invocation, Shell, Value};
use abyss_hadal_port_image::ImagePort;
use abyss_hadal_port_image_host::ImageHost;
use abyss_hadal_port_raster::{RasterPort, Reply, Request};
use abyss_hadal_tyrian::{EngineLaunch, Layers, Tyrian};
use brush_model::Point;
use brush_model::text::{write_brush, write_points};
use port_harness::adapter::{Handler, RequestCtx};
use port_harness::supervisor::Launch;
use port_harness::{Hello, PortError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// How many strokes the adapter painted.
struct Counted(Adapter, Arc<AtomicUsize>);

impl Handler<RasterPort> for Counted {
    fn hello(&self) -> Hello {
        self.0.hello()
    }
    fn handle(&self, req: Request, ctx: &RequestCtx<'_, RasterPort>) -> Result<Reply, PortError> {
        if matches!(req, Request::StrokeBegin { .. }) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
        self.0.handle(req, ctx)
    }
}

/// A shell that journals, as the window's does, and how many strokes its engine painted.
struct Test {
    s: Shell,
    docs: Peek<Layers>,
    painted: Arc<AtomicUsize>,
}

impl Test {
    fn new(dir: &Path) -> Test {
        let painted = Arc::new(AtomicUsize::new(0));
        let count = painted.clone();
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
        Test { s, docs, painted }
    }

    fn run(&mut self, id: &str, args: &[(&str, Value)]) -> String {
        let inv = args.iter().fold(Invocation::new(id), |i, (k, v)| i.arg(k, v.clone()));
        self.s.run(&inv).unwrap_or_else(|e| panic!("{id}: {e}"))
    }

    fn path(&mut self, id: &str, path: &Path) {
        self.run(id, &[("path", text(path.to_str().unwrap()))]);
    }

    fn stroke(&mut self, layer: u64, mask: i64, brush: &str, points: &[Point]) {
        let (layer, points) = (text(&layer.to_string()), text(&write_points(points)));
        self.run("brush.stroke", &[("layer", layer), ("mask", Value::Int(mask)), ("brush", text(brush)), ("points", points)]);
    }

    /// Strokes painted since the last call.
    fn painted(&self) -> usize {
        self.painted.swap(0, Ordering::SeqCst)
    }

    fn shown(&self) -> Vec<[u8; 4]> {
        let p = &self.s.active_doc().unwrap().image().expect("pixels").pyramid;
        (0..p.height).flat_map(|y| (0..p.width).map(move |x| p.pixel(0, x.into(), y.into()))).collect()
    }

    fn names(&self) -> (Vec<String>, Vec<String>) {
        let (done, undone) = self.s.history();
        (done.iter().map(|e| e.invocation.id.clone()).collect(), undone.iter().map(|e| e.invocation.id.clone()).collect())
    }
}

fn text(v: &str) -> Value {
    Value::Text(v.into())
}

/// `n` points from left to right.
fn line(n: u16, y: f32) -> Vec<Point> {
    (0..n).map(|i| Point::new(40.0 + f32::from(i) * 200.0 / f32::from(n), y, f32::from(i) * 8.0)).collect()
}

fn grey(path: &Path, light: fn(u32, u32) -> bool) -> String {
    let mut e = png::Encoder::new(std::fs::File::create(path).unwrap(), 32, 32);
    e.set_color(png::ColorType::Grayscale);
    let px: Vec<u8> = (0..32 * 32).map(|i| if light(i % 32, i / 32) { 255 } else { 60 }).collect();
    e.write_header().unwrap().write_image_data(&px).unwrap();
    path.to_str().unwrap().into()
}

/// A 16-bit picture of two tiles each way.
fn picture(path: &Path) {
    let mut e = png::Encoder::new(std::fs::File::create(path).unwrap(), 300, 270);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Sixteen);
    let px: Vec<u8> = (0..270 * 300 * 3u32).flat_map(|i| ((i * 37) as u16).to_be_bytes()).collect();
    e.write_header().unwrap().write_image_data(&px).unwrap();
}

/// Paints a layered document, with what it shows after every edit.
fn paint(t: &mut Test, dir: &Path) -> Vec<Vec<[u8; 4]>> {
    let files = [dir.join("in.png"), dir.join("tip.png"), dir.join("second.png"), dir.join("grain.png")];
    picture(&files[0]);
    let mut brush =
        brush_model::text::read_brush("size=60 color=1,0,0 second_tip=x/0.5/0.1/0.2/multiply grain_image=x/2/multiply/false").unwrap();
    let images =
        [grey(&files[1], |x, _| x > 10), grey(&files[2], |x, y| (x / 4 + y / 4) % 2 == 0), grey(&files[3], |x, y| (x + y) % 8 < 5)];
    brush.tip = Some(String::new());
    for (name, image) in brush.images_mut().into_iter().flatten().zip(images) {
        *name = image;
    }
    t.path("file.open", &files[0]);
    let mut states = vec![t.shown()];
    let int = Value::Int;
    let mut step = |t: &mut Test, f: &dyn Fn(&mut Test)| {
        f(t);
        states.push(t.shown());
    };
    step(t, &|t| t.stroke(1, -1, &write_brush(&brush), &line(12, 60.0)));
    // Another picture under the same name: the stroke before it keeps the one it had.
    let tip = &files[1];
    step(t, &|t| {
        grey(tip, |_, y| y > 20);
        t.stroke(1, -1, &write_brush(&brush), &line(6, 150.0));
    });
    step(t, &|t| t.stroke(1, -1, "size=50 mode=erase", &line(9, 90.0)));
    step(t, &|t| drop(t.run("tyrian.add_layer", &[("name", text("Paint"))])));
    step(t, &|t| t.stroke(2, -1, "size=40 smudge=0.4 color=0,1,0 scatter=1", &line(20, 200.0)));
    step(t, &|t| drop(t.run("tyrian.add_mask", &[("layer", int(2))])));
    step(t, &|t| t.stroke(2, 0, "size=30", &line(9, 210.0)));
    step(t, &|t| drop(t.run("tyrian.invert_mask", &[("layer", int(2))])));
    step(t, &|t| t.stroke(2, 0, "size=30", &line(9, 190.0)));
    step(t, &|t| drop(t.run("tyrian.set_layer_opacity", &[("layer", int(2)), ("opacity", Value::Float(0.7))])));
    step(t, &|t| t.stroke(2, -1, "size=20 color=0,0,1", &line(9, 185.0)));
    // Strokes from before and after a move, on a layer that ends up turned.
    let by = |x, y| [("layer", int(2)), ("x", int(x)), ("y", int(y))];
    step(t, &|t| drop(t.run("tyrian.move_layer_by", &by(30, -20))));
    step(t, &|t| t.stroke(2, -1, "size=20 color=1,0,1", &line(9, 160.0)));
    step(t, &|t| t.stroke(2, 0, "size=10", &line(9, 170.0)));
    let (degrees, middle) = (("degrees", Value::Float(25.0)), Value::Float(130.0));
    step(t, &|t| drop(t.run("tyrian.rotate_layer", &[("layer", int(2)), degrees.clone(), ("x", middle.clone()), ("y", middle.clone())])));
    step(t, &|t| t.stroke(1, -1, "size=20 color=1,1,0", &line(9, 240.0)));
    // Strokes that go over the edges of a smaller canvas and of a larger one.
    let size = |w, h| [("width", int(w)), ("height", int(h))];
    step(t, &|t| drop(t.run("tyrian.crop", &[[("x", int(70)), ("y", int(20))], size(150, 200)].concat())));
    step(t, &|t| t.stroke(1, -1, "size=30 color=0,1,1", &line(9, 40.0)));
    step(t, &|t| drop(t.run("tyrian.resize_canvas", &size(320, 280))));
    step(t, &|t| t.stroke(1, -1, "size=30 color=0,0,1 smudge=0.5", &line(9, 70.0)));
    step(t, &|t| drop(t.run("tyrian.resize_image", &size(200, 0))));
    step(t, &|t| drop(t.run("tyrian.rotate_image", &[("degrees", Value::Float(12.0))])));
    step(t, &|t| drop(t.run("tyrian.add_layer", &[])));
    step(t, &|t| t.stroke(3, -1, "size=30 color=1,0.5,0", &line(9, 90.0)));
    // Every picture is Hadal's by now.
    files.iter().skip(1).for_each(|f| std::fs::remove_file(f).unwrap());
    states
}

fn undo_all_and_redo(t: &mut Test, states: &[Vec<[u8; 4]>], at: usize) {
    for n in (0..at).rev() {
        t.run("history.undo", &[]);
        assert!(t.shown() == states[n], "undo to {n}");
    }
    for (n, state) in states.iter().enumerate().skip(1) {
        t.run("history.redo", &[]);
        assert!(t.shown() == *state, "redo to {n}");
    }
}

#[test]
fn a_painted_document_reopens_with_its_pixels_and_its_history() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::new(d.path());
    let states = paint(&mut t, d.path());
    t.run("history.undo", &[]);
    let at = states.len() - 2;
    assert!(t.shown() == states[at]);
    // The app's own name is not the extension.
    let other = Invocation::new("file.save_as").arg("path", text(d.path().join("one.tyrian").to_str().unwrap()));
    let refused = t.s.run(&other).unwrap_err().to_string();
    assert!(refused.contains("ends in .tyr;"), "{refused}");
    t.path("file.save_as", &d.path().join("out/one"));
    std::fs::remove_file(d.path().join("in.png")).unwrap();
    let names = t.names();
    t.run("file.close", &[]);
    t.run("app.quit", &[]);
    drop(t);

    // The file can move: nothing in it names a place outside it.
    let two = d.path().join("two.tyr");
    std::fs::rename(d.path().join("out/one.tyr"), &two).unwrap();
    for again in 0..2 {
        let mut t = Test::new(d.path());
        assert!(t.s.recoveries().is_empty());
        t.path("file.open", &two);
        assert_eq!((t.names(), t.painted()), (names.clone(), 0), "nothing is painted again");
        assert!(t.shown() == states[at], "opened {again}");
        assert!(!t.s.unsaved(t.s.active_doc().unwrap().id()));
        // What it opened with is saved again.
        t.run("file.save", &[]);
        undo_all_and_redo(&mut t, &states, at);
        t.run("app.quit", &[]);
    }
    assert_eq!(std::fs::read_dir(d.path().join("state")).unwrap().flatten().filter(|e| e.path().is_dir()).count(), 0);
}

#[test]
fn a_crash_loses_no_stroke() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::new(d.path());
    let states = paint(&mut t, d.path());
    let last = states.len() - 1;
    // Dropped without quitting, as after a crash. First never saved, then saved and painted on.
    drop(t);
    let mut t = Test::new(d.path());
    t.run("doc.recover", &[]);
    assert!(t.shown() == states[last]);
    assert_eq!(t.painted(), 13, "no document held them");
    t.path("file.save_as", &d.path().join("one"));
    t.stroke(3, -1, "size=20 color=0,0,1", &line(9, 100.0));
    let more = t.shown();
    drop(t);
    let mut t = Test::new(d.path());
    t.run("doc.recover", &[]);
    assert_eq!(t.painted(), 1, "the rest came from the document");
    assert!(t.shown() == more);
    t.run("history.undo", &[]);
    undo_all_and_redo(&mut t, &[&states[..], &[more]].concat(), last);
}

#[test]
fn a_recipe_takes_its_pictures_along() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Test::new(d.path());
    let states = paint(&mut t, d.path());
    let recipe = d.path().join("r/look.hcl");
    t.path("history.export_recipe", &recipe);
    t.run("app.quit", &[]);
    drop(t);
    std::fs::rename(d.path().join("r"), d.path().join("moved")).unwrap();
    let mut t = Test::new(d.path());
    t.path("file.open", &d.path().join("in.png"));
    t.path("recipe.apply", &d.path().join("moved/look.hcl"));
    assert!(t.shown() == *states.last().unwrap());
}

/// Many strokes on a canvas of `edge` pixels, saved.
fn many(t: &mut Test, n: usize, edge: i64, to: &Path) {
    t.run("tyrian.new", &[("width", Value::Int(edge)), ("height", Value::Int(edge))]);
    let edge = edge as f32;
    for i in 0..n {
        let f = |k: usize| (i * k % 997) as f32 / 997.0;
        let at = |j: u16| Point::new(f(131) * edge + f32::from(j) * 6.0, f(577) * edge + f32::from(j) * 4.0, f32::from(j) * 8.0);
        let brush = format!("size={} color={},{},{}", 10.0 + 50.0 * f(29), f(3), f(5), f(7));
        t.stroke(1, -1, &brush, &(0..40).map(at).collect::<Vec<_>>());
    }
    t.path("file.save_as", to);
}

#[test]
fn going_back_after_opening_paints_little() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("many.tyr");
    let mut t = Test::new(d.path());
    many(&mut t, 60, 300, &file);
    t.run("file.close", &[]);
    t.painted();
    t.path("file.open", &file);
    assert_eq!(t.painted(), 0);
    for back in 1..=40 {
        t.run("history.undo", &[]);
        assert!(t.painted() <= back, "{back} strokes back");
    }
    assert_eq!(t.docs.state(t.s.docs().active_id().unwrap()).unwrap().entries()[0].strokes.len(), 20);
}

/// `cargo test --release --test saving -- --ignored --nocapture time_to`
#[test]
#[ignore = "a measurement"]
fn time_to_open_thousands_of_strokes() {
    let d = tempfile::tempdir().unwrap();
    let file: PathBuf = d.path().join("many.tyr");
    let mut t = Test::new(d.path());
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    let now = Instant::now();
    many(&mut t, 3000, 4096, &file);
    println!("painted and saved in {:.0} ms", ms(now));
    let now = Instant::now();
    t.run("file.save", &[]);
    println!("saved in {:.0} ms, {:.1} MB", ms(now), file.metadata().unwrap().len() as f64 / 1e6);
    let shown = t.shown();
    // Without quitting, and never saved: what a crash leaves is painted again.
    t.run("file.close", &[]);
    t.painted();
    let now = Instant::now();
    t.path("file.open", &file);
    println!("opened in {:.0} ms, {} strokes painted", ms(now), t.painted());
    assert!(t.shown() == shown);
    let now = Instant::now();
    t.run("history.undo", &[]);
    println!("undo in {:.0} ms", ms(now));
    let recipe = d.path().join("r.hcl");
    t.run("history.redo", &[]);
    t.path("history.export_recipe", &recipe);
    t.run("tyrian.new", &[("width", Value::Int(4096)), ("height", Value::Int(4096))]);
    t.painted();
    let now = Instant::now();
    t.path("recipe.apply", &recipe);
    println!("painted again from the strokes in {:.0} ms, {} strokes painted", ms(now), t.painted());
    assert!(t.shown() == shown);
}

#[test]
fn merged_copied_and_locked_layers_are_kept() {
    let d = tempfile::tempdir().unwrap();
    grey(&d.path().join("in.png"), |x, y| x > y);
    let mut t = Test::new(d.path());
    let int = Value::Int;
    t.path("file.open", &d.path().join("in.png"));
    t.run("tyrian.resize_image", &[("width", int(260)), ("height", int(260))]);
    let mut states = vec![];
    let mut step = |t: &mut Test, f: &dyn Fn(&mut Test)| {
        if states.is_empty() {
            states.push(t.shown());
        }
        f(t);
        states.push(t.shown());
    };
    step(&mut t, &|t| drop(t.run("tyrian.add_layer", &[])));
    step(&mut t, &|t| t.stroke(2, -1, "size=60 color=1,0,0 opacity=0.6", &line(9, 80.0)));
    step(&mut t, &|t| drop(t.run("tyrian.add_mask", &[("layer", int(2))])));
    step(&mut t, &|t| t.stroke(2, 0, "size=20 color=0,0,0", &line(9, 90.0)));
    step(&mut t, &|t| drop(t.run("tyrian.duplicate_layer", &[("layer", int(2))])));
    step(&mut t, &|t| {
        drop(t.run(
            "tyrian.rotate_layer",
            &[("layer", int(3)), ("degrees", Value::Float(30.0)), ("x", Value::Float(130.0)), ("y", Value::Float(130.0))],
        ))
    });
    step(&mut t, &|t| drop(t.run("tyrian.merge_down", &[("layer", int(3))])));
    step(&mut t, &|t| t.stroke(2, -1, "size=30 color=0,0,1", &line(9, 120.0)));
    step(&mut t, &|t| drop(t.run("tyrian.duplicate_layer", &[("layer", int(2))])));
    step(&mut t, &|t| drop(t.run("tyrian.set_transparency_locked", &[("layer", int(4)), ("locked", Value::Bool(true))])));
    step(&mut t, &|t| t.stroke(4, -1, "size=50 color=0,1,0", &line(9, 130.0)));
    step(&mut t, &|t| drop(t.run("tyrian.group_layers", &[("layers", text("2,4"))])));
    step(&mut t, &|t| drop(t.run("tyrian.merge_group", &[("group", int(5))])));
    step(&mut t, &|t| drop(t.run("tyrian.set_layer_locked", &[("layer", int(5)), ("locked", Value::Bool(true))])));
    let last = states.len() - 1;
    let layers = |t: &Test| t.docs.state(t.s.active_doc().unwrap().id()).unwrap();
    let want = layers(&t);
    assert_eq!(want.entries().iter().map(|e| (e.layer.id.0, e.locked)).collect::<Vec<_>>(), [(1, false), (5, true)]);
    // After a crash, and saved.
    drop(t);
    let mut t = Test::new(d.path());
    t.run("doc.recover", &[]);
    assert_eq!(layers(&t).entries(), want.entries());
    assert!(t.shown() == states[last]);
    t.path("file.save_as", &d.path().join("one"));
    t.run("app.quit", &[]);
    drop(t);
    for _ in 0..2 {
        let mut t = Test::new(d.path());
        t.path("file.open", &d.path().join("one.tyr"));
        assert_eq!(t.painted(), 0, "nothing is painted or merged again");
        assert_eq!(layers(&t).entries(), want.entries());
        assert!(t.shown() == states[last]);
        // What is painted on after opening has the merged pixels under it.
        t.run("tyrian.set_layer_locked", &[("layer", int(5)), ("locked", Value::Bool(false))]);
        t.stroke(5, -1, "size=10", &line(4, 200.0));
        assert!(t.shown() != states[last]);
        t.run("history.undo", &[]);
        t.run("history.undo", &[]);
        t.run("history.redo", &[]);
        assert!(t.shown() == states[last]);
        t.run("history.undo", &[]);
        for n in (0..last).rev() {
            assert!(t.shown() == states[n + 1], "undo to {}", n + 1);
            t.run("history.undo", &[]);
        }
        assert!(t.shown() == states[0]);
        for (n, state) in states.iter().enumerate().skip(1) {
            t.run("history.redo", &[]);
            assert!(t.shown() == *state, "redo to {n}");
        }
        t.run("app.quit", &[]);
    }
}

#[test]
fn placed_pictures_are_kept_when_their_files_go() {
    let d = tempfile::tempdir().unwrap();
    let (source, placed) = (d.path().join("in.png"), d.path().join("Sunset.png"));
    grey(&source, |x, y| x > y);
    picture(&placed);
    let mut t = Test::new(d.path());
    t.path("file.open", &source);
    t.run("tyrian.resize_canvas", &[("width", Value::Int(400)), ("height", Value::Int(320))]);
    let mut states = vec![t.shown()];
    let mut step = |t: &mut Test, f: &dyn Fn(&mut Test)| {
        f(t);
        states.push(t.shown());
    };
    step(&mut t, &|t| t.path("tyrian.place_image", &placed));
    // Another picture under the same name, and then none at all.
    grey(&placed, |x, _| x % 2 == 0);
    step(&mut t, &|t| t.path("tyrian.place_image", &placed));
    std::fs::remove_file(&placed).unwrap();
    step(&mut t, &|t| t.stroke(2, -1, "size=60 color=1,0,0 opacity=0.6", &line(9, 80.0)));
    step(&mut t, &|t| t.stroke(3, -1, "size=9 color=0,0,1", &line(9, 160.0)));
    step(&mut t, &|t| drop(t.run("tyrian.duplicate_layer", &[("layer", Value::Int(2))])));
    let last = states.len() - 1;
    let names = |t: &Test| {
        let layers = t.docs.state(t.s.active_doc().unwrap().id()).unwrap();
        layers.entries().iter().map(|e| e.name.clone()).collect::<Vec<_>>()
    };
    assert_eq!(names(&t), ["Background", "Sunset", "Sunset copy", "Sunset"]);
    let recipe = d.path().join("r/look.hcl");
    t.path("history.export_recipe", &recipe);
    // After a crash, and saved.
    drop(t);
    let mut t = Test::new(d.path());
    t.run("doc.recover", &[]);
    assert!(t.shown() == states[last]);
    t.path("file.save_as", &d.path().join("one"));
    t.run("app.quit", &[]);
    drop(t);
    std::fs::rename(d.path().join("one.tyr"), d.path().join("moved.tyr")).unwrap();
    let mut t = Test::new(d.path());
    let said = t.run("file.open", &[("path", text(d.path().join("moved.tyr").to_str().unwrap()))]);
    assert!(!said.contains("became"), "that was said when it was placed: {said}");
    assert_eq!((t.painted(), names(&t).len()), (0, 4), "nothing is painted again");
    assert!(t.shown() == states[last]);
    for n in (0..last).rev() {
        t.run("history.undo", &[]);
        assert!(t.shown() == states[n], "undo to {n}");
    }
    for (n, state) in states.iter().enumerate().skip(1) {
        t.run("history.redo", &[]);
        assert!(t.shown() == *state, "redo to {n}");
    }
    t.run("app.quit", &[]);
    drop(t);
    // The recipe, in another place.
    std::fs::rename(d.path().join("r"), d.path().join("elsewhere")).unwrap();
    let mut t = Test::new(d.path());
    t.path("file.open", &source);
    t.path("recipe.apply", &d.path().join("elsewhere/look.hcl"));
    assert!(t.shown() == states[last]);
}

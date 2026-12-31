// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tyrian through the shell, with the real engines in process. Pixels are compared with the raster
//! port's reference compositor.

use abyss_hadal_adapter_image::ImageEngine;
use abyss_hadal_adapter_raster::RasterEngine as Adapter;
use abyss_hadal_app::panel::{Control, Row, Shows};
use abyss_hadal_app::{Panel, Peek, link, link_and_peek};
use abyss_hadal_core::{Config, DeviceChoice, EngineHealth, EngineState, Invocation, Job, Shell, Thumbnail, Value};
use abyss_hadal_port_image::{Channels, Colour, Depth as FileDepth, EncodeFormat, EncodeSpec, ImagePort};
use abyss_hadal_port_image_host::ImageHost;
use abyss_hadal_port_raster::{BlendMode, ColorSpace, Depth, DocSpec, LayerId, Plane, RasterPort, Reply, Request, TILE};
use abyss_hadal_port_raster_conformance::reference::{Tiles, composite, unpremultiply};
use abyss_hadal_tyrian::{BACKGROUND, EngineLaunch, Layers, Tyrian, blend_label, blend_modes};
use brush_model::Point;
use brush_model::commands::Target;
use port_harness::adapter::{Handler, RequestCtx};
use port_harness::supervisor::Launch;
use port_harness::{Hello, PortError};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const W: u32 = 300;
const H: u32 = 270;

/// What the adapter was asked. It gets stuck on the next request that `hang` names, for longer than its
/// deadline (30 seconds for a tile, 10 for an edit), so that the supervisor starts another. While `broken`, every adapter that starts is refused.
#[derive(Default)]
struct Watch {
    asked: Mutex<Vec<&'static str>>,
    hang: Mutex<Option<&'static str>>,
    broken: AtomicBool,
}

impl Watch {
    fn take(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
    fn count(&self, what: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|a| **a == what).count()
    }
}

struct Watched(Adapter, Arc<Watch>);

impl Handler<RasterPort> for Watched {
    fn hello(&self) -> Hello {
        self.0.hello()
    }
    fn handle(&self, req: Request, ctx: &RequestCtx<'_, RasterPort>) -> Result<Reply, PortError> {
        let name = match &req {
            Request::SetDocument { .. } => "document",
            Request::ApplyDelta { .. } => "delta",
            Request::WriteTile { .. } => "write",
            Request::RenderTile { .. } => "render",
            Request::Close { .. } => "close",
            Request::StrokeBegin { .. } => "begin",
            Request::StrokeAdd { .. } => "add",
            Request::StrokeEnd { .. } => "end",
            Request::StrokeCancel { .. } => "cancel",
            _ => "other",
        };
        self.1.asked.lock().unwrap().push(name);
        let stuck = self.1.hang.lock().unwrap().take_if(|on| *on == name).is_some();
        if stuck {
            std::thread::sleep(Duration::from_secs(if name == "render" { 32 } else { 12 }));
        }
        self.0.handle(req, ctx)
    }
}

fn images() -> Arc<ImageHost> {
    let launch = || Launch::InProcess(Arc::new(|| Box::new(ImageEngine::new(false, None)) as Box<dyn Handler<ImagePort>>));
    Arc::new(ImageHost::new(move || Ok(launch())))
}

/// The shell, and Tyrian's own documents, which the shell cannot read.
struct Suite {
    shell: Shell,
    docs: Peek<Layers>,
}

impl std::ops::Deref for Suite {
    type Target = Shell;
    fn deref(&self) -> &Shell {
        &self.shell
    }
}

impl std::ops::DerefMut for Suite {
    fn deref_mut(&mut self) -> &mut Shell {
        &mut self.shell
    }
}

fn shell() -> (Suite, Arc<Watch>) {
    shell_with(Config::default())
}

fn shell_with(config: Config) -> (Suite, Arc<Watch>) {
    let watch = Arc::new(Watch::default());
    let seen = watch.clone();
    let launch = EngineLaunch::Custom(Arc::new(move || {
        let seen = seen.clone();
        Launch::InProcess(Arc::new(move || {
            let fake_major = seen.broken.load(Ordering::SeqCst).then_some(99);
            Box::new(Watched(Adapter::new(false, fake_major), seen.clone())) as Box<dyn Handler<RasterPort>>
        }))
    }));
    let (app, docs) = link_and_peek(Tyrian::new(launch, images()));
    let (shell, warning) = Shell::new(config, vec![app]);
    assert_eq!(warning, None);
    (Suite { shell, docs }, watch)
}

/// A 16-bit picture with soft alpha, bigger than one tile each way.
fn sample(x: u32, y: u32) -> [u16; 4] {
    [(x * 218) as u16, (y * 242) as u16, ((x ^ y) * 100) as u16, if (x / 40 + y / 40).is_multiple_of(3) { 20_000 } else { 65_535 }]
}

fn picture(dir: &Path) -> PathBuf {
    let path = dir.join("in.png");
    let mut e = png::Encoder::new(std::fs::File::create(&path).unwrap(), W, H);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Sixteen);
    let px: Vec<u8> = (0..H).flat_map(|y| (0..W).flat_map(move |x| sample(x, y))).flat_map(u16::to_be_bytes).collect();
    e.write_header().unwrap().write_image_data(&px).unwrap();
    path
}

fn text(v: impl Into<String>) -> Value {
    Value::Text(v.into())
}
fn cmd(id: &str, args: &[(&str, Value)]) -> Invocation {
    args.iter().fold(Invocation::new(id), |i, (k, v)| i.arg(k, v.clone()))
}
fn run(s: &mut Suite, id: &str, args: &[(&str, Value)]) -> String {
    s.run(&cmd(id, args)).unwrap_or_else(|e| panic!("{id}: {e}"))
}
fn open(s: &mut Suite, path: &Path) {
    run(s, "file.open", &[("path", text(path.to_str().unwrap()))]);
}
fn layers(s: &Suite) -> Layers {
    Layers::clone(&s.docs.state(s.shell.docs().active_id().unwrap()).expect("a Tyrian document"))
}
fn ids(s: &Suite) -> Vec<u64> {
    layers(s).entries().iter().map(|e| e.layer.id.0).collect()
}

/// Top to bottom: each layer's id and how many groups it is in.
fn rows(s: &Suite) -> Vec<(u64, usize)> {
    layers(s).rows().iter().map(|r| (r.entry.layer.id.0, r.depth)).collect()
}

/// How large the canvas is.
fn canvas(s: &Suite) -> [u32; 2] {
    layers(s).canvas().unwrap_or([W, H])
}

fn shown(s: &Suite) -> Vec<[u8; 4]> {
    let image = s.active_doc().unwrap().image().expect("pixels");
    let [w, h] = canvas(s);
    assert_eq!(image.size(), [f64::from(w), f64::from(h)]);
    (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| image.pyramid.pixel(0, x.into(), y.into())).collect()
}

/// The canvas is what the reference makes of the document's layers, within one step of 255.
fn check(s: &Suite, what: &str) {
    let got: Vec<_> = shown(s).into_iter().map(|px| px.map(f64::from)).collect();
    compare(s, what, &got, 255.0);
}

/// `got` holds the picture's pixels, with samples from 0 to `max`. Each may be one step off.
fn compare(s: &Suite, what: &str, got: &[[f64; 4]], max: f64) {
    compare_masked(s, what, got, max, &[]);
}

/// As [`compare`], for a document with strokes on its masks: `masks` has a layer's id, and what its mask
/// shows of each of the picture's pixels, from 0 to 1.
fn compare_masked(s: &Suite, what: &str, got: &[[f64; 4]], max: f64, masks: &[(u64, &[f64])]) {
    let [width, height] = canvas(s);
    assert_eq!(got.len(), (width * height) as usize, "{what}");
    let spec = DocSpec { width, height, depth: Depth::U16, color_space: ColorSpace::Srgb };
    let mut tiles = Tiles::default();
    for ty in 0..H.div_ceil(TILE) {
        for tx in 0..W.div_ceil(TILE) {
            let at = |i: u32| (tx * TILE + i % TILE, ty * TILE + i / TILE);
            let px = (0..TILE * TILE).map(at).flat_map(|(x, y)| if x < W && y < H { sample(x, y) } else { [0; 4] });
            let bytes: Vec<u8> = px.flat_map(u16::to_ne_bytes).collect();
            tiles.write(Depth::U16, BACKGROUND, Plane::Pixels, (tx as i32, ty as i32), Some(&bytes));
        }
    }
    let graph = layers(s).graph();
    for (id, shows) in masks {
        // The reference reads the tiles of an inverted mask the other way round.
        let inverted = layers(s).entry(*id).unwrap().is_mask_inverted();
        for (ty, tx) in (0..H.div_ceil(TILE)).flat_map(|ty| (0..W.div_ceil(TILE)).map(move |tx| (ty, tx))) {
            let at = |i: u32| (tx * TILE + i % TILE, ty * TILE + i / TILE);
            let px = (0..TILE * TILE).map(at).map(|(x, y)| if x < W && y < H { shows[(y * W + x) as usize] } else { 1.0 });
            let px = px.map(|v| ((if inverted { 1.0 - v } else { v }) * 65535.0).round() as u16);
            let bytes: Vec<u8> = px.flat_map(u16::to_ne_bytes).collect();
            tiles.write(Depth::U16, LayerId(*id), Plane::Mask(0), (tx as i32, ty as i32), Some(&bytes));
        }
    }
    tiles.prune(&graph);
    let want = composite(&spec, &graph, &tiles);
    for (i, got) in got.iter().enumerate() {
        let (x, y) = (i as u32 % width, i as u32 / width);
        let (c, a) = unpremultiply(want.pixel(x, y).unwrap());
        let want = [c[0], c[1], c[2], a].map(|v| v * max);
        // The fainter a pixel is, the less its colour is known. With no alpha it has none.
        let near = got.iter().zip(want).enumerate().all(|(c, (g, w))| (g - w).abs() <= if c < 3 { (0.1 / a).max(1.0) } else { 1.0 });
        assert!(near, "{what}: pixel {x},{y} is {got:?}, not {want:?}");
    }
}

/// One of every edit. Ends with layer 3, group 6 with 7, 1 and 5 in it, and layer 2, bottom to top.
fn edits() -> Vec<Invocation> {
    let (l, above, int) = ("layer", "above", Value::Int);
    vec![
        cmd("tyrian.add_layer", &[("name", text("Sketch"))]),
        cmd("tyrian.add_fill_layer", &[("color", text("#3080C0")), (above, int(0))]),
        cmd("tyrian.add_fill_layer", &[("color", text("#FF8800A0")), ("name", text("Glow"))]),
        cmd("tyrian.set_layer_blend", &[(l, int(4)), ("mode", text("multiply"))]),
        cmd("tyrian.set_layer_opacity", &[(l, int(4)), ("opacity", Value::Float(0.6))]),
        cmd("tyrian.move_layer", &[(l, int(4)), (above, int(3))]),
        cmd("tyrian.add_fill_layer", &[("color", text("#20FF40")), (above, int(1))]),
        cmd("tyrian.set_layer_blend", &[(l, int(5)), ("mode", text("soft-light"))]),
        cmd("tyrian.set_layer_clip", &[(l, int(5)), ("clip", Value::Bool(true))]),
        cmd("tyrian.rename_layer", &[(l, int(5)), ("name", text("Tint"))]),
        cmd("tyrian.set_layer_visible", &[(l, int(4)), ("visible", Value::Bool(false))]),
        cmd("tyrian.remove_layer", &[(l, int(4))]),
        cmd("tyrian.add_group", &[(above, int(0))]),
        cmd("tyrian.move_layer", &[(l, int(1)), ("group", int(6))]),
        cmd("tyrian.move_layer", &[(l, int(5)), (above, int(1))]),
        cmd("tyrian.move_layer", &[(l, int(3)), (above, int(0))]),
        cmd("tyrian.add_fill_layer", &[("color", text("#C04020")), (above, int(0)), ("group", int(6))]),
        cmd("tyrian.set_layer_blend", &[(l, int(1)), ("mode", text("multiply"))]),
        cmd("tyrian.set_layer_opacity", &[(l, int(6)), ("opacity", Value::Float(0.7))]),
        cmd("tyrian.set_layer_blend", &[(l, int(6)), ("mode", text("screen"))]),
        cmd("tyrian.set_layer_blend", &[(l, int(6)), ("mode", text("pass-through"))]),
    ]
}

#[test]
fn every_edit_shows_what_the_reference_shows_and_undoes() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    assert_eq!((s.active_doc().unwrap().app(), ids(&s)), ("tyrian", vec![1]));
    check(&s, "opened");
    let mut states = vec![(layers(&s), shown(&s))];
    for edit in edits() {
        s.run(&edit).unwrap_or_else(|e| panic!("{}: {e}", edit.id));
        check(&s, &edit.id);
        states.push((layers(&s), shown(&s)));
    }
    assert_eq!(rows(&s), [(2, 0), (6, 0), (5, 1), (1, 1), (7, 1), (3, 0)]);
    assert_eq!(layers(&s).entry(5).unwrap().name, "Tint");
    let end = states.len() - 1;
    for (n, (state, pixels)) in states.iter().enumerate().rev().skip(1) {
        run(&mut s, "history.undo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "undo to {n}");
    }
    for (n, (state, pixels)) in states.iter().enumerate().skip(1) {
        run(&mut s, "history.redo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "redo to {n} of {end}");
    }
}

#[test]
fn a_deleted_group_comes_back_with_its_pixels() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    for edit in edits() {
        s.run(&edit).unwrap();
    }
    let before = shown(&s);
    run(&mut s, "tyrian.set_layer_visible", &[("layer", Value::Int(6)), ("visible", Value::Bool(false))]);
    let hidden = shown(&s);
    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(6))]);
    assert_eq!(rows(&s), [(2, 0), (3, 0)]);
    check(&s, "without the group");
    assert!(shown(&s) == hidden);
    run(&mut s, "history.undo", &[]);
    run(&mut s, "history.undo", &[]);
    check(&s, "with the group again");
    assert!(shown(&s) == before);
}

#[test]
fn selecting_a_layer_is_not_an_edit() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    let selected = |s: &Suite| layers(s).selected().map(|e| e.layer.id.0);
    assert_eq!(selected(&s), Some(1));
    run(&mut s, "tyrian.add_layer", &[]);
    watch.take();
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(1))]);
    assert_eq!((selected(&s), s.history().0.len()), (Some(1), 1));
    assert!(watch.take().is_empty(), "the engine has nothing to do");
    let e = s.run(&cmd("tyrian.select_layer", &[("layer", Value::Int(9))])).unwrap_err().to_string();
    assert!(e.contains("no layer 9"), "{e}");
    assert_eq!(selected(&s), Some(1));
    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(1))]);
    assert_eq!(selected(&s), Some(2));
    run(&mut s, "history.undo", &[]);
    assert_eq!(selected(&s), Some(1), "undo selects what was selected");
}

#[test]
fn the_layer_to_delete_is_picked_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(dir.path()));
    run(&mut s, "tyrian.add_layer", &[("name", text("Sky"))]);
    run(&mut s, "tyrian.add_group", &[]);
    run(&mut s, "tyrian.add_layer", &[("name", text("Sky")), ("group", Value::Int(3))]);
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(2))]);

    let spec = s.registry().spec("tyrian.remove_layer").unwrap();
    let choices = s.choices(spec.params[0].choices.expect("a list"));
    let list: Vec<_> = choices.list.iter().map(|c| (c.value.clone(), c.label.as_str())).collect();
    let want = [(3, "Group 3"), (4, "Sky (row 2)"), (2, "Sky (row 3)"), (1, "Background")];
    assert_eq!(list, want.map(|(id, name)| (Value::Int(id), name)), "as in the panel, from the top down");
    assert_eq!(choices.picked, Some(Value::Int(2)), "the selected one");
    assert_eq!(s.choices("tyrian.nope"), Default::default());

    run(&mut s, "tyrian.remove_layer", &[("layer", choices.picked.unwrap())]);
    assert_eq!(ids(&s), [1, 3, 4]);
    let last = s.history().0.last().unwrap().invocation.clone();
    assert_eq!(last, cmd("tyrian.remove_layer", &[("layer", Value::Int(2))]), "history holds the id");
    for id in [1, 3] {
        assert_eq!(s.ready("tyrian.remove_layer"), Ok(()));
        run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(id))]);
    }
    assert_eq!(s.ready("tyrian.remove_layer").unwrap_err().to_string(), "this document has no layers");
}

/// The list a command's form offers for a parameter, and the value that is picked in it.
fn offered(s: &Suite, id: &str, param: &str) -> (Vec<(Value, String)>, Option<Value>) {
    let spec = s.registry().spec(id).unwrap().params.iter().find(|p| p.name == param).unwrap();
    let choices = s.choices(spec.choices.unwrap_or_else(|| panic!("{id} has no list for {param}")));
    (choices.list.into_iter().map(|c| (c.value, c.label)).collect(), spec.default.clone().or(choices.picked))
}

const NEED_A_LAYER: [&str; 17] = [
    "tyrian.move_layer_by",
    "tyrian.scale_layer",
    "tyrian.rotate_layer",
    "tyrian.flip_layer",
    "tyrian.reset_layer",
    "tyrian.remove_layer",
    "tyrian.move_layer",
    "tyrian.select_layer",
    "tyrian.rename_layer",
    "tyrian.set_layer_visible",
    "tyrian.set_layer_opacity",
    "tyrian.set_layer_blend",
    "tyrian.set_layer_clip",
    "tyrian.add_mask",
    "tyrian.remove_mask",
    "tyrian.invert_mask",
    "tyrian.set_mask_enabled",
];

#[test]
fn forms_offer_layers_places_and_groups_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(dir.path()));
    let ints = |list: &[(i64, &str)]| list.iter().map(|(v, l)| (Value::Int(*v), l.to_string())).collect::<Vec<_>>();
    let places = ["tyrian.add_layer", "tyrian.add_group", "tyrian.add_fill_layer", "tyrian.move_layer"];
    assert_eq!(offered(&s, "tyrian.move_layer", "group").0, ints(&[(0, "Outside every group")]), "no groups yet");

    run(&mut s, "tyrian.add_layer", &[("name", text("Sky"))]);
    run(&mut s, "tyrian.add_group", &[("name", text("Sky"))]);
    run(&mut s, "tyrian.add_group", &[("name", text("Birds")), ("group", Value::Int(3))]);
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(2))]);
    let layers = [(3, "Sky (row 1)"), (4, "Birds"), (2, "Sky (row 3)"), (1, "Background")];
    for id in NEED_A_LAYER {
        assert_eq!(offered(&s, id, "layer"), (ints(&layers), Some(Value::Int(2))), "{id}");
    }
    let above = [&[(-1, "At the top"), (0, "At the bottom")], &layers[..]].concat();
    let groups = [(0, "Outside every group"), (3, "Sky (row 1)"), (4, "Birds")];
    for id in places {
        assert_eq!(offered(&s, id, "above"), (ints(&above), Some(Value::Int(-1))), "{id}");
        assert_eq!(offered(&s, id, "group"), (ints(&groups), Some(Value::Int(0))), "{id}");
    }
}

#[test]
fn the_form_offers_blend_modes_as_the_panel_names_them() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(dir.path()));
    let modes = |group| blend_modes(group).map(|m| (text(m), blend_label(m))).collect::<Vec<_>>();
    let (list, picked) = offered(&s, "tyrian.set_layer_blend", "mode");
    assert_eq!((&list, picked), (&modes(false), None));
    assert!(list.contains(&(text("soft-light"), "Soft light".into())), "{list:?}");
    for (mode, _) in list {
        run(&mut s, "tyrian.set_layer_blend", &[("layer", Value::Int(1)), ("mode", mode)]);
    }
    run(&mut s, "tyrian.add_group", &[]);
    let (list, _) = offered(&s, "tyrian.set_layer_blend", "mode");
    assert_eq!((&list, list[0].1.as_str()), (&modes(true), "Pass through"), "a group has one more");
}

#[test]
fn commands_that_need_a_layer_wait_for_one() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(dir.path()));
    for id in NEED_A_LAYER {
        assert_eq!(s.ready(id), Ok(()), "{id}");
    }
    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(1))]);
    for id in NEED_A_LAYER {
        assert_eq!(s.ready(id).unwrap_err().to_string(), "this document has no layers", "{id}");
    }
    assert_eq!(s.ready("tyrian.add_fill_layer"), Ok(()));
}

#[test]
fn a_recipe_gives_the_same_pixels() {
    let d = tempfile::tempdir().unwrap();
    let file = picture(d.path());
    let recipe = d.path().join("edits.recipe.hcl");
    let (mut a, _) = shell();
    open(&mut a, &file);
    // An undone addition must not shift the ids of later ones.
    run(&mut a, "tyrian.add_layer", &[]);
    run(&mut a, "history.undo", &[]);
    for edit in edits() {
        a.run(&edit).unwrap();
    }
    run(&mut a, "history.export_recipe", &[("path", text(recipe.to_str().unwrap()))]);
    let (mut b, _) = shell();
    open(&mut b, &file);
    run(&mut b, "recipe.apply", &[("path", text(recipe.to_str().unwrap()))]);
    assert_eq!(layers(&a), layers(&b));
    assert!(shown(&a) == shown(&b));
}

#[test]
fn only_what_changed_is_sent() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    let all = 4;
    let asked = watch.take();
    assert_eq!(asked.iter().filter(|a| **a == "write").count(), all, "{asked:?}");
    // An empty layer and a new name change no pixels.
    run(&mut s, "tyrian.add_layer", &[]);
    run(&mut s, "tyrian.rename_layer", &[("layer", Value::Int(2)), ("name", text("Ink"))]);
    assert_eq!((watch.count("delta"), watch.count("render"), watch.count("write")), (1, 0, 0));
    watch.take();
    run(&mut s, "tyrian.set_layer_opacity", &[("layer", Value::Int(1)), ("opacity", Value::Float(0.5))]);
    assert_eq!((watch.count("delta"), watch.count("render"), watch.count("write")), (1, all, 0));
    // The file's pixels go again only when its layer comes back.
    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(1))]);
    assert!(shown(&s).iter().all(|px| px[3] == 0));
    watch.take();
    run(&mut s, "history.undo", &[]);
    assert_eq!(watch.count("write"), all);
    check(&s, "the background is back");
    run(&mut s, "file.close", &[]);
    assert_eq!(watch.count("close"), 1);
}

fn health(s: &Suite) -> EngineHealth {
    s.engines().into_iter().find(|e| e.port == "raster").unwrap().health
}

#[test]
fn a_lost_adapter_gets_the_document_again() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C080"))]);
    watch.take();
    *watch.hang.lock().unwrap() = Some("delta");
    run(&mut s, "tyrian.set_layer_blend", &[("layer", Value::Int(2)), ("mode", text("screen"))]);
    assert_eq!((health(&s).state, health(&s).restarts), (EngineState::Up, 1));
    assert_eq!((watch.count("document"), watch.count("write"), watch.count("render")), (1, 4, 4));
    check(&s, "after the loss");
}

#[test]
fn an_adapter_that_does_not_come_back_costs_only_the_edit() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C080"))]);
    let before = layers(&s);
    *watch.hang.lock().unwrap() = Some("delta");
    watch.broken.store(true, Ordering::SeqCst);
    let blend = cmd("tyrian.set_layer_blend", &[("layer", Value::Int(2)), ("mode", text("screen"))]);
    let e = s.run(&blend).unwrap_err().to_string();
    assert!(e.contains("restarts exhausted"), "{e}");
    assert_eq!((health(&s).state, layers(&s)), (EngineState::Down, before));
    // Mended: the next command starts a new one, which gets the document without reading the file.
    std::fs::remove_file(d.path().join("in.png")).unwrap();
    watch.broken.store(false, Ordering::SeqCst);
    s.run(&blend).unwrap();
    assert_eq!(health(&s).state, EngineState::Up);
    check(&s, "with a new adapter");
}

#[test]
fn it_follows_the_device_setting() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    assert_eq!(s.device().choice(), &DeviceChoice::CPU);
    open(&mut s, &picture(d.path()));
    let device = |s: &Suite| health(s).device.unwrap();
    assert_eq!((device(&s).device.id.as_str(), device(&s).fell_back), ("cpu:0", None));
    run(&mut s, "device.use", &[("device", text("gpu:dead:beef:0")), ("save", Value::Bool(false))]);
    let why = device(&s).fell_back.expect("this machine has no such card");
    assert!(why.contains("gpu:dead:beef:0"), "{why}");
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C080"))]);
    // On a machine with a GPU, Automatic may have moved there.
    check(&s, "after the choice");
}

#[test]
fn refused_edits_say_why_and_change_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let before = layers(&s);
    for (edit, why) in [
        (cmd("tyrian.remove_layer", &[("layer", Value::Int(7))]), "no layer 7"),
        (cmd("tyrian.set_layer_clip", &[("layer", Value::Int(1)), ("clip", Value::Bool(true))]), "needs a layer below it"),
        (cmd("tyrian.set_layer_blend", &[("layer", Value::Int(1)), ("mode", text("glow"))]), "no blend mode `glow`; there are normal, "),
        (cmd("tyrian.set_layer_opacity", &[("layer", Value::Int(1)), ("opacity", Value::Float(1.5))]), "opacity"),
        (cmd("tyrian.rename_layer", &[("layer", Value::Int(1)), ("name", text(" "))]), "needs a name"),
    ] {
        let e = s.run(&edit).unwrap_err().to_string();
        assert!(e.contains(why), "{}: {e}", edit.id);
    }
    assert_eq!(layers(&s), before);
    assert!(s.history().0.is_empty());
}

#[test]
fn every_blend_mode_has_a_name() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_layer", &[]);
    let e = s.run(&cmd("tyrian.set_layer_blend", &[("layer", Value::Int(2)), ("mode", text("?"))])).unwrap_err().to_string();
    let names: Vec<String> = e.split("there are ").nth(1).unwrap().split(", ").map(String::from).collect();
    assert_eq!(names.len(), BlendMode::ALL.len());
    for (name, mode) in names.into_iter().zip(BlendMode::ALL) {
        run(&mut s, "tyrian.set_layer_blend", &[("layer", Value::Int(2)), ("mode", text(name))]);
        assert_eq!(layers(&s).graph().layer(LayerId(2)).unwrap().blend, mode);
    }
    // A group has one more, and only a group.
    let pass = |layer| cmd("tyrian.set_layer_blend", &[("layer", Value::Int(layer)), ("mode", text("pass-through"))]);
    assert!(s.run(&pass(2)).unwrap_err().to_string().contains("no blend mode `pass-through`"));
    run(&mut s, "tyrian.add_group", &[]);
    for name in blend_modes(true) {
        run(&mut s, "tyrian.set_layer_blend", &[("layer", Value::Int(3)), ("mode", text(name))]);
        assert_eq!(layers(&s).entry(3).unwrap().blend_name(), name);
    }
    s.run(&pass(3)).unwrap();
}

#[test]
fn a_file_that_cannot_open_does_not_stay_open() {
    let d = tempfile::tempdir().unwrap();
    let bad = d.path().join("bad.png");
    std::fs::write(&bad, b"no picture").unwrap();
    let (mut s, _) = shell();
    let e = s.run(&cmd("file.open", &[("path", text(bad.to_str().unwrap()))])).unwrap_err().to_string();
    assert!(e.contains("bad.png"), "{e}");
    assert!(s.docs().is_empty());

    let off = Tyrian::new(EngineLaunch::Off("no adapter here".into()), images());
    let (mut s, _) = Shell::new(Config::default(), vec![link(off)]);
    let e = s.run(&cmd("file.open", &[("path", text(picture(d.path()).to_str().unwrap()))])).unwrap_err().to_string();
    assert!(e.contains("no raster engine: no adapter here"), "{e}");
    assert!(s.docs().is_empty());
}

/// Runs the export and reads the file back.
fn export(s: &mut Suite, path: &Path) -> abyss_hadal_port_image_host::ImageData {
    let said = run(s, "file.export", &[("path", text(path.to_str().unwrap()))]);
    assert!(said.starts_with("Exported "), "{said}");
    images().read(path).unwrap()
}

/// Every sample of a 16-bit image.
fn deep(image: &abyss_hadal_port_image_host::ImageData) -> Vec<[f64; 4]> {
    let (w, h) = (image.info.width, image.info.height);
    let at = |x: u32, y: u32| ((y / TILE * w.div_ceil(TILE) + x / TILE) as usize, ((y % TILE * TILE + x % TILE) * 8) as usize);
    let sample = |tile: &[u8], i: usize| f64::from(u16::from_ne_bytes([tile[i], tile[i + 1]]));
    let pixel = |(tile, i): (usize, usize)| [0, 2, 4, 6].map(|c| sample(&image.tiles[tile], i + c));
    (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| pixel(at(x, y))).collect()
}

/// Writes the sample picture with colour data of its own.
fn tagged(path: &Path, colour: Colour) {
    let source = images().read(&picture(path.parent().unwrap())).unwrap();
    let spec = EncodeSpec { format: EncodeFormat::Png, width: W, height: H, depth: FileDepth::U16, channels: Channels::Rgba, colour };
    let mut tiles = source.tiles.iter();
    let copy = |_, _, out: &mut [u8]| {
        out.copy_from_slice(tiles.next().unwrap());
        Ok(())
    };
    images().write(path, spec, copy).unwrap();
}

#[test]
fn an_export_keeps_the_depth_the_colours_and_every_edit() {
    let d = tempfile::tempdir().unwrap();
    let (source, out) = (d.path().join("tagged.png"), d.path().join("new/out.png"));
    let colour = Colour { gama: Some(80_000), ..Colour::default() };
    tagged(&source, colour.clone());
    let (mut s, _) = shell();
    open(&mut s, &source);
    let same = export(&mut s, &out);
    assert_eq!((same.info.depth, &same.colour), (FileDepth::U16, &colour));
    assert!(same.tiles == images().read(&source).unwrap().tiles, "without edits the pixels stay the same");
    for edit in edits() {
        s.run(&edit).unwrap();
    }
    let edited = export(&mut s, &out);
    assert_eq!((edited.info.depth, &edited.colour), (FileDepth::U16, &colour));
    compare(&s, "exported", &deep(&edited), 65535.0);
    // The document is the same as before, and goes on.
    run(&mut s, "history.undo", &[]);
}

#[test]
fn an_export_that_would_lose_something_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("out.png");
    let refused = |s: &mut Suite, to: &Path| s.run(&cmd("file.export", &[("path", text(to.to_str().unwrap()))])).unwrap_err().to_string();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let e = refused(&mut s, &d.path().join("out.gif"));
    assert!(e.contains("has to end in .png, .jpg, .tif or .webp"), "{e}");

    let float = d.path().join("float.tif");
    let colour = Colour::default();
    let spec = EncodeSpec { format: EncodeFormat::Tiff, width: 2, height: 2, depth: FileDepth::F32, channels: Channels::Rgba, colour };
    images().write(&float, spec, |_, _, _| Ok(())).unwrap();
    open(&mut s, &float);
    let e = refused(&mut s, &out);
    assert!(e.contains("32-bit float"), "{e}");

    // A grey profile fits as long as the picture is grey.
    let grey = d.path().join("grey.png");
    let colour = Colour { icc: Some(moxcms::ColorProfile::new_gray_with_gamma(2.2).encode().unwrap()), ..Colour::default() };
    let spec = EncodeSpec { format: EncodeFormat::Png, width: 2, height: 2, depth: FileDepth::U8, channels: Channels::Gray, colour };
    images().write(&grey, spec, |_, _, _| Ok(())).unwrap();
    open(&mut s, &grey);
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#404040"))]);
    let back = export(&mut s, &out);
    assert_eq!(
        (back.info.channels, back.colour.icc.is_some(), &back.tiles[0][..4]),
        (Channels::GrayAlpha, true, &[0x40, 0x40, 0x40, 255][..])
    );
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#404080"))]);
    let before = std::fs::read(&out).unwrap();
    let e = refused(&mut s, &out);
    assert!(e.contains("for greys only"), "{e}");
    assert_eq!(std::fs::read(&out).unwrap(), before, "the file that was there stays");
}

/// Exports to `name` in `dir`. What was said after the size, and the file.
fn export_as(s: &mut Suite, dir: &Path, name: &str, args: &[(&str, Value)]) -> (String, abyss_hadal_port_image_host::ImageData) {
    let to = dir.join(name);
    let args = [&[("path", text(to.to_str().unwrap()))], args].concat();
    let said = run(s, "file.export", &args);
    let (_, notes) = said.split_once(" bytes)").unwrap_or_else(|| panic!("{said}"));
    (notes.into(), images().read(&to).unwrap())
}

/// Every pixel in sRGB, as the window shows it.
fn in_srgb(image: &abyss_hadal_port_image_host::ImageData) -> Vec<[u8; 4]> {
    let mut out = vec![];
    for (i, tile) in image.tiles.iter().enumerate() {
        let mut px = vec![0; (TILE * TILE * 4) as usize];
        image.to_srgb.convert(tile, &mut px);
        let i = i as u32;
        let cols = image.info.width.div_ceil(TILE);
        let (right, down) = ((image.info.width - i % cols * TILE).min(TILE), (image.info.height - i / cols * TILE).min(TILE));
        let rows = px.as_chunks::<4>().0.as_chunks::<{ TILE as usize }>().0.iter().take(down as usize);
        out.extend(rows.flat_map(|row| row[..right as usize].to_vec()));
    }
    out
}

/// How far apart two pictures are: at most, and on average.
fn apart(a: &[[u8; 4]], b: &[[u8; 4]]) -> (u8, f64) {
    assert_eq!(a.len(), b.len());
    let off = || a.as_flattened().iter().zip(b.as_flattened()).map(|(a, b)| a.abs_diff(*b));
    (off().max().unwrap(), off().map(f64::from).sum::<f64>() / (a.len() * 4) as f64)
}

#[test]
fn every_format_shows_the_document_as_it_is() {
    let d = tempfile::tempdir().unwrap();
    let source = d.path().join("tagged.png");
    // Only a PNG has these colours. The others get a profile that means the same.
    let chrm = Some([31_270, 32_900, 64_000, 33_000, 21_000, 71_000, 15_000, 6_000]);
    tagged(&source, Colour { gama: Some(60_000), chrm, ..Colour::default() });
    let (mut s, _) = shell();
    open(&mut s, &source);
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C060"))]);
    let (said, png) = export_as(&mut s, d.path(), "a.png", &[]);
    assert_eq!((said.as_str(), png.info.depth), ("", FileDepth::U16));
    let want = in_srgb(&png);

    let (said, tiff) = export_as(&mut s, d.path(), "a.tif", &[]);
    assert_eq!((said.as_str(), tiff.info.depth, tiff.info.channels), ("", FileDepth::U16, Channels::Rgba));
    assert!(tiff.colour.icc.is_some() && tiff.tiles == png.tiles, "the same numbers");
    assert!(apart(&in_srgb(&tiff), &want).0 <= 1);

    let (said, webp) = export_as(&mut s, d.path(), "a.webp", &[]);
    assert_eq!((said.as_str(), webp.info.depth), (". 16 bits per channel became 8.", FileDepth::U8));
    let narrow = png.tiles.iter().map(|t| t.as_chunks().0.iter().map(|v| ((u32::from(u16::from_ne_bytes(*v)) + 128) / 257) as u8));
    assert!(webp.colour.icc.is_some() && webp.tiles.iter().zip(narrow).all(|(got, want)| got.iter().copied().eq(want)));
    assert!(apart(&in_srgb(&webp), &want).1 < 1.0);

    let (said, jpeg) = export_as(&mut s, d.path(), "a.jpg", &[("quality", Value::Int(100)), ("background", text("#20A060"))]);
    assert_eq!(said, ". 16 bits per channel became 8. Transparent parts show the background colour.");
    assert_eq!((jpeg.info.depth, jpeg.info.channels, jpeg.colour.icc.is_some()), (FileDepth::U8, Channels::Rgb, true));
    // As with a layer of that colour at the bottom.
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#20A060")), ("above", Value::Int(0))]);
    let want = in_srgb(&export_as(&mut s, d.path(), "b.png", &[]).1);
    let off = apart(&in_srgb(&jpeg), &want);
    assert!(off.1 < 4.0, "{off:?}");

    // A lower quality is a smaller file that is further from the picture.
    for ext in ["jpg", "webp"] {
        let mut of = |quality: i64| {
            let name = format!("q{quality}.{ext}");
            let (_, image) = export_as(&mut s, d.path(), &name, &[("quality", Value::Int(quality))]);
            (std::fs::metadata(d.path().join(name)).unwrap().len(), apart(&in_srgb(&image), &want).1)
        };
        let (high, low) = (of(95), of(10));
        assert!(high.0 > 2 * low.0 && high.1 < low.1 && low.1 < 40.0, "{ext}: {high:?} {low:?}");
    }
}

#[test]
fn what_a_format_cannot_hold_is_converted_and_said() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    let write = |name: &str, format, depth, channels, colour, px: &[u8]| {
        let path = d.path().join(name);
        let spec = EncodeSpec { format, width: 2, height: 2, depth, channels, colour };
        let fill = |_, _, out: &mut [u8]| {
            out.chunks_exact_mut(px.len()).for_each(|p| p.copy_from_slice(px));
            Ok(())
        };
        images().write(&path, spec, fill).unwrap();
        path
    };
    let first = |image: &abyss_hadal_port_image_host::ImageData| in_srgb(image)[0];

    // Linear light, with more than white in it.
    let light: Vec<u8> = [0.5f32, 2.0, 0.0, 1.0].iter().flat_map(|v| v.to_ne_bytes()).collect();
    let float = write("float.tif", EncodeFormat::Tiff, FileDepth::F32, Channels::Rgba, Colour::default(), &light);
    open(&mut s, &float);
    let (said, tiff) = export_as(&mut s, d.path(), "f.tiff", &[]);
    assert_eq!((said.as_str(), tiff.info.depth, &tiff.tiles[0][..16]), ("", FileDepth::F32, &light[..]));
    let (said, webp) = export_as(&mut s, d.path(), "f.webp", &[]);
    assert_eq!((said.as_str(), first(&webp)), (". 32-bit float became 8 bits per channel in sRGB.", [188, 255, 0, 255]));
    let (_, jpeg) = export_as(&mut s, d.path(), "f.jpg", &[("quality", Value::Int(100))]);
    assert!(apart(&[first(&jpeg)], &[[188, 255, 0, 255]]).0 <= 2);

    // Greys keep their profile in a JPEG, and become sRGB where they cannot.
    let icc = Some(moxcms::ColorProfile::new_gray_with_gamma(1.0).encode().unwrap());
    let colour = Colour { icc, ..Colour::default() };
    let grey = write("grey.png", EncodeFormat::Png, FileDepth::U8, Channels::Gray, colour.clone(), &[128, 128, 128, 255]);
    open(&mut s, &grey);
    let (said, jpeg) = export_as(&mut s, d.path(), "g.jpg", &[]);
    assert_eq!((said.as_str(), jpeg.info.channels, &jpeg.colour), ("", Channels::Gray, &colour));
    assert!(apart(&[first(&jpeg)], &[[188, 188, 188, 255]]).0 <= 1);
    let (said, tiff) = export_as(&mut s, d.path(), "g.tif", &[]);
    assert_eq!(said, ". Its colours became sRGB, because a TIFF file cannot hold a profile for greys.");
    assert_eq!((first(&tiff), tiff.colour.icc.is_none()), ([188, 188, 188, 255], true));
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#404080"))]);
    let to = d.path().join("h.jpg");
    let e = s.run(&cmd("file.export", &[("path", text(to.to_str().unwrap()))])).unwrap_err().to_string();
    assert!(e.contains("for greys only") && !to.exists(), "{e}");
    export_as(&mut s, d.path(), "h.webp", &[]);

    // HDR: a PNG has it, and no profile does.
    let white: Vec<u8> = [65535u16; 4].iter().flat_map(|v| v.to_ne_bytes()).collect();
    let cicp = Colour { cicp: Some([9, 16, 0, 1]), ..Colour::default() };
    let hdr = write("hdr.png", EncodeFormat::Png, FileDepth::U16, Channels::Rgba, cicp.clone(), &white);
    open(&mut s, &hdr);
    assert_eq!(export_as(&mut s, d.path(), "i.png", &[]).1.colour, cicp);
    let (said, tiff) = export_as(&mut s, d.path(), "i.tif", &[]);
    assert!(said.contains("HDR") && said.ends_with("16 bits per channel became 8."), "{said}");
    assert_eq!((first(&tiff), tiff.info.depth), ([255; 4], FileDepth::U8));
}

#[test]
fn a_new_canvas_has_the_size_and_depth_asked_for() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell_with(Config { documents_dir: Some(d.path().join("state")), ..Config::default() });
    let int = Value::Int;
    for (args, why) in [
        (vec![("width", int(0)), ("height", int(10))], "width"),
        (vec![("width", int(100_000)), ("height", int(100_000))], "at most 134 megapixels"),
        (vec![("width", int(5_000_000_000)), ("height", int(1))], "the width is too large"),
        (vec![("width", int(10)), ("height", int(10)), ("depth", int(12))], "8 or 16 bits"),
    ] {
        let e = s.run(&cmd("tyrian.new", &args)).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    }
    assert!(s.docs().is_empty());

    for (depth, want) in [(None, FileDepth::U8), (Some(16), FileDepth::U16)] {
        let mut args = vec![("width", int(W.into())), ("height", int(H.into()))];
        args.extend(depth.map(|d| ("depth", int(d))));
        assert_eq!(run(&mut s, "tyrian.new", &args), "Created Untitled");
        assert_eq!((s.active_doc().unwrap().app(), ids(&s)), ("tyrian", vec![1]));
        assert!(shown(&s).iter().all(|px| px[3] == 0));
        run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C0"))]);
        assert!(shown(&s).iter().all(|px| *px == [0x30, 0x80, 0xC0, 255]));
        let out = export(&mut s, &d.path().join("out.png"));
        assert_eq!((out.info.width, out.info.height, out.info.depth, out.colour.srgb_intent), (W, H, want, Some(0)));
    }
}

#[test]
fn colour_data_that_cannot_be_used_is_said_once() {
    let d = tempfile::tempdir().unwrap();
    let source = d.path().join("broken.png");
    tagged(&source, Colour { gama: Some(1), ..Colour::default() });
    let (mut s, _) = shell();
    let said = run(&mut s, "file.open", &[("path", text(source.to_str().unwrap()))]);
    assert!(said.starts_with("Opened broken.png. Its gamma tag cannot be used"), "{said}");
    assert_eq!(run(&mut s, "tyrian.add_layer", &[]), "Add layer");
}

#[test]
fn the_version_names_both_engines() {
    let (s, _) = shell();
    let version = s.engine_versions().remove(0).1.unwrap();
    assert!(version.contains("raster") && version.contains("image"), "{version}");
}

/// From left to right over the seam between the upper tiles, `n` points.
fn points(n: u16, y: f32) -> Vec<Point> {
    (0..n).map(|i| Point::new(200.0 + f32::from(i) * 100.0 / f32::from(n), y, f32::from(i) * 8.0)).collect()
}

fn stroke(layer: u64, brush: &str, points: &[Point]) -> Invocation {
    let points = brush_model::text::write_points(points);
    cmd("brush.stroke", &[("layer", text(layer.to_string())), ("brush", text(brush)), ("points", text(points))])
}

const RED: &str = "size=30 hardness=1 color=1,0,0";

/// Does what the window does with the jobs of a stroke.
fn finish(s: &mut Suite, mut jobs: Vec<Job>) -> Result<(), String> {
    let mut done = Ok(());
    while let Some(job) = jobs.pop() {
        let (r, more) = s.finish(job.run());
        done = done.and(r.map(drop).map_err(|e| e.to_string()));
        jobs.extend(more);
    }
    done
}

fn pixel(s: &Suite, x: u32, y: u32) -> [u8; 4] {
    s.active_doc().unwrap().image().unwrap().pyramid.pixel(0, x.into(), y.into())
}

#[test]
fn a_stroke_on_the_canvas_is_the_same_as_its_command() {
    let d = tempfile::tempdir().unwrap();
    let file = picture(d.path());
    let (mut s, watch) = shell();
    open(&mut s, &file);
    run(&mut s, "tyrian.add_layer", &[]);
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#0000FF80"))]);
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(2))]);
    run(&mut s, "brush.use", &[("brush", text(RED))]);
    let before = shown(&s);
    watch.take();

    let all = points(40, 50.0);
    let jobs = s.begin_stroke(all[0], 3).unwrap();
    finish(&mut s, jobs).unwrap();
    let mut growing = vec![];
    for some in all[1..].chunks(13) {
        let jobs = s.add_to_stroke(some);
        finish(&mut s, jobs).unwrap();
        growing.push(shown(&s).iter().zip(&before).filter(|(a, b)| a != b).count());
    }
    assert!(growing[0] > 0 && growing.is_sorted_by(|a, b| a < b), "it shows while it is drawn: {growing:?}");
    assert!(layers(&s).entry(2).unwrap().strokes.is_empty() && s.history().0.len() == 2);
    assert_eq!((watch.count("begin"), watch.count("add"), watch.count("end")), (1, 4, 0));
    assert!(watch.count("render") <= 2 * 4, "only the tiles it is on");
    let (r, jobs) = s.end_stroke().unwrap();
    assert_eq!(r.unwrap(), "Paint Stroke");
    finish(&mut s, jobs).unwrap();
    assert_eq!((watch.count("begin"), watch.count("add"), watch.count("end")), (1, 4, 1), "it is not painted again");
    assert_eq!((layers(&s).entry(2).unwrap().strokes.len(), s.history().0.len()), (1, 3));
    let [r, _, b, _] = pixel(&s, 250, 50);
    assert!(r > 120 && b > 120, "under the blue layer");

    let (mut other, _) = shell();
    open(&mut other, &file);
    run(&mut other, "tyrian.add_layer", &[]);
    run(&mut other, "tyrian.add_fill_layer", &[("color", text("#0000FF80"))]);
    let recorded = s.history().0.last().unwrap().invocation.clone();
    other.run(&recorded).unwrap();
    assert!(shown(&other) == shown(&s));
}

/// The rows of the Layers panel, and the commands of all its controls. One that is off counts too if `off`.
fn panel(s: &Suite, off: bool) -> (Vec<Row>, Vec<Invocation>) {
    fn read(c: &Control, off: bool, rows: &mut Vec<Row>, run: &mut Vec<Invocation>) {
        match &c.shows {
            Shows::Text { .. } => {}
            Shows::Buttons { buttons } => run.extend(buttons.iter().filter(|b| b.on || off).map(|b| b.run.clone())),
            Shows::Row { controls } => controls.iter().for_each(|c| read(c, off, rows, run)),
            Shows::Pick { options, fill, .. } => run.extend(options.iter().map(|o| fill.with(o.value.clone()))),
            Shows::Slider { fill, on, .. } => run.extend((*on || off).then(|| fill.with(Value::Float(0.5)))),
            Shows::List(list) => {
                for r in &list.rows {
                    run.extend(r.select.iter().chain(r.visible.as_ref().map(|v| &v.run)).cloned());
                    run.extend(r.pictures.iter().filter_map(|p| p.pick.clone()));
                    run.extend(r.rename.iter().map(|f| f.with(text("New"))));
                    // To the bottom of the document, which every row can.
                    let mut moves = r.moves.clone().unwrap();
                    moves.args.extend(list.bottom.clone().unwrap());
                    run.push(moves);
                }
                rows.extend(list.rows.clone());
            }
            other => panic!("{other:?}"),
        }
    }
    let (mut rows, mut run) = (vec![], vec![]);
    let panel = s.active_doc().unwrap().panel(Panel::LAYERS).unwrap();
    panel.controls.iter().for_each(|c| read(c, off, &mut rows, &mut run));
    (rows, run)
}

#[test]
fn every_command_in_the_layers_panel_runs() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    for (id, args) in [
        ("tyrian.add_layer", &[][..]),
        ("tyrian.add_mask", &[("layer", Value::Int(2))]),
        ("tyrian.add_group", &[]),
        ("tyrian.add_fill_layer", &[("color", text("#3080C0")), ("group", Value::Int(3))]),
    ] {
        run(&mut s, id, args);
    }
    for selected in 1..5 {
        run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(selected))]);
        let (rows, all) = panel(&s, false);
        assert_eq!(rows.iter().filter(|r| r.selected).map(|r| r.id as i64).collect::<Vec<_>>(), [selected]);
        assert!(all.len() > 20, "{all:?}");
        for inv in all {
            let edits = s.history().0.len();
            s.run(&inv).unwrap_or_else(|e| panic!("{inv:?}: {e}"));
            if s.history().0.len() > edits {
                run(&mut s, "history.undo", &[]);
            }
            run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(selected))]);
        }
    }
    for id in [1, 2, 3] {
        run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(id))]);
    }
    let (rows, all) = panel(&s, true);
    assert!(rows.is_empty() && all.iter().all(|i| s.registry().spec(&i.id).is_some()), "without layers its tooltips name commands");
    assert_eq!(panel(&s, false).1, [cmd("tyrian.add_layer", &[]), cmd("tyrian.add_group", &[])]);
}

#[test]
fn the_layers_panel_says_what_is_in_the_document() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    edits().iter().for_each(|e| drop(s.run(e).unwrap()));
    let (rows, _) = panel(&s, false);
    assert_eq!(rows.iter().map(|r| (r.id, r.depth as usize)).collect::<Vec<_>>(), self::rows(&s));
    for r in &rows {
        let l = layers(&s);
        let e = l.entry(r.id).unwrap();
        assert_eq!((&r.name, r.bottom.is_some(), r.pictures.len() == 2), (&e.name, e.is_group(), e.has_mask()));
        assert_eq!(r.visible.as_ref().unwrap().on, e.layer.visible);
        assert_eq!(r.notes.contains(&"Clipped".to_string()), e.layer.clip, "{:?}", r.notes);
    }
    assert_eq!(s.active_doc().unwrap().shown().summary, format!("layers={}", rows.len()));
}

/// What the Layers panel shows of a layer, or of its mask.
fn thumbnail(s: &Suite, layer: u64, mask: bool) -> Option<&Thumbnail> {
    s.active_doc().unwrap().thumbnail(Target { layer, mask: mask.then_some(0) })
}

/// The thumbnail's pixel over canvas pixel (x, y).
fn seen(s: &Suite, layer: u64, mask: bool, x: u32, y: u32) -> [u8; 4] {
    let t = thumbnail(s, layer, mask).unwrap_or_else(|| panic!("layer {layer} has a thumbnail (mask: {mask})"));
    let (w, h) = t.size();
    assert_eq!((w, h), (64, 58), "the canvas's shape");
    t.rgba()[(((y * h / H) * w + x * w / W) * 4) as usize..][..4].try_into().unwrap()
}

#[test]
fn thumbnails_follow_what_is_painted() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let opened = thumbnail(&s, 1, false).unwrap().clone();
    // In the middle of a see-through square. Blue is too rough to compare.
    let ([r, g, _, a], want) = (seen(&s, 1, false, 140, 140), sample(140, 140).map(|v| (v >> 8) as u8));
    assert!([(r, want[0]), (g, want[1]), (a, want[3])].iter().all(|(a, b)| a.abs_diff(*b) < 6), "the opened image: {r} {g} {a}");

    run(&mut s, "tyrian.add_layer", &[]);
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#0000FF"))]);
    assert!(thumbnail(&s, 2, false).unwrap().rgba().iter().all(|v| *v == 0), "nothing is on it yet");
    assert_eq!(thumbnail(&s, 3, false), None, "a fill is a colour");

    s.run(&stroke(2, RED, &points(9, 50.0))).unwrap();
    assert_eq!((seen(&s, 2, false, 250, 50), seen(&s, 2, false, 250, 150)), ([255, 0, 0, 255], [0; 4]));
    let painted = thumbnail(&s, 2, false).unwrap().clone();
    s.run(&stroke(2, "size=40 hardness=1 mode=erase", &points(9, 50.0))).unwrap();
    assert_eq!(seen(&s, 2, false, 250, 50), [0; 4]);

    let same = |a: &Thumbnail, b: &Thumbnail| Arc::ptr_eq(a.rgba(), b.rgba());
    run(&mut s, "history.undo", &[]);
    assert_eq!(thumbnail(&s, 2, false), Some(&painted));
    run(&mut s, "tyrian.set_layer_opacity", &[("layer", Value::Int(2)), ("opacity", Value::Float(0.5))]);
    run(&mut s, "tyrian.set_layer_visible", &[("layer", Value::Int(2)), ("visible", Value::Bool(false))]);
    assert_eq!(seen(&s, 2, false, 250, 50), [255, 0, 0, 255], "without its opacity");
    run(&mut s, "history.undo", &[]);
    run(&mut s, "history.undo", &[]);
    run(&mut s, "history.undo", &[]);
    assert_eq!(seen(&s, 2, false, 250, 50), [0; 4]);
    run(&mut s, "history.redo", &[]);
    assert_eq!(thumbnail(&s, 2, false), Some(&painted));
    assert!(same(thumbnail(&s, 1, false).unwrap(), &opened), "a layer nothing happened to is not made again");

    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(2))]);
    assert_eq!(thumbnail(&s, 2, false), None);
    run(&mut s, "history.undo", &[]);
    assert_eq!(thumbnail(&s, 2, false), Some(&painted));
}

#[test]
fn a_thumbnail_waits_for_the_end_of_the_stroke() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_layer", &[]);
    run(&mut s, "brush.use", &[("brush", text(RED))]);
    let all = points(20, 50.0);
    let jobs = s.begin_stroke(all[0], 1).unwrap();
    finish(&mut s, jobs).unwrap();
    let jobs = s.add_to_stroke(&all[1..]);
    finish(&mut s, jobs).unwrap();
    assert_eq!(seen(&s, 2, false, 250, 50), [0; 4]);
    let (r, jobs) = s.end_stroke().unwrap();
    r.unwrap();
    finish(&mut s, jobs).unwrap();
    assert_eq!(seen(&s, 2, false, 250, 50), [255, 0, 0, 255]);
}

#[test]
fn a_mask_has_a_thumbnail_too() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let layer = [("layer", Value::Int(1))];
    assert_eq!(thumbnail(&s, 1, true), None);
    run(&mut s, "tyrian.add_mask", &layer);
    let pixels = thumbnail(&s, 1, false).unwrap().clone();
    let at = |s: &Suite| [seen(s, 1, true, 250, 50), seen(s, 1, true, 250, 150)];
    let (black, white) = ([0, 0, 0, 255], [255; 4]);
    assert_eq!(at(&s), [white, white]);
    s.run(&on_mask(1, "size=30 hardness=1 color=0,0,0", &points(9, 50.0))).unwrap();
    assert_eq!(at(&s), [black, white]);
    run(&mut s, "tyrian.invert_mask", &layer);
    assert_eq!(at(&s), [white, black]);
    run(&mut s, "history.undo", &[]);
    assert_eq!(at(&s), [black, white]);
    run(&mut s, "history.undo", &[]);
    assert_eq!(at(&s), [white, white]);
    assert_eq!(thumbnail(&s, 1, false), Some(&pixels), "the mask is not in the layer's own");
    run(&mut s, "history.undo", &[]);
    assert_eq!(thumbnail(&s, 1, true), None);
}

#[test]
fn undo_and_redo_put_the_tiles_back() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    let mut states = vec![shown(&s)];
    for (y, brush) in [(50.0, RED), (60.0, "size=30 mode=erase"), (70.0, "size=20 smudge=0.7 color=0,1,0")] {
        s.run(&stroke(1, brush, &points(9, y))).unwrap();
        assert!(states.last().unwrap() != &shown(&s));
        states.push(shown(&s));
    }
    assert!(states[2].iter().zip(&states[1]).any(|(erased, before)| erased[3] < before[3]));
    watch.take();
    for step in ["history.undo", "history.redo"] {
        for n in 1..=3 {
            run(&mut s, step, &[]);
            let want = if step == "history.undo" { 3 - n } else { n };
            assert!(shown(&s) == states[want], "{step} to {want}");
        }
    }
    assert_eq!((watch.count("begin"), watch.count("document")), (0, 0), "nothing is painted again");
    assert_eq!((watch.count("write"), watch.count("render")), (2 * 6, 2 * 6), "and only the two tiles are touched");

    // With its layer deleted and back, and after another stroke instead of the undone one.
    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(1))]);
    run(&mut s, "history.undo", &[]);
    assert!(shown(&s) == states[3]);
    run(&mut s, "history.undo", &[]);
    s.run(&stroke(1, RED, &points(9, 90.0))).unwrap();
    assert_eq!(watch.count("begin"), 1);
    run(&mut s, "history.undo", &[]);
    run(&mut s, "history.undo", &[]);
    assert!(shown(&s) == states[1]);
}

#[test]
fn a_cancelled_stroke_leaves_the_picture_alone() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "brush.use", &[("brush", text(RED))]);
    let before = shown(&s);
    let all = points(20, 50.0);
    let jobs = s.begin_stroke(all[0], 0).unwrap();
    finish(&mut s, jobs).unwrap();
    let jobs = s.add_to_stroke(&all);
    finish(&mut s, jobs).unwrap();
    assert!(shown(&s) != before);
    let jobs = s.cancel_stroke();
    finish(&mut s, jobs).unwrap();
    assert!(shown(&s) == before);
    assert_eq!((watch.count("cancel"), s.history().0.len()), (1, 0));
    // An edit during a stroke does not lose it.
    let jobs = s.begin_stroke(all[0], 0).unwrap();
    finish(&mut s, jobs).unwrap();
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#0000FF80"))]);
    let jobs = s.add_to_stroke(&all[1..]);
    finish(&mut s, jobs).unwrap();
    let (r, jobs) = s.end_stroke().unwrap();
    r.unwrap();
    finish(&mut s, jobs).unwrap();
    let shows = shown(&s);
    let whole = s.history().0.last().unwrap().invocation.clone();
    run(&mut s, "history.undo", &[]);
    s.run(&whole).unwrap();
    assert!(shown(&s) == shows);
}

#[test]
fn an_adapter_lost_during_a_stroke_loses_none_of_it() {
    let d = tempfile::tempdir().unwrap();
    let file = picture(d.path());
    let all = points(20, 50.0);
    let paint = |hang: bool| {
        let (mut s, watch) = shell();
        open(&mut s, &file);
        run(&mut s, "brush.use", &[("brush", text(RED))]);
        s.run(&stroke(1, "size=9", &points(5, 20.0))).unwrap();
        let jobs = s.begin_stroke(all[0], 0).unwrap();
        finish(&mut s, jobs).unwrap();
        for (i, some) in all[1..].chunks(7).enumerate() {
            if hang && i == 1 {
                *watch.hang.lock().unwrap() = Some("render");
            }
            let jobs = s.add_to_stroke(some);
            finish(&mut s, jobs).unwrap();
        }
        let (r, jobs) = s.end_stroke().unwrap();
        r.unwrap();
        finish(&mut s, jobs).unwrap();
        assert_eq!(health(&s).restarts, u32::from(hang));
        shown(&s)
    };
    assert!(paint(true) == paint(false));
}

#[test]
fn a_stroke_an_ended_adapter_had_is_painted_by_the_next() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "brush.use", &[("brush", text(RED))]);
    let all = points(20, 50.0);
    let jobs = s.begin_stroke(all[0], 0).unwrap();
    finish(&mut s, jobs).unwrap();
    *watch.hang.lock().unwrap() = Some("render");
    watch.broken.store(true, Ordering::SeqCst);
    let jobs = s.add_to_stroke(&all[1..9]);
    assert!(finish(&mut s, jobs).unwrap_err().contains("restarts exhausted"));
    assert!(s.is_painting(), "the hand is still down");
    watch.broken.store(false, Ordering::SeqCst);
    let jobs = s.add_to_stroke(&all[9..]);
    finish(&mut s, jobs).unwrap();
    let (r, jobs) = s.end_stroke().unwrap();
    r.unwrap();
    finish(&mut s, jobs).unwrap();
    let got = shown(&s);
    run(&mut s, "history.undo", &[]);
    check(&s, "before the stroke");
    s.run(&stroke(1, RED, &all)).unwrap();
    assert!(shown(&s) == got);
}

#[test]
fn a_layer_that_takes_no_strokes_says_why() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C0")), ("name", text("Sky"))]);
    run(&mut s, "tyrian.add_group", &[("name", text("Set"))]);
    run(&mut s, "tyrian.add_layer", &[("group", Value::Int(3))]);
    let before = (layers(&s), shown(&s));
    let at = points(2, 9.0);
    for (layer, why) in [(2, "layer 2 (`Sky`) is a fill layer"), (3, "layer 3 (`Set`) is a group"), (9, "no layer 9")] {
        let e = s.run(&stroke(layer, RED, &at)).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
        if layer != 9 {
            run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(layer as i64))]);
            assert!(s.begin_stroke(at[0], 0).unwrap_err().contains(why));
        }
    }
    assert!(s.run(&on_mask(1, RED, &at)).unwrap_err().to_string().contains("layer 1 (`Background`) has no mask 0"));
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(4))]);
    assert!((layers(&s), shown(&s)) == before);
    run(&mut s, "tyrian.set_layer_visible", &[("layer", Value::Int(3)), ("visible", Value::Bool(false))]);
    assert!(s.begin_stroke(at[0], 0).unwrap_err().contains("layer 3 (`Set`) is hidden"));
}

/// A picture that is white on the right half, for a tip.
fn tip(path: &Path, width: u32) {
    let mut e = png::Encoder::new(std::fs::File::create(path).unwrap(), width, 300);
    e.set_color(png::ColorType::Grayscale);
    let px: Vec<u8> = (0..300 * width).map(|i| if i % width < width / 2 { 0 } else { 255 }).collect();
    e.write_header().unwrap().write_image_data(&px).unwrap();
}

#[test]
fn brushes_paint_with_the_pictures_they_name() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#FFFFFF"))]);
    run(&mut s, "tyrian.add_layer", &[]);
    let (half, large) = (d.path().join("half.png"), d.path().join("large.png"));
    tip(&half, 300);
    tip(&large, 1025);
    let dab = [Point::new(100.0, 100.0, 0.0), Point::new(100.1, 100.0, 1.0)];
    let mut brush = brush_model::text::read_brush("size=80 color=1,0,0").unwrap();
    let mut paint = |s: &mut Suite, path: &Path| {
        brush.tip = Some(path.to_str().unwrap().into());
        s.run(&stroke(3, &brush_model::text::write_brush(&brush), &dab)).map_err(|e| e.to_string())
    };
    assert!(paint(&mut s, &large).unwrap_err().contains("1025 x 300 is too large"));
    assert!(paint(&mut s, &d.path().join("none.png")).unwrap_err().contains("none.png"));
    assert!(layers(&s).entry(3).unwrap().strokes.is_empty(), "taken back");
    paint(&mut s, &half).unwrap();
    assert_eq!((pixel(&s, 80, 100), pixel(&s, 120, 100)), ([255; 4], [255, 0, 0, 255]));
}

#[test]
fn a_brush_colour_looks_the_same_in_linear_light() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("in.tif");
    let (colour, bytes) = (Colour::default(), [0f32; 16].map(f32::to_ne_bytes).concat());
    let spec = EncodeSpec { format: EncodeFormat::Tiff, width: 2, height: 2, depth: FileDepth::F32, channels: Channels::Rgba, colour };
    let written = images().write(&path, spec, |_, _, out| {
        out[..bytes.len()].copy_from_slice(&bytes);
        Ok(())
    });
    written.unwrap();
    let (mut s, _) = shell();
    open(&mut s, &path);
    s.run(&stroke(1, "size=9 hardness=1 color=0.5,0.2,1", &[Point::new(1.0, 1.0, 0.0)])).unwrap();
    let got = pixel(&s, 0, 0);
    assert!(got.iter().zip([128, 51, 255, 255]).all(|(g, want)| g.abs_diff(want) <= 1), "{got:?}");
    // A mask has no colours to convert: middle grey hides half.
    run(&mut s, "tyrian.add_mask", &[("layer", Value::Int(1))]);
    s.run(&on_mask(1, "size=9 hardness=1 color=0.5,0.5,0.5", &[Point::new(1.0, 1.0, 0.0)])).unwrap();
    assert!(pixel(&s, 0, 0)[3].abs_diff(128) <= 1, "{:?}", pixel(&s, 0, 0));
}

fn on_mask(layer: u64, brush: &str, points: &[Point]) -> Invocation {
    stroke(layer, brush, points).arg("mask", Value::Int(0))
}

/// How much of each pixel a stroke covers: the alpha it leaves on an empty 16-bit canvas.
fn coverage(brush: &str, points: &[Point]) -> Vec<f64> {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell_with(Config { documents_dir: Some(d.path().join("state")), ..Config::default() });
    let size = [("width", Value::Int(W.into())), ("height", Value::Int(H.into())), ("depth", Value::Int(16))];
    run(&mut s, "tyrian.new", &size);
    s.run(&stroke(1, brush, points)).unwrap();
    deep(&export(&mut s, &d.path().join("alpha.png"))).iter().map(|px| px[3] / 65535.0).collect()
}

/// Goes over a mask with a value.
fn paint_over(mask: &mut [f64], coverage: &[f64], value: f64) {
    mask.iter_mut().zip(coverage).for_each(|(m, a)| *m = *m * (1.0 - a) + value * a);
}

#[test]
fn masks_show_what_the_reference_shows_and_undo() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C0C0"))]);
    run(&mut s, "tyrian.add_group", &[]);
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#FF8800")), ("group", Value::Int(3))]);
    run(&mut s, "tyrian.set_layer_blend", &[("layer", Value::Int(4)), ("mode", text("multiply"))]);

    let soft = "size=80 hardness=0.3 opacity=0.8";
    let at = |i: usize| points(9, [60.0, 100.0, 140.0, 180.0, 90.0][i]);
    let covers: Vec<_> = (0..5).map(|i| coverage(soft, &at(i))).collect();
    let brush = |more: &str| format!("{soft} {more}");
    let layer = |id: &str, l: i64| cmd(id, &[("layer", Value::Int(l))]);
    let enabled = |on| cmd("tyrian.set_mask_enabled", &[("layer", Value::Int(1)), ("enabled", Value::Bool(on))]);
    let mut masks: BTreeMap<u64, Vec<f64>> = BTreeMap::new();
    let mut states = vec![(layers(&s), shown(&s))];
    let mut step = |s: &mut Suite, what: &str, edit: Invocation, masks: &BTreeMap<u64, Vec<f64>>| {
        s.run(&edit).unwrap_or_else(|e| panic!("{what}: {e}"));
        let got: Vec<_> = shown(s).into_iter().map(|px| px.map(f64::from)).collect();
        let list: Vec<_> = masks.iter().map(|(id, m)| (*id, &m[..])).collect();
        compare_masked(s, what, &got, 255.0, &list);
        states.push((layers(s), shown(s)));
    };

    // On a layer of pixels, a fill layer and a group.
    for id in [1, 2, 3] {
        masks.insert(id, vec![1.0; (W * H) as usize]);
        step(&mut s, "a new mask hides nothing", layer("tyrian.add_mask", id as i64), &masks);
        paint_over(masks.get_mut(&id).unwrap(), &covers[0], 0.0);
        step(&mut s, "black hides", on_mask(id, &brush("color=0,0,0"), &at(0)), &masks);
    }
    let m = |masks: &mut BTreeMap<u64, Vec<f64>>, f: &dyn Fn(&mut [f64])| f(masks.get_mut(&1).unwrap());
    m(&mut masks, &|m| paint_over(m, &covers[4], 0.5));
    step(&mut s, "grey hides half", on_mask(1, &brush("color=0.5,0.5,0.5"), &at(4)), &masks);
    m(&mut masks, &|m| m.iter_mut().for_each(|v| *v = 1.0 - *v));
    step(&mut s, "inverted", layer("tyrian.invert_mask", 1), &masks);
    m(&mut masks, &|m| paint_over(m, &covers[1], 1.0));
    step(&mut s, "white shows, also when inverted", on_mask(1, &brush("color=1,1,1"), &at(1)), &masks);
    m(&mut masks, &|m| paint_over(m, &covers[2], 0.59));
    step(&mut s, "a colour counts as its brightness", on_mask(1, &brush("color=0,1,0"), &at(2)), &masks);
    m(&mut masks, &|m| paint_over(m, &covers[0], 0.0));
    step(&mut s, "the eraser hides, also when inverted", on_mask(1, &brush("mode=erase color=1,1,1"), &at(0)), &masks);
    m(&mut masks, &|m| paint_over(m, &covers[3], 0.25));
    let lighter = brush("color=0,0,0 brightness=0.25");
    step(&mut s, "a brightness shift goes the same way", on_mask(1, &lighter, &at(3)), &masks);
    step(&mut s, "switched off", enabled(false), &masks);
    step(&mut s, "and on", enabled(true), &masks);
    m(&mut masks, &|m| m.iter_mut().for_each(|v| *v = 1.0 - *v));
    step(&mut s, "inverted back", layer("tyrian.invert_mask", 1), &masks);
    m(&mut masks, &|m| paint_over(m, &covers[1], 0.0));
    step(&mut s, "the eraser hides", on_mask(1, &brush("mode=erase"), &at(1)), &masks);
    masks.remove(&1);
    step(&mut s, "without the mask", layer("tyrian.remove_mask", 1), &masks);
    masks.insert(1, vec![1.0; (W * H) as usize]);
    step(&mut s, "a mask again, with nothing on it", layer("tyrian.add_mask", 1), &masks);

    watch.take();
    for (n, (state, pixels)) in states.iter().enumerate().rev().skip(1) {
        run(&mut s, "history.undo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "undo to {n}");
    }
    for (n, (state, pixels)) in states.iter().enumerate().skip(1) {
        run(&mut s, "history.redo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "redo to {n}");
    }
    assert_eq!(watch.count("begin"), 0, "nothing is painted again");

    // The same from a recipe, in a new engine.
    let recipe = d.path().join("masks.recipe.hcl");
    run(&mut s, "history.undo", &[]);
    run(&mut s, "history.undo", &[]);
    run(&mut s, "history.export_recipe", &[("path", text(recipe.to_str().unwrap()))]);
    let (mut other, _) = shell();
    open(&mut other, &d.path().join("in.png"));
    run(&mut other, "recipe.apply", &[("path", text(recipe.to_str().unwrap()))]);
    assert!(layers(&other) == layers(&s) && shown(&other) == shown(&s));
}

#[test]
fn the_pointer_paints_on_the_mask_that_is_picked() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    let picked = |s: &Suite| (layers(s).selected().unwrap().layer.id.0, layers(s).is_on_mask());
    let select =
        |s: &mut Suite, layer, mask| s.run(&cmd("tyrian.select_layer", &[("layer", Value::Int(layer)), ("mask", Value::Bool(mask))]));
    assert!(select(&mut s, 1, true).unwrap_err().to_string().contains("layer 1 (`Background`) has no mask"));
    run(&mut s, "tyrian.add_mask", &[("layer", Value::Int(1))]);
    assert_eq!(picked(&s), (1, true));
    run(&mut s, "tyrian.invert_mask", &[("layer", Value::Int(1))]);
    assert!(shown(&s).iter().all(|px| px[3] == 0));
    run(&mut s, "brush.use", &[("brush", text("size=30 hardness=1 color=1,1,1"))]);
    watch.take();
    let all = points(20, 50.0);
    let draw = |s: &mut Suite| {
        let jobs = s.begin_stroke(all[0], 3).unwrap();
        finish(s, jobs).unwrap();
        let jobs = s.add_to_stroke(&all[1..]);
        finish(s, jobs).unwrap();
        let live = shown(s);
        let (r, jobs) = s.end_stroke().unwrap();
        r.unwrap();
        finish(s, jobs).unwrap();
        live
    };
    let live = draw(&mut s);
    assert!(live[(50 * W + 250) as usize][3] > 0, "it shows while it is drawn");
    let done = shown(&s);
    assert_eq!((watch.count("begin"), watch.count("cancel")), (1, 0), "it is not painted again");
    let last = s.history().0.last().unwrap().invocation.clone();
    assert_eq!(last.args.get("mask"), Some(&Value::Int(0)));
    run(&mut s, "history.undo", &[]);
    assert!(shown(&s).iter().all(|px| px[3] == 0));
    s.run(&last).unwrap();
    assert!(shown(&s) == done, "its command paints the same");

    // The layer's own pixels again.
    select(&mut s, 1, false).unwrap();
    draw(&mut s);
    assert_eq!(layers(&s).entry(1).unwrap().strokes.len(), 1);

    select(&mut s, 1, true).unwrap();
    run(&mut s, "tyrian.set_mask_enabled", &[("layer", Value::Int(1)), ("enabled", Value::Bool(false))]);
    assert!(s.begin_stroke(all[0], 0).unwrap_err().contains("the mask of layer 1 (`Background`) is off"));
    // A layer without pixels takes strokes on its mask.
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C0"))]);
    assert_eq!(picked(&s), (2, false));
    run(&mut s, "tyrian.add_mask", &[("layer", Value::Int(2))]);
    draw(&mut s);
    run(&mut s, "tyrian.remove_mask", &[("layer", Value::Int(2))]);
    assert_eq!(picked(&s), (2, false));
    run(&mut s, "history.undo", &[]);
    assert_eq!(picked(&s), (2, true));
    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(2))]);
    assert_eq!(picked(&s), (1, false));
}

#[test]
fn mask_edits_that_make_no_sense_say_why() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let one = [("layer", Value::Int(1))];
    for id in ["tyrian.remove_mask", "tyrian.invert_mask"] {
        assert!(s.run(&cmd(id, &one)).unwrap_err().to_string().contains("has no mask"), "{id}");
    }
    run(&mut s, "tyrian.add_mask", &one);
    let before = layers(&s);
    for (edit, why) in [
        (cmd("tyrian.add_mask", &one), "has a mask already"),
        (cmd("tyrian.add_mask", &[("layer", Value::Int(7))]), "no layer 7"),
        (on_mask(1, "mode=behind", &points(2, 9.0)), "nothing behind it"),
        (stroke(1, RED, &points(2, 9.0)).arg("mask", Value::Int(3)), "has no mask 3"),
    ] {
        let e = s.run(&edit).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    }
    assert_eq!((layers(&s), s.history().0.len()), (before, 1));
}

#[test]
fn a_warmed_up_engine_has_started_and_painted_before_the_first_canvas() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell_with(Config { documents_dir: Some(d.path().join("state")), ..Config::default() });
    s.warm_up();
    // Nothing says when it is done: it is no command.
    let warm = |asked: &[&str]| asked.last() == Some(&"close");
    for _ in 0..3000 {
        if warm(&watch.asked.lock().unwrap()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(watch.take(), ["other", "document", "begin", "add", "render", "cancel", "close"]);
    run(&mut s, "tyrian.new", &[("width", Value::Int(W.into())), ("height", Value::Int(H.into()))]);
    assert_eq!(watch.count("other"), 0, "the device is not started a second time");
    assert!(shown(&s).iter().all(|px| px[3] == 0), "nothing of the warm-up is on the canvas");
}

fn on_layer(id: &str, layer: i64, args: &[(&str, Value)]) -> Invocation {
    args.iter().fold(cmd(id, &[("layer", Value::Int(layer))]), |i, (k, v)| i.arg(k, v.clone()))
}

fn move_by(layer: i64, x: i64, y: i64) -> Invocation {
    on_layer("tyrian.move_layer_by", layer, &[("x", Value::Int(x)), ("y", Value::Int(y))])
}

/// Around the point 150, 135, with more arguments.
fn around(id: &str, layer: i64, args: &[(&str, Value)]) -> Invocation {
    on_layer(id, layer, args).arg("x", Value::Float(150.0)).arg("y", Value::Float(135.0))
}

#[test]
fn layers_move_scale_turn_and_flip_as_the_reference_shows() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let float = Value::Float;
    let mut states = vec![(layers(&s), shown(&s))];
    let edits = [
        move_by(1, 40, -25),
        around("tyrian.scale_layer", 1, &[("width", float(0.7))]),
        around("tyrian.rotate_layer", 1, &[("degrees", float(30.0)), ("sampling", text("linear"))]),
        on_layer("tyrian.flip_layer", 1, &[("direction", text("horizontal")), ("at", float(100.0))]),
        around("tyrian.scale_layer", 1, &[("width", float(1.0)), ("height", float(1.8)), ("sampling", text("nearest"))]),
        on_layer("tyrian.flip_layer", 1, &[("direction", text("vertical")), ("at", float(135.5))]),
        // With everything in a group.
        cmd("tyrian.add_group", &[("above", Value::Int(0))]),
        cmd("tyrian.move_layer", &[("layer", Value::Int(1)), ("group", Value::Int(2))]),
        cmd("tyrian.add_fill_layer", &[("color", text("#FF880080")), ("group", Value::Int(2))]),
        move_by(2, -30, 10),
        around("tyrian.rotate_layer", 2, &[("degrees", float(-90.0))]),
        on_layer("tyrian.reset_layer", 2, &[]),
    ];
    for edit in edits {
        s.run(&edit).unwrap_or_else(|e| panic!("{}: {e}", edit.id));
        check(&s, &format!("{edit:?}"));
        states.push((layers(&s), shown(&s)));
    }
    assert!(states.windows(2).filter(|w| w[0].1 == w[1].1).count() <= 2, "only grouping shows nothing");
    // 40, -25 and then -30, 10.
    let left = layers(&s).entry(1).unwrap().layer.offset(Plane::Pixels);
    assert_eq!((left, layers(&s).entry(1).unwrap().is_transformed()), (Some([10, -15]), false));
    for (n, (state, pixels)) in states.iter().enumerate().rev().skip(1) {
        run(&mut s, "history.undo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "undo to {n}");
    }
    for (n, (state, pixels)) in states.iter().enumerate().skip(1) {
        run(&mut s, "history.redo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "redo to {n}");
    }
}

#[test]
fn a_mask_goes_where_its_layer_goes() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.set_layer_visible", &[("layer", Value::Int(1)), ("visible", Value::Bool(false))]);
    // The colour of a fill layer is everywhere, so only its mask can move.
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C0"))]);
    run(&mut s, "tyrian.add_mask", &[("layer", Value::Int(2))]);
    run(&mut s, "tyrian.invert_mask", &[("layer", Value::Int(2))]);
    s.run(&on_mask(2, "size=60 hardness=0.5 color=1,1,1", &points(2, 60.0))).unwrap();
    let before = shown(&s);
    let alpha = |px: &[[u8; 4]], x: i64, y: i64| {
        let inside = (0..i64::from(W)).contains(&x) && (0..i64::from(H)).contains(&y);
        if inside { px[(y * i64::from(W) + x) as usize][3] } else { 0 }
    };
    let all = || (0..i64::from(H)).flat_map(|y| (0..i64::from(W)).map(move |x| (x, y)));
    assert!(before.iter().any(|px| px[3] == 255) && before.iter().any(|px| px[3] == 0));
    s.run(&move_by(2, 21, 90)).unwrap();
    let moved = shown(&s);
    assert!(all().all(|(x, y)| alpha(&moved, x, y) == alpha(&before, x - 21, y - 90)));
    s.run(&move_by(2, -21, -90)).unwrap();
    assert!(shown(&s) == before);
    // Upside down around the middle of the canvas.
    s.run(&on_layer("tyrian.flip_layer", 2, &[("direction", text("vertical")), ("at", Value::Float(135.0))])).unwrap();
    let flipped = shown(&s);
    assert!(all().all(|(x, y)| alpha(&flipped, x, y) == alpha(&before, x, i64::from(H) - 1 - y)));
    let e = s.run(&on_mask(2, "size=60", &points(2, 60.0))).unwrap_err().to_string();
    assert!(e.contains("the mask of layer 2 (`Layer 2`) is scaled, turned or flipped"), "{e}");
}

#[test]
fn strokes_stay_on_a_layer_that_moves() {
    let d = tempfile::tempdir().unwrap();
    let file = picture(d.path());
    let (mut s, _) = shell();
    open(&mut s, &file);
    run(&mut s, "tyrian.add_layer", &[]);
    // A grain lies still on the canvas, not on the layer.
    let grain = d.path().join("grain.png");
    tip(&grain, 32);
    let mut brush = brush_model::text::read_brush("size=40 grain_image=x/1/multiply/false color=1,0,0").unwrap();
    brush.grain.as_mut().unwrap().image = grain.to_str().unwrap().into();
    let brush = brush_model::text::write_brush(&brush);
    let int = Value::Int;
    s.run(&stroke(2, &brush, &points(6, 60.0))).unwrap();
    s.run(&move_by(2, 13, 50)).unwrap();
    s.run(&stroke(2, &brush, &points(6, 90.0))).unwrap();
    run(&mut s, "tyrian.add_mask", &[("layer", int(2))]);
    s.run(&on_mask(2, "size=30 color=0,0,0", &points(3, 100.0))).unwrap();
    s.run(&move_by(2, -5, 7)).unwrap();
    s.run(&around("tyrian.rotate_layer", 2, &[("degrees", Value::Float(20.0))])).unwrap();
    s.run(&around("tyrian.scale_layer", 2, &[("width", Value::Float(1.3))])).unwrap();
    let (state, before) = (layers(&s), shown(&s));

    // It is refused while it is turned, by hand and by command, and says what helps.
    let at = points(2, 60.0);
    let why = "layer 2 (`Layer 2`) is scaled, turned or flipped: reset it to paint on it";
    let refused = |r: Result<String, String>| assert!(r.as_ref().is_err_and(|e| e.contains(why)), "{r:?}");
    refused(s.run(&stroke(2, RED, &at)).map_err(|e| e.to_string()));
    refused(s.begin_stroke(at[0], 0).map(|_| String::new()));
    run(&mut s, "tyrian.select_layer", &[("layer", int(2))]);
    refused(s.begin_stroke(at[0], 0).map(|_| String::new()));
    assert!(layers(&s).entry(2) == state.entry(2) && shown(&s) == before);

    // The same in a new engine. `saving.rs` has strokes painted again after the moves.
    let recipe = d.path().join("moved.recipe.hcl");
    run(&mut s, "history.export_recipe", &[("path", text(recipe.to_str().unwrap()))]);
    let (mut other, _) = shell();
    open(&mut other, &file);
    run(&mut other, "recipe.apply", &[("path", text(recipe.to_str().unwrap()))]);
    assert!(shown(&other) == before, "from a recipe");
    // Reset, it can be painted on, where the pointer is.
    run(&mut s, "tyrian.reset_layer", &[("layer", int(2))]);
    s.run(&stroke(2, "size=20 hardness=1 color=0,0,1", &[Point::new(280.0, 250.0, 0.0), Point::new(281.0, 250.0, 9.0)])).unwrap();
    assert_eq!(pixel(&s, 280, 250), [0, 0, 255, 255]);
}

#[test]
fn a_layer_that_cannot_move_says_why() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#3080C0")), ("name", text("Sky"))]);
    run(&mut s, "tyrian.add_group", &[("name", text("Set"))]);
    let before = layers(&s);
    let float = Value::Float;
    let wide = |w: f64, more: &[(&str, Value)]| around("tyrian.scale_layer", 1, &[&[("width", float(w))], more].concat());
    for (edit, why) in [
        (move_by(9, 1, 1), "no layer 9"),
        (move_by(2, 1, 1), "layer 2 (`Sky`) is one colour everywhere, so it cannot move"),
        (move_by(3, 1, 1), "group 3 (`Set`) has nothing in it that can move"),
        (move_by(1, i64::from(i32::MAX) + 1, 0), "too far from the canvas"),
        (move_by(1, 0, i64::from(i32::MAX)), "is past"),
        (wide(0.0, &[]), "width"),
        (wide(1.0, &[("height", float(0.0001))]), "at least 0.001"),
        (wide(2.0, &[("sampling", text("best"))]), "no sampling `best`; there are cubic, linear and nearest"),
        (
            on_layer("tyrian.flip_layer", 1, &[("direction", text("over")), ("at", float(1.0))]),
            "no direction `over`; there are horizontal and vertical",
        ),
        (on_layer("tyrian.reset_layer", 1, &[]), "layer 1 (`Background`) is not scaled, turned or flipped"),
    ] {
        let e = s.run(&edit).unwrap_err().to_string();
        assert!(e.contains(why), "{edit:?}: {e}");
    }
    assert_eq!((layers(&s), s.history().0.len()), (before, 2));
    let (samplings, picked) = offered(&s, "tyrian.scale_layer", "sampling");
    assert_eq!((samplings.len(), picked), (3, Some(text("cubic"))));
    assert_eq!(offered(&s, "tyrian.flip_layer", "direction").0.len(), 2);
}

fn crop(x: i64, y: i64, width: i64, height: i64) -> Invocation {
    cmd("tyrian.crop", &[("x", Value::Int(x)), ("y", Value::Int(y)), ("width", Value::Int(width)), ("height", Value::Int(height))])
}

fn sized(id: &str, width: i64, height: i64, more: &[(&str, Value)]) -> Invocation {
    cmd(id, &[&[("width", Value::Int(width)), ("height", Value::Int(height))], more].concat())
}

fn rotate_image(degrees: f64) -> Invocation {
    cmd("tyrian.rotate_image", &[("degrees", Value::Float(degrees))])
}

fn flip_image(direction: &str) -> Invocation {
    cmd("tyrian.flip_image", &[("direction", text(direction))])
}

#[test]
fn the_image_crops_resizes_turns_and_flips_as_the_reference_shows() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let first = shown(&s);
    // Another layer that is turned on its own, and one that is everywhere.
    run(&mut s, "tyrian.add_fill_layer", &[("color", text("#FF880060")), ("above", Value::Int(0))]);
    s.run(&around("tyrian.rotate_layer", 1, &[("degrees", Value::Float(10.0))])).unwrap();
    let mut states = vec![(layers(&s), shown(&s))];
    let (image, side) = ("tyrian.resize_image", "tyrian.resize_canvas");
    let edits = [
        (crop(20, 30, 250, 200), [250, 200]),
        // Past two edges.
        (crop(-15, 100, 200, 170), [200, 170]),
        (sized(side, 290, 263, &[("anchor", text("bottom-right"))]), [290, 263]),
        (sized(side, 200, 300, &[]), [200, 300]),
        // Proportions are kept unless both are given.
        (sized(image, 260, 0, &[]), [260, 390]),
        (sized(image, 0, 260, &[("sampling", text("linear"))]), [173, 260]),
        (sized(image, 280, 100, &[("sampling", text("nearest"))]), [280, 100]),
        (rotate_image(90.0), [100, 280]),
        (rotate_image(-33.0), [237, 290]),
        (flip_image("horizontal"), [237, 290]),
        (flip_image("vertical"), [237, 290]),
        (rotate_image(180.0), [237, 290]),
        (on_layer("tyrian.reset_layer", 1, &[]), [237, 290]),
    ];
    for (edit, size) in edits {
        s.run(&edit).unwrap_or_else(|e| panic!("{edit:?}: {e}"));
        assert_eq!(canvas(&s), size, "{edit:?}");
        check(&s, &format!("{edit:?}"));
        states.push((layers(&s), shown(&s)));
    }
    assert!(states.windows(2).all(|w| w[0].1 != w[1].1), "every one shows");
    let out = export(&mut s, &d.path().join("out.png"));
    assert_eq!([out.info.width, out.info.height], [237, 290]);
    // Resampling is not exact to one step of 65535.
    let out: Vec<_> = deep(&out).into_iter().map(|px| px.map(|v| v / 257.0)).collect();
    compare(&s, "exported", &out, 255.0);
    for (n, (state, pixels)) in states.iter().enumerate().rev().skip(1) {
        run(&mut s, "history.undo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "undo to {n}");
    }
    for (n, (state, pixels)) in states.iter().enumerate().skip(1) {
        run(&mut s, "history.redo", &[]);
        assert!(layers(&s) == *state && shown(&s) == *pixels, "redo to {n}");
    }

    let recipe = d.path().join("image.recipe.hcl");
    run(&mut s, "history.export_recipe", &[("path", text(recipe.to_str().unwrap()))]);
    let (mut other, _) = shell();
    open(&mut other, &d.path().join("in.png"));
    assert!(shown(&other) == first);
    run(&mut other, "recipe.apply", &[("path", text(recipe.to_str().unwrap()))]);
    assert!(layers(&other) == layers(&s) && shown(&other) == shown(&s), "from a recipe");
}

/// Pixels come out where they should, to the pixel, with strokes and masks on them.
#[test]
fn everything_stays_lined_up_when_the_image_changes() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    let int = Value::Int;
    run(&mut s, "tyrian.add_layer", &[]);
    s.run(&stroke(2, "size=40 color=1,0,0", &points(9, 100.0))).unwrap();
    run(&mut s, "tyrian.add_mask", &[("layer", int(2))]);
    s.run(&on_mask(2, "size=30 color=0,0,0", &points(3, 110.0))).unwrap();
    run(&mut s, "tyrian.add_mask", &[("layer", int(1))]);
    s.run(&on_mask(1, "size=60 color=0,0,0", &points(9, 200.0))).unwrap();
    watch.take();

    // Runs an edit, and looks where each pixel of the new canvas was on the old one.
    let moves = |s: &mut Suite, edit: Invocation, from: &dyn Fn(i64, i64) -> (i64, i64)| {
        let ([w, h], before) = (canvas(s).map(i64::from), shown(s));
        s.run(&edit).unwrap_or_else(|e| panic!("{edit:?}: {e}"));
        let ([nw, nh], after) = (canvas(s).map(i64::from), shown(s));
        for (x, y) in (0..nh).flat_map(|y| (0..nw).map(move |x| (x, y))) {
            let (u, v) = from(x, y);
            // What comes into view is not looked at here.
            if (0..w).contains(&u) && (0..h).contains(&v) {
                let (got, want) = (after[(y * nw + x) as usize], before[(v * w + u) as usize]);
                // Resampled at whole pixels, a value may still round the other way.
                let near = got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 1);
                assert!(near, "{edit:?}: {x},{y} is {got:?}, not {want:?}");
            }
        }
    };
    let whole = shown(&s);
    moves(&mut s, crop(150, 60, 100, 120), &|x, y| (x + 150, y + 60));
    // Cut-off pixels are only out of sight.
    let back = sized("tyrian.resize_canvas", 250, 180, &[("anchor", text("bottom-right"))]);
    moves(&mut s, back, &|x, y| (x - 150, y - 60));
    moves(&mut s, sized("tyrian.resize_canvas", 300, 270, &[("anchor", text("top-left"))]), &|x, y| (x, y));
    assert!(shown(&s) == whole);
    moves(&mut s, sized("tyrian.resize_canvas", 331, 270, &[("anchor", text("right"))]), &|x, y| (x - 31, y));
    moves(&mut s, sized("tyrian.resize_canvas", 301, 200, &[]), &|x, y| (x + 15, y + 35));
    moves(&mut s, rotate_image(90.0), &|x, y| (y, 199 - x));
    moves(&mut s, flip_image("horizontal"), &|x, y| (199 - x, y));
    moves(&mut s, rotate_image(180.0), &|x, y| (199 - x, 300 - y));
    moves(&mut s, sized("tyrian.resize_image", 400, 0, &[("sampling", text("nearest"))]), &|x, y| (x / 2, y / 2));
    moves(&mut s, sized("tyrian.resize_image", 200, 0, &[("sampling", text("nearest"))]), &|x, y| (x * 2, y * 2));
    moves(&mut s, flip_image("vertical"), &|x, y| (x, 300 - y));
    moves(&mut s, rotate_image(-90.0), &|x, y| (199 - y, x));
    moves(&mut s, flip_image("vertical"), &|x, y| (x, 199 - y));
    moves(&mut s, flip_image("horizontal"), &|x, y| (300 - x, y));
    assert_eq!(watch.count("begin"), 0, "nothing is painted again");
}

#[test]
fn a_stroke_ends_at_the_edge_of_the_canvas_it_was_painted_on() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    run(&mut s, "tyrian.add_layer", &[]);
    s.run(&crop(100, 0, 120, 270)).unwrap();
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(2))]);
    // By hand, over the right edge, which is at 220 of the first canvas.
    let at = [Point::new(60.0, 50.0, 0.0), Point::new(118.0, 50.0, 90.0)];
    run(&mut s, "brush.use", &[("brush", text(RED))]);
    let jobs = s.begin_stroke(at[0], 0).unwrap();
    finish(&mut s, jobs).unwrap();
    let jobs = s.add_to_stroke(&at[1..]);
    finish(&mut s, jobs).unwrap();
    let (done, jobs) = s.end_stroke().unwrap();
    done.unwrap();
    finish(&mut s, jobs).unwrap();
    assert_eq!(pixel(&s, 119, 50), [255, 0, 0, 255]);
    run(&mut s, "tyrian.resize_canvas", &[("width", Value::Int(300)), ("height", Value::Int(270)), ("anchor", text("left"))]);
    assert_eq!(pixel(&s, 119, 50), [255, 0, 0, 255]);
    check_no_red(&s, 120);
    // Painted again, by an engine that has none of its tiles, it ends there too.
    let before = shown(&s);
    s.run(&move_by(2, 0, 5)).unwrap();
    *watch.hang.lock().unwrap() = Some("delta");
    watch.take();
    s.run(&move_by(2, 0, -5)).unwrap();
    assert!(watch.count("document") >= 1 && shown(&s) == before);
}

/// There is nothing red from `x` on, on the line of the stroke.
fn check_no_red(s: &Suite, x: u32) {
    assert!((x..x + 40).all(|x| pixel(s, x, 50) != [255, 0, 0, 255]));
}

#[test]
fn layers_that_changed_with_the_image_say_so() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    s.run(&sized("tyrian.resize_image", 150, 0, &[])).unwrap();
    let error = |s: &mut Suite, edit: Invocation| s.run(&edit).unwrap_err().to_string();
    let e = error(&mut s, on_layer("tyrian.reset_layer", 1, &[]));
    assert!(e.contains("is not scaled, turned or flipped"), "{e}");
    let e = error(&mut s, stroke(1, RED, &[Point::new(70.0, 50.0, 0.0)]));
    assert!(e.contains("layer 1 (`Background`) changed with the whole image") && e.contains("paint on a new layer"), "{e}");
    // A new layer takes strokes, where the pointer is.
    run(&mut s, "tyrian.add_layer", &[]);
    s.run(&stroke(2, RED, &[Point::new(70.0, 50.0, 0.0), Point::new(72.0, 50.0, 9.0)])).unwrap();
    assert_eq!(pixel(&s, 70, 50), [255, 0, 0, 255]);
}

#[test]
fn image_edits_that_make_no_sense_say_why() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let before = layers(&s);
    for (edit, why) in [
        (crop(300, 0, 10, 10), "off the canvas, which is 300 x 270"),
        (crop(-20, 0, 20, 10), "off the canvas"),
        (crop(i64::MAX, 0, i64::MAX, 10), "off the canvas"),
        (crop(0, 0, 0, 10), "width"),
        (crop(0, 0, i64::MAX, 10), "at most 134 megapixels"),
        (sized("tyrian.resize_canvas", 100_000, 100_000, &[]), "cannot be 100000 x 100000"),
        (sized("tyrian.resize_canvas", i64::MAX, i64::MAX, &[]), "megapixels"),
        (sized("tyrian.resize_canvas", 10, 10, &[("anchor", text("up"))]), "no anchor `up`; there are center, top-left, "),
        (sized("tyrian.resize_image", 0, 0, &[]), "give a width, a height or both"),
        (sized("tyrian.resize_image", 100_000, 0, &[]), "megapixels"),
        (sized("tyrian.resize_image", 10, 0, &[("sampling", text("best"))]), "no sampling `best`"),
        (flip_image("over"), "no direction `over`"),
    ] {
        let e = s.run(&edit).unwrap_err().to_string();
        assert!(e.contains(why), "{edit:?}: {e}");
    }
    assert_eq!((layers(&s), s.history().0.len()), (before, 0));
    let (anchors, picked) = offered(&s, "tyrian.resize_canvas", "anchor");
    assert_eq!((anchors.len(), picked), (9, Some(text("center"))));
    // They need no layer.
    run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(1))]);
    s.run(&crop(0, 0, 10, 20)).unwrap();
    s.run(&rotate_image(90.0)).unwrap();
    assert_eq!(canvas(&s), [20, 10]);
}

/// Whether two pictures look the same: premultiplied, each sample at most `most` of 255 apart.
fn alike(what: &str, a: &[[u8; 4]], b: &[[u8; 4]], most: f64) {
    let part = |px: [u8; 4], c: usize| if c == 3 { f64::from(px[3]) } else { f64::from(px[c]) * f64::from(px[3]) / 255.0 };
    let apart = |i: usize| (0..4).map(|c| (part(a[i], c) - part(b[i], c)).abs()).fold(0.0, f64::max);
    assert_eq!(a.len(), b.len(), "{what}");
    let worst = (0..a.len()).max_by(|i, j| apart(*i).total_cmp(&apart(*j))).unwrap();
    assert!(apart(worst) <= most, "{what}: pixel {} was {:?} and is {:?}", worst, a[worst], b[worst]);
}

fn ints(id: &str, args: &[(&str, i64)]) -> Invocation {
    args.iter().fold(Invocation::new(id), |i, (k, v)| i.arg(k, Value::Int(*v)))
}

fn these(id: &str, layers: &str) -> Invocation {
    cmd(id, &[("layers", text(layers))])
}

fn blend(layer: i64, mode: &str) -> Invocation {
    on_layer("tyrian.set_layer_blend", layer, &[("mode", text(mode))])
}

fn opacity(layer: i64, v: f64) -> Invocation {
    on_layer("tyrian.set_layer_opacity", layer, &[("opacity", Value::Float(v))])
}

fn flag(id: &str, layer: i64, name: &str, v: bool) -> Invocation {
    on_layer(id, layer, &[(name, Value::Bool(v))])
}

const SOFT_BLUE: &str = "size=120 hardness=0.2 color=0,0.2,1 opacity=0.7";

/// Top to bottom: 5 (soft), group 4 with 3 (a masked, turned layer) in it, 2 (red), 1 (the picture).
fn stacked(s: &mut Suite) {
    for inv in [
        cmd("tyrian.add_layer", &[]),
        stroke(2, RED, &points(9, 100.0)),
        cmd("tyrian.add_layer", &[]),
        stroke(3, SOFT_BLUE, &points(9, 130.0)),
        ints("tyrian.add_mask", &[("layer", 3)]),
        on_mask(3, "size=50 hardness=0.5 color=0,0,0", &points(9, 160.0)),
        around("tyrian.rotate_layer", 3, &[("degrees", Value::Float(20.0))]),
        these("tyrian.group_layers", "3"),
        opacity(4, 0.8),
        cmd("tyrian.add_layer", &[]),
        stroke(5, SOFT_BLUE, &points(9, 90.0)),
        opacity(5, 0.6),
    ] {
        s.run(&inv).unwrap_or_else(|e| panic!("{inv:?}: {e}"));
    }
    assert_eq!(rows(s), [(5, 0), (4, 0), (3, 1), (2, 0), (1, 0)]);
}

#[test]
fn a_copy_looks_like_its_layer() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, watch) = shell();
    open(&mut s, &picture(d.path()));
    stacked(&mut s);
    let before = shown(&s);
    watch.take();
    // A copy alone shows what the original did: the group, a layer, and the picture itself.
    for (id, copy) in [(4, 6), (2, 6), (1, 6)] {
        run(&mut s, "tyrian.duplicate_layer", &[("layer", Value::Int(id))]);
        let l = layers(&s);
        assert_eq!((l.selected().unwrap().layer.id.0, l.entry(copy).unwrap().name.ends_with(" copy")), (copy, true));
        assert_eq!(watch.count("begin"), 0, "the copy shares the tiles");
        run(&mut s, "tyrian.remove_layer", &[("layer", Value::Int(id))]);
        assert!(shown(&s) == before, "the copy of {id}");
        run(&mut s, "history.undo", &[]);
        run(&mut s, "history.undo", &[]);
        assert!(shown(&s) == before && rows(&s).len() == 5);
    }
    // The group brings a layer of its own along, and each can be painted on without the other.
    run(&mut s, "tyrian.duplicate_layer", &[("layer", Value::Int(4)), ("name", text("Twin"))]);
    assert_eq!(rows(&s), [(5, 0), (6, 0), (7, 1), (4, 0), (3, 1), (2, 0), (1, 0)]);
    run(&mut s, "tyrian.duplicate_layer", &[("layer", Value::Int(2))]);
    s.run(&stroke(8, SOFT_BLUE, &points(9, 200.0))).unwrap();
    let l = layers(&s);
    assert_eq!((l.entry(6).unwrap().name.as_str(), l.entry(2).unwrap().strokes.len(), l.entry(8).unwrap().strokes.len()), ("Twin", 1, 2));
}

#[test]
fn a_copy_leaves_clipped_layers_where_they_are() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    for _ in 0..3 {
        run(&mut s, "tyrian.add_layer", &[]);
    }
    s.run(&flag("tyrian.set_layer_clip", 3, "clip", true)).unwrap();
    run(&mut s, "tyrian.duplicate_layer", &[("layer", Value::Int(2))]);
    assert_eq!(rows(&s), [(4, 0), (5, 0), (3, 0), (2, 0), (1, 0)], "above what is clipped to it");
    run(&mut s, "tyrian.duplicate_layer", &[("layer", Value::Int(3))]);
    assert_eq!(rows(&s), [(4, 0), (5, 0), (6, 0), (3, 0), (2, 0), (1, 0)]);
    assert!(layers(&s).entry(6).unwrap().layer.clip);
}

/// Merges in `s`, and checks that the picture stays, also when it is undone and done again.
fn merges(s: &mut Suite, what: &str, merge: &Invocation, left: &[(u64, usize)]) {
    let before = (layers(s), shown(s));
    s.run(merge).unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(rows(s), left, "{what}");
    let after = (layers(s), shown(s));
    alike(what, &before.1, &after.1, 1.0);
    run(s, "history.undo", &[]);
    assert!((layers(s), shown(s)) == before, "{what} undone");
    run(s, "history.redo", &[]);
    assert!((layers(s), shown(s)) == after, "{what} done again");
}

#[test]
fn a_merged_picture_looks_the_same() {
    let d = tempfile::tempdir().unwrap();
    let file = picture(d.path());
    let down = |id| ints("tyrian.merge_down", &[("layer", id)]);
    let group = ints("tyrian.merge_group", &[("group", 4)]);
    let clip = |id| flag("tyrian.set_layer_clip", id, "clip", true);
    let hide = |id| flag("tyrian.set_layer_visible", id, "visible", false);
    let red_fill = cmd("tyrian.add_fill_layer", &[("color", text("#FF000080"))]);
    let all = [(5, 0), (4, 0), (3, 1), (2, 0), (1, 0)];
    let without = |ids: &[u64]| all.into_iter().filter(|(id, _)| !ids.contains(id)).collect::<Vec<_>>();
    let cases = [
        ("onto the picture", vec![], down(2), without(&[2])),
        ("a mode with nothing below", vec![blend(2, "multiply"), blend(1, "screen")], down(2), without(&[2])),
        ("over a group", vec![], down(5), vec![(4, 0), (2, 0), (1, 0)]),
        (
            "dissolve",
            vec![blend(5, "dissolve"), blend(2, "dissolve"), opacity(2, 0.5)],
            these("tyrian.merge_layers", "2,4,5"),
            without(&[3, 4, 5]),
        ),
        ("a group that is passed through", vec![], group.clone(), without(&[3])),
        ("a group that is not", vec![blend(4, "multiply"), blend(3, "difference")], group.clone(), without(&[3])),
        (
            "a masked group",
            vec![ints("tyrian.add_mask", &[("layer", 4)]), on_mask(4, SOFT_BLUE, &points(9, 100.0)), move_by(4, 9, 4)],
            group.clone(),
            without(&[3]),
        ),
        ("a hidden group", vec![hide(4)], group, without(&[3])),
        (
            "clipped to a layer that mixes",
            vec![clip(5), blend(5, "color-dodge"), blend(4, "luminosity")],
            down(5),
            vec![(4, 0), (2, 0), (1, 0)],
        ),
        ("two that are clipped", vec![red_fill, clip(5), clip(6)], down(6), vec![(5, 0), (4, 0), (3, 1), (2, 0), (1, 0)]),
        ("all", vec![], cmd("tyrian.flatten", &[]), vec![(1, 0)]),
        ("all that shows", vec![hide(1), hide(3), blend(2, "multiply"), blend(5, "overlay")], cmd("tyrian.flatten", &[]), vec![(2, 0)]),
        ("on a smaller canvas", vec![crop(40, 50, 180, 90)], cmd("tyrian.flatten", &[]), vec![(1, 0)]),
        ("with a hidden one between", vec![hide(4)], these("tyrian.merge_layers", "5, 2"), vec![(4, 0), (3, 1), (2, 0), (1, 0)]),
    ];
    for (what, edits, merge, left) in cases {
        let (mut s, _) = shell();
        open(&mut s, &file);
        stacked(&mut s);
        for inv in edits {
            // "Clipped to" needs a base with pixels of its own.
            if inv.id == "tyrian.set_layer_clip" && layers(&s).entry(4).unwrap().blend_name() == "pass-through" {
                s.run(&blend(4, "normal")).unwrap();
            }
            s.run(&inv).unwrap_or_else(|e| panic!("{what}: {inv:?}: {e}"));
        }
        merges(&mut s, what, &merge, &left);
    }
}

#[test]
fn merged_layers_take_paint_and_every_other_edit() {
    let d = tempfile::tempdir().unwrap();
    let file = picture(d.path());
    let recipe = d.path().join("merged.recipe.hcl");
    let (mut s, _) = shell();
    open(&mut s, &file);
    stacked(&mut s);
    merges(&mut s, "first", &these("tyrian.merge_layers", "2,4"), &[(5, 0), (2, 0), (1, 0)]);
    for inv in [
        stroke(2, RED, &points(9, 200.0)),
        ints("tyrian.duplicate_layer", &[("layer", 2)]),
        move_by(6, 20, -10),
        stroke(6, SOFT_BLUE, &points(9, 40.0)),
    ] {
        let before = shown(&s);
        s.run(&inv).unwrap();
        assert!(shown(&s) != before, "{inv:?}");
    }
    merges(&mut s, "second", &these("tyrian.merge_layers", "2,6,5"), &[(2, 0), (1, 0)]);
    run(&mut s, "history.export_recipe", &[("path", text(recipe.to_str().unwrap()))]);
    let (mut again, _) = shell();
    open(&mut again, &file);
    run(&mut again, "recipe.apply", &[("path", text(recipe.to_str().unwrap()))]);
    assert_eq!(layers(&again), layers(&s));
    assert!(shown(&again) == shown(&s), "the same edits from the start");
}

#[test]
fn a_merge_that_would_change_the_picture_says_why() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let these = |ids| these("tyrian.merge_layers", ids);
    let down = |id| ints("tyrian.merge_down", &[("layer", id)]);
    refused(&mut s, &down(1), "layer 1 (`Background`) has nothing below it");
    refused(&mut s, &cmd("tyrian.flatten", &[]), "only one layer");
    stacked(&mut s);
    refused(&mut s, &these("2"), "at least two");
    refused(&mut s, &these("4,3"), "at least two");
    refused(&mut s, &these("2,x"), "`x` is not a layer's id");
    refused(&mut s, &these("2,9"), "no layer 9");
    refused(&mut s, &these("3,2"), "not in the same group");
    refused(&mut s, &these("2,5"), "group 4 (`Group 4`) is between them");
    refused(&mut s, &ints("tyrian.merge_group", &[("group", 2)]), "layer 2 (`Layer 2`) is not a group");
    s.run(&blend(5, "multiply")).unwrap();
    refused(&mut s, &down(5), "layer 5 (`Layer 5`) is set to multiply and mixes with what is below");
    s.run(&blend(3, "screen")).unwrap();
    refused(&mut s, &ints("tyrian.merge_group", &[("group", 4)]), "layer 3 (`Layer 3`) is set to screen");
}

/// Runs what is refused, and checks that it says why and changes nothing.
fn refused(s: &mut Suite, inv: &Invocation, why: &str) {
    let (before, edits) = (layers(s), s.history().0.len());
    let said = s.run(inv).unwrap_err().to_string();
    assert!(said.contains(why), "{inv:?}: {said}");
    assert!(layers(s) == before && s.history().0.len() == edits, "{inv:?}");
}

#[test]
fn a_locked_layer_does_not_change() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    stacked(&mut s);
    let lock = |id, on| flag("tyrian.set_layer_locked", id, "locked", on);
    let before = shown(&s);
    s.run(&lock(3, true)).unwrap();
    let why = "layer 3 (`Layer 3`) is locked";
    let at_three = [
        stroke(3, RED, &points(4, 100.0)),
        on_mask(3, RED, &points(4, 100.0)),
        opacity(3, 0.5),
        blend(3, "multiply"),
        ints("tyrian.invert_mask", &[("layer", 3)]),
        ints("tyrian.remove_mask", &[("layer", 3)]),
        move_by(3, 1, 1),
        ints("tyrian.remove_layer", &[("layer", 3)]),
        flag("tyrian.set_transparency_locked", 3, "locked", true),
    ];
    for inv in &at_three {
        refused(&mut s, inv, why);
    }
    // Nor with the group it is in, or along with others.
    for inv in [
        ints("tyrian.remove_layer", &[("layer", 4)]),
        move_by(4, 1, 1),
        ints("tyrian.merge_group", &[("group", 4)]),
        these("tyrian.remove_layers", "2,4"),
        these("tyrian.merge_layers", "2,4"),
        cmd("tyrian.flatten", &[]),
    ] {
        refused(&mut s, &inv, why);
    }
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(3))]);
    let live = s.begin_stroke(points(1, 100.0)[0], 1).err().unwrap().to_string();
    assert!(live.contains(why), "{live}");
    // A copy is not locked. Hiding still works, and unlocking.
    run(&mut s, "tyrian.duplicate_layer", &[("layer", Value::Int(3))]);
    assert!(!layers(&s).entry(6).unwrap().locked);
    run(&mut s, "history.undo", &[]);
    s.run(&flag("tyrian.set_layer_visible", 3, "visible", false)).unwrap();
    run(&mut s, "history.undo", &[]);
    assert!(shown(&s) == before);
    s.run(&lock(3, false)).unwrap();
    // A locked group protects what is in it.
    s.run(&lock(4, true)).unwrap();
    for inv in at_three.iter().chain([
        &on_layer("tyrian.move_layer", 3, &[("group", Value::Int(0))]),
        &on_layer("tyrian.move_layer", 2, &[("group", Value::Int(4))]),
    ]) {
        refused(&mut s, inv, "group 4 (`Group 4`) is locked");
    }
    s.run(&lock(4, false)).unwrap();
    s.run(&at_three[2]).unwrap();
}

#[test]
fn paint_stays_on_what_is_there_when_transparency_is_locked() {
    let d = tempfile::tempdir().unwrap();
    let file = picture(d.path());
    let green = "size=80 hardness=0.5 color=0,1,0";
    let paint = |s: &mut Suite| {
        open(s, &file);
        run(s, "tyrian.add_layer", &[]);
        s.run(&stroke(2, SOFT_BLUE, &points(9, 100.0))).unwrap();
        // Only the layer shows, so its transparency can be read.
        s.run(&flag("tyrian.set_layer_visible", 1, "visible", false)).unwrap();
        s.run(&flag("tyrian.set_transparency_locked", 2, "locked", true)).unwrap();
    };
    let (mut s, _) = shell();
    paint(&mut s);
    let before = shown(&s);
    s.run(&stroke(2, green, &points(9, 130.0))).unwrap();
    let after = shown(&s);
    let alphas = |p: &[[u8; 4]]| p.iter().map(|p| p[3]).collect::<Vec<_>>();
    assert_eq!(alphas(&before), alphas(&after));
    assert!(before.iter().zip(&after).filter(|(a, b)| b[1] > a[1].saturating_add(100)).count() > 1000, "it is painted on");
    for (mode, name) in [("erase", "erase"), ("behind", "behind")] {
        let inv = stroke(2, &format!("size=20 mode={mode}"), &points(4, 100.0));
        refused(&mut s, &inv, "the transparency of layer 2 (`Layer 2`) is locked: unlock it to erase or to paint behind");
        run(&mut s, "brush.use", &[("brush", text(format!("size=20 mode={name}")))]);
        let jobs = s.begin_stroke(points(1, 100.0)[0], 1).unwrap();
        let e = finish(&mut s, jobs).unwrap_err();
        assert!(e.contains("the transparency of layer 2 (`Layer 2`) is locked"), "{e}");
    }

    // The same with the pen, and it stays the same when it is unlocked, as well as from a recipe.
    let (mut live, _) = shell();
    paint(&mut live);
    run(&mut live, "brush.use", &[("brush", text(green))]);
    let at = points(9, 130.0);
    let seed = match s.history().0.last().unwrap().invocation.args.get("seed") {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    let jobs = live.begin_stroke(at[0], seed as u64).unwrap();
    finish(&mut live, jobs).unwrap();
    let jobs = live.add_to_stroke(&at[1..]);
    finish(&mut live, jobs).unwrap();
    assert_eq!(alphas(&shown(&live)), alphas(&before), "while it is drawn");
    let (r, jobs) = live.end_stroke().unwrap();
    r.unwrap();
    finish(&mut live, jobs).unwrap();
    assert!(shown(&live) == after);
    for s in [&mut s, &mut live] {
        s.run(&flag("tyrian.set_transparency_locked", 2, "locked", false)).unwrap();
        assert!(shown(s) == after);
    }
    let recipe = d.path().join("locked.recipe.hcl");
    run(&mut live, "history.export_recipe", &[("path", text(recipe.to_str().unwrap()))]);
    let (mut again, _) = shell();
    open(&mut again, &file);
    run(&mut again, "recipe.apply", &[("path", text(recipe.to_str().unwrap()))]);
    assert!(shown(&again) == after);
    // The mask is not the layer's transparency, and what has no pixels has none.
    s.run(&flag("tyrian.set_transparency_locked", 2, "locked", true)).unwrap();
    s.run(&ints("tyrian.add_mask", &[("layer", 2)])).unwrap();
    s.run(&on_mask(2, "size=60 mode=erase", &points(9, 100.0))).unwrap();
    assert!(shown(&s) != after);
    run(&mut s, "tyrian.add_group", &[]);
    refused(&mut s, &flag("tyrian.set_transparency_locked", 3, "locked", true), "group 3 (`Group 3`) has no pixels of its own");
}

fn selected(s: &Suite) -> Vec<u64> {
    layers(s).selection().iter().map(|e| e.layer.id.0).collect()
}

#[test]
fn several_layers_are_selected_and_changed_in_one_step() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    stacked(&mut s);
    let pick = |s: &mut Suite, id: i64, how: &str| drop(s.run(&on_layer("tyrian.select_layer", id, &[("how", text(how))])).unwrap());
    pick(&mut s, 2, "only");
    pick(&mut s, 5, "through");
    assert_eq!(selected(&s), [5, 4, 3, 2]);
    pick(&mut s, 3, "also");
    assert_eq!(selected(&s), [5, 4, 2]);
    assert_eq!(panel(&s, false).0.iter().filter(|r| r.selected).map(|r| r.id).collect::<Vec<_>>(), [5, 4, 2]);
    assert_eq!(offered(&s, "tyrian.remove_layers", "layers").1, Some(text("5,4,2")));
    assert!(s.begin_stroke(points(1, 100.0)[0], 1).is_err(), "which one it would go on is not clear");

    // Each is one step, shows what the same shows when it is done to one after the other, and undoes.
    let before = (rows(&s), shown(&s));
    let place = |id, above: i64, group: i64| these(id, "2,5").arg("above", Value::Int(above)).arg("group", Value::Int(group));
    let to = |layer, above: i64, group: i64| ints("tyrian.move_layer", &[("layer", layer), ("above", above), ("group", group)]);
    let hide = |layer| flag("tyrian.set_layer_visible", layer, "visible", false);
    let remove = |layer| ints("tyrian.remove_layer", &[("layer", layer)]);
    for (inv, want, singles) in [
        (these("tyrian.remove_layers", "2,4,5"), vec![(1, 0)], vec![remove(2), remove(4), remove(5)]),
        (
            these("tyrian.group_layers", "2,5").arg("name", text("Both")),
            vec![(6, 0), (5, 1), (2, 1), (4, 0), (3, 1), (1, 0)],
            vec![to(2, 4, 0)],
        ),
        (place("tyrian.move_layers", 0, 0), vec![(4, 0), (3, 1), (1, 0), (5, 0), (2, 0)], vec![to(5, 0, 0), to(2, 0, 0)]),
        (place("tyrian.move_layers", 3, 4), vec![(4, 0), (5, 1), (2, 1), (3, 1), (1, 0)], vec![to(2, 3, 4), to(5, 2, 4)]),
        (these("tyrian.set_layers_visible", "2,3,5").arg("visible", Value::Bool(false)), before.0.clone(), vec![hide(2), hide(3), hide(5)]),
        (
            these("tyrian.move_layers_by", "2,4").arg("x", Value::Int(30)).arg("y", Value::Int(-12)),
            before.0.clone(),
            vec![move_by(2, 30, -12), move_by(4, 30, -12)],
        ),
    ] {
        let edits = s.history().0.len();
        s.run(&inv).unwrap_or_else(|e| panic!("{inv:?}: {e}"));
        assert_eq!((rows(&s), s.history().0.len()), (want, edits + 1), "{inv:?}");
        let after = shown(&s);
        assert!(after != before.1, "{inv:?}");
        run(&mut s, "history.undo", &[]);
        assert!((rows(&s), shown(&s)) == before, "{inv:?} undone");
        run(&mut s, "history.redo", &[]);
        assert!(shown(&s) == after);
        run(&mut s, "history.undo", &[]);
        singles.iter().for_each(|one| drop(s.run(one).unwrap()));
        alike(&format!("{inv:?}"), &shown(&s), &after, 1.0);
        singles.iter().for_each(|_| drop(run(&mut s, "history.undo", &[])));
    }
    refused(&mut s, &these("tyrian.remove_layers", "2,8"), "no layer 8");
    refused(&mut s, &place("tyrian.move_layers", 0, 2), "layer 2 (`Layer 2`) is not a group");
    refused(&mut s, &these("tyrian.move_layers", "3,4").arg("group", Value::Int(4)), "group 4 cannot go inside itself");
    let e = s.run(&on_layer("tyrian.select_layer", 1, &[("how", text("all"))])).unwrap_err().to_string();
    assert!(e.contains("there are only, also and through"), "{e}");
}

#[test]
fn the_panel_works_on_all_that_is_selected() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    stacked(&mut s);
    run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(2))]);
    for id in [4, 5] {
        run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(id)), ("how", text("also"))]);
    }
    let (rows, all) = panel(&s, false);
    let on_all = |id: &str| these(id, "5,4,2");
    for want in [on_all("tyrian.remove_layers"), on_all("tyrian.group_layers"), on_all("tyrian.merge_layers")] {
        assert!(all.contains(&want), "{want:?} in {all:?}");
    }
    for r in &rows {
        let together = [2, 4, 5].contains(&r.id);
        assert_eq!(r.moves.as_ref().unwrap().id == "tyrian.move_layers", together);
        assert_eq!(r.visible.as_ref().unwrap().run.id == "tyrian.set_layers_visible", together);
    }
    for inv in all {
        let (edits, before) = (s.history().0.len(), shown(&s));
        s.run(&inv).unwrap_or_else(|e| panic!("{inv:?}: {e}"));
        if s.history().0.len() > edits {
            run(&mut s, "history.undo", &[]);
        }
        assert!(shown(&s) == before);
        for (id, how) in [(2, "only"), (4, "also"), (5, "also")] {
            run(&mut s, "tyrian.select_layer", &[("layer", Value::Int(id)), ("how", text(how))]);
        }
    }
}

/// An opaque picture of 40 x 30 pixels, with no two alike.
fn small(x: u32, y: u32) -> [u8; 4] {
    [(x * 6) as u8, (y * 8) as u8, ((x * 5) ^ (y * 7)) as u8, 255]
}

/// Writes a picture as `spec` says, from 8-bit pixels.
fn write(path: &Path, spec: EncodeSpec, pixel: fn(u32, u32) -> [u8; 4]) {
    let (width, height, depth) = (spec.width, spec.height, spec.depth);
    let fill = |tx: u32, ty: u32, out: &mut [u8]| {
        for (i, px) in out.chunks_exact_mut(4 * depth.tile_bytes() / (TILE * TILE * 4) as usize).enumerate() {
            let (x, y) = (tx * TILE + i as u32 % TILE, ty * TILE + i as u32 / TILE);
            if x < width && y < height {
                let bytes = pixel(x, y).into_iter().flat_map(|v| match depth {
                    FileDepth::U8 => vec![v],
                    FileDepth::U16 => (u16::from(v) * 257).to_ne_bytes().to_vec(),
                    FileDepth::F32 => (f32::from(v) / 255.0).to_ne_bytes().to_vec(),
                });
                px.copy_from_slice(&bytes.collect::<Vec<_>>());
            }
        }
        Ok(())
    };
    images().write(path, spec, fill).unwrap();
}

fn small_spec(format: EncodeFormat, depth: FileDepth, colour: Colour) -> EncodeSpec {
    let channels = if matches!(format, EncodeFormat::Jpeg { .. }) { Channels::Rgb } else { Channels::Rgba };
    EncodeSpec { format, width: 40, height: 30, depth, channels, colour }
}

fn srgb() -> Colour {
    Colour { srgb_intent: Some(0), ..Colour::default() }
}

fn display_p3() -> Colour {
    Colour { cicp: Some([12, 13, 0, 1]), ..Colour::default() }
}

fn place(path: &Path, args: &[(&str, Value)]) -> Invocation {
    cmd("tyrian.place_image", &[&[("path", text(path.to_str().unwrap()))], args].concat())
}

/// What the canvas shows from `at` on, as large as a [`small`] picture.
fn window(s: &Suite, [left, top]: [u32; 2]) -> Vec<[u8; 4]> {
    let (all, [w, _]) = (shown(s), canvas(s));
    (0..30).flat_map(|y| (0..40).map(move |x| (x, y))).map(|(x, y)| all[((y + top) * w + x + left) as usize]).collect()
}

/// In the middle of the canvas of [`picture`].
const MIDDLE: [u32; 2] = [130, 120];

#[test]
fn a_placed_picture_shows_in_the_middle_whatever_its_format() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let before = shown(&s);
    let formats = [
        ("a.png", EncodeFormat::Png),
        ("b.jpg", EncodeFormat::Jpeg { quality: 90 }),
        ("c.tif", EncodeFormat::Tiff),
        ("d.webp", EncodeFormat::WebpLossless),
    ];
    for (i, (file, format)) in formats.into_iter().enumerate() {
        let path = d.path().join(file);
        write(&path, small_spec(format, FileDepth::U8, srgb()), small);
        // What the file itself shows.
        let want = in_srgb(&images().read(&path).unwrap());
        let said = s.run(&place(&path, &[])).unwrap();
        assert_eq!(said, format!("Placed {}: 8 bits per channel became 16 bits per channel.", &file[..1]));
        let layers = layers(&s);
        let new = layers.selected().unwrap();
        assert_eq!((new.name.as_str(), new.layer.id.0), (&file[..1], i as u64 + 2));
        assert_eq!(window(&s, MIDDLE), want, "{file}");
        // Around it, nothing changed.
        let around = |i: &usize| !(130..170).contains(&(i % W as usize)) || !(120..150).contains(&(i / W as usize));
        let now = shown(&s);
        assert!((0..now.len()).filter(around).all(|i| now[i] == before[i]), "{file}");
        if i == 0 {
            // Exactly the pixels that were written.
            assert_eq!(want, (0..30).flat_map(|y| (0..40).map(move |x| small(x, y))).collect::<Vec<_>>());
        }
    }
    for _ in 0..4 {
        run(&mut s, "history.undo", &[]);
    }
    assert!(shown(&s) == before);
    run(&mut s, "history.redo", &[]);
    assert_eq!(window(&s, MIDDLE)[41], small(1, 1));
}

#[test]
fn a_placed_picture_gets_the_documents_colours_and_depth() {
    let d = tempfile::tempdir().unwrap();
    let file = |name: &str, format, depth, colour| {
        let path = d.path().join(name);
        write(&path, small_spec(format, depth, colour), small);
        path
    };
    let icc = colour_convert::profile_of(colour_convert::Space::Cicp([12, 13, 0, 1])).unwrap();
    let icc = || Colour { icc: Some(icc.clone()), ..Colour::default() };
    let linear = |depth| Colour { gama: (depth != FileDepth::F32).then_some(100_000), ..Colour::default() };
    let (png, tiff) = (EncodeFormat::Png, EncodeFormat::Tiff);
    let (u8, u16, f32) = (FileDepth::U8, FileDepth::U16, FileDepth::F32);
    let pictures = [
        ("srgb8", file("srgb8.png", png, u8, srgb()), u8, "s"),
        ("p3", file("p3.png", png, u8, display_p3()), u8, "p"),
        ("p3icc", file("p3icc.tif", tiff, u16, icc()), u16, "p"),
        ("linear", file("linear.png", png, u16, linear(u16)), u16, "l"),
        ("float", file("float.tif", tiff, f32, linear(f32)), f32, "l"),
    ];
    let bits = |depth| match depth {
        FileDepth::U8 => "8 bits per channel",
        FileDepth::U16 => "16 bits per channel",
        FileDepth::F32 => "32-bit float",
    };
    for (into, source, depth, colours) in &pictures {
        for (from, path, had, own) in &pictures {
            let (mut s, _) = shell();
            open(&mut s, source);
            let small_image = |s: &Suite| {
                let p = &s.active_doc().unwrap().image().expect("pixels").pyramid;
                (0..30u32).flat_map(|y| (0..40u32).map(move |x| p.pixel(0, x.into(), y.into()))).collect::<Vec<_>>()
            };
            run(&mut s, "tyrian.set_layer_visible", &[("layer", Value::Int(1)), ("visible", Value::Bool(false))]);
            let said = s.run(&place(path, &[])).unwrap();
            let changes = [
                (own != colours).then(|| "its colours were converted to the document's".to_string()),
                (had != depth).then(|| format!("{} became {}", bits(*had), bits(*depth))),
            ];
            let changes: Vec<_> = changes.into_iter().flatten().collect();
            let want = if changes.is_empty() { "Place image".into() } else { format!("Placed {from}: {}.", changes.join(", and ")) };
            assert_eq!(said, want, "{from} into {into}");
            // The window shows the picture as if it were opened by itself.
            let alone = in_srgb(&images().read(path).unwrap());
            let (most, mean) = apart(&small_image(&s), &alone);
            // Next to a bright channel, one step of an 8-bit document is several in a channel near black.
            let limit = if *depth == u8 && own != colours { 8 } else { 1 };
            assert!(most <= limit && mean < 0.6, "{from} into {into}: {most} apart at most, {mean} on average");
        }
    }
}

#[test]
fn a_placed_picture_is_a_layer_like_any_other() {
    let d = tempfile::tempdir().unwrap();
    let (file, small_file, large) = (picture(d.path()), d.path().join("small.png"), d.path().join("large.png"));
    write(&small_file, small_spec(EncodeFormat::Png, FileDepth::U8, srgb()), small);
    let spec = EncodeSpec { width: 620, height: 530, ..small_spec(EncodeFormat::Png, FileDepth::U16, srgb()) };
    write(&large, spec, |x, y| [(x / 3) as u8, (y / 3) as u8, (x ^ y) as u8, 255]);
    let (mut s, _) = shell();
    open(&mut s, &file);
    let (above, group, name) = ("above", "group", "name");
    // Larger than the canvas: cut off on all sides, and still there when it is moved.
    assert_eq!(s.run(&place(&large, &[(above, Value::Int(0))])).unwrap(), "Place image", "there is nothing to convert");
    run(&mut s, "tyrian.set_layer_visible", &[("layer", Value::Int(1)), ("visible", Value::Bool(false))]);
    let at = |x: u32, y: u32| [(x / 3) as u8, (y / 3) as u8, (x ^ y) as u8, 255];
    assert_eq!((pixel(&s, 0, 0), pixel(&s, W - 1, H - 1)), (at(160, 130), at(459, 399)));
    s.run(&move_by(2, 160, 130)).unwrap();
    assert_eq!(pixel(&s, 0, 0), at(0, 0));
    run(&mut s, "tyrian.add_group", &[]);
    s.run(&place(&small_file, &[(group, Value::Int(3)), (name, text("Logo"))])).unwrap();
    assert_eq!(rows(&s), [(3, 0), (4, 1), (1, 0), (2, 0)]);
    assert_eq!(layers(&s).entry(4).unwrap().name, "Logo");
    // A copy, paint on it, and both merged.
    let mut states = vec![shown(&s)];
    for inv in [
        ints("tyrian.duplicate_layer", &[("layer", 4)]),
        move_by(5, 30, 20),
        stroke(5, RED, &points(9, 150.0)),
        around("tyrian.rotate_layer", 4, &[("degrees", Value::Float(20.0))]),
        these("tyrian.merge_layers", "4,5"),
        stroke(4, SOFT_BLUE, &points(9, 130.0)),
    ] {
        let had = shown(&s);
        s.run(&inv).unwrap_or_else(|e| panic!("{inv:?}: {e}"));
        match inv.id.as_str() {
            "tyrian.duplicate_layer" => assert!(shown(&s) == had, "it lies on the first one"),
            "tyrian.merge_layers" => alike("merged", &had, &shown(&s), 1.0),
            _ => assert!(shown(&s) != had, "{inv:?}"),
        }
        states.push(shown(&s));
    }
    for state in states.iter().rev().skip(1) {
        run(&mut s, "history.undo", &[]);
        assert!(shown(&s) == *state);
    }
}

#[test]
fn a_file_that_cannot_be_placed_says_why() {
    let d = tempfile::tempdir().unwrap();
    let (text_file, cut) = (d.path().join("notes.png"), d.path().join("cut.png"));
    std::fs::write(&text_file, "not a picture").unwrap();
    write(&cut, small_spec(EncodeFormat::Png, FileDepth::U8, srgb()), small);
    let bytes = std::fs::read(&cut).unwrap();
    let (mut s, _) = shell();
    open(&mut s, &picture(d.path()));
    let before = shown(&s);
    refused(&mut s, &place(&text_file, &[]), "cannot place `notes`");
    refused(&mut s, &place(&d.path().join("gone.png"), &[]), "gone");
    refused(&mut s, &place(&cut, &[("group", Value::Int(1))]), "is not a group");
    // Its header is fine, and its pixels are not.
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    refused(&mut s, &place(&cut, &[]), "the picture `cut`");
    assert!(shown(&s) == before);
    std::fs::write(&cut, &bytes).unwrap();
    s.run(&place(&cut, &[])).unwrap();
    assert_eq!(window(&s, MIDDLE)[0], small(0, 0));
}

#[test]
fn a_picture_that_is_dropped_is_placed() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("Dropped.PNG");
    write(&d.path().join("small.png"), small_spec(EncodeFormat::Png, FileDepth::U8, srgb()), small);
    std::fs::rename(d.path().join("small.png"), &file).unwrap();
    let (mut s, _) = shell();
    assert_eq!(s.drop_file(&file).id, "file.open");
    open(&mut s, &picture(d.path()));
    let dropped = s.drop_file(&file);
    s.run(&dropped).unwrap();
    assert_eq!((dropped.id.as_str(), window(&s, MIDDLE)[0]), ("tyrian.place_image", small(0, 0)));
    assert_eq!(layers(&s).selected().unwrap().name, "Dropped");
}

// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! The engine behind the raster port: keeps it in step with the documents' layers.
//!
//! The documents own the truth. After every command the shell calls [`RasterEngine::sync`], which
//! sends the difference between the layers a document has and those the engine was last given, and
//! renders the tiles the engine says can have changed. So undo, redo and recipes need no engine code
//! of their own. [`RasterClient`] repairs what a restart of the adapter loses.
//!
//! Calls block, but the shell runs this on its own worker thread (hadal ADR-012).

use crate::export::{Plan, Source};
use crate::kept;
use crate::layers::{Layers, is_mask_inverted};
use crate::merging::Merged;
use crate::moving::transform_of;
use crate::painting::{Mark, Moments, Origin, Painted, Pictures, Place, Strokes, changes, for_mask, keeping_alpha};
use crate::placing::Ready;
use crate::selecting::{Region, Regions, Shown, Step};
use crate::thumbnails::{Subject, picture};
use abyss_hadal_app::{
    Device, DeviceChoice, DocId, EngineDocs, EngineHealth, EngineState, ExportTo, ImageData, Images, Kept, LiveStroke, Outline, PortEngine,
    Pyramid, Thumbnail, Thumbnails,
};
use abyss_hadal_port_image::{Colour, Depth as FileDepth};
use abyss_hadal_port_raster::{
    ColorSpace, Content, Depth, DocSpec, Graph, GraphDelta, Layer, LayerId, LayerTiles, MaskSource, MaskStep, Plane, RasterClient,
    RasterDoc, RasterPort, Rect, SelectionTiles, TILE, outline, tile_grid, tiles_under,
};
use brush_model::commands::Target;
use brush_model::{Setup, Stroke};
use colour_convert::ToSrgb;
use cpu_pool::{Pool, Priority};
use gpu_canvas::TILE_BYTES;
use port_harness::manifest::LoadedManifest;
use port_harness::runtime::SharedRuntime;
use port_harness::supervisor::{AdapterState, Launch};
use port_harness::{PortDescriptor, PortError};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

// Tiles pass from the file to the engine to the canvas whole.
const _: () = assert!(TILE == gpu_canvas::TILE && TILE == abyss_hadal_port_image::TILE);

/// Tiles rendered before they are converted for the canvas, so that a large document is not held
/// twice at its full depth.
const WAVE: usize = 64;

/// How to start the raster adapter.
#[derive(Clone)]
pub enum EngineLaunch {
    /// No engine, and why: opening a file fails with that reason.
    Off(String),
    /// Out of process, from this manifest (the binary sits next to it).
    Manifest(PathBuf),
    /// Any launch, built fresh on each start. Tests use the in-process adapter here.
    Custom(Arc<dyn Fn() -> Launch<RasterPort> + Send + Sync>),
}

impl std::fmt::Debug for EngineLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineLaunch::Off(why) => write!(f, "Off({why})"),
            EngineLaunch::Manifest(p) => write!(f, "Manifest({})", p.display()),
            EngineLaunch::Custom(_) => write!(f, "Custom"),
        }
    }
}

struct Running {
    rt: SharedRuntime,
    client: RasterClient,
}

struct Held {
    /// The file's pixels, shared with the engine's copy. Kept for when the background comes back
    /// after it was deleted, and for a new adapter.
    background: LayerTiles,
    /// The document as the engine has it, which is as large as the canvas is.
    spec: DocSpec,
    /// How large the file's image is.
    file: [u32; 2],
    /// The file's colour data behind `spec`, for exports.
    colour: Colour,
    to_srgb: ToSrgb,
    /// What the user should know about the file's colours, until they have been told.
    notice: Option<String>,
    /// `None` until the running adapter has the document.
    doc: Option<RasterDoc>,
    /// The strokes in the tiles that `doc` has of each layer and mask. One that is not in here has to
    /// be looked at.
    painted: BTreeMap<Place, Strokes>,
    /// The stroke that is open in `doc`.
    open: Option<Open>,
    /// What is selected in `doc`. `None` if that is not known.
    region: Option<Option<Region>>,
    /// What selections that were made before look like.
    regions: Regions,
    /// The selection whose outline the canvas has.
    outlined: Option<(Option<Region>, Outline)>,
    moments: Moments,
    /// The pictures placed in it.
    placed: Ready,
    /// Canvas tiles to render again.
    stale: BTreeSet<(u32, u32)>,
    /// What the canvas shows. The shell gets snapshots, which share the tiles.
    pixels: Option<Pyramid>,
    /// The picture of each layer and mask, with what it was made from.
    thumbnails: BTreeMap<Place, (Subject, Thumbnail)>,
}

/// A stroke under way, as the adapter has it.
struct Open {
    id: u64,
    place: Place,
    /// As the document will have it.
    setup: Arc<Setup>,
    /// How many of its points the adapter has.
    sent: usize,
}

/// The raster port's [`PortEngine`]. It stays here while Tyrian is the only app on that port (hadal
/// ADR-005).
pub struct RasterEngine {
    launch: EngineLaunch,
    images: Arc<dyn Images>,
    running: Option<Running>,
    docs: BTreeMap<DocId, Held>,
    pictures: Pictures,
    /// Restarts by adapters this engine has already replaced.
    restarts_before: u32,
    /// Why the adapter last went down for good or could not start.
    last_loss: Option<String>,
    /// The user's device setting, and whether the running adapter has been told.
    device: DeviceChoice,
    device_set: bool,
}

impl RasterEngine {
    pub fn new(launch: EngineLaunch, images: Arc<dyn Images>) -> RasterEngine {
        RasterEngine {
            launch,
            images,
            running: None,
            docs: BTreeMap::new(),
            pictures: Pictures::default(),
            restarts_before: 0,
            last_loss: None,
            device: DeviceChoice::CPU,
            device_set: false,
        }
    }

    fn running(&mut self) -> Result<&Running, String> {
        if self.running.is_none() {
            let started = self.start().inspect_err(|why| self.last_loss = Some(why.clone()))?;
            self.running = Some(started);
            self.device_set = false;
        }
        let r = self.running.as_ref().expect("just set");
        if !self.device_set {
            block(&r.rt, r.client.follow_device(&self.device)).map_err(failed)?;
            self.device_set = true;
        }
        Ok(r)
    }

    fn start(&self) -> Result<Running, String> {
        let launch = match &self.launch {
            EngineLaunch::Off(why) => return Err(format!("no raster engine: {why}")),
            EngineLaunch::Manifest(p) => {
                Launch::Process(Box::new(LoadedManifest::load(p).map_err(|e| format!("raster engine manifest: {e}"))?))
            }
            EngineLaunch::Custom(f) => f(),
        };
        let rt = SharedRuntime::get().map_err(|e| format!("engine runtime: {e}"))?;
        let client = block(&rt, RasterClient::start(launch)).map_err(failed)?;
        Ok(Running { rt, client })
    }

    /// Lets go of an adapter whose supervisor has given up, so the next use starts a new one with a
    /// fresh restart budget. The new one gets every document again.
    fn drop_if_ended(&mut self) {
        let Some(why) = self.running.as_ref().and_then(ended) else { return };
        let r = self.running.take().expect("checked above");
        tracing::warn!(port = RasterPort::NAME, documents = self.docs.len(), "replacing the raster adapter: {why}");
        self.restarts_before += r.client.client.restarts();
        self.last_loss = Some(why);
        for held in self.docs.values_mut() {
            held.forget();
        }
    }

    /// Reads a document's file. The engine gets it with the first [`RasterEngine::update`].
    fn read(&self, source: &Path) -> Result<Held, String> {
        let ImageData { info, tiles, colour, to_srgb, notice } = self.images.read(source)?;
        let depth = match info.depth {
            FileDepth::U8 => Depth::U8,
            FileDepth::U16 => Depth::U16,
            FileDepth::F32 => Depth::F32,
        };
        let spec = DocSpec { width: info.width, height: info.height, depth, color_space: color_space(&colour, depth) };
        let (cols, _) = tile_grid((spec.width, spec.height), 0);
        let at = |i: usize| ((i as u32 % cols) as i32, (i as u32 / cols) as i32);
        Ok(Held {
            background: tiles.into_iter().enumerate().map(|(i, t)| (at(i), t)).collect(),
            file: [spec.width, spec.height],
            spec,
            colour,
            to_srgb,
            notice,
            doc: None,
            painted: BTreeMap::new(),
            open: None,
            region: None,
            regions: Regions::default(),
            outlined: None,
            moments: Moments::default(),
            placed: Ready::default(),
            stale: BTreeSet::new(),
            pixels: None,
            thumbnails: BTreeMap::new(),
        })
    }

    /// Brings the engine's copy of a document to `want` with `live` on it, and hands the canvas what
    /// changed.
    fn update(&mut self, docs: &mut EngineDocs<Layers>, id: DocId, want: &Layers, live: Option<&LiveStroke>) -> Result<(), String> {
        self.running()?;
        let Running { rt, client } = self.running.as_ref().expect("running");
        let held = self.docs.get_mut(&id).expect("read before");
        let graph = in_document_colours(want.graph(), &held.spec.color_space);
        let mut hand = Hand { rt, client, images: &*self.images, pictures: &mut self.pictures };
        let [w, h] = want.canvas().unwrap_or(held.file);
        let size = (w, h);
        if held.doc.is_some() && (held.spec.width, held.spec.height) != size {
            hand.close_stroke(held, want)?;
            hand.resize(held, size)?;
        }
        if held.doc.is_none() {
            held.forget();
            (held.spec.width, held.spec.height) = size;
            held.doc = Some(block(rt, client.create(held.spec.clone(), Graph::default())).map_err(failed)?);
            held.region = Some(None);
            held.stale = tiles_under(size, 0, &[[0, 0, size.0, size.1]]).into_iter().collect();
        }
        let deltas = deltas(held.doc.as_ref().expect("just set").graph(), &graph);
        // The document takes no other edit while a stroke is open.
        let goes_on =
            |o: &Open| live.is_some_and(|l| l.id == o.id) && deltas.is_empty() && held.has_painted(want) && held.has_selected(want);
        if !held.open.as_ref().is_some_and(goes_on) {
            hand.close_stroke(held, want)?;
        }
        if !deltas.is_empty() {
            let doc = held.doc.as_mut().expect("just set");
            let changed = block(rt, client.apply(doc, deltas));
            held.painted.retain(|(layer, plane), _| graph.has_plane(*layer, *plane));
            held.settle(changed).map_err(failed)?;
        }
        for (place, strokes) in want.places() {
            hand.bring_strokes(held, place, strokes)?;
        }
        hand.bring_region(held, want.region.as_ref())?;
        let outline = held.outline(want, docs);
        docs.set_outline(id, outline);
        if let Some(live) = live
            && let Err(e) = hand.follow(held, want, live)
        {
            // Otherwise it starts again with the next request.
            if !e.lost {
                docs.refuse_stroke(live.id);
            }
            return Err(e.why);
        }
        // Not while a stroke is under way: that would hold up the canvas.
        if held.open.is_none()
            && let Some(thumbnails) = held.new_thumbnails(want)
        {
            docs.set_thumbnails(id, thumbnails);
        }
        if held.stale.is_empty() {
            return Ok(());
        }
        let doc = held.doc.as_mut().expect("just set");
        let stale: Vec<_> = held.stale.iter().map(|&(x, y)| (y, x)).collect::<BTreeSet<_>>().into_iter().map(|(y, x)| (x, y)).collect();
        let mut tiles = Vec::with_capacity(stale.len());
        for wave in stale.chunks(WAVE) {
            let rendered = block(rt, client.render(doc, 0, wave)).map_err(failed)?;
            tiles.extend(for_canvas(&held.to_srgb, rendered));
        }
        held.stale.clear();
        match &mut held.pixels {
            Some(pixels) if (pixels.width, pixels.height) == size => {
                pixels.replace_tiles(tiles);
                docs.edit_pixels(id, pixels.snapshot());
            }
            // The first time, and on a canvas of another size, every tile is stale, and they are in the
            // pyramid's order.
            _ => {
                let pixels = Pyramid::from_shared_tiles(size.0, size.1, tiles.into_iter().map(|(_, px)| px));
                docs.set_pixels(id, pixels.snapshot());
                held.pixels = Some(pixels);
            }
        }
        Ok(())
    }
}

/// Why the engine did not take a stroke.
struct Refused {
    why: String,
    /// The adapter went down: the stroke itself may be fine.
    lost: bool,
}

impl From<PortError> for Refused {
    fn from(e: PortError) -> Refused {
        Refused { lost: matches!(e, PortError::AdapterLost(_)), why: failed(e) }
    }
}

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        Refused { why, lost: false }
    }
}

impl From<Refused> for String {
    fn from(e: Refused) -> String {
        e.why
    }
}

impl Held {
    /// The adapter's copy is gone.
    fn forget(&mut self) {
        (self.doc, self.open, self.region) = (None, None, None);
        self.painted.clear();
    }

    fn doc(&mut self) -> &mut RasterDoc {
        self.doc.as_mut().expect("created before it is painted on")
    }

    /// Whether `doc` has the strokes of every layer, besides one that is open.
    fn has_painted(&self, want: &Layers) -> bool {
        want.places().all(|(place, strokes)| self.painted.get(&place).map_or(*strokes == Strokes::default(), |s| s == strokes))
    }

    fn has_selected(&self, want: &Layers) -> bool {
        self.region.as_ref() == Some(&want.region)
    }

    /// Where the selection ends, which `doc` has already. Says so if it is one of nothing.
    fn outline(&mut self, want: &Layers, docs: &mut EngineDocs<Layers>) -> Outline {
        if let Some((_, outline)) = self.outlined.as_ref().filter(|(of, _)| *of == want.region) {
            return outline.clone();
        }
        let (size, depth) = ([self.spec.width, self.spec.height], self.spec.depth);
        let tiles = self.doc.as_ref().and_then(|d| d.selection());
        if tiles.is_some_and(|t| t.is_empty()) {
            docs.say("No pixel is selected, so paint changes nothing. Select none to paint everywhere.");
        }
        let made = Outline::new(tiles.map_or(vec![], |t| outline(size, depth, t, Outline::MAX_CORNERS)));
        self.outlined = Some((want.region.clone(), made.clone()));
        made
    }

    /// Notes what an edit changed. Until the engine has answered, anything can have.
    fn settle(&mut self, changed: Result<Vec<Rect>, PortError>) -> Result<(), PortError> {
        let size = (self.spec.width, self.spec.height);
        let (rects, done) = match changed {
            Ok(rects) => (rects, Ok(())),
            Err(e) => (vec![[0, 0, size.0, size.1]], Err(e)),
        };
        self.stale.extend(tiles_under(size, 0, &rects));
        // The client lets go of a stroke that the engine refused.
        if self.doc.as_ref().is_none_or(|d| !d.is_painting()) {
            self.open = None;
        }
        done
    }

    /// The pictures of all layers and masks, if any is not as it was. Only those that changed are made.
    fn new_thumbnails(&mut self, want: &Layers) -> Option<Thumbnails> {
        let graph = self.doc.as_ref()?.graph();
        let canvas = (self.spec.width, self.spec.height);
        let subject = |place: Place| {
            let layer = graph.layer(place.0)?;
            let (offset, back) = (layer.offset(place.1)?, transform_of(layer, place.1).and_then(|t| t.inverse()));
            let (outside, inverted) = (layer.outside(place.1).unwrap_or(0.0), place.1 != Plane::Pixels && is_mask_inverted(layer));
            Some((place, Subject { plane: place.1, tiles: self.tiles(place), offset, back, outside, inverted, canvas }))
        };
        let subjects: Vec<_> = want.places().filter_map(|(place, _)| subject(place)).collect();
        let mut had = std::mem::take(&mut self.thumbnails);
        let mut changed = false;
        for (place, subject) in subjects {
            let kept = had.remove(&place).filter(|(of, _)| of.is_same(&subject));
            let made = kept.unwrap_or_else(|| {
                changed = true;
                let shown = picture(&subject, self.spec.depth, &self.to_srgb);
                (subject, shown)
            });
            self.thumbnails.insert(place, made);
        }
        // What is left belongs to layers and masks that are gone.
        let target = |(layer, plane): Place| Target { layer: layer.0, mask: if let Plane::Mask(id) = plane { Some(id) } else { None } };
        (changed || !had.is_empty()).then(|| self.thumbnails.iter().map(|(place, (_, t))| (target(*place), t.clone())).collect())
    }

    /// What a layer is before its first stroke, if the engine does not have to make that.
    fn first(&mut self, images: &dyn Images, from: &Origin) -> Result<LayerTiles, String> {
        match from {
            Origin::Image => Ok(self.background.clone()),
            Origin::Placed(p) => self.placed.tiles(images, p, &self.spec),
            Origin::Nothing | Origin::Merged(_) | Origin::Selected(_) => Ok(LayerTiles::new()),
        }
    }

    /// The tiles of a layer or a mask as `doc` has them.
    fn tiles(&self, (layer, plane): Place) -> LayerTiles {
        self.doc.as_ref().and_then(|d| d.tiles(layer, plane)).cloned().unwrap_or_default()
    }
}

/// Paints on the adapter's documents.
struct Hand<'a> {
    rt: &'a SharedRuntime,
    client: &'a RasterClient,
    images: &'a dyn Images,
    pictures: &'a mut Pictures,
}

impl Hand<'_> {
    /// Ends the open stroke, if there is one: for good if `want` has it as the next one in its place, else
    /// it is taken back.
    fn close_stroke(&mut self, held: &mut Held, want: &Layers) -> Result<(), String> {
        let Some(open) = held.open.take() else {
            // One the adapter was lost with is still in the client's copy.
            if held.doc().is_painting() {
                let changed = block(self.rt, self.client.cancel_stroke(held.doc()));
                held.settle(changed).map_err(failed)?;
            }
            return Ok(());
        };
        let place = open.place;
        let before = held.painted.remove(&place).unwrap_or_default();
        let next = want.places().find(|(p, _)| *p == place).map(|(_, s)| s);
        let next = next.filter(|s| s.len() > before.len() && s.starts_with(&before));
        let next = next.and_then(|s| Some((s.first(before.len() + 1), s.painted().nth(before.len())?)));
        let next = next.filter(|(_, p)| held.region.as_ref() == Some(&p.within));
        let next = next.and_then(|(strokes, p)| if let Mark::Stroke(s) = &p.mark { Some((strokes, s)) } else { None });
        // As many points as were sent, because they only ever get more.
        let next = next.filter(|(_, s)| s.setup == *open.setup && s.points.len() >= open.sent);
        let Some((strokes, stroke)) = next else {
            let changed = block(self.rt, self.client.cancel_stroke(held.doc()));
            held.settle(changed).map_err(failed)?;
            held.painted.insert(place, before);
            return Ok(());
        };
        let tiles = held.tiles(place);
        let rest = &stroke.points[open.sent..];
        self.finish(held, rest).map_err(failed)?;
        held.moments.add(place, strokes.clone(), &tiles, held.tiles(place));
        held.painted.insert(place, strokes);
        Ok(())
    }

    /// Paints the last points of the open stroke, and ends it.
    fn finish(&self, held: &mut Held, rest: &[brush_model::Point]) -> Result<(), PortError> {
        if !rest.is_empty() {
            let changed = block(self.rt, self.client.add_points(held.doc(), rest));
            held.settle(changed)?;
        }
        let changed = block(self.rt, self.client.end_stroke(held.doc()));
        held.settle(changed)
    }

    fn begin(&mut self, held: &mut Held, (layer, plane): Place, setup: &Setup) -> Result<(), Refused> {
        let images = self.pictures.of(&setup.brush, self.images)?;
        let mut setup = setup.clone();
        // A mask holds no colours: a middle grey hides half in every document.
        if held.spec.color_space == ColorSpace::LinearSrgb && plane == Plane::Pixels {
            setup.brush.color = setup.brush.color.map(to_linear);
            setup.brush.second_color = setup.brush.second_color.map(to_linear);
        }
        let begun = block(self.rt, self.client.begin_stroke(held.doc(), layer, plane, setup, images));
        Ok(held.settle(begun.map(|()| vec![]))?)
    }

    /// Gives a layer or a mask the tiles it has after `want`: from the nearest moment that is kept, or
    /// from the opened image, the picture that was placed or the layers it was merged from, and then by painting what is left.
    fn bring_strokes(&mut self, held: &mut Held, place: Place, want: &Strokes) -> Result<(), String> {
        if held.painted.get(&place) == Some(want) {
            return Ok(());
        }
        // Not known until all of this has worked.
        let there = held.painted.remove(&place).filter(|s| want.starts_with(s)).map(|s| s.len());
        let mut kept = held.moments.nearest(place, want).map(|(n, tiles)| (n, tiles.clone()));
        if there.is_none() && kept.is_none() && want.starts_made() {
            let tiles = match want.from() {
                Origin::Merged(m) => self.merged(held, m)?,
                Origin::Selected(r) => self.selected(held, r)?.into_iter().map(|((x, y), t)| ((x as i32, y as i32), t)).collect(),
                Origin::Nothing | Origin::Image | Origin::Placed(_) => unreachable!("these are read"),
            };
            held.moments.add(place, want.first(0), &LayerTiles::new(), tiles.clone());
            kept = Some((0, tiles));
        }
        let from = match (there, kept) {
            (Some(there), kept) if kept.as_ref().is_none_or(|(n, _)| *n <= there) => there,
            (_, kept) => {
                let (from, tiles) = match kept {
                    Some(kept) => kept,
                    None => (0, held.first(self.images, want.from())?),
                };
                let edits = changes(&held.tiles(place), &tiles);
                if !edits.is_empty() {
                    let changed = block(self.rt, self.client.write_tiles(held.doc(), place.0, place.1, edits));
                    held.settle(changed).map_err(failed)?;
                }
                from
            }
        };
        // Those that were painted on a canvas of the same size, together.
        let strokes: Vec<_> = want.painted().enumerate().skip(from).collect();
        let file = held.file;
        for run in strokes.chunk_by(|a, b| a.1.canvas_or(file) == b.1.canvas_or(file)) {
            let size = run[0].1.canvas_or(file);
            if size == (held.spec.width, held.spec.height) {
                self.paint(held, place, want, run)?;
            } else {
                self.paint_on_another_canvas(held, place, want, run, size)?;
            }
        }
        held.painted.insert(place, want.clone());
        Ok(())
    }

    /// Paints some of the strokes `want`, each with the layer where it was then.
    fn paint(&mut self, held: &mut Held, place: Place, want: &Strokes, run: &[(usize, &Painted)]) -> Result<(), String> {
        // Where it is now, if it has to go back to where a stroke was painted.
        let mut now = None;
        for (i, Painted { mark, at, within, .. }) in run {
            let tiles = held.tiles(place);
            let layer = held.doc().graph().layer(place.0).ok_or("a layer to paint on is gone")?;
            if layer.offset(place.1) != Some(*at) || layer.is_resampled(place.1) {
                let layer = layer.clone();
                let there = painted_at(layer.clone(), place.1, *at);
                now.get_or_insert(layer);
                self.set_layer(held, there)?;
            }
            self.bring_region(held, within.as_ref())?;
            match mark {
                Mark::Stroke(Stroke { setup, points }) => {
                    self.begin(held, place, setup)?;
                    self.finish(held, points).map_err(failed)?;
                }
                Mark::Fill(paint) => {
                    let mut paint = *paint;
                    if held.spec.color_space == ColorSpace::LinearSrgb && place.1 == Plane::Pixels {
                        paint.color = paint.color.map(to_linear);
                    }
                    let changed = block(self.rt, self.client.fill(held.doc(), place.0, place.1, paint));
                    held.settle(changed).map_err(failed)?;
                }
            }
            held.moments.add(place, want.first(i + 1), &tiles, held.tiles(place));
        }
        if let Some(layer) = now {
            self.set_layer(held, layer)?;
        }
        Ok(())
    }

    /// As [`Hand::paint`], for strokes from when the canvas had another size. The edge of the canvas cuts a
    /// stroke off, so they are painted in a document of that size, with nothing but this layer in it.
    fn paint_on_another_canvas(
        &mut self,
        held: &mut Held,
        place: Place,
        want: &Strokes,
        run: &[(usize, &Painted)],
        (width, height): (u32, u32),
    ) -> Result<(), String> {
        let before = held.tiles(place);
        let layer = held.doc().graph().layer(place.0).ok_or("a layer to paint on is gone")?.clone();
        let layer = Layer { parent: None, clip: false, ..layer };
        let spec = DocSpec { width, height, ..held.spec.clone() };
        let after = self.aside(held, spec, Graph { layers: vec![layer] }, |hand, held| {
            let tiles = changes(&LayerTiles::new(), &before);
            block(hand.rt, hand.client.write_tiles(held.doc(), place.0, place.1, tiles)).map_err(failed)?;
            hand.paint(held, place, want, run)?;
            Ok(held.tiles(place))
        })?;
        let changed = block(self.rt, self.client.write_tiles(held.doc(), place.0, place.1, changes(&before, &after)));
        held.settle(changed).map_err(failed)
    }

    /// Runs `f` with another document in place of `held`'s, and closes that one after.
    fn aside<T>(
        &mut self,
        held: &mut Held,
        spec: DocSpec,
        graph: Graph,
        f: impl FnOnce(&mut Self, &mut Held) -> Result<T, String>,
    ) -> Result<T, String> {
        let doc = block(self.rt, self.client.create(spec.clone(), graph)).map_err(failed)?;
        let main = (held.doc.replace(doc), std::mem::replace(&mut held.spec, spec));
        let state = (std::mem::take(&mut held.stale), std::mem::take(&mut held.painted), held.region.replace(None));
        let done = f(self, held);
        let there = held.doc.take();
        ((held.doc, held.spec), (held.stale, held.painted, held.region)) = (main, state);
        if let Some(doc) = there {
            self.close(doc);
        }
        done
    }

    /// The pixels of a merged layer: what the layers it was made from show without anything else.
    fn merged(&mut self, held: &mut Held, m: &Merged) -> Result<LayerTiles, String> {
        let (width, height) = m.canvas_or(held.file);
        let spec = DocSpec { width, height, ..held.spec.clone() };
        let graph = in_document_colours(m.graph(), &spec.color_space);
        self.aside(held, spec, graph, |hand, held| {
            for (place, strokes) in m.places() {
                hand.bring_strokes(held, place, strokes)?;
            }
            let mut out = LayerTiles::new();
            hand.render(held, |((x, y), px)| {
                if px.iter().any(|b| *b != 0) {
                    out.insert((x as i32, y as i32), px);
                }
            })?;
            Ok(out)
        })
    }

    /// Renders all of the document at hand.
    fn render(&self, held: &mut Held, mut take: impl FnMut(CanvasTile)) -> Result<(), String> {
        let size = (held.spec.width, held.spec.height);
        let all: Vec<_> = tiles_under(size, 0, &[[0, 0, size.0, size.1]]).into_iter().collect();
        for wave in all.chunks(WAVE) {
            block(self.rt, self.client.render(held.doc(), 0, wave)).map_err(failed)?.into_iter().for_each(&mut take);
        }
        Ok(())
    }

    /// Selects in the document at hand what `want` selects: from what it has, or the nearest step that is kept,
    /// and then by taking the steps that are left.
    fn bring_region(&mut self, held: &mut Held, want: Option<&Region>) -> Result<(), String> {
        if held.region.as_ref().is_some_and(|has| has.as_ref() == want) {
            return Ok(());
        }
        let mut steps = vec![];
        let mut from = None;
        for region in want.into_iter().flat_map(Region::steps) {
            if matches!(&held.region, Some(Some(has)) if has == region) {
                from = Some(None);
                break;
            }
            if let Some(tiles) = held.regions.get(region) {
                from = Some(Some((region, tiles)));
                break;
            }
            steps.push(region);
        }
        match from {
            Some(None) => {}
            Some(Some((region, tiles))) => self.set_selection(held, Some(region), Some(tiles))?,
            None => self.set_selection(held, None, None)?,
        }
        for region in steps.into_iter().rev() {
            match &region.step {
                Step::Do(step) => {
                    block(self.rt, self.client.select(held.doc(), step.clone())).map_err(failed)?;
                    held.region = Some(Some(region.clone()));
                }
                Step::Mask(mask) => {
                    let tiles = self.seen_through(held, mask)?;
                    self.set_selection(held, Some(region), Some(tiles))?;
                }
            }
            let tiles = held.doc().selection().cloned().unwrap_or_default();
            held.regions.add(region.clone(), tiles);
        }
        Ok(())
    }

    fn set_selection(&self, held: &mut Held, region: Option<&Region>, tiles: Option<SelectionTiles>) -> Result<(), String> {
        // Not known until it has worked.
        held.region = None;
        block(self.rt, self.client.set_selection(held.doc(), tiles)).map_err(failed)?;
        held.region = Some(region.cloned());
        Ok(())
    }

    /// What `region` selects, on the canvas it was made on.
    fn selected(&mut self, held: &mut Held, region: &Region) -> Result<SelectionTiles, String> {
        if let Some(tiles) = held.regions.get(region) {
            return Ok(tiles);
        }
        let (width, height) = region.canvas_or(held.file);
        let spec = DocSpec { width, height, ..held.spec.clone() };
        self.aside(held, spec, Graph::default(), |hand, held| {
            hand.bring_region(held, Some(region))?;
            Ok(held.doc().selection().cloned().unwrap_or_default())
        })
    }

    /// How much a mask shows of each pixel, as a selection.
    fn seen_through(&mut self, held: &mut Held, mask: &Shown) -> Result<SelectionTiles, String> {
        let bytes = held.spec.depth.sample_bytes();
        self.aside(held, held.spec.clone(), mask.graph(), |hand, held| {
            hand.bring_strokes(held, mask.place(), &mask.strokes)?;
            let mut out = SelectionTiles::new();
            hand.render(held, |(at, px)| {
                let alpha: Vec<u8> = px.chunks_exact(4 * bytes).flat_map(|px| &px[3 * bytes..]).copied().collect();
                if alpha.iter().any(|b| *b != 0) {
                    out.insert(at, alpha.into());
                }
            })?;
            Ok(out)
        })
    }

    /// Gives the adapter the document on a canvas of another size, which to the port is another document. No
    /// tile is painted again. If it fails, the next update starts from nothing.
    fn resize(&mut self, held: &mut Held, size: (u32, u32)) -> Result<(), String> {
        let painted = std::mem::take(&mut held.painted);
        let graph = held.doc().graph().clone();
        let planes = graph.layers.iter().flat_map(|l| l.planes().map(|p| (l.id, p)));
        let tiles: Vec<_> = planes.map(|place| (place, held.tiles(place))).filter(|(_, t)| !t.is_empty()).collect();
        // First, so that the adapter never holds both.
        let old = held.doc.take().expect("there is one");
        held.forget();
        self.close(old);
        (held.spec.width, held.spec.height) = size;
        let mut doc = block(self.rt, self.client.create(held.spec.clone(), graph)).map_err(failed)?;
        for ((layer, plane), tiles) in tiles {
            let tiles = changes(&LayerTiles::new(), &tiles);
            if let Err(e) = block(self.rt, self.client.write_tiles(&mut doc, layer, plane, tiles)) {
                self.close(doc);
                return Err(failed(e));
            }
        }
        (held.doc, held.painted) = (Some(doc), painted);
        held.stale = tiles_under(size, 0, &[[0, 0, size.0, size.1]]).into_iter().collect();
        Ok(())
    }

    fn close(&self, doc: RasterDoc) {
        if let Err(e) = block(self.rt, self.client.close(doc)) {
            // The adapter may keep the document; nothing else will retry.
            tracing::warn!("the raster engine could not close a document: {e}");
        }
    }

    fn set_layer(&self, held: &mut Held, layer: Layer) -> Result<(), String> {
        let changed = block(self.rt, self.client.apply(held.doc(), vec![GraphDelta::Set(layer)]));
        held.settle(changed).map_err(failed)
    }

    /// Goes on with the stroke under the pointer.
    fn follow(&mut self, held: &mut Held, want: &Layers, live: &LiveStroke) -> Result<(), Refused> {
        if held.open.is_none() {
            let layer = LayerId(live.target.layer);
            let place = (layer, live.target.mask.map_or(Plane::Pixels, Plane::Mask));
            let inverted = place.1 != Plane::Pixels && held.doc().graph().layer(layer).is_some_and(is_mask_inverted);
            let setup = match want.entry(live.target.layer) {
                _ if inverted => Arc::new(for_mask(Setup::clone(&live.setup), true)),
                Some(e) if place.1 == Plane::Pixels && e.alpha_locked => Arc::new(keeping_alpha(Setup::clone(&live.setup), e)?),
                _ => live.setup.clone(),
            };
            self.begin(held, place, &setup)?;
            held.open = Some(Open { id: live.id, place, setup, sent: 0 });
        }
        let Some(open) = &mut held.open else { return Ok(()) };
        let new = &live.points[open.sent..];
        if new.is_empty() {
            return Ok(());
        }
        // The client keeps them, also if the adapter goes down now.
        open.sent = live.points.len();
        let changed = block(self.rt, self.client.add_points(held.doc(), new));
        Ok(held.settle(changed)?)
    }
}

impl PortEngine<Layers> for RasterEngine {
    fn port(&self) -> &'static str {
        RasterPort::NAME
    }

    fn sync(&mut self, docs: &mut EngineDocs<Layers>) -> Result<(), String> {
        self.drop_if_ended();
        if self.running.is_some() {
            // Moves to a device chosen since.
            self.running()?;
        }
        let gone: Vec<DocId> = self.docs.keys().copied().filter(|id| docs.get(*id).is_none()).collect();
        for id in gone {
            let held = self.docs.remove(&id).expect("listed");
            if let (Some(r), Some(doc)) = (&self.running, held.doc)
                && let Err(e) = block(&r.rt, r.client.close(doc))
            {
                // The adapter may keep the document; nothing else will retry.
                tracing::warn!(doc = id.0, "the raster engine could not close a document: {e}");
            }
        }
        let wanted: Vec<_> = docs
            .iter()
            .map(|d| {
                let kept = d.kept().filter(|_| !self.docs.contains_key(&d.id())).map(PathBuf::from);
                (d.id(), PathBuf::from(d.source()), d.name().to_string(), d.state().clone(), d.stroke().cloned(), kept)
            })
            .collect();
        // One document's trouble does not hold up the others.
        let mut first = Ok(());
        for (id, source, name, layers, live, kept) in wanted {
            let new = !self.docs.contains_key(&id);
            let read = |mut held: Held| {
                layers.opened(held.file);
                if let Some(path) = &kept {
                    match kept::read(path, &layers, held.spec.depth, |from| held.first(&*self.images, from)) {
                        Ok(moments) => held.moments.open(moments),
                        Err(e) => tracing::warn!("painting {name} again, because its painted tiles do not read: {e}"),
                    }
                }
                held
            };
            let done = if new { self.read(&source).map(read).map(|held| drop(self.docs.insert(id, held))) } else { Ok(()) };
            let done = done.and_then(|()| self.update(docs, id, &layers, live.as_ref()));
            if let Err(e) = done {
                // Never shown: a file that cannot be opened does not stay open.
                if self.docs.get(&id).is_none_or(|held| held.pixels.is_none()) {
                    self.docs.remove(&id);
                    docs.refuse(id);
                }
                first = first.and(Err(format!("{}: {e}", source.display())));
            } else if let Some(held) = self.docs.get_mut(&id) {
                if let Some(notice) = held.notice.take() {
                    docs.say(format!("Opened {name}. {notice}"));
                }
                // Those of a document that opens were said when they were placed.
                let placed = std::mem::take(&mut held.placed.notices);
                placed.into_iter().filter(|_| !new).for_each(|n| docs.say(n));
            }
        }
        first
    }

    /// Writes the document as [`Plan`] says.
    fn export(&mut self, id: DocId, to: &mut ExportTo) -> Result<u64, String> {
        let (Some(Running { rt, client }), Some(held)) = (&self.running, self.docs.get_mut(&id)) else {
            return Err("the raster engine does not have this document".into());
        };
        let doc = held.doc.as_mut().ok_or("the raster engine does not have this document")?;
        let depth = match held.spec.depth {
            Depth::U8 => FileDepth::U8,
            Depth::U16 => FileDepth::U16,
            Depth::F32 => FileDepth::F32,
        };
        let (width, height) = (held.spec.width, held.spec.height);
        let linear = held.spec.color_space == ColorSpace::LinearSrgb;
        let from = Source { width, height, depth, colour: &held.colour, to_srgb: &held.to_srgb, linear };
        let path = to.path().to_path_buf();
        let failed_at = |e: String| format!("{}: {e}", path.display());
        let plan = Plan::new(&path, to.options(), &from).map_err(failed_at)?;
        let all: Vec<_> = abyss_hadal_port_image::tiles(width, height).collect();
        let mut waves = all.chunks(WAVE);
        let mut ready = Vec::new().into_iter();
        let written = self.images.write(&path, plan.spec.clone(), &mut |tx, ty, out| {
            if ready.len() == 0 {
                let wave = waves.next().ok_or("more tiles were asked for than there are")?;
                let rendered = block(rt, client.render(doc, 0, wave)).map_err(failed)?;
                ready = for_file(&plan, rendered)?.into_iter();
            }
            let (at, tile) = ready.next().ok_or("the raster engine left out a tile")?;
            debug_assert_eq!(at, (tx, ty));
            out.copy_from_slice(&tile);
            Ok(())
        });
        let bytes = written.map_err(failed_at)?;
        plan.report(to);
        Ok(bytes)
    }

    /// The painted tiles. Those a lost adapter had are painted again first, so it may keep none.
    fn keep(&mut self, id: DocId) -> Option<Kept> {
        let held = self.docs.get_mut(&id)?;
        let painted = held.painted.clone();
        // Read again if they are no longer there. What cannot be read is not kept.
        let first = painted.values().filter(|s| !s.is_empty()).filter_map(|s| Some((s.from(), held.first(&*self.images, s.from()).ok()?)));
        let first: Vec<_> = first.collect();
        let first = |from: &Origin| first.iter().find(|(f, _)| *f == from).map(|(_, tiles)| tiles);
        let doc = held.doc.as_ref()?;
        kept::write(&painted, |(layer, plane)| doc.tiles(layer, plane), first, &held.moments)
    }

    /// The image adapter's too: it decodes and encodes what this engine exports (hadal ADR-028).
    fn version(&mut self) -> Result<String, String> {
        self.drop_if_ended();
        self.running()?;
        let raster = self.health().version.ok_or("the raster adapter gave no version")?;
        Ok(format!("{raster}; {}", self.images.version()?))
    }

    /// The image adapter too: a new canvas starts from a file it writes.
    fn warm_up(&mut self) -> Result<(), String> {
        self.drop_if_ended();
        let r = self.running()?;
        block(&r.rt, r.client.warm_up()).map_err(failed)?;
        self.images.version().map(|_| ())
    }

    fn has_devices(&self) -> bool {
        true
    }

    fn set_device(&mut self, choice: &DeviceChoice) {
        (self.device, self.device_set) = (choice.clone(), false);
    }

    fn devices(&mut self) -> Result<Vec<Device>, String> {
        self.drop_if_ended();
        let r = self.running()?;
        block(&r.rt, r.client.devices()).map_err(failed)
    }

    fn health(&self) -> EngineHealth {
        let Some(r) = &self.running else {
            let state = if self.last_loss.is_some() { EngineState::Down } else { EngineState::NotStarted };
            return EngineHealth { state, restarts: self.restarts_before, last_loss: self.last_loss.clone(), ..EngineHealth::default() };
        };
        let c = &r.client.client;
        let ended = ended(r);
        EngineHealth {
            state: if ended.is_some() { EngineState::Down } else { EngineState::Up },
            pid: c.pid(),
            restarts: self.restarts_before + c.restarts(),
            last_loss: ended.or_else(|| self.last_loss.clone()),
            version: c.hello().map(|h| format!("{} {} (engine {} {})", h.adapter, h.adapter_version, h.engine, h.engine_version)),
            device: r.client.device(),
        }
    }
}

impl Drop for RasterEngine {
    fn drop(&mut self) {
        if let Some(r) = self.running.take() {
            block(&r.rt, r.client.client.shutdown(Duration::from_secs(1)));
        }
    }
}

fn failed(e: impl std::fmt::Display) -> String {
    format!("raster engine: {e}")
}

/// Why the adapter is gone for good, if it is.
fn ended(r: &Running) -> Option<String> {
    let c = &r.client.client;
    let stopped = matches!(*c.state().borrow(), AdapterState::Unavailable | AdapterState::Stopped);
    c.ended().or_else(|| stopped.then(|| "raster adapter stopped".to_string()))
}

/// `colour` is the one description the image host found usable, or none.
pub(crate) fn color_space(colour: &Colour, depth: Depth) -> ColorSpace {
    match colour {
        Colour { cicp: Some(cicp), .. } => ColorSpace::Cicp(*cicp),
        Colour { icc: Some(icc), .. } => ColorSpace::Icc(icc.clone()),
        Colour { srgb_intent: Some(_), .. } => ColorSpace::Srgb,
        Colour { gama: Some(gama), chrm, .. } => ColorSpace::Gamma { gama: *gama, chrm: *chrm },
        _ if depth == Depth::F32 => ColorSpace::LinearSrgb,
        _ => ColorSpace::Srgb,
    }
}

pub(crate) fn to_linear(v: f32) -> f32 {
    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

/// Fill colours as the document's own numbers. Only linear light is converted: in a document with
/// another profile the sRGB numbers are used as they are, which is a little off.
fn in_document_colours(mut graph: Graph, space: &ColorSpace) -> Graph {
    if *space == ColorSpace::LinearSrgb {
        for layer in &mut graph.layers {
            if let Content::Fill([r, g, b, _]) = &mut layer.content {
                [*r, *g, *b] = [*r, *g, *b].map(to_linear);
            }
        }
    }
    graph
}

/// The layer with one plane where a stroke was painted on it: only moved, to `at`.
fn painted_at(mut layer: Layer, plane: Plane, at: [i32; 2]) -> Layer {
    if plane == Plane::Pixels {
        layer.content = Content::pixels(at);
        return layer;
    }
    for step in layer.mask.iter_mut().flat_map(|m| &mut m.steps) {
        if let MaskStep::Shape(shape) = step
            && let MaskSource::Painted(p) = &mut shape.source
            && Plane::Mask(p.id) == plane
        {
            (p.offset, p.transform) = (at, None);
        }
    }
    layer
}

/// Edits that turn `have` into `want`. From the top down, so that a layer's place can be given by the
/// one above it, which is already right.
fn deltas(have: &Graph, want: &Graph) -> Vec<GraphDelta> {
    let mut out = vec![];
    let mut order: Vec<LayerId> = have.layers.iter().map(|l| l.id).filter(|id| want.layer(*id).is_some()).collect();
    let mut before = None;
    for layer in want.layers.iter().rev() {
        let at = order.iter().position(|id| *id == layer.id);
        if at.is_some_and(|at| order.get(at + 1).copied() == before) {
            if have.layer(layer.id) != Some(layer) {
                out.push(GraphDelta::Set(layer.clone()));
            }
        } else {
            at.map(|at| order.remove(at));
            let to = before.map_or(order.len(), |b| order.iter().position(|id| *id == b).expect("placed before"));
            order.insert(to, layer.id);
            out.push(GraphDelta::Place { layer: layer.clone(), before });
        }
        before = Some(layer.id);
    }
    // Last, because a group takes along what is still in it.
    out.extend(have.layers.iter().filter(|l| want.layer(l.id).is_none()).map(|l| GraphDelta::Remove(l.id)));
    out
}

type CanvasTile = ((u32, u32), Arc<[u8]>);

fn for_canvas(to_srgb: &ToSrgb, tiles: Vec<CanvasTile>) -> Vec<CanvasTile> {
    // 8-bit sRGB is what the canvas takes: nothing to convert, and nothing to copy.
    if to_srgb.is_srgb() && tiles.iter().all(|(_, tile)| tile.len() == TILE_BYTES) {
        return tiles;
    }
    let out: Vec<OnceLock<CanvasTile>> = tiles.iter().map(|_| OnceLock::new()).collect();
    Pool::shared().for_each(Priority::Normal, tiles.into_iter().zip(&out), |((at, tile), out)| {
        let mut px = vec![0; TILE_BYTES];
        to_srgb.convert(&tile, &mut px);
        let _ = out.set((at, px.into()));
    });
    out.into_iter().map(|t| t.into_inner().expect("every tile was converted")).collect()
}

type FileTile = ((u32, u32), Vec<u8>);

/// The tiles as the file has them.
fn for_file(plan: &Plan<'_>, tiles: Vec<CanvasTile>) -> Result<Vec<FileTile>, String> {
    let out: Vec<OnceLock<Result<_, String>>> = tiles.iter().map(|_| OnceLock::new()).collect();
    Pool::shared().for_each(Priority::Normal, tiles.into_iter().zip(&out), |((at, tile), out)| {
        let mut px = vec![0; plan.spec.depth.tile_bytes()];
        let _ = out.set(plan.tile(at, &tile, &mut px).map(|()| (at, px)));
    });
    out.into_iter().map(|t| t.into_inner().expect("every tile was converted")).collect()
}

/// Runs `fut` to completion on `rt`, also when the caller is itself inside a tokio runtime (where
/// `block_on` would panic): then it runs on a scoped helper thread.
fn block<F: Future + Send>(rt: &SharedRuntime, fut: F) -> F::Output
where
    F::Output: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| s.spawn(|| rt.block_on(fut)).join().expect("engine call panicked"))
    } else {
        rt.block_on(fut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use colour_convert::{Sample, Space};

    fn graph(layers: &[(u64, f32)]) -> Graph {
        let layer = |&(id, opacity): &(u64, f32)| Layer { opacity, ..Layer::new(LayerId(id), Content::pixels([0, 0])) };
        Graph { layers: layers.iter().map(layer).collect() }
    }

    #[test]
    fn only_tiles_the_canvas_cannot_take_are_converted() {
        let tiles = |bytes: usize| vec![((1, 2), Arc::<[u8]>::from(vec![7; bytes]))];
        let srgb = |sample| ToSrgb::new(Space::Srgb, sample).unwrap();
        let ready = tiles(TILE_BYTES);
        assert!(Arc::ptr_eq(&for_canvas(&srgb(Sample::U8), ready.clone())[0].1, &ready[0].1), "8-bit sRGB is passed on");
        let deep = for_canvas(&srgb(Sample::U16), tiles(2 * TILE_BYTES));
        assert_eq!((deep[0].0, deep[0].1.len()), ((1, 2), TILE_BYTES), "16 bits become 8");
        let linear = ToSrgb::new(Space::LinearSrgb, Sample::U8).unwrap();
        assert!(for_canvas(&linear, tiles(TILE_BYTES))[0].1[0] > 7, "linear light is encoded");
    }

    #[test]
    fn deltas_reach_every_order_and_send_no_more_than_needed() {
        let have = graph(&[(1, 1.0), (2, 1.0), (3, 1.0)]);
        let cases: [(&[(u64, f32)], usize); 8] = [
            (&[(1, 1.0), (2, 1.0), (3, 1.0)], 0),
            (&[(1, 1.0), (2, 0.5), (3, 1.0)], 1),
            (&[(1, 1.0), (3, 1.0)], 1),
            (&[(2, 1.0), (3, 1.0), (1, 1.0)], 1),
            (&[(1, 1.0), (4, 1.0), (2, 1.0), (3, 1.0)], 1),
            (&[(3, 1.0), (2, 1.0), (1, 1.0)], 2),
            (&[(5, 1.0), (3, 0.2), (4, 1.0), (1, 1.0)], 5),
            (&[], 3),
        ];
        for (want, most) in cases {
            let want = graph(want);
            let deltas = deltas(&have, &want);
            assert_eq!(have.applied(&deltas).unwrap(), want);
            assert!(deltas.len() <= most, "{deltas:?}");
        }
    }

    #[test]
    fn deltas_move_layers_in_and_out_of_groups() {
        let within = |parent: Option<u64>, layer: Layer| Layer { parent: parent.map(LayerId), ..layer };
        let pixels = |id| Layer::new(LayerId(id), Content::pixels([0, 0]));
        let group = |id| Layer::new(LayerId(id), Content::Group { isolated: false });
        let graphs = [
            vec![],
            vec![pixels(1), pixels(2), pixels(3)],
            vec![pixels(1), within(Some(4), pixels(2)), group(4), pixels(3)],
            // Its child stands before the group, and the group is new.
            vec![within(Some(5), pixels(1)), within(Some(4), group(5)), group(4), pixels(2)],
            vec![group(5), within(Some(5), group(4)), within(Some(4), pixels(1))],
        ];
        for have in &graphs {
            for want in &graphs {
                let (have, want) = (Graph { layers: have.clone() }, Graph { layers: want.clone() });
                assert_eq!(have.applied(&deltas(&have, &want)).unwrap(), want);
            }
        }
    }

    #[test]
    fn fills_are_converted_for_linear_light_only() {
        let fill = |v| Graph { layers: vec![Layer::new(LayerId(1), Content::Fill([v, 0.0, 1.0, 0.5]))] };
        let red = |g: Graph| match g.layers[0].content {
            Content::Fill([r, 0.0, b, 0.5]) if (b - 1.0).abs() < 1e-6 => r,
            ref other => panic!("{other:?}"),
        };
        assert!((red(in_document_colours(fill(0.5), &ColorSpace::LinearSrgb)) - 0.21404).abs() < 1e-4);
        assert_eq!(red(in_document_colours(fill(0.5), &ColorSpace::Srgb)), 0.5);
    }
}

// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! What painting needs besides the engine: which layer takes a stroke, the strokes a layer has, the
//! pictures brushes name, and the tiles from before and after each stroke.

use crate::Tyrian;
use crate::layers::{Entry, Layers, MASK};
use crate::merging::Merged;
use crate::moving::transform_of;
use crate::placing::Placed;
use crate::selecting::Region;
use abyss_hadal_app::{Images, Painter};
use abyss_hadal_port_raster::{BrushImage, Content, FillPaint, LayerId, LayerTiles, Plane, TILE, TileEdit};
use brush_model::commands::Target;
use brush_model::{Brush, MAX_IMAGE_EDGE, Mode, Setting, Setup, Stroke};
use design_tokens::Rgba;
use gpu_canvas::TILE_BYTES;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

/// What strokes go on: the pixels of a layer, or its mask.
pub(crate) type Place = (LayerId, Plane);

/// The strokes and fills on a layer or a mask, oldest first. Cheap to clone, and to compare with one it was cloned from:
/// the shell does both for every engine request. The colours of their brushes are sRGB whatever the
/// document's are.
#[derive(Clone, Default)]
pub struct Strokes {
    from: Origin,
    list: Arc<Vec<Arc<Painted>>>,
}

/// What a layer or a mask is before the first stroke. Two layers with the same origin and the same strokes
/// have the same pixels.
#[derive(Clone, Debug, Default)]
pub(crate) enum Origin {
    #[default]
    Nothing,
    /// The image the document was opened from.
    Image,
    /// A picture of its own.
    Placed(Arc<Placed>),
    Merged(Arc<Merged>),
    /// What was selected when it became a mask.
    Selected(Region),
}

impl PartialEq for Origin {
    fn eq(&self, o: &Origin) -> bool {
        match (self, o) {
            (Origin::Nothing, Origin::Nothing) | (Origin::Image, Origin::Image) => true,
            (Origin::Placed(a), Origin::Placed(b)) => a == b,
            (Origin::Merged(a), Origin::Merged(b)) => Arc::ptr_eq(a, b) || a == b,
            (Origin::Selected(a), Origin::Selected(b)) => a == b,
            _ => false,
        }
    }
}

/// What paint was put on.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)] // Nearly all are strokes, and each is behind an `Arc`.
pub(crate) enum Mark {
    Stroke(Stroke),
    /// The whole canvas, as far as it is selected.
    Fill(FillPaint),
}

impl From<Stroke> for Mark {
    fn from(s: Stroke) -> Mark {
        Mark::Stroke(s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Painted {
    pub mark: Mark,
    /// Where the layer or the mask was on the canvas. The stroke's points are on the canvas, so when it is
    /// painted again after a move, it has to be from there.
    pub at: [i32; 2],
    /// How large the canvas was, which nothing is painted past. `None`: as large as the opened image.
    pub canvas: Option<[u32; 2]>,
    /// What was selected on it, which it stays inside.
    pub within: Option<Region>,
}

impl Painted {
    /// How large the canvas was that it was painted on, for a document whose file's image is `file` large.
    pub(crate) fn canvas_or(&self, file: [u32; 2]) -> (u32, u32) {
        let [w, h] = self.canvas.unwrap_or(file);
        (w, h)
    }
}

fn same(a: &Arc<Painted>, b: &Arc<Painted>) -> bool {
    Arc::ptr_eq(a, b) || a == b
}

impl Strokes {
    /// On the opened image.
    pub(crate) fn on_image() -> Strokes {
        Strokes { from: Origin::Image, ..Strokes::default() }
    }

    pub(crate) fn placed(from: Placed) -> Strokes {
        Strokes { from: Origin::Placed(Arc::new(from)), ..Strokes::default() }
    }

    pub(crate) fn merged(from: Merged) -> Strokes {
        Strokes { from: Origin::Merged(Arc::new(from)), ..Strokes::default() }
    }

    pub(crate) fn from(&self) -> &Origin {
        &self.from
    }

    pub(crate) fn selected(from: Region) -> Strokes {
        Strokes { from: Origin::Selected(from), ..Strokes::default() }
    }

    /// Whether the engine has to make what is there before the first stroke.
    pub(crate) fn starts_made(&self) -> bool {
        matches!(self.from, Origin::Merged(_) | Origin::Selected(_))
    }

    /// Whether its pixels had to be made, by strokes or before them.
    pub(crate) fn is_made(&self) -> bool {
        !self.is_empty() || self.starts_made()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Without the fills.
    pub fn iter(&self) -> impl Iterator<Item = &Stroke> {
        self.painted().filter_map(|p| if let Mark::Stroke(s) = &p.mark { Some(s) } else { None })
    }

    pub(crate) fn painted(&self) -> impl Iterator<Item = &Painted> {
        self.list.iter().map(|p| &**p)
    }

    pub(crate) fn push(&mut self, painted: Painted) {
        Arc::make_mut(&mut self.list).push(Arc::new(painted));
    }

    pub(crate) fn first(&self, n: usize) -> Strokes {
        if n == self.len() { self.clone() } else { Strokes { from: self.from.clone(), list: Arc::new(self.list[..n].to_vec()) } }
    }

    pub(crate) fn starts_with(&self, o: &Strokes) -> bool {
        // From the end, where two that differ most likely do.
        let strokes = Arc::ptr_eq(&self.list, &o.list)
            || (o.len() <= self.len() && self.list[..o.len()].iter().zip(&*o.list).rev().all(|(a, b)| same(a, b)));
        strokes && self.from == o.from
    }
}

impl PartialEq for Strokes {
    fn eq(&self, o: &Strokes) -> bool {
        self.len() == o.len() && self.starts_with(o)
    }
}

impl std::fmt::Debug for Strokes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Strokes({})", self.len())
    }
}

/// How a mask's tiles take a stroke. Those of an inverted mask are read the other way round, so there the
/// stroke is too: black still hides, and the eraser, which paints black, too.
pub(crate) fn for_mask(mut setup: Setup, inverted: bool) -> Setup {
    if inverted {
        let b = &mut setup.brush;
        if b.mode == Mode::Erase {
            (b.mode, b.color, b.second_color) = (Mode::Paint, [0.0; 3], [0.0; 3]);
        }
        (b.color, b.second_color) = (b.color.map(|v| 1.0 - v), b.second_color.map(|v| 1.0 - v));
        b.set(Setting::Brightness, -b.get(Setting::Brightness));
        for d in b.drives.iter_mut().filter(|d| d.setting == Setting::Brightness) {
            d.curve.0.iter_mut().for_each(|[_, y]| *y = -*y);
        }
    }
    setup
}

/// How a layer whose transparency is locked takes a stroke, or why it cannot.
pub(crate) fn keeping_alpha(mut setup: Setup, e: &Entry) -> Result<Setup, String> {
    if e.alpha_locked {
        setup.brush.mode = match setup.brush.mode {
            Mode::Paint | Mode::Inside => Mode::Inside,
            Mode::Erase | Mode::Behind => {
                let what = "unlock it to erase or to paint behind";
                return Err(format!("the transparency of {} is locked: {what}", e.called()));
            }
        };
    }
    Ok(setup)
}

/// Whether strokes go on this layer's pixels, or why not.
fn paintable(e: &Entry) -> Result<(), String> {
    let what = match e.layer.content {
        Content::Pixels { .. } => return Ok(()),
        Content::Group { .. } => "is a group",
        Content::Fill(_) => "is a fill layer",
        _ => "has no pixels of its own",
    };
    Err(format!("layer {} (`{}`) {what}: paint on another layer", e.layer.id.0, e.name))
}

/// Where a stroke finds the pixels or the mask of a layer, or why it cannot.
fn place(e: &Entry, plane: Plane) -> Result<[i32; 2], String> {
    let what = if plane == Plane::Pixels { "" } else { "the mask of " };
    let name = || format!("{what}layer {} (`{}`)", e.layer.id.0, e.name);
    if e.layer.is_resampled(plane) {
        // Nothing of its own to reset.
        if transform_of(&e.layer, plane) == e.base.of(plane) {
            return Err(format!("{} changed with the whole image, and brushes do not follow that yet: paint on a new layer", name()));
        }
        return Err(format!("{} is scaled, turned or flipped: reset it to paint on it, or paint on another layer", name()));
    }
    e.layer.offset(plane).ok_or_else(|| format!("{} has nothing to paint on", name()))
}

impl Painter<Layers> for Tyrian {
    /// The selected layer, or its mask.
    fn target(&self, layers: &Layers) -> Result<Target, String> {
        let entry = layers.selected().ok_or("there is no layer to paint on")?;
        if layers.selection().len() > 1 {
            return Err("several layers are selected: pick one to paint on".into());
        }
        layers.check_free(entry)?;
        let on_mask = layers.is_on_mask();
        if !on_mask {
            paintable(entry)?;
        }
        place(entry, if on_mask { MASK } else { Plane::Pixels })?;
        // A stroke nobody sees is a mistake. `brush.stroke` itself allows it.
        let mut shown = Some(entry);
        while let Some(e) = shown {
            if !e.layer.visible {
                return Err(format!("layer {} (`{}`) is hidden: show it to paint", e.layer.id.0, e.name));
            }
            shown = e.layer.parent.and_then(|id| layers.entry(id.0));
        }
        if on_mask && !entry.is_masked() {
            return Err(format!("the mask of layer {} (`{}`) is off: switch it on to paint", entry.layer.id.0, entry.name));
        }
        Ok(Target { layer: entry.layer.id.0, mask: on_mask.then_some(0) })
    }

    fn paint(&self, layers: &mut Layers, target: Target, stroke: Stroke) -> Result<(), String> {
        let (canvas, within) = (layers.canvas(), layers.region.clone());
        let painted = |stroke, at| Painted { mark: Mark::Stroke(stroke), at, canvas, within };
        let entry = layers.entry(target.layer).ok_or_else(|| format!("no layer {}", target.layer))?;
        let id = i64::try_from(target.layer).map_err(|_| format!("no layer {}", target.layer))?;
        layers.check_free(entry)?;
        let Some(mask) = target.mask else {
            paintable(entry)?;
            let at = place(entry, Plane::Pixels)?;
            let Stroke { setup, points } = stroke;
            let stroke = Stroke { setup: keeping_alpha(setup, entry)?, points };
            return layers.set(id, |e| e.strokes.push(painted(stroke, at)));
        };
        if !entry.has_mask() || Plane::Mask(mask) != MASK {
            return Err(format!("layer {id} (`{}`) has no mask {mask}", entry.name));
        }
        if stroke.setup.brush.mode == Mode::Behind {
            return Err("a mask has nothing behind it: paint or erase on it".into());
        }
        if stroke.setup.brush.mode == Mode::Inside {
            return Err("a mask has no transparency to keep: paint or erase on it".into());
        }
        let at = place(entry, MASK)?;
        let Stroke { setup, points } = stroke;
        let stroke = Stroke { setup: for_mask(setup, entry.is_mask_inverted()), points };
        layers.set(id, |e| e.mask_strokes.push(painted(stroke, at)))
    }
}

impl Layers {
    /// Puts a colour on a layer or on its mask, over the whole canvas or what is selected of it.
    pub(crate) fn fill(&mut self, id: i64, on_mask: bool, color: Rgba) -> Result<(), String> {
        let (canvas, within) = (self.canvas(), self.region.clone());
        let entry = &self.entries()[self.position(id)?];
        self.check_free(entry)?;
        if color.a == 0 {
            return Err("that colour is see-through: a fill with it changes nothing".into());
        }
        let [r, g, b, opacity] = [color.r, color.g, color.b, color.a].map(|v| f32::from(v) / 255.0);
        let mut paint = FillPaint { color: [r, g, b], opacity, mode: Mode::Paint };
        if on_mask && !entry.has_mask() {
            return Err(format!("{} has no mask", entry.called()));
        }
        if !on_mask {
            paintable(entry)?;
            if entry.alpha_locked {
                paint.mode = Mode::Inside;
            }
        } else if entry.is_mask_inverted() {
            paint.color = paint.color.map(|v| 1.0 - v);
        }
        let at = place(entry, if on_mask { MASK } else { Plane::Pixels })?;
        let painted = Painted { mark: Mark::Fill(paint), at, canvas, within };
        self.set(id, |e| if on_mask { e.mask_strokes.push(painted) } else { e.strokes.push(painted) })
    }
}

/// The pictures of brush tips and grains, by the path a brush names them with. Read again when the file
/// changes.
#[derive(Default)]
pub(crate) struct Pictures(HashMap<String, (Option<SystemTime>, BrushImage)>);

impl Pictures {
    pub(crate) fn of(&mut self, brush: &Brush, images: &dyn Images) -> Result<[Option<BrushImage>; 3], String> {
        let mut out = [const { None }; 3];
        for (to, name) in out.iter_mut().zip(brush.images()) {
            let Some(name) = name else { continue };
            let changed = std::fs::metadata(name).and_then(|m| m.modified()).ok();
            let kept = self.0.get(name).filter(|(then, _)| *then == changed);
            *to = Some(match kept {
                Some((_, image)) => image.clone(),
                None => {
                    let image = read_grey(images, Path::new(name)).map_err(|e| format!("brush image {name}: {e}"))?;
                    self.0.insert(name.into(), (changed, image.clone()));
                    image
                }
            });
        }
        Ok(out)
    }
}

/// White paints and black does not, and neither does what is transparent.
fn read_grey(images: &dyn Images, path: &Path) -> Result<BrushImage, String> {
    let data = images.read(path)?;
    let (width, height) = (data.info.width, data.info.height);
    if width.max(height) > MAX_IMAGE_EDGE {
        return Err(format!("{width} x {height} is too large: at most {MAX_IMAGE_EDGE} pixels each way"));
    }
    let across = width.div_ceil(TILE) as usize;
    let edge = TILE as usize;
    let mut px = vec![0; width as usize * height as usize];
    let mut tile = vec![0; TILE_BYTES];
    for (i, raw) in data.tiles.iter().enumerate() {
        data.to_srgb.convert(raw, &mut tile);
        let (left, top) = (i % across * edge, i / across * edge);
        for (y, row) in px.chunks_exact_mut(width as usize).enumerate().skip(top).take(edge) {
            let from = &tile[(y - top) * edge * 4..][..edge * 4];
            for (out, [r, g, b, a]) in row[left..].iter_mut().zip(from.as_chunks::<4>().0) {
                let grey = 0.2126 * f32::from(*r) + 0.7152 * f32::from(*g) + 0.0722 * f32::from(*b);
                *out = (grey * f32::from(*a) / 255.0).round() as u8;
            }
        }
    }
    Ok(BrushImage { width, height, px: px.into() })
}

/// The tiles of a layer or a mask right after its first so many strokes. They share what did not change. A copy
/// of a layer has the same ones, so only the kind of plane counts.
struct Moment {
    plane: Plane,
    strokes: Strokes,
    tiles: LayerTiles,
    /// What it holds that the moment before it did not.
    bytes: usize,
}

/// The latest moments of a document's layers, so that undo and redo put tiles back instead of painting.
#[derive(Default)]
pub(crate) struct Moments {
    /// Those a saved document came with. They stay, whatever their size: the strokes before them were never
    /// painted here.
    opened: Vec<(Plane, Strokes, LayerTiles)>,
    kept: VecDeque<Moment>,
    bytes: usize,
}

/// How much one document's moments may hold. Going back past them paints the layer's strokes again.
const MAX_MOMENTS: usize = 512 << 20;

impl Moments {
    pub(crate) fn open(&mut self, opened: Vec<(Place, Strokes, LayerTiles)>) {
        self.opened = opened.into_iter().map(|((_, plane), strokes, tiles)| (plane, strokes, tiles)).collect();
    }

    fn all(&self) -> impl Iterator<Item = (Plane, &Strokes, &LayerTiles)> {
        let opened = self.opened.iter().map(|(plane, strokes, tiles)| (*plane, strokes, tiles));
        opened.chain(self.kept.iter().map(|m| (m.plane, &m.strokes, &m.tiles)))
    }

    /// The moments on the way to `strokes` that have fewer of them, latest first: how many, and the tiles.
    pub(crate) fn before(&self, place: Place, strokes: &Strokes) -> Vec<(usize, &LayerTiles)> {
        let earlier = self.all().filter(|(p, s, _)| *p == place.1 && s.is_made() && s.len() < strokes.len() && strokes.starts_with(s));
        let mut out: Vec<_> = earlier.map(|(_, s, tiles)| (s.len(), tiles)).collect();
        out.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
        out
    }

    pub(crate) fn add(&mut self, place: Place, strokes: Strokes, before: &LayerTiles, tiles: LayerTiles) {
        let bytes = changes(before, &tiles).iter().filter_map(|(_, t)| t.as_ref()).map(|t| t.len()).sum();
        self.kept.push_back(Moment { plane: place.1, strokes, tiles, bytes });
        self.bytes += bytes;
        while self.bytes > MAX_MOMENTS && self.kept.len() > 1 {
            self.bytes -= self.kept.pop_front().map_or(0, |m| m.bytes);
        }
    }

    /// The latest moment on the way to `strokes`: how many of them it has, and its tiles.
    pub(crate) fn nearest(&self, place: Place, strokes: &Strokes) -> Option<(usize, &LayerTiles)> {
        let on_the_way = self.all().filter(|(p, s, _)| *p == place.1 && strokes.starts_with(s));
        on_the_way.max_by_key(|(_, s, _)| s.len()).map(|(_, s, tiles)| (s.len(), tiles))
    }
}

/// The edits that turn `have` into `want`.
pub(crate) fn changes(have: &LayerTiles, want: &LayerTiles) -> Vec<TileEdit> {
    let gone = have.keys().filter(|at| !want.contains_key(at)).map(|at| (*at, None));
    let new = want.iter().filter(|(at, t)| !have.get(at).is_some_and(|h| Arc::ptr_eq(h, t))).map(|(at, t)| (*at, Some(t.clone())));
    gone.chain(new).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use brush_model::Point;

    fn at(x: f32, at: [i32; 2], canvas: Option<[u32; 2]>) -> Painted {
        let stroke = Stroke { points: vec![Point::new(x, 0.0, 0.0)], ..Stroke::default() };
        Painted { mark: stroke.into(), at, canvas, within: None }
    }

    fn strokes(xs: &[u8]) -> Strokes {
        let mut out = Strokes::default();
        for x in xs {
            out.push(at(f32::from(*x), [0, 0], None));
        }
        out
    }

    #[test]
    fn strokes_are_compared_by_what_they_are() {
        let a = strokes(&[1, 2, 3]);
        assert_eq!(a, strokes(&[1, 2, 3]));
        assert_ne!(a, strokes(&[1, 2]));
        assert_ne!(a, strokes(&[1, 9, 3]));
        assert!(a.starts_with(&strokes(&[1, 2])) && a.starts_with(&strokes(&[])) && a.starts_with(&a.clone()));
        assert!(!a.starts_with(&strokes(&[2])) && !strokes(&[1, 2]).starts_with(&a));
        assert_eq!((a.first(2), a.first(3)), (strokes(&[1, 2]), a));
        let mut moved = strokes(&[1, 2]);
        moved.push(at(3.0, [4, 0], None));
        assert_ne!(moved, strokes(&[1, 2, 3]), "the same stroke on a layer that was elsewhere");
        let mut cropped = strokes(&[1, 2]);
        cropped.push(at(3.0, [0, 0], Some([5, 5])));
        assert_ne!(cropped, strokes(&[1, 2, 3]), "or on another canvas");
    }

    #[test]
    fn the_oldest_moments_go_first() {
        let tile = |n: usize| -> LayerTiles { [((0, 0), vec![0; n].into())].into() };
        let (none, layer) = (LayerTiles::new(), (LayerId(1), Plane::Pixels));
        let mut m = Moments::default();
        for n in 1..=3 {
            m.add(layer, strokes(&[1, 2, 3]).first(n), &none, tile(MAX_MOMENTS / 5 * 2));
        }
        let len = |m: &Moments, layer, s: &[u8]| m.nearest(layer, &strokes(s)).map(|(n, _)| n);
        assert_eq!(len(&m, layer, &[1]), None, "the first one is gone");
        assert_eq!(len(&m, layer, &[1, 2]), Some(2));
        assert_eq!(len(&m, layer, &[1, 2, 3, 4]), Some(3));
        assert_eq!(len(&m, layer, &[1, 2, 5]), Some(2), "another stroke after an undo");
        assert_eq!(len(&m, (LayerId(2), Plane::Pixels), &[1, 2]), Some(2), "a copy of the layer");
        assert_eq!(len(&m, (LayerId(1), MASK), &[1, 2]), None);
        m.add(layer, strokes(&[7]), &none, tile(MAX_MOMENTS * 2));
        assert_eq!((m.kept.len(), len(&m, layer, &[7])), (1, Some(1)), "the last one stays, however large");
    }

    #[test]
    fn only_tiles_that_differ_are_written() {
        let t = |v: u8| -> Arc<[u8]> { vec![v].into() };
        let (a, b) = (t(1), t(2));
        let have = LayerTiles::from([((0, 0), a.clone()), ((1, 0), b.clone())]);
        let want = LayerTiles::from([((0, 0), a), ((2, 0), b.clone())]);
        assert_eq!(changes(&have, &want), [((1, 0), None), ((2, 0), Some(b))]);
        assert!(changes(&want, &want).is_empty());
    }
}

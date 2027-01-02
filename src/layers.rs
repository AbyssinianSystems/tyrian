// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! A document's layers: what its commands edit and its engine follows. It holds strokes, but no pixels.

use crate::commands::{PASS_THROUGH, blend_name};
use crate::moving::{Base, Change, transform_of};
use crate::painting::Place;
use crate::painting::Strokes;
use crate::selecting::Region;
use abyss_hadal_port_raster::{Content, Graph, Layer, LayerId, MAX_PIXELS, Mask, MaskStep, Plane};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The layer that shows the file the document was opened from.
pub const BACKGROUND: LayerId = LayerId(1);

/// One layer, and what the engine need not know about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    /// As the raster port has it, except that the colour of a fill is sRGB whatever the document's
    /// colours are.
    pub layer: Layer,
    /// What was painted on it, over the picture if it is the opened image. Only a layer of pixels has any.
    pub strokes: Strokes,
    /// What was painted on its mask, as the mask's tiles take it: inverting the mask turns round how they
    /// are read, so strokes made while it is inverted are kept turned round. Empty without a mask.
    pub(crate) mask_strokes: Strokes,
    /// Where changes of the whole image put it.
    pub(crate) base: Base,
    /// It cannot be painted on, changed, merged or deleted, and neither can what is in it if it is a group.
    pub locked: bool,
    /// Paint stays on what is there.
    pub alpha_locked: bool,
}

/// The one mask a layer can have: white everywhere, which shows the layer, until it is painted on.
pub(crate) const MASK: Plane = Plane::Mask(0);

/// The shape of a layer's [`MASK`] is read the other way round.
pub(crate) fn is_mask_inverted(layer: &Layer) -> bool {
    layer.mask.iter().flat_map(|m| &m.steps).any(|s| matches!(s, MaskStep::Shape(s) if s.invert))
}

impl Entry {
    pub(crate) fn new(name: String, layer: Layer) -> Entry {
        let (strokes, mask_strokes) = (Strokes::default(), Strokes::default());
        Entry { name, layer, strokes, mask_strokes, base: Base::default(), locked: false, alpha_locked: false }
    }

    /// What messages call it.
    pub(crate) fn called(&self) -> String {
        format!("{} {} (`{}`)", if self.is_group() { "group" } else { "layer" }, self.layer.id.0, self.name)
    }

    pub fn is_group(&self) -> bool {
        matches!(self.layer.content, Content::Group { .. })
    }

    pub fn has_mask(&self) -> bool {
        self.layer.mask.is_some()
    }

    /// Whether it has a mask that is switched on.
    pub fn is_masked(&self) -> bool {
        self.layer.mask.as_ref().is_some_and(|m| m.enabled)
    }

    /// Whether its mask hides where nothing was painted on it.
    pub fn is_mask_inverted(&self) -> bool {
        is_mask_inverted(&self.layer)
    }

    /// Whether its pixels or its mask are scaled, turned or flipped. The brush does not follow that.
    pub fn is_transformed(&self) -> bool {
        self.layer.planes().any(|plane| self.layer.is_resampled(plane))
    }

    /// Whether it was scaled, turned or flipped on its own, and not only with the whole image.
    fn has_changed_place(&self) -> bool {
        self.layer.planes().any(|plane| transform_of(&self.layer, plane) != self.base.of(plane))
    }

    /// Its blend mode as `tyrian.set_layer_blend` names it.
    pub fn blend_name(&self) -> &'static str {
        match self.layer.content {
            Content::Group { isolated: false } => PASS_THROUGH,
            _ => blend_name(self.layer.blend),
        }
    }
}

/// A layer as a list shows it ([`Layers::rows`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Row<'a> {
    pub entry: &'a Entry,
    /// How many groups it is in.
    pub depth: usize,
}

/// The file a document was opened from, and how large its image is once someone has looked.
#[derive(Debug)]
struct Source {
    path: PathBuf,
    size: OnceLock<[u32; 2]>,
}

impl PartialEq for Source {
    fn eq(&self, o: &Source) -> bool {
        self.path == o.path
    }
}

/// Everything in `entries` that can have strokes, with those it has.
pub(crate) fn places(entries: &[Entry]) -> impl Iterator<Item = (Place, &Strokes)> {
    entries.iter().flat_map(|e| {
        let pixels = matches!(e.layer.content, Content::Pixels { .. }).then_some((Plane::Pixels, &e.strokes));
        let mask = e.has_mask().then_some((MASK, &e.mask_strokes));
        pixels.into_iter().chain(mask).map(|(plane, strokes)| ((e.layer.id, plane), strokes))
    })
}

/// Which layers are selected after one is picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum How {
    /// Only this one.
    Only,
    /// This one too, or no longer if it was.
    Also,
    /// All from the one picked before to this one, as the panel lists them.
    Through,
}

/// The layers and groups of a document. Cheap to clone: the shell does it for every engine request.
#[derive(Clone, Debug, PartialEq)]
pub struct Layers {
    /// Bottom to top among those with the same parent, as in the port's [`Graph`]. Where a group stands
    /// relative to what is in it means nothing.
    pub(crate) entries: Arc<Vec<Entry>>,
    source: Arc<Source>,
    /// How large the canvas is. `None`: as large as the opened image.
    pub(crate) canvas: Option<[u32; 2]>,
    /// What of the canvas is selected, so that paint stays in it. `None`: no selection, all can be painted.
    pub(crate) region: Option<Region>,
    /// The next new layer's id. Undoing an addition gives its id back, so commands that replay the
    /// edits still name the right layers.
    next: u64,
    /// The layer a person works on. No edit reads it, so recipes do not depend on it. `None` only
    /// without layers.
    selected: Option<LayerId>,
    /// Those that are selected besides it.
    also: Vec<LayerId>,
    /// The brush in the window paints on the selected layer's mask. Only while it has one.
    on_mask: bool,
}

impl Layers {
    /// The document the image file `source` opens as.
    pub fn of_image(source: impl Into<PathBuf>) -> Layers {
        let layer = Layer::new(BACKGROUND, Content::pixels([0, 0]));
        let background = Entry { strokes: Strokes::on_image(), ..Entry::new("Background".into(), layer) };
        let source = Arc::new(Source { path: source.into(), size: OnceLock::new() });
        let entries = Arc::new(vec![background]);
        Layers {
            entries,
            source,
            canvas: None,
            region: None,
            next: BACKGROUND.0 + 1,
            selected: Some(BACKGROUND),
            also: vec![],
            on_mask: false,
        }
    }

    /// How large the canvas is, if that was ever changed. If not, it is as large as the opened image.
    pub fn canvas(&self) -> Option<[u32; 2]> {
        self.canvas
    }

    /// How large the canvas is. `look` gets the size of the opened image from its file, if the engine has not
    /// said it yet ([`Layers::opened`]).
    pub(crate) fn size(&self, look: impl FnOnce(&Path) -> Result<[u32; 2], String>) -> Result<[u32; 2], String> {
        match self.canvas.or(self.source.size.get().copied()) {
            Some(size) => Ok(size),
            None => look(&self.source.path).map(|size| *self.source.size.get_or_init(|| size)),
        }
    }

    /// Notes how large the opened image is, for all states of the document.
    pub(crate) fn opened(&self, size: [u32; 2]) {
        self.source.size.get_or_init(|| size);
    }

    /// Makes the canvas `size` large, after `change` to where everything is on it.
    pub(crate) fn change_image(&mut self, size: [f64; 2], change: Change) -> Result<(), String> {
        let [w, h] = size;
        if w < 1.0 || h < 1.0 || w * h > MAX_PIXELS as f64 {
            let most = MAX_PIXELS / 1_000_000;
            return Err(format!("the image cannot be {w} x {h}: it has at least one pixel and at most {most} megapixels"));
        }
        let mut done = Ok(());
        self.change(|entries| done = entries.iter_mut().try_for_each(|e| change.apply(&mut e.layer, &mut e.base, true).map(drop)))?;
        done?;
        // It does not follow the picture.
        self.region = None;
        self.canvas = Some(size.map(|v| v as u32));
        Ok(())
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn entry(&self, id: u64) -> Option<&Entry> {
        self.entries.iter().find(|e| e.layer.id.0 == id)
    }

    /// The layer a person works on, in the window. An edit names its layer itself.
    pub fn selected(&self) -> Option<&Entry> {
        self.selected.and_then(|id| self.entry(id.0))
    }

    /// All that is selected, from the top down.
    pub fn selection(&self) -> Vec<&Entry> {
        if self.also.is_empty() {
            return self.selected().into_iter().collect();
        }
        self.rows().into_iter().map(|r| r.entry).filter(|e| self.is_selected(e)).collect()
    }

    pub fn is_selected(&self, e: &Entry) -> bool {
        self.selected == Some(e.layer.id) || self.also.contains(&e.layer.id)
    }

    /// Whether the brush in the window paints on the selected layer's mask, not on its pixels.
    pub fn is_on_mask(&self) -> bool {
        self.on_mask
    }

    /// Everything that can have strokes, with those it has.
    pub(crate) fn places(&self) -> impl Iterator<Item = (Place, &Strokes)> {
        places(&self.entries)
    }

    /// Every layer from the top down, each group right before what is in it.
    pub fn rows(&self) -> Vec<Row<'_>> {
        fn add<'a>(within: &HashMap<Option<LayerId>, Vec<&'a Entry>>, parent: Option<LayerId>, depth: usize, out: &mut Vec<Row<'a>>) {
            for entry in within.get(&parent).into_iter().flatten().rev() {
                out.push(Row { entry, depth });
                if entry.is_group() {
                    add(within, Some(entry.layer.id), depth + 1, out);
                }
            }
        }
        let mut within: HashMap<_, Vec<&Entry>> = HashMap::new();
        for entry in self.entries.iter() {
            within.entry(entry.layer.parent).or_default().push(entry);
        }
        let mut out = Vec::with_capacity(self.entries.len());
        add(&within, None, 0, &mut out);
        out
    }

    pub fn graph(&self) -> Graph {
        Graph { layers: self.entries.iter().map(|e| e.layer.clone()).collect() }
    }

    /// Picks a layer, and whether the brush paints on its mask.
    pub(crate) fn select(&mut self, id: i64, on_mask: bool, how: How) -> Result<(), String> {
        let at = if on_mask { self.masked(id)? } else { self.position(id)? };
        let id = self.entries[at].layer.id;
        let Some(now) = self.selected.filter(|_| how != How::Only) else {
            self.pick(id);
            self.on_mask = on_mask;
            return Ok(());
        };
        if on_mask {
            return Err("a mask is picked by itself, without other layers".into());
        }
        if how == How::Through {
            let rows: Vec<LayerId> = self.rows().iter().map(|r| r.entry.layer.id).collect();
            let row = |id| rows.iter().position(|r| *r == id).ok_or("it is not in the list");
            let (a, b) = (row(now)?, row(id)?);
            self.also = rows[a.min(b)..=a.max(b)].iter().copied().filter(|r| *r != now).collect();
        } else if id == now {
            // Something stays selected.
            if let Some(next) = self.also.pop() {
                (self.selected, self.on_mask) = (Some(next), false);
            }
        } else if let Some(i) = self.also.iter().position(|a| *a == id) {
            self.also.remove(i);
        } else {
            self.also.push(now);
            (self.selected, self.on_mask) = (Some(id), false);
        }
        Ok(())
    }

    /// Selects one layer alone.
    pub(crate) fn pick(&mut self, id: LayerId) {
        (self.selected, self.on_mask) = (Some(id), false);
        self.also.clear();
    }

    /// Gives a layer a mask that hides nothing yet, and picks it to paint on.
    pub(crate) fn add_mask(&mut self, id: i64) -> Result<(), String> {
        let at = self.free(id)?;
        if self.entries[at].has_mask() {
            return Err(format!("layer {id} (`{}`) has a mask already", self.entries[at].name));
        }
        self.change(|entries| entries[at].layer.mask = Some(Mask::plain([0, 0], 1.0)))?;
        self.select(id, true, How::Only)
    }

    pub(crate) fn remove_mask(&mut self, id: i64) -> Result<(), String> {
        self.free(id)?;
        let at = self.masked(id)?;
        self.change(|entries| {
            let e = &mut entries[at];
            (e.layer.mask, e.mask_strokes, e.base.mask) = (None, Strokes::default(), None);
        })?;
        self.on_mask &= self.selected != Some(self.entries[at].layer.id);
        Ok(())
    }

    /// Changes a layer's mask in place.
    pub(crate) fn set_mask(&mut self, id: i64, f: impl FnOnce(&mut Mask)) -> Result<(), String> {
        self.free(id)?;
        let at = self.masked(id)?;
        self.change(|entries| f(entries[at].layer.mask.as_mut().expect("it has one")))
    }

    /// Where a layer that has a mask is.
    fn masked(&self, id: i64) -> Result<usize, String> {
        let at = self.position(id)?;
        let e = &self.entries[at];
        if e.has_mask() { Ok(at) } else { Err(format!("layer {id} (`{}`) has no mask", e.name)) }
    }

    /// Adds a layer where [`Layers::slot`] says, selects it and returns its id. Without a name it is
    /// called after its id.
    pub(crate) fn add(&mut self, content: Content, name: &str, above: i64, group: i64) -> Result<u64, String> {
        let (at, parent) = self.slot(above, group)?;
        let id = self.next;
        let kind = if matches!(content, Content::Group { .. }) { "Group" } else { "Layer" };
        let name = if name.is_empty() { format!("{kind} {id}") } else { name.into() };
        self.change(|entries| {
            let layer = Layer { parent, ..Layer::new(LayerId(id), content) };
            entries.insert(at, Entry::new(name, layer));
        })?;
        self.next += 1;
        self.pick(LayerId(id));
        Ok(id)
    }

    /// Puts a copy of a layer, or of a group with everything in it, above it, and selects the copy.
    pub(crate) fn duplicate(&mut self, id: i64, name: &str) -> Result<(), String> {
        let at = self.position(id)?;
        let top = &self.entries[at];
        let (old, parent) = (top.layer.id, top.layer.parent);
        self.check_open(parent)?;
        let name = if name.is_empty() { format!("{} copy", top.name) } else { name.into() };
        let within = self.within(old);
        let mut copies: Vec<Entry> = self.entries.iter().filter(|e| within.contains(&e.layer.id)).cloned().collect();
        // The copy itself gets the first number.
        let order = std::iter::once(old).chain(copies.iter().map(|e| e.layer.id).filter(|e| *e != old));
        let new: HashMap<LayerId, LayerId> = order.zip(self.next..).map(|(old, new)| (old, LayerId(new))).collect();
        for e in &mut copies {
            if e.layer.id == old {
                (e.name, e.locked) = (name.clone(), false);
            } else {
                e.layer.parent = e.layer.parent.map(|p| new[&p]);
            }
            e.layer.id = new[&e.layer.id];
        }
        // Above what is clipped to it, or that would be clipped to the copy.
        let above = (at + 1..self.entries.len()).filter(|i| self.entries[*i].layer.parent == parent);
        let clipped = above.take_while(|i| !top.layer.clip && self.entries[*i].layer.clip).last();
        let to = clipped.unwrap_or(at) + 1;
        let count = copies.len() as u64;
        self.change(|entries| drop(entries.splice(to..to, copies)))?;
        self.next += count;
        self.pick(new[&old]);
        Ok(())
    }

    /// Takes out layers, and with a group everything in it. If the selected one goes, the layer below is
    /// selected, or else the one above, or else the group they were in.
    pub(crate) fn remove(&mut self, ids: &[i64]) -> Result<(), String> {
        let units = self.tops(ids)?;
        units.iter().try_for_each(|at| self.check_free_within(*at))?;
        let gone: HashSet<LayerId> = units.iter().flat_map(|at| self.within(self.entries[*at].layer.id)).collect();
        let at = units[0];
        let parent = self.entries[at].layer.parent;
        let sibling = |e: &&Entry| e.layer.parent == parent && !gone.contains(&e.layer.id);
        let below = self.entries[..at].iter().rfind(sibling);
        let next = below.or_else(|| self.entries[at + 1..].iter().find(sibling)).map(|e| e.layer.id).or(parent);
        self.change(|entries| entries.retain(|e| !gone.contains(&e.layer.id)))?;
        self.also.retain(|id| !gone.contains(id));
        if self.selected.is_some_and(|s| gone.contains(&s)) {
            (self.selected, self.on_mask) = (self.also.pop().or(next), false);
        }
        Ok(())
    }

    /// Moves layers, or groups with everything in them, to where [`Layers::slot`] says. They stay in the order
    /// they have.
    pub(crate) fn reorder(&mut self, ids: &[i64], above: i64, group: i64) -> Result<(), String> {
        let units = self.tops(ids)?;
        if let ([id], true) = (ids, ids.contains(&above)) {
            return Err(format!("layer {id} cannot go above itself"));
        }
        let (_, parent) = self.slot(above, group)?;
        let moved: Vec<LayerId> = units.iter().map(|at| self.entries[*at].layer.id).collect();
        for at in &units {
            self.check_open(self.entries[*at].layer.parent)?;
        }
        if let Some(id) = moved.iter().find(|id| self.is_within(parent, **id)) {
            return Err(format!("group {} cannot go inside itself", id.0));
        }
        // Above the nearest one that stays.
        let from = if above > 0 { self.position(above)? + 1 } else { 0 };
        let stays = self.entries[..from].iter().rfind(|e| e.layer.parent == parent && !moved.contains(&e.layer.id)).map(|e| e.layer.id);
        self.change(|entries| {
            let mut going = Vec::with_capacity(moved.len());
            for id in &moved {
                let at = entries.iter().position(|e| e.layer.id == *id).expect("it was there");
                let mut entry = entries.remove(at);
                entry.layer.parent = parent;
                going.push(entry);
            }
            let to = match above {
                -1 => entries.len(),
                _ => stays.and_then(|id| entries.iter().position(|e| e.layer.id == id)).map_or(0, |at| at + 1),
            };
            entries.splice(to..to, going);
        })
    }

    /// Puts layers in a new group, where the topmost of them is, and selects it.
    pub(crate) fn group(&mut self, ids: &[i64], name: &str) -> Result<(), String> {
        let units = self.tops(ids)?;
        for at in &units {
            self.check_open(self.entries[*at].layer.parent)?;
        }
        let moved: Vec<LayerId> = units.iter().map(|at| self.entries[*at].layer.id).collect();
        let top = &self.entries[units[units.len() - 1]].layer;
        let (top, parent) = (top.id, top.parent);
        let id = LayerId(self.next);
        let name = if name.is_empty() { format!("Group {}", id.0) } else { name.into() };
        self.change(|entries| {
            let group = Layer { parent, ..Layer::new(id, Content::Group { isolated: false }) };
            let at = entries.iter().position(|e| e.layer.id == top).expect("it is there");
            entries.insert(at + 1, Entry::new(name, group));
            for m in &moved {
                // One after the other to the end, so that they keep their order.
                let at = entries.iter().position(|e| e.layer.id == *m).expect("it is there");
                let mut entry = entries.remove(at);
                entry.layer.parent = Some(id);
                entries.push(entry);
            }
        })?;
        self.next += 1;
        self.pick(id);
        Ok(())
    }

    /// Where the layers `ids` are, from the bottom up as the panel lists them, without those that are in
    /// another one of them.
    pub(crate) fn tops(&self, ids: &[i64]) -> Result<Vec<usize>, String> {
        let named: Vec<LayerId> = ids.iter().map(|id| Ok(self.entries[self.position(*id)?].layer.id)).collect::<Result<_, String>>()?;
        if let [id] = ids {
            return Ok(vec![self.position(*id)?]);
        }
        let above = |e: &Entry| named.iter().any(|n| self.is_within(e.layer.parent, *n));
        let rows = self.rows();
        let tops = rows.iter().rev().filter(|r| named.contains(&r.entry.layer.id) && !above(r.entry));
        let tops: Vec<usize> = tops.map(|r| self.position(r.entry.layer.id.0 as i64)).collect::<Result<_, _>>()?;
        if tops.is_empty() { Err("name at least one layer".into()) } else { Ok(tops) }
    }

    /// A layer, and all that is in it.
    pub(crate) fn within(&self, id: LayerId) -> HashSet<LayerId> {
        self.entries.iter().map(|e| e.layer.id).filter(|e| self.is_within(Some(*e), id)).collect()
    }

    /// Whether a layer can be changed: it is not locked, nor any group it is in.
    pub(crate) fn check_free(&self, e: &Entry) -> Result<(), String> {
        if e.locked { Err(format!("{} is locked: unlock it first", e.called())) } else { self.check_open(e.layer.parent) }
    }

    /// Whether layers can go into and out of a group, or the document.
    fn check_open(&self, group: Option<LayerId>) -> Result<(), String> {
        match group.and_then(|id| self.entry(id.0)) {
            Some(e) => self.check_free(e),
            None => Ok(()),
        }
    }

    /// Whether the layer at `at` can be changed with all that is in it.
    pub(crate) fn check_free_within(&self, at: usize) -> Result<(), String> {
        let e = &self.entries[at];
        self.check_free(e)?;
        if !e.is_group() {
            return Ok(());
        }
        let within = self.within(e.layer.id);
        self.entries.iter().filter(|e| within.contains(&e.layer.id)).try_for_each(|e| self.check_free(e))
    }

    /// Where a layer is that can be changed.
    fn free(&self, id: i64) -> Result<usize, String> {
        let at = self.position(id)?;
        self.check_free(&self.entries[at]).map(|()| at)
    }

    /// Whether `layer` is `group` or somewhere in it.
    fn is_within(&self, mut layer: Option<LayerId>, group: LayerId) -> bool {
        while let Some(id) = layer {
            if id == group {
                return true;
            }
            layer = self.entry(id.0).and_then(|e| e.layer.parent);
        }
        false
    }

    /// Changes where layers are on the canvas, and their masks with them. A group takes everything in it along.
    pub(crate) fn transform(&mut self, ids: &[i64], change: Change) -> Result<(), String> {
        let units = self.tops(ids)?;
        units.iter().try_for_each(|at| self.check_free_within(*at))?;
        let within: HashSet<LayerId> = units.iter().flat_map(|at| self.within(self.entries[*at].layer.id)).collect();
        let entry = &self.entries[units[0]];
        if matches!(change, Change::Reset) && !self.entries.iter().any(|e| within.contains(&e.layer.id) && e.has_changed_place()) {
            return Err(format!("{} is not scaled, turned or flipped", entry.called()));
        }
        let nothing = match entry.layer.content {
            _ if units.len() > 1 => "none of these layers can move: each is one colour everywhere, or empty".into(),
            Content::Group { .. } => format!("{} has nothing in it that can move", entry.called()),
            _ => format!("{} is one colour everywhere, so it cannot move", entry.called()),
        };
        let mut done = Ok(false);
        self.change(|entries| {
            let entries = entries.iter_mut().filter(|e| within.contains(&e.layer.id));
            done = entries.map(|e| change.apply(&mut e.layer, &mut e.base, false)).try_fold(false, |any, one| one.map(|one| any | one));
        })?;
        if done? { Ok(()) } else { Err(nothing) }
    }

    /// Changes how a layer looks, unless it is locked.
    pub(crate) fn look(&mut self, id: i64, f: impl FnOnce(&mut Entry)) -> Result<(), String> {
        self.free(id)?;
        self.set(id, f)
    }

    /// Shows or hides layers.
    pub(crate) fn show(&mut self, ids: &[i64], visible: bool) -> Result<(), String> {
        let at: Vec<usize> = ids.iter().map(|id| self.position(*id)).collect::<Result<_, _>>()?;
        self.change(|entries| at.iter().for_each(|at| entries[*at].layer.visible = visible))
    }

    pub(crate) fn lock_alpha(&mut self, id: i64, locked: bool) -> Result<(), String> {
        let e = &self.entries[self.free(id)?];
        if locked && !matches!(e.layer.content, Content::Pixels { .. }) {
            return Err(format!("{} has no pixels of its own, so no transparency to lock", e.called()));
        }
        self.set(id, |e| e.alpha_locked = locked)
    }

    /// Changes one layer in place.
    pub(crate) fn set(&mut self, id: i64, f: impl FnOnce(&mut Entry)) -> Result<(), String> {
        let at = self.position(id)?;
        self.change(|entries| f(&mut entries[at]))
    }

    /// Runs `f` on a copy and keeps it only if the port would take the result, so a refused command
    /// changes nothing.
    pub(crate) fn change(&mut self, f: impl FnOnce(&mut Vec<Entry>)) -> Result<(), String> {
        let mut next = Layers { entries: Arc::new(self.entries.to_vec()), ..self.clone() };
        f(Arc::make_mut(&mut next.entries));
        // The port would refuse this too, but it names layers by id only.
        let mut bases = HashMap::new();
        for e in next.entries.iter() {
            if !e.layer.clip {
                bases.insert(e.layer.parent, e);
                continue;
            }
            let clipped = format!("layer {} (`{}`) is clipped", e.layer.id.0, e.name);
            match bases.get(&e.layer.parent) {
                None => return Err(format!("{clipped}, so it needs a layer below it")),
                Some(base) if matches!(base.layer.content, Content::Group { isolated: false }) => {
                    return Err(format!("{clipped}, and group {} (`{}`) below it is pass-through", base.layer.id.0, base.name));
                }
                Some(_) => {}
            }
        }
        next.graph().validate().map_err(|e| e.to_string())?;
        *self = next;
        Ok(())
    }

    pub(crate) fn position(&self, id: i64) -> Result<usize, String> {
        let found = self.entries.iter().position(|e| i64::try_from(e.layer.id.0) == Ok(id));
        found.ok_or_else(|| format!("no layer {id}"))
    }

    /// Where a layer right above layer `above` goes, and the group that puts it in: that of `above`.
    /// An `above` of 0 is the bottom of `group` and -1 its top, and a `group` of 0 is the document.
    fn slot(&self, above: i64, group: i64) -> Result<(usize, Option<LayerId>), String> {
        let parent = match group {
            0 => None,
            id => {
                let e = &self.entries[self.position(id)?];
                if !e.is_group() {
                    return Err(format!("layer {id} (`{}`) is not a group", e.name));
                }
                Some(e.layer.id)
            }
        };
        self.check_open(parent)?;
        match above {
            0 => Ok((0, parent)),
            -1 => Ok((self.entries.len(), parent)),
            id => {
                let at = self.position(id)?;
                let beside = self.entries[at].layer.parent;
                if parent.is_some() && parent != beside {
                    return Err(format!("layer {id} is not directly in group {group}"));
                }
                self.check_open(beside)?;
                Ok((at + 1, beside))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(l: &Layers) -> Vec<u64> {
        l.entries().iter().map(|e| e.layer.id.0).collect()
    }

    fn three() -> Layers {
        let mut l = Layers::of_image("a.png");
        l.add(Content::pixels([0, 0]), "", -1, 0).unwrap();
        l.add(Content::pixels([0, 0]), "Top", -1, 0).unwrap();
        l
    }

    #[test]
    fn layers_go_where_they_are_put() {
        let l = three();
        assert_eq!(ids(&l), [1, 2, 3]);
        assert_eq!((l.entry(2).unwrap().name.as_str(), l.entry(3).unwrap().name.as_str()), ("Layer 2", "Top"));
        for (id, above, want) in [(1, -1, [2, 3, 1]), (3, 0, [3, 1, 2]), (3, 1, [1, 3, 2]), (1, 2, [2, 1, 3]), (2, 1, [1, 2, 3])] {
            let mut l = l.clone();
            l.reorder(&[id], above, 0).unwrap();
            assert_eq!(ids(&l), want, "{id} above {above}");
        }
        let mut l = l;
        assert_eq!(l.add(Content::pixels([0, 0]), "", 1, 0).unwrap(), 4);
        assert_eq!(ids(&l), [1, 4, 2, 3]);
    }

    #[test]
    fn what_the_port_would_refuse_changes_nothing() {
        let mut l = three();
        l.set(2, |e| e.layer.clip = true).unwrap();
        let before = l.clone();
        for refused in [
            l.clone().remove(&[1]),
            l.clone().reorder(&[2], 0, 0),
            l.clone().reorder(&[1], -1, 0),
            l.clone().set(1, |e| e.layer.clip = true),
        ] {
            assert!(refused.unwrap_err().contains("is clipped, so it needs a layer below it"));
        }
        assert!(l.set(3, |e| e.layer.opacity = 2.0).unwrap_err().contains("opacity"));
        assert_eq!(l.remove(&[9]).unwrap_err(), "no layer 9");
        assert_eq!(l.reorder(&[3], 3, 0).unwrap_err(), "layer 3 cannot go above itself");
        assert!(l.add(Content::pixels([0, 0]), "", 9, 0).is_err());
        assert_eq!(l, before);
    }

    /// The rows as text, top to bottom, indented by group.
    fn tree(l: &Layers) -> Vec<String> {
        l.rows().iter().map(|r| format!("{}{}", " ".repeat(r.depth), r.entry.layer.id.0)).collect()
    }

    const GROUP: Content = Content::Group { isolated: false };

    /// Top to bottom: 3, group 4 with 2 and group 5 (with 6) in it, 1.
    fn grouped() -> Layers {
        let mut l = three();
        assert_eq!(l.add(GROUP, "", 1, 0).unwrap(), 4);
        l.add(GROUP, "Inner", -1, 4).unwrap();
        l.reorder(&[2], -1, 4).unwrap();
        l.add(Content::pixels([0, 0]), "", 0, 5).unwrap();
        l
    }

    #[test]
    fn groups_hold_layers_and_groups() {
        let l = grouped();
        assert_eq!(tree(&l), ["3", "4", " 2", " 5", "  6", "1"]);
        assert_eq!((l.entry(4).unwrap().name.as_str(), l.entry(6).unwrap().name.as_str()), ("Group 4", "Layer 6"));
        for (id, above, group, want) in [
            // `above` a layer in a group goes into that group.
            (3, 5, 0, ["4", " 2", " 3", " 5", "  6", "1"]),
            (3, 0, 4, ["4", " 2", " 5", "  6", " 3", "1"]),
            (6, -1, 0, ["6", "3", "4", " 2", " 5", "1"]),
            (6, 1, 0, ["3", "4", " 2", " 5", "6", "1"]),
            // A group takes along what is in it.
            (4, -1, 0, ["4", " 2", " 5", "  6", "3", "1"]),
            (5, 0, 0, ["3", "4", " 2", "1", "5", " 6"]),
        ] {
            let mut l = l.clone();
            l.reorder(&[id], above, group).unwrap();
            assert_eq!(tree(&l), want, "{id} above {above} in {group}");
        }
        for (id, above, group, why) in [
            (4, -1, 5, "group 4 cannot go inside itself"),
            (4, 2, 0, "group 4 cannot go inside itself"),
            (4, -1, 4, "group 4 cannot go inside itself"),
            (3, -1, 1, "layer 1 (`Background`) is not a group"),
            (3, 1, 4, "layer 1 is not directly in group 4"),
        ] {
            assert_eq!(l.clone().reorder(&[id], above, group).unwrap_err(), why);
        }
    }

    #[test]
    fn a_group_goes_with_everything_in_it() {
        let mut l = grouped();
        l.remove(&[4]).unwrap();
        assert_eq!((tree(&l), l.next), (vec!["3".to_string(), "1".into()], 7));
    }

    #[test]
    fn clipping_stays_within_a_group() {
        let mut l = grouped();
        assert!(l.set(6, |e| e.layer.clip = true).unwrap_err().contains("layer 6 (`Layer 6`) is clipped"));
        assert!(l.set(3, |e| e.layer.clip = true).unwrap_err().ends_with("and group 4 (`Group 4`) below it is pass-through"));
        l.reorder(&[3], 6, 0).unwrap();
        l.set(3, |e| e.layer.clip = true).unwrap();
        assert!(l.reorder(&[6], -1, 0).unwrap_err().contains("layer 3 (`Top`) is clipped"));
    }

    #[test]
    fn something_is_selected_while_there_are_layers() {
        let selected = |l: &Layers| l.selected().map(|e| e.layer.id.0);
        let mut l = grouped();
        assert_eq!(selected(&l), Some(6), "the last one added");
        assert_eq!(l.select(9, false, How::Only).unwrap_err(), "no layer 9");
        l.remove(&[3]).unwrap();
        assert_eq!(selected(&l), Some(6), "another one went");
        l.remove(&[6]).unwrap();
        assert_eq!(selected(&l), Some(5), "the group it was in");
        l.remove(&[5]).unwrap();
        assert_eq!(selected(&l), Some(2), "the one above");
        l.remove(&[4]).unwrap();
        assert_eq!(selected(&l), Some(1), "the one below its group");
        l.remove(&[1]).unwrap();
        assert_eq!((selected(&l), l.rows().len()), (None, 0));
    }
}

// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! A document's layers: what its commands edit and its engine follows. It holds strokes, but no pixels.

use crate::commands::{PASS_THROUGH, blend_name};
use crate::moving::{Base, Change, transform_of};
use crate::painting::Place;
use crate::painting::Strokes;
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
}

/// The one mask a layer can have: white everywhere, which shows the layer, until it is painted on.
pub(crate) const MASK: Plane = Plane::Mask(0);

/// The shape of a layer's [`MASK`] is read the other way round.
pub(crate) fn is_mask_inverted(layer: &Layer) -> bool {
    layer.mask.iter().flat_map(|m| &m.steps).any(|s| matches!(s, MaskStep::Shape(s) if s.invert))
}

impl Entry {
    fn new(name: String, layer: Layer) -> Entry {
        Entry { name, layer, strokes: Strokes::default(), mask_strokes: Strokes::default(), base: Base::default() }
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

/// The layers and groups of a document. Cheap to clone: the shell does it for every engine request.
#[derive(Clone, Debug, PartialEq)]
pub struct Layers {
    /// Bottom to top among those with the same parent, as in the port's [`Graph`]. Where a group stands
    /// relative to what is in it means nothing.
    entries: Arc<Vec<Entry>>,
    source: Arc<Source>,
    /// How large the canvas is. `None`: as large as the opened image.
    canvas: Option<[u32; 2]>,
    /// The next new layer's id. Undoing an addition gives its id back, so commands that replay the
    /// edits still name the right layers.
    next: u64,
    /// The layer a person works on. No edit reads it, so recipes do not depend on it. `None` only
    /// without layers.
    selected: Option<LayerId>,
    /// The brush in the window paints on the selected layer's mask. Only while it has one.
    on_mask: bool,
}

impl Layers {
    /// The document the image file `source` opens as.
    pub fn of_image(source: impl Into<PathBuf>) -> Layers {
        let background = Entry::new("Background".into(), Layer::new(BACKGROUND, Content::pixels([0, 0])));
        let source = Arc::new(Source { path: source.into(), size: OnceLock::new() });
        let entries = Arc::new(vec![background]);
        Layers { entries, source, canvas: None, next: BACKGROUND.0 + 1, selected: Some(BACKGROUND), on_mask: false }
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

    /// Whether the brush in the window paints on the selected layer's mask, not on its pixels.
    pub fn is_on_mask(&self) -> bool {
        self.on_mask
    }

    /// Everything that can have strokes, with those it has.
    pub(crate) fn places(&self) -> impl Iterator<Item = (Place, &Strokes)> {
        self.entries.iter().flat_map(|e| {
            let pixels = matches!(e.layer.content, Content::Pixels { .. }).then_some((Plane::Pixels, &e.strokes));
            let mask = e.has_mask().then_some((MASK, &e.mask_strokes));
            pixels.into_iter().chain(mask).map(|(plane, strokes)| ((e.layer.id, plane), strokes))
        })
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
    pub(crate) fn select(&mut self, id: i64, on_mask: bool) -> Result<(), String> {
        let at = if on_mask { self.masked(id)? } else { self.position(id)? };
        (self.selected, self.on_mask) = (Some(self.entries[at].layer.id), on_mask);
        Ok(())
    }

    /// Gives a layer a mask that hides nothing yet, and picks it to paint on.
    pub(crate) fn add_mask(&mut self, id: i64) -> Result<(), String> {
        let at = self.position(id)?;
        if self.entries[at].has_mask() {
            return Err(format!("layer {id} (`{}`) has a mask already", self.entries[at].name));
        }
        self.change(|entries| entries[at].layer.mask = Some(Mask::plain([0, 0], 1.0)))?;
        self.select(id, true)
    }

    pub(crate) fn remove_mask(&mut self, id: i64) -> Result<(), String> {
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
        (self.selected, self.on_mask) = (Some(LayerId(id)), false);
        Ok(id)
    }

    /// Takes out a layer, and with a group everything in it. If the selected one goes, the layer below
    /// is selected, or else the one above, or else the group they were in.
    pub(crate) fn remove(&mut self, id: i64) -> Result<(), String> {
        let at = self.position(id)?;
        let Layer { id, parent, .. } = self.entries[at].layer;
        let sibling = |e: &&Entry| e.layer.parent == parent;
        let below = self.entries[..at].iter().rfind(sibling);
        let next = below.or_else(|| self.entries[at + 1..].iter().find(sibling)).map(|e| e.layer.id).or(parent);
        let gone: HashSet<LayerId> = self.entries.iter().map(|e| e.layer.id).filter(|e| self.is_within(Some(*e), id)).collect();
        self.change(|entries| entries.retain(|e| !gone.contains(&e.layer.id)))?;
        if self.selected.is_some_and(|s| gone.contains(&s)) {
            (self.selected, self.on_mask) = (next, false);
        }
        Ok(())
    }

    /// Moves a layer, or a group with everything in it, to where [`Layers::slot`] says.
    pub(crate) fn reorder(&mut self, id: i64, above: i64, group: i64) -> Result<(), String> {
        let from = self.position(id)?;
        if id == above {
            return Err(format!("layer {id} cannot go above itself"));
        }
        let (to, parent) = self.slot(above, group)?;
        if self.is_within(parent, self.entries[from].layer.id) {
            return Err(format!("group {id} cannot go inside itself"));
        }
        self.change(|entries| {
            let mut entry = entries.remove(from);
            entry.layer.parent = parent;
            entries.insert(if to > from { to - 1 } else { to }, entry);
        })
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

    /// Changes where a layer is on the canvas, and its mask with it. A group takes everything in it along.
    pub(crate) fn transform(&mut self, id: i64, change: Change) -> Result<(), String> {
        let entry = &self.entries[self.position(id)?];
        let within: HashSet<LayerId> =
            self.entries.iter().map(|e| e.layer.id).filter(|e| self.is_within(Some(*e), entry.layer.id)).collect();
        if matches!(change, Change::Reset) && !self.entries.iter().any(|e| within.contains(&e.layer.id) && e.has_changed_place()) {
            return Err(format!("layer {id} (`{}`) is not scaled, turned or flipped", entry.name));
        }
        let nothing = match entry.layer.content {
            Content::Group { .. } => "has nothing in it that can move",
            _ => "is one colour everywhere, so it cannot move",
        };
        let nothing = format!("layer {id} (`{}`) {nothing}", entry.name);
        let mut done = Ok(false);
        self.change(|entries| {
            let entries = entries.iter_mut().filter(|e| within.contains(&e.layer.id));
            done = entries.map(|e| change.apply(&mut e.layer, &mut e.base, false)).try_fold(false, |any, one| one.map(|one| any | one));
        })?;
        if done? { Ok(()) } else { Err(nothing) }
    }

    /// Changes one layer in place.
    pub(crate) fn set(&mut self, id: i64, f: impl FnOnce(&mut Entry)) -> Result<(), String> {
        let at = self.position(id)?;
        self.change(|entries| f(&mut entries[at]))
    }

    /// Runs `f` on a copy and keeps it only if the port would take the result, so a refused command
    /// changes nothing.
    fn change(&mut self, f: impl FnOnce(&mut Vec<Entry>)) -> Result<(), String> {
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

    fn position(&self, id: i64) -> Result<usize, String> {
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
        match above {
            0 => Ok((0, parent)),
            -1 => Ok((self.entries.len(), parent)),
            id => {
                let at = self.position(id)?;
                let beside = self.entries[at].layer.parent;
                if parent.is_some() && parent != beside {
                    return Err(format!("layer {id} is not directly in group {group}"));
                }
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
            l.reorder(id, above, 0).unwrap();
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
        for refused in
            [l.clone().remove(1), l.clone().reorder(2, 0, 0), l.clone().reorder(1, -1, 0), l.clone().set(1, |e| e.layer.clip = true)]
        {
            assert!(refused.unwrap_err().contains("is clipped, so it needs a layer below it"));
        }
        assert!(l.set(3, |e| e.layer.opacity = 2.0).unwrap_err().contains("opacity"));
        assert_eq!(l.remove(9).unwrap_err(), "no layer 9");
        assert_eq!(l.reorder(3, 3, 0).unwrap_err(), "layer 3 cannot go above itself");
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
        l.reorder(2, -1, 4).unwrap();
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
            l.reorder(id, above, group).unwrap();
            assert_eq!(tree(&l), want, "{id} above {above} in {group}");
        }
        for (id, above, group, why) in [
            (4, -1, 5, "group 4 cannot go inside itself"),
            (4, 2, 0, "group 4 cannot go inside itself"),
            (4, -1, 4, "group 4 cannot go inside itself"),
            (3, -1, 1, "layer 1 (`Background`) is not a group"),
            (3, 1, 4, "layer 1 is not directly in group 4"),
        ] {
            assert_eq!(l.clone().reorder(id, above, group).unwrap_err(), why);
        }
    }

    #[test]
    fn a_group_goes_with_everything_in_it() {
        let mut l = grouped();
        l.remove(4).unwrap();
        assert_eq!((tree(&l), l.next), (vec!["3".to_string(), "1".into()], 7));
    }

    #[test]
    fn clipping_stays_within_a_group() {
        let mut l = grouped();
        assert!(l.set(6, |e| e.layer.clip = true).unwrap_err().contains("layer 6 (`Layer 6`) is clipped"));
        assert!(l.set(3, |e| e.layer.clip = true).unwrap_err().ends_with("and group 4 (`Group 4`) below it is pass-through"));
        l.reorder(3, 6, 0).unwrap();
        l.set(3, |e| e.layer.clip = true).unwrap();
        assert!(l.reorder(6, -1, 0).unwrap_err().contains("layer 3 (`Top`) is clipped"));
    }

    #[test]
    fn something_is_selected_while_there_are_layers() {
        let selected = |l: &Layers| l.selected().map(|e| e.layer.id.0);
        let mut l = grouped();
        assert_eq!(selected(&l), Some(6), "the last one added");
        assert_eq!(l.select(9, false).unwrap_err(), "no layer 9");
        l.remove(3).unwrap();
        assert_eq!(selected(&l), Some(6), "another one went");
        l.remove(6).unwrap();
        assert_eq!(selected(&l), Some(5), "the group it was in");
        l.remove(5).unwrap();
        assert_eq!(selected(&l), Some(2), "the one above");
        l.remove(4).unwrap();
        assert_eq!(selected(&l), Some(1), "the one below its group");
        l.remove(1).unwrap();
        assert_eq!((selected(&l), l.rows().len()), (None, 0));
    }
}

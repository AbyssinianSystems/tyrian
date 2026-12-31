// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Merging layers. A document holds no pixels, so a merged layer remembers the layers it was made from, and the
//! engine makes its pixels from those.
//!
//! Layers are merged on nothing, without what is below them. The picture stays as it is where that makes no
//! difference: normal layers cover what is below in the same way one by one and together. A layer that mixes
//! with what is below can only be merged along with all of that. What is not possible is refused.

use crate::layers::{Entry, Layers, places};
use crate::moving::Base;
use crate::painting::{Place, Strokes};
use abyss_hadal_port_raster::{BlendMode, Content, Graph, Layer, LayerId};
use std::collections::HashSet;
use std::sync::OnceLock;

/// What a merged layer was made from.
#[derive(Debug)]
pub(crate) struct Merged {
    entries: Vec<Entry>,
    /// How large the canvas was, whose edge cuts them off. `None`: as large as the opened image.
    canvas: Option<[u32; 2]>,
    /// For `kept.rs`, which has to work it out again for each layer that is made from this one.
    pub digest: OnceLock<String>,
}

impl PartialEq for Merged {
    fn eq(&self, o: &Merged) -> bool {
        self.canvas == o.canvas && self.entries == o.entries
    }
}

impl Merged {
    pub(crate) fn graph(&self) -> Graph {
        Graph { layers: self.entries.iter().map(|e| e.layer.clone()).collect() }
    }

    pub(crate) fn places(&self) -> impl Iterator<Item = (Place, &Strokes)> {
        places(&self.entries)
    }

    /// How large the canvas was, in a document whose file's image is `file` large.
    pub(crate) fn canvas_or(&self, file: [u32; 2]) -> (u32, u32) {
        self.canvas.unwrap_or(file).into()
    }

    pub(crate) fn canvas(&self) -> Option<[u32; 2]> {
        self.canvas
    }
}

const PIXELS: Content = Content::pixels([0, 0]);

impl Layers {
    /// Merges layers and groups into the lowest of them, which keeps its name and id.
    pub(crate) fn merge(&mut self, ids: &[i64]) -> Result<(), String> {
        let units = self.tops(ids)?;
        if units.len() < 2 {
            return Err("there is nothing to merge: name at least two layers".into());
        }
        let entry = |at: &usize| &self.entries[*at];
        let first = entry(&units[0]);
        if let Some(other) = units.iter().map(entry).find(|e| e.layer.parent != first.layer.parent) {
            return Err(format!("{} and {} are not in the same group: move one of them first", first.called(), other.called()));
        }
        for at in &units {
            self.check_free_within(*at)?;
            if !entry(at).layer.visible {
                return Err(format!("{} is hidden: show it or delete it first", entry(at).called()));
            }
        }
        // Layers clipped to the first one change only its colours. How that one then mixes stays as it is.
        let stack = !first.layer.clip && units[1..].iter().all(|at| self.base(*at) == Some(units[0]));
        // All of them clipped to a layer that stays.
        let clipped = units.iter().all(|at| entry(at).layer.clip && self.base(*at) == self.base(units[0]));
        let siblings = |e: &Entry| e.layer.parent == first.layer.parent;
        let (from, to) = (units[0], units[units.len() - 1]);
        for (at, e) in self.entries.iter().enumerate().filter(|(at, e)| siblings(e) && !units.contains(at)) {
            if from < at && at < to && self.shows(at) {
                return Err(format!("{} is between them: merge it too, or move it first", e.called()));
            }
            if let Some(base) = self.base(at).filter(|b| !stack && units.contains(b)) {
                return Err(format!("{} is clipped to {}: merge those two first", e.called(), entry(&base).called()));
            }
        }
        let outside = |at: &usize| self.base(*at).filter(|b| !stack && !clipped && !units.contains(b));
        if let Some((at, base)) = units.iter().find_map(|at| Some((at, outside(at)?))) {
            return Err(format!("{} is clipped to {}: merge those two first", entry(at).called(), entry(&base).called()));
        }
        if !stack {
            self.check_alone(&units, !clipped && self.is_nothing_below(from))?;
        }
        let made = match stack {
            true => Layer { content: PIXELS, ..first.layer.clone() },
            false => Layer { parent: first.layer.parent, clip: clipped, ..Layer::new(first.layer.id, PIXELS) },
        };
        self.join(&units, made, stack)
    }

    /// Merges a layer into the one right below it.
    pub(crate) fn merge_down(&mut self, id: i64) -> Result<(), String> {
        let at = self.position(id)?;
        let e = &self.entries[at];
        let below = self.entries[..at].iter().rfind(|b| b.layer.parent == e.layer.parent);
        let below = below.ok_or_else(|| format!("{} has nothing below it to merge with", e.called()))?;
        let below = i64::try_from(below.layer.id.0).map_err(|e| e.to_string())?;
        self.merge(&[below, id])
    }

    /// Makes one layer of a group. It keeps the group's name and id, mask, opacity and blend mode.
    pub(crate) fn merge_group(&mut self, id: i64) -> Result<(), String> {
        let at = self.position(id)?;
        let group = &self.entries[at];
        let Content::Group { isolated } = group.layer.content else {
            return Err(format!("{} is not a group", group.called()));
        };
        self.check_free_within(at)?;
        let inside: Vec<usize> = (0..self.entries.len()).filter(|i| self.entries[*i].layer.parent == Some(group.layer.id)).collect();
        let Some(first) = inside.first() else { return Err(format!("{} is empty", group.called())) };
        if !isolated {
            self.check_alone(&inside, self.is_nothing_below(*first))?;
        }
        self.join(&[at], Layer { content: PIXELS, ..group.layer.clone() }, true)
    }

    /// Merges all that shows, and deletes the rest.
    pub(crate) fn flatten(&mut self) -> Result<(), String> {
        if let Some(e) = self.entries.iter().find(|e| e.locked) {
            return Err(format!("{} is locked: unlock it first", e.called()));
        }
        let all = 0..self.entries.len();
        let units: Vec<usize> = all.filter(|at| self.entries[*at].layer.parent.is_none() && self.shows(*at)).collect();
        let first = units.first().ok_or("no layer shows")?;
        if self.entries.len() == 1 && self.entries[0].layer == Layer::new(self.entries[0].layer.id, PIXELS) {
            return Err("there is only one layer".into());
        }
        let id = self.entries[*first].layer.id;
        let mut next = self.clone();
        next.join(&units, Layer::new(id, PIXELS), false)?;
        next.change(|entries| entries.retain(|e| e.layer.id == id))?;
        *self = next;
        Ok(())
    }

    /// Puts `made` in the place of the layers and groups at `units`, with the pixels they have together. With
    /// `keeps`, its mask, its opacity and how it mixes are those of the first one, and not in its pixels.
    fn join(&mut self, units: &[usize], made: Layer, keeps: bool) -> Result<(), String> {
        let roots: HashSet<LayerId> = units.iter().map(|at| self.entries[*at].layer.id).collect();
        let gone: HashSet<LayerId> = roots.iter().flat_map(|id| self.within(*id)).collect();
        let first = self.entries[units[0]].clone();
        let clipped = first.layer.clip;
        let mut from: Vec<Entry> = self.entries.iter().filter(|e| gone.contains(&e.layer.id)).cloned().collect();
        for e in from.iter_mut().filter(|e| roots.contains(&e.layer.id)) {
            e.layer.parent = None;
            if clipped {
                e.layer.clip = false;
            }
            if keeps && e.layer.id == first.layer.id {
                (e.layer.blend, e.layer.opacity, e.layer.visible, e.layer.mask) = (BlendMode::Normal, 1.0, true, None);
                (e.mask_strokes, e.base.mask) = (Strokes::default(), None);
            }
        }
        let strokes = Strokes::merged(Merged { entries: from, canvas: self.canvas, digest: OnceLock::new() });
        let mut merged = Entry { strokes, ..Entry::new(first.name, made) };
        if keeps {
            (merged.mask_strokes, merged.base) = (first.mask_strokes, Base { pixels: None, mask: first.base.mask });
        }
        let id = merged.layer.id;
        let at = self.entries[..units[0]].iter().filter(|e| !gone.contains(&e.layer.id)).count();
        self.change(|entries| {
            entries.retain(|e| !gone.contains(&e.layer.id));
            entries.insert(at, merged);
        })?;
        self.pick(id);
        Ok(())
    }

    /// Whether the layers at `units` look the same when they are merged on their own.
    fn check_alone(&self, units: &[usize], nothing_below: bool) -> Result<(), String> {
        let Some(at) = units.iter().find_map(|at| self.mixes(*at)).filter(|_| !nothing_below) else { return Ok(()) };
        let e = &self.entries[at];
        Err(format!(
            "{} is set to {} and mixes with what is below, so the picture would change: merge it with everything below it, or set it to normal",
            e.called(),
            e.blend_name()
        ))
    }

    /// The layer that makes the one at `at` look different when there is something below it: itself, or one in
    /// a pass-through group.
    fn mixes(&self, at: usize) -> Option<usize> {
        let Entry { layer, .. } = &self.entries[at];
        // One that is clipped mixes with its base, which comes along or is looked at by itself.
        if let Content::Group { isolated: false } = layer.content {
            let inside = (0..self.entries.len()).filter(|i| self.entries[*i].layer.parent == Some(layer.id));
            return inside.filter(|i| self.shows(*i) && !self.entries[*i].layer.clip).find_map(|i| self.mixes(i));
        }
        // Dissolve covers whole pixels as normal does, always the same ones.
        (!matches!(layer.blend, BlendMode::Normal | BlendMode::Dissolve)).then_some(at)
    }

    /// Whether the layer at `at` stands on nothing: no layer below it shows, up to the group that mixes on its
    /// own first, or the document.
    fn is_nothing_below(&self, mut at: usize) -> bool {
        loop {
            let parent = self.entries[at].layer.parent;
            if (0..at).any(|i| self.entries[i].layer.parent == parent && self.shows(i)) {
                return false;
            }
            let Some(group) = parent.and_then(|id| self.entries.iter().position(|e| e.layer.id == id)) else { return true };
            if self.entries[group].layer.content != (Content::Group { isolated: false }) {
                return true;
            }
            at = group;
        }
    }

    /// Whether a layer is not hidden, by itself or by the one it is clipped to. The groups it is in do not count.
    fn shows(&self, at: usize) -> bool {
        self.entries[at].layer.visible && self.base(at).is_none_or(|b| self.entries[b].layer.visible)
    }

    /// The layer that the one at `at` is clipped to.
    fn base(&self, at: usize) -> Option<usize> {
        let Layer { clip, parent, .. } = self.entries[at].layer;
        clip.then(|| self.entries[..at].iter().rposition(|e| e.layer.parent == parent && !e.layer.clip)).flatten()
    }
}

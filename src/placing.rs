// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pictures placed in a document as layers. The document keeps a copy of the file, and the layer names it. The
//! engine reads the copy and converts its pixels to the document's colours and depth.

use crate::engine::color_space;
use crate::layers::Layers;
use crate::painting::Strokes;
use abyss_hadal_app::{ImageData, Images};
use abyss_hadal_port_image::Depth as FileDepth;
use abyss_hadal_port_raster::{ColorSpace, Content, Depth, DocSpec, LayerTiles, tile_grid};
use colour_convert::{Convert, Sample, Space};
use cpu_pool::{Pool, Priority};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// A picture that a layer was placed from.
#[derive(Debug, PartialEq)]
pub(crate) struct Placed {
    /// The document's copy, which is named by what is in it.
    pub path: PathBuf,
    /// What the user calls it.
    pub name: String,
}

impl Layers {
    /// Adds the picture at `path`, which is `size` large, in the middle of the canvas and as large as it is.
    pub(crate) fn place(&mut self, path: &Path, size: [u32; 2], canvas: [u32; 2], name: &str, at: [i64; 2]) -> Result<(), String> {
        let middle = [0, 1].map(|i| ((i64::from(canvas[i]) - i64::from(size[i])).div_euclid(2)) as i32);
        let id = self.add(Content::pixels(middle), name, at[0], at[1])?;
        let placed = Placed { path: path.into(), name: name.into() };
        let id = i64::try_from(id).map_err(|e| e.to_string())?;
        self.set(id, |e| e.strokes = Strokes::placed(placed))
    }
}

/// How many bytes of pictures a document keeps ready besides the last one. Undoing past them reads them again.
const MAX_READY: usize = 512 << 20;

/// The pictures of a document in its own colours and depth, the last used one at the end.
#[derive(Default)]
pub(crate) struct Ready {
    pictures: Vec<(PathBuf, LayerTiles)>,
    /// What the user should know about those that were read since the last look: full sentences.
    pub notices: Vec<String>,
}

impl Ready {
    /// The picture's tiles for a document like `spec`.
    pub(crate) fn tiles(&mut self, images: &dyn Images, placed: &Placed, spec: &DocSpec) -> Result<LayerTiles, String> {
        let picture = match self.pictures.iter().position(|(path, _)| *path == placed.path) {
            Some(at) => self.pictures.remove(at),
            None => {
                let (tiles, notice) = read(images, placed, spec).map_err(|e| format!("the picture `{}`: {e}", placed.name))?;
                self.notices.extend(notice);
                (placed.path.clone(), tiles)
            }
        };
        let tiles = picture.1.clone();
        self.pictures.push(picture);
        let bytes = |(_, tiles): &(PathBuf, LayerTiles)| tiles.values().map(|t| t.len()).sum::<usize>();
        let mut held: usize = self.pictures.iter().map(bytes).sum();
        while held > MAX_READY && self.pictures.len() > 1 {
            held -= bytes(&self.pictures.remove(0));
        }
        Ok(tiles)
    }
}

fn read(images: &dyn Images, placed: &Placed, spec: &DocSpec) -> Result<(LayerTiles, Option<String>), String> {
    let ImageData { info, tiles, colour, notice, .. } = images.read(&placed.path)?;
    let depth = match info.depth {
        FileDepth::U8 => Depth::U8,
        FileDepth::U16 => Depth::U16,
        FileDepth::F32 => Depth::F32,
    };
    let own = color_space(&colour, depth);
    let convert = Convert::new(space(&own), sample(depth), space(&spec.color_space), sample(spec.depth))
        .map_err(|e| format!("its colours cannot be converted to the document's: {e}"))?;
    let tiles = if convert.changes_nothing() { tiles } else { converted(&convert, &tiles, spec.depth) };
    let (cols, _) = tile_grid((info.width, info.height), 0);
    let at = |i: usize| ((i as u32 % cols) as i32, (i as u32 / cols) as i32);
    let tiles = tiles.into_iter().enumerate().map(|(i, t)| (at(i), t)).collect();
    let colours = convert.changes_colours().then(|| "its colours were converted to the document's".to_string());
    let bits = |d| match d {
        Depth::U8 => "8 bits per channel",
        Depth::U16 => "16 bits per channel",
        Depth::F32 => "32-bit float",
    };
    let depths = (depth != spec.depth).then(|| format!("{} became {}", bits(depth), bits(spec.depth)));
    let done: Vec<String> = colours.into_iter().chain(depths).collect();
    let done = (!done.is_empty()).then(|| format!("Placed {}: {}.", placed.name, done.join(", and ")));
    // One about the file alone does not say which picture it is.
    let notice = notice.map(|n| if done.is_some() { n } else { format!("Placed {}. {n}", placed.name) });
    let said: Vec<String> = done.into_iter().chain(notice).collect();
    Ok((tiles, (!said.is_empty()).then(|| said.join(" "))))
}

fn converted(convert: &Convert, tiles: &[Arc<[u8]>], depth: Depth) -> Vec<Arc<[u8]>> {
    let bytes = abyss_hadal_port_raster::Plane::Pixels.tile_bytes(depth);
    let out: Vec<OnceLock<Arc<[u8]>>> = tiles.iter().map(|_| OnceLock::new()).collect();
    Pool::shared().for_each(Priority::Normal, tiles.iter().zip(&out), |(tile, out)| {
        let mut px = vec![0; bytes];
        convert.convert(tile, &mut px);
        let _ = out.set(px.into());
    });
    out.into_iter().map(|t| t.into_inner().expect("every tile was converted")).collect()
}

fn sample(depth: Depth) -> Sample {
    match depth {
        Depth::U8 => Sample::U8,
        Depth::U16 => Sample::U16,
        Depth::F32 => Sample::F32,
    }
}

fn space(of: &ColorSpace) -> Space<'_> {
    match of {
        ColorSpace::Srgb => Space::Srgb,
        ColorSpace::LinearSrgb => Space::LinearSrgb,
        ColorSpace::Icc(profile) => Space::Icc(profile),
        ColorSpace::Cicp(code) => Space::Cicp(*code),
        ColorSpace::Gamma { gama, chrm } => Space::Gamma { gama: *gama, chrm: *chrm },
    }
}

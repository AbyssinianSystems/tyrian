// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! The painted tiles a saved document holds, so that opening one does not paint its strokes again
//! (hadal ADR-063). A cache: what does not fit the strokes, or does not read, is left out, and those
//! strokes are painted.
//!
//! The file is the length of a header (8 bytes, little-endian), the header as JSON, and then the tiles as
//! the raster port has them, one after the other.

use crate::layers::{BACKGROUND, Layers};
use crate::merging::Merged;
use crate::painting::{Mark, Moments, Origin, Painted, Place, Strokes, changes};
use crate::selecting::{Region, describe};
use abyss_hadal_app::Kept;
use abyss_hadal_port_raster::{Depth, LayerId, LayerTiles, Plane, check_tile_position};
use brush_model::text::{write_brush, write_symmetry};
use brush_model::{Point, Stroke};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

/// Raised when the header, the tiles or [`add_stroke`] change. Another one is not read.
const FORMAT: u32 = 1;

/// How much a document holds for going back in its history, on top of the tiles it opens with.
const MAX_BACK: usize = 64 << 20;

#[derive(Serialize, Deserialize)]
struct Header {
    format: u32,
    /// The length of each tile, in order.
    tiles: Vec<usize>,
    moments: Vec<Saved>,
}

/// The tiles of a layer or a mask after its first `strokes` strokes, where they differ from what it was
/// before the first: nothing, or the opened or placed picture. A merged layer and a mask from a selection have some
/// without any strokes too.
#[derive(Serialize, Deserialize)]
struct Saved {
    layer: u64,
    mask: Option<u32>,
    strokes: usize,
    /// Of those strokes ([`digests`]).
    digest: String,
    /// Column, row and which tile. No tile: it was cleared.
    at: Vec<(i32, i32, Option<usize>)>,
}

/// The file for `painted`: the strokes on each layer and mask, whose tiles are `tiles`. `first` has the
/// pictures they are on, and what is on another one is left out. `moments` has the tiles from before. `None` if
/// nothing was painted.
pub(crate) fn write<'a>(
    painted: &BTreeMap<Place, Strokes>,
    tiles: impl Fn(Place) -> Option<&'a LayerTiles>,
    first: impl Fn(&Origin) -> Option<&'a LayerTiles>,
    moments: &Moments,
) -> Option<Kept> {
    let mut header = Header { format: FORMAT, tiles: vec![], moments: vec![] };
    let mut parts: Vec<Arc<[u8]>> = vec![];
    let mut known = HashMap::new();
    let mut add = |(layer, plane): Place, before: &LayerTiles, strokes: usize, digest: &str, tiles: &LayerTiles| {
        let mut bytes = 0;
        let mut index = |t: Arc<[u8]>| {
            *known.entry(t.as_ptr()).or_insert_with(|| {
                bytes += t.len();
                header.tiles.push(t.len());
                parts.push(t);
                parts.len() - 1
            })
        };
        let at = changes(before, tiles).into_iter().map(|((x, y), t)| (x, y, t.map(&mut index))).collect();
        let mask = if let Plane::Mask(n) = plane { Some(n) } else { None };
        header.moments.push(Saved { layer: layer.0, mask, strokes, digest: digest.into(), at });
        bytes
    };
    let nothing = LayerTiles::new();
    let before = |s: &Strokes| match s.from() {
        Origin::Nothing | Origin::Merged(_) | Origin::Selected(_) => Some(&nothing),
        from => first(from),
    };
    let painted = painted.iter().filter(|(_, s)| s.is_made());
    let painted: Vec<_> = painted.filter_map(|(place, s)| Some((*place, s, before(s)?, digests(place.0, s)))).collect();
    for (place, strokes, before, digests) in &painted {
        add(*place, before, strokes.len(), digests.last()?, tiles(*place)?);
    }
    let mut left = MAX_BACK;
    'all: for (place, strokes, before, digests) in &painted {
        // Twice as far back each time, so going back paints no more strokes again than it takes away.
        let mut back = 1;
        for (n, tiles) in moments.before(*place, strokes) {
            if strokes.len() - n >= back {
                back = 2 * (strokes.len() - n);
                left = left.saturating_sub(add(*place, before, n, &digests[n], tiles));
                if left == 0 {
                    break 'all;
                }
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let header = serde_json::to_vec(&header).ok()?;
    let start = [&(header.len() as u64).to_le_bytes()[..], &header].concat();
    parts.insert(0, start.into());
    Some(Kept(parts))
}

/// The moments in the file at `path` that are on the way to `want`. `first` gives what a layer was before its
/// first stroke.
pub(crate) fn read(
    path: &Path,
    want: &Layers,
    depth: Depth,
    mut first: impl FnMut(&Origin) -> Result<LayerTiles, String>,
) -> Result<Vec<(Place, Strokes, LayerTiles)>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let short = "it is cut short";
    let (len, rest) = bytes.split_first_chunk::<8>().ok_or(short)?;
    let (header, mut rest) = usize::try_from(u64::from_le_bytes(*len)).ok().and_then(|n| rest.split_at_checked(n)).ok_or(short)?;
    let format = serde_json::from_slice::<serde_json::Value>(header).map_err(|e| e.to_string())?;
    if format.get("format").and_then(serde_json::Value::as_u64) != Some(FORMAT.into()) {
        return Err("another version of Tyrian wrote it".into());
    }
    let header: Header = serde_json::from_slice(header).map_err(|e| e.to_string())?;
    let mut tiles: Vec<Arc<[u8]>> = Vec::with_capacity(header.tiles.len());
    for len in header.tiles {
        let (tile, more) = rest.split_at_checked(len).ok_or(short)?;
        tiles.push(tile.into());
        rest = more;
    }
    let digests: BTreeMap<Place, (&Strokes, Vec<String>)> = want.places().map(|(place, s)| (place, (s, digests(place.0, s)))).collect();
    let mut out = vec![];
    for m in header.moments {
        let place = (LayerId(m.layer), m.mask.map_or(Plane::Pixels, Plane::Mask));
        let Some((strokes, digests)) = digests.get(&place) else { continue };
        // Painted by other strokes: someone changed the history in the file.
        if digests.get(m.strokes) != Some(&m.digest) || !(m.strokes > 0 || strokes.starts_made()) {
            continue;
        }
        // The layer itself says what is wrong with its picture.
        let Ok(mut has) = first(strokes.from()) else { continue };
        for (x, y, tile) in m.at {
            check_tile_position(x, y).map_err(|e| e.to_string())?;
            let Some(tile) = tile else {
                has.remove(&(x, y));
                continue;
            };
            let tile = tiles.get(tile).filter(|t| t.len() == place.1.tile_bytes(depth)).ok_or("a tile has the wrong size")?;
            has.insert((x, y), tile.clone());
        }
        out.push((place, strokes.first(m.strokes), has));
    }
    Ok(out)
}

/// A digest of what a layer or a mask was before its first stroke, and for each stroke one of it and all
/// before it.
fn digests(layer: LayerId, strokes: &Strokes) -> Vec<String> {
    let mut all = Sha256::new();
    let hex = |d: &Sha256| d.clone().finalize().iter().map(|b| format!("{b:02x}")).collect();
    match strokes.from() {
        Origin::Nothing => {}
        // Left out where it always was so, so that documents from before layers could be copied still fit.
        Origin::Image if layer == BACKGROUND => {}
        Origin::Image => all.update(b"image"),
        Origin::Placed(p) => {
            all.update(b"placed");
            all.update(name_in_document(&p.path));
        }
        Origin::Merged(m) => {
            all.update(b"merged");
            all.update(m.digest.get_or_init(|| hex(&of_merged(m))));
        }
        Origin::Selected(r) => {
            all.update(b"selected");
            all.update(of_region(r));
        }
    }
    let mut out = vec![hex(&all)];
    for Painted { mark, at, canvas, within } in strokes.painted() {
        match mark {
            Mark::Stroke(stroke) => add_stroke(&mut all, stroke),
            Mark::Fill(paint) => {
                all.update(b"fill");
                all.update(format!("{paint:?}"));
            }
        }
        // Left out where it says nothing, so that documents from before layers could move still fit.
        if *at != [0, 0] {
            all.update(b"at");
            at.iter().for_each(|v| all.update(v.to_le_bytes()));
        }
        if let Some(size) = canvas {
            all.update(b"canvas");
            size.iter().for_each(|v| all.update(v.to_le_bytes()));
        }
        if let Some(region) = within {
            all.update(b"within");
            all.update(of_region(region));
        }
        out.push(hex(&all));
    }
    out
}

fn of_region(region: &Region) -> &str {
    region.digest.get_or_init(|| {
        let strokes = |layer, s: &Strokes| digests(layer, s).pop().expect("there is always one");
        Sha256::digest(describe(region, strokes)).iter().map(|b| format!("{b:02x}")).collect()
    })
}

fn of_merged(m: &Merged) -> Sha256 {
    let mut all = Sha256::new();
    // Text that changes with another version only costs making the tiles again.
    all.update(format!("{:?} {:?}", m.canvas(), m.graph()));
    for ((layer, plane), strokes) in m.places() {
        all.update(format!("{layer:?} {plane:?}"));
        all.update(digests(layer, strokes).last().expect("there is always one"));
    }
    all
}

/// What a file is called without its folder, which is another one each time the document is open. Hadal names the
/// file by what is in it.
fn name_in_document(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

fn add_stroke(all: &mut Sha256, stroke: &Stroke) {
    let mut brush = stroke.setup.brush.clone();
    for image in brush.images_mut().into_iter().flatten() {
        *image = name_in_document(Path::new(image.as_str()));
    }
    for text in [write_brush(&brush), write_symmetry(&stroke.setup.symmetry)] {
        all.update((text.len() as u64).to_le_bytes());
        all.update(text);
    }
    all.update(stroke.setup.seed.to_le_bytes());
    all.update((stroke.points.len() as u64).to_le_bytes());
    for Point { x, y, pressure, tilt, tilt_direction, rotation, time } in &stroke.points {
        for v in [x, y, pressure, tilt, tilt_direction, rotation, time] {
            all.update(v.to_bits().to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layers::MASK;

    const PAINT: LayerId = LayerId(2);
    const SIZE: usize = Plane::Pixels.tile_bytes(Depth::U8);

    fn stroke(x: f32, tip: &str) -> Stroke {
        let mut s = Stroke { points: vec![Point::new(x, 0.0, 0.0)], ..Stroke::default() };
        s.setup.brush.tip = Some(tip.into());
        s
    }

    fn painted(stroke: Stroke) -> Painted {
        Painted { mark: stroke.into(), at: [0, 0], canvas: None, within: None }
    }

    /// An image with a masked layer on it: three strokes on the layer, one on the mask and one on the image.
    fn document(folder: &str) -> Layers {
        let mut l = Layers::of_image("a.png");
        l.add(abyss_hadal_port_raster::Content::pixels([0, 0]), "", -1, 0).unwrap();
        l.add_mask(2).unwrap();
        l.set(1, |e| e.strokes.push(painted(stroke(9.0, &format!("{folder}/a.png"))))).unwrap();
        l.set(2, |e| (0..3u8).for_each(|x| e.strokes.push(painted(stroke(x.into(), &format!("{folder}/a.png")))))).unwrap();
        l.set(2, |e| e.mask_strokes.push(painted(stroke(7.0, &format!("{folder}/b.png"))))).unwrap();
        l
    }

    fn tile(v: u8, plane: Plane) -> Arc<[u8]> {
        vec![v; plane.tile_bytes(Depth::U8)].into()
    }

    /// What the document's layers show, and its file.
    fn kept() -> (LayerTiles, BTreeMap<Place, LayerTiles>, Vec<u8>) {
        let l = document("/one");
        let painted: BTreeMap<Place, Strokes> = l.places().map(|(p, s)| (p, s.clone())).collect();
        let background = LayerTiles::from([((0, 0), tile(1, Plane::Pixels)), ((1, 0), tile(2, Plane::Pixels))]);
        let mut image = background.clone();
        image.remove(&(1, 0));
        image.insert((0, 1), tile(3, Plane::Pixels));
        let layer = LayerTiles::from([((-1, 0), tile(4, Plane::Pixels)), ((0, 0), tile(5, Plane::Pixels))]);
        let tiles = BTreeMap::from([
            ((BACKGROUND, Plane::Pixels), image),
            ((PAINT, Plane::Pixels), layer),
            ((PAINT, MASK), LayerTiles::from([((0, 0), tile(6, MASK))])),
        ]);
        let mut moments = Moments::default();
        let place = (PAINT, Plane::Pixels);
        moments.add(place, painted[&place].first(1), &LayerTiles::new(), LayerTiles::from([((0, 0), tile(8, Plane::Pixels))]));
        let Kept(parts) = write(&painted, |p| tiles.get(&p), |_| Some(&background), &moments).unwrap();
        (background, tiles, parts.concat())
    }

    fn read_bytes(bytes: &[u8], want: &Layers, depth: Depth) -> Result<Vec<(Place, Strokes, LayerTiles)>, String> {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("kept"), bytes).unwrap();
        read(&d.path().join("kept"), want, depth, |from| Ok(if *from == Origin::Image { kept().0 } else { LayerTiles::new() }))
    }

    #[test]
    fn tiles_come_back_for_the_strokes_that_painted_them() {
        let (_, tiles, bytes) = kept();
        // Five of them were painted, and one is from earlier. The untouched tile of the image is not there.
        assert!(bytes.len() < 5 * SIZE + 2000);
        // The same pictures in another folder.
        let want = document("/two");
        let got = read_bytes(&bytes, &want, Depth::U8).unwrap();
        assert_eq!(got.len(), 4);
        for (place, strokes) in want.places() {
            let (_, _, has) = got.iter().find(|(p, s, _)| *p == place && s == strokes).unwrap();
            assert_eq!(*has, tiles[&place]);
        }
        assert!(got.iter().any(|(p, s, _)| *p == (PAINT, Plane::Pixels) && s.len() == 1));

        // One stroke more is still on the way; another one is not, but the moment before it is.
        let mut more = want.clone();
        more.set(2, |e| e.strokes.push(painted(stroke(5.0, "x")))).unwrap();
        assert_eq!(read_bytes(&bytes, &more, Depth::U8).unwrap().len(), 4);
        let mut other = Layers::of_image("a.png");
        other.add(abyss_hadal_port_raster::Content::pixels([0, 0]), "", -1, 0).unwrap();
        other.set(2, |e| [0.0, 1.5, 2.0].map(|x| e.strokes.push(painted(stroke(x, "a.png")))).iter().for_each(drop)).unwrap();
        let got = read_bytes(&bytes, &other, Depth::U8).unwrap();
        assert_eq!(got.iter().map(|(_, s, _)| s.len()).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn a_file_that_makes_no_sense_is_an_error() {
        let (_, _, bytes) = kept();
        let want = document("/one");
        for cut in [0, 7, 8, 100, bytes.len() - 1] {
            assert!(read_bytes(&bytes[..cut], &want, Depth::U8).is_err(), "cut at {cut}");
        }
        assert!(read_bytes(&bytes, &want, Depth::U16).unwrap_err().contains("wrong size"));
        assert!(read_bytes(&[&u64::MAX.to_le_bytes()[..], b"{}"].concat(), &want, Depth::U8).is_err());
        let newer = br#"{"format":2}"#;
        let newer = [&(newer.len() as u64).to_le_bytes()[..], newer].concat();
        assert!(read_bytes(&newer, &want, Depth::U8).unwrap_err().contains("another version"));
        assert!(write(&BTreeMap::new(), |_| None, |_| None, &Moments::default()).is_none());
    }
}

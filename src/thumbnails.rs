// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Small pictures of single layers and masks, for the Layers panel.
//!
//! They are made here from the tiles the raster port's client holds, so the engine is not asked: the port
//! only renders the whole canvas.

use crate::painting::changes;
use abyss_hadal_app::Thumbnail;
use abyss_hadal_port_raster::{Depth, LayerTiles, Plane, TILE};
use colour_convert::ToSrgb;

/// Pixels looked at for each one of the picture, along each side. All of them up to a canvas of 512 pixels,
/// and evenly spread ones on a larger canvas, so that a picture costs the same however large it is.
const LOOKS: u32 = 8;

/// A layer's pixels or its mask, and all that its picture depends on.
pub(crate) struct Subject {
    pub plane: Plane,
    pub tiles: LayerTiles,
    /// Where its first tile lies on the canvas. Tyrian does not repeat layers.
    pub offset: [i32; 2],
    /// From the canvas, less `offset`, to its pixels, if it is scaled, turned or flipped. Tyrian has no
    /// perspective, so the last row is 0, 0, 1.
    pub back: Option<[[f64; 3]; 3]>,
    /// What a mask is where it has no tile.
    pub outside: f32,
    pub inverted: bool,
    /// How large the canvas is.
    pub canvas: (u32, u32),
}

impl Subject {
    /// Whether it has the very same tiles in the same place. Tiles are not compared pixel by pixel.
    pub(crate) fn is_same(&self, o: &Subject) -> bool {
        (self.plane, self.offset, self.back, self.canvas) == (o.plane, o.offset, o.back, o.canvas)
            && (self.outside, self.inverted) == (o.outside, o.inverted)
            && changes(&self.tiles, &o.tiles).is_empty()
    }
}

/// The whole canvas with only `of` on it: without its opacity, its blend mode and, for pixels, its mask.
pub(crate) fn picture(of: &Subject, depth: Depth, to_srgb: &ToSrgb) -> Thumbnail {
    let size = of.canvas;
    let long = size.0.max(size.1).max(1);
    let edge = long.min(Thumbnail::EDGE);
    let scaled = |side: u32| ((f64::from(side) * f64::from(edge) / f64::from(long)).round() as u32).max(1);
    let (width, height) = (scaled(size.0), scaled(size.1));
    let (xs, ys) = (looks(size.0, width), looks(size.1, height));
    let read = Reader { of, depth };
    let is_mask = of.plane != Plane::Pixels;
    // Colours add up with premultiplied alpha, as in the engine's previews.
    let mut out = Vec::with_capacity((width * height) as usize * 4 * depth.sample_bytes());
    let mut greys = Vec::new();
    for ys in &ys {
        let mut sums = vec![[0.0f32; 4]; xs.len()];
        for &y in ys {
            read.row(y, &xs, &mut sums);
        }
        for (sum, xs) in sums.iter().zip(&xs) {
            let n = (xs.len() * ys.len()) as f32;
            if is_mask {
                let v = (sum[0] / n).clamp(0.0, 1.0);
                let v = ((if of.inverted { 1.0 - v } else { v }) * 255.0).round() as u8;
                greys.extend([v, v, v, 255]);
            } else {
                let a = sum[3];
                let straight = |c: f32| if a > 0.0 { c / a } else { 0.0 };
                [straight(sum[0]), straight(sum[1]), straight(sum[2]), a / n].into_iter().for_each(|v| put(&mut out, depth, v));
            }
        }
    }
    if is_mask {
        return Thumbnail::new(width, height, greys);
    }
    let mut rgba = vec![0; (width * height) as usize * 4];
    to_srgb.convert(&out, &mut rgba);
    Thumbnail::new(width, height, rgba)
}

/// For each of `small` pixels, the ones of `side` to look at.
fn looks(side: u32, small: u32) -> Vec<Vec<u32>> {
    let at = |i: u32| (u64::from(i) * u64::from(side) / u64::from(small)) as u32;
    let within = |i| {
        let (from, to) = (at(i), at(i + 1).max(at(i) + 1));
        let n = (to - from).min(LOOKS);
        (0..n).map(|k| from + (2 * k + 1) * (to - from) / (2 * n)).collect()
    };
    (0..small).map(within).collect()
}

struct Reader<'a> {
    of: &'a Subject,
    depth: Depth,
}

impl Reader<'_> {
    /// Adds what canvas row `y` has at each of `xs` to its sum.
    fn row(&self, y: u32, xs: &[Vec<u32>], sums: &mut [[f32; 4]]) {
        const SIDE: i32 = TILE as i32;
        let y = y as i32 - self.of.offset[1];
        let (channels, bytes) = (self.of.plane.channels(), self.depth.sample_bytes());
        let (mut here, mut tile) = (None, None);
        for (xs, sum) in xs.iter().zip(sums) {
            for &x in xs {
                let x = x as i32 - self.of.offset[0];
                let (x, y) = match self.of.back {
                    None => (x, y),
                    Some(m) => {
                        let (u, v) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
                        let to = |row: [f64; 3]| (row[0] * u + row[1] * v + row[2]).floor() as i32;
                        (to(m[0]), to(m[1]))
                    }
                };
                let tile_at = (x.div_euclid(SIDE), y.div_euclid(SIDE));
                if here != Some(tile_at) {
                    (here, tile) = (Some(tile_at), self.of.tiles.get(&tile_at).map(|t| &t[..]));
                }
                let Some(tile) = tile else {
                    // Nothing for pixels.
                    if channels == 1 {
                        sum[0] += self.of.outside;
                    }
                    continue;
                };
                let at = (y.rem_euclid(SIDE) * SIDE + x.rem_euclid(SIDE)) as usize * channels * bytes;
                let v = |c: usize| sample(&tile[at + c * bytes..][..bytes]);
                if channels == 1 {
                    sum[0] += v(0);
                } else {
                    let a = v(3);
                    (0..3).for_each(|c| sum[c] += v(c) * a);
                    sum[3] += a;
                }
            }
        }
    }
}

/// One sample as 0 to 1; a float can be past that. One that is not finite counts as 0, as in the port.
fn sample(bytes: &[u8]) -> f32 {
    match *bytes {
        [a] => f32::from(a) / 255.0,
        [a, b] => f32::from(u16::from_ne_bytes([a, b])) / 65535.0,
        [a, b, c, d] => Some(f32::from_ne_bytes([a, b, c, d])).filter(|v| v.is_finite()).unwrap_or(0.0),
        _ => unreachable!("samples have 1, 2 or 4 bytes"),
    }
}

fn put(out: &mut Vec<u8>, depth: Depth, v: f32) {
    match depth {
        Depth::U8 => out.push((v * 255.0).round() as u8),
        Depth::U16 => out.extend(((v * 65535.0).round() as u16).to_ne_bytes()),
        Depth::F32 => out.extend(v.to_ne_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use colour_convert::{Sample, Space};
    use std::sync::Arc;

    fn subject(plane: Plane, tiles: LayerTiles) -> Subject {
        Subject { plane, tiles, offset: [0, 0], back: None, outside: 1.0, inverted: false, canvas: (4 * TILE, 2 * TILE) }
    }

    fn at(t: &Thumbnail, x: u32, y: u32) -> [u8; 4] {
        t.rgba()[((y * t.size().0 + x) * 4) as usize..][..4].try_into().unwrap()
    }

    /// A tile of one depth, with `px` for each pixel in it.
    fn tile(depth: Depth, px: impl Fn(u32, u32) -> Vec<f32>) -> Arc<[u8]> {
        let mut out = vec![];
        (0..TILE * TILE).flat_map(|i| px(i % TILE, i / TILE)).for_each(|v| put(&mut out, depth, v));
        out.into()
    }

    #[test]
    fn a_picture_is_the_whole_canvas_and_keeps_its_shape() {
        let srgb = ToSrgb::new(Space::Srgb, Sample::U8).unwrap();
        for (size, want) in [((4000, 1000), (64, 16)), ((50, 20), (50, 20)), ((1, 30_000), (1, 64)), ((64, 64), (64, 64))] {
            let t = picture(&Subject { canvas: size, ..subject(Plane::Pixels, LayerTiles::new()) }, Depth::U8, &srgb);
            assert_eq!(t.size(), want);
            assert!(t.rgba().iter().all(|v| *v == 0), "an empty layer is transparent");
        }
    }

    #[test]
    fn every_depth_gives_the_same_picture() {
        // The left half red, then nothing; the second tile over is half see-through green.
        let left = |x, _| if x < TILE / 2 { vec![1.0, 0.0, 0.0, 1.0] } else { vec![0.0; 4] };
        let green = |_, _| vec![0.0, 1.0, 0.0, 0.5];
        for (depth, sample) in [(Depth::U8, Sample::U8), (Depth::U16, Sample::U16), (Depth::F32, Sample::F32)] {
            let srgb = ToSrgb::new(Space::Srgb, sample).unwrap();
            let tiles = LayerTiles::from([((0, 0), tile(depth, left)), ((1, 0), tile(depth, green))]);
            let mut of = subject(Plane::Pixels, tiles);
            let t = picture(&of, depth, &srgb);
            assert_eq!(t.size(), (64, 32));
            assert_eq!([at(&t, 0, 0), at(&t, 7, 15), at(&t, 8, 0), at(&t, 0, 16)], [[255, 0, 0, 255], [255, 0, 0, 255], [0; 4], [0; 4]]);
            assert_eq!((at(&t, 20, 5), at(&t, 32, 5)), ([0, 255, 0, 128], [0; 4]), "{depth:?}");
            // Moved a tile to the left and up, half of what was there is off the canvas.
            of.offset = [-(TILE as i32), 0];
            assert_eq!(at(&picture(&of, depth, &srgb), 5, 5), [0, 255, 0, 128]);
            // Twice as large, the red goes on to twice as far.
            (of.offset, of.back) = ([0, 0], Some([[0.5, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 1.0]]));
            let t = picture(&of, depth, &srgb);
            assert_eq!([at(&t, 15, 31), at(&t, 16, 0), at(&t, 40, 31)], [[255, 0, 0, 255], [0; 4], [0, 255, 0, 128]]);
        }
    }

    #[test]
    fn see_through_pixels_do_not_darken_an_edge() {
        let srgb = ToSrgb::new(Space::Srgb, Sample::U8).unwrap();
        let stripes = tile(Depth::U8, |x, _| if x % 2 == 0 { vec![1.0, 1.0, 1.0, 1.0] } else { vec![0.0; 4] });
        let of = Subject { canvas: (128, 128), ..subject(Plane::Pixels, [((0, 0), stripes)].into()) };
        let t = picture(&of, Depth::U8, &srgb);
        assert_eq!(at(&t, 40, 40), [255, 255, 255, 128]);
    }

    #[test]
    fn a_mask_is_grey_and_shows_what_it_does_where_nothing_was_painted() {
        let srgb = ToSrgb::new(Space::Srgb, Sample::U16).unwrap();
        let mut of = subject(Plane::Mask(0), [((0, 0), tile(Depth::U16, |_, _| vec![0.2]))].into());
        of.canvas = (2 * TILE, TILE);
        let shown = |of: &Subject| {
            let t = picture(of, Depth::U16, &srgb);
            [at(&t, 10, 10), at(&t, 60, 10)]
        };
        assert_eq!(shown(&of), [[51, 51, 51, 255], [255; 4]]);
        of.inverted = true;
        assert_eq!(shown(&of), [[204, 204, 204, 255], [0, 0, 0, 255]]);
    }
}

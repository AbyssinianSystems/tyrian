// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! From a document's pixels to a file's. Each format gets the document's own numbers where it can hold them.
//! What it cannot hold is converted, and the user hears of it, or the export is refused.

use abyss_hadal_app::{ExportOptions, ExportTo, ExportType};
use abyss_hadal_port_image::{Channels, Colour, Depth, EncodeFormat, EncodeSpec, TILE};
use colour_convert::{Sample, Space, ToSrgb, profile_of};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// What Tyrian exports.
pub const EXPORTS: &[ExportType] = &[ExportType::PNG, ExportType::JPEG, ExportType::TIFF, ExportType::WEBP];

/// The pixels to export.
pub struct Source<'a> {
    pub width: u32,
    pub height: u32,
    pub depth: Depth,
    /// What describes them, as [`abyss_hadal_app::ImageData::colour`] does.
    pub colour: &'a Colour,
    pub to_srgb: &'a ToSrgb,
    /// They are linear light.
    pub linear: bool,
}

enum Convert<'a> {
    No,
    /// Only the sample size changes.
    ToU8(ToSrgb),
    ToSrgb(&'a ToSrgb),
}

/// How a document becomes a file.
pub struct Plan<'a> {
    pub spec: EncodeSpec,
    depth: Depth,
    /// Goes behind the pixels, in their own numbers.
    background: Option<[f32; 3]>,
    /// The file holds one number for each pixel, so all three have to be the same.
    grey: bool,
    convert: Convert<'a>,
    /// What the user should know.
    said: Vec<String>,
    was_transparent: AtomicBool,
}

impl<'a> Plan<'a> {
    /// The plan for a file called `path`, or why the format cannot hold the document.
    pub fn new(path: &Path, options: ExportOptions, from: &Source<'a>) -> Result<Plan<'a>, String> {
        let of = ExportType::of(EXPORTS, path)
            .ok_or("Tyrian exports PNG, JPEG, TIFF and WebP files, so the name has to end in .png, .jpg, .tif or .webp")?;
        let quality = options.quality.or(of.quality).unwrap_or_default();
        let format = match of {
            ExportType::JPEG => EncodeFormat::Jpeg { quality },
            ExportType::TIFF => EncodeFormat::Tiff,
            ExportType::WEBP if quality > 0 => EncodeFormat::WebpLossy { quality },
            ExportType::WEBP => EncodeFormat::WebpLossless,
            _ => EncodeFormat::Png,
        };
        let (png, jpeg, tiff) = (of == ExportType::PNG, of == ExportType::JPEG, of == ExportType::TIFF);
        let float = from.depth == Depth::F32;
        if png && float {
            return Err("PNG holds 8 or 16 bits per channel, and this document has 32-bit float. A TIFF holds it".into());
        }
        let mut said = vec![];
        let own = from.colour;
        let is_grey = own.icc.as_deref().is_some_and(is_grey_profile);
        let only_png = own.cicp.or(own.gama.map(|_| [0; 4])).is_some();
        // `None`: the pixels become sRGB.
        let colour = if float && !tiff {
            said.push("32-bit float became 8 bits per channel in sRGB.".into());
            None
        } else if is_grey && !png && !jpeg {
            said.push(format!("Its colours became sRGB, because a {} file cannot hold a profile for greys.", of.name));
            None
        } else if png || !only_png {
            Some(own.clone())
        } else if from.to_srgb.is_srgb() {
            Some(Colour { srgb_intent: Some(0), ..Colour::default() })
        } else {
            let space = match *own {
                Colour { cicp: Some(cicp), .. } => Space::Cicp(cicp),
                Colour { gama, chrm, .. } => Space::Gamma { gama: gama.unwrap_or_default(), chrm },
            };
            let icc = profile_of(space);
            if icc.is_none() {
                said.push(format!(
                    "Its HDR colours became sRGB, because a {} file cannot hold them: what is brighter than white is lost.",
                    of.name
                ));
            }
            icc.map(|icc| Colour { icc: Some(icc), ..Colour::default() })
        };
        let depth = if tiff && colour.is_some() || png { from.depth } else { Depth::U8 };
        if from.depth == Depth::U16 && depth == Depth::U8 {
            said.push("16 bits per channel became 8.".into());
        }
        let convert = match colour {
            None => Convert::ToSrgb(from.to_srgb),
            Some(_) if depth != from.depth => Convert::ToU8(ToSrgb::new(Space::Srgb, Sample::U16).map_err(|e| e.to_string())?),
            Some(_) => Convert::No,
        };
        let grey = is_grey && colour.is_some();
        let channels = match (jpeg, grey) {
            (true, true) => Channels::Gray,
            (true, false) => Channels::Rgb,
            (false, true) => Channels::GrayAlpha,
            (false, false) => Channels::Rgba,
        };
        let own_numbers = |c: [f32; 3]| if from.linear { c.map(crate::engine::to_linear) } else { c };
        let colour = colour.unwrap_or(Colour { srgb_intent: Some(0), ..Colour::default() });
        Ok(Plan {
            spec: EncodeSpec { format, width: from.width, height: from.height, depth, channels, colour },
            depth: from.depth,
            background: of.background.then(|| own_numbers(options.background.unwrap_or([1.0; 3]))),
            grey,
            convert,
            said,
            was_transparent: AtomicBool::new(false),
        })
    }

    /// Writes the document's tile (`tx`, `ty`) as the file has it into `out`.
    pub fn tile(&self, (tx, ty): (u32, u32), tile: &[u8], out: &mut [u8]) -> Result<(), String> {
        let mut flat;
        let mut tile = tile;
        if let Some(background) = self.background {
            flat = tile.to_vec();
            // Past the edge of the image a tile is transparent, which is nobody's concern.
            let inside = ((self.spec.width - tx * TILE).min(TILE), (self.spec.height - ty * TILE).min(TILE));
            if flatten(&mut flat, inside, self.depth, background) {
                self.was_transparent.store(true, Ordering::Relaxed);
            }
            tile = &flat;
        }
        if self.grey && !all_grey(tile, self.depth) {
            return Err("its colour profile is for greys only, and its layers have colours".into());
        }
        match &self.convert {
            Convert::No => out.copy_from_slice(tile),
            Convert::ToU8(to) => to.convert(tile, out),
            Convert::ToSrgb(to) => to.convert(tile, out),
        }
        Ok(())
    }

    /// Tells the user what became of the document, once every tile is written.
    pub fn report(self, to: &mut ExportTo) {
        self.said.into_iter().for_each(|s| to.say(s));
        if self.was_transparent.into_inner() {
            to.say("Transparent parts show the background colour.");
        }
    }
}

/// An ICC profile names the colours it describes at byte 16 of its header.
fn is_grey_profile(icc: &[u8]) -> bool {
    icc.get(16..20) == Some(b"GRAY")
}

/// Whether red, green and blue are the same in every pixel of a tile.
fn all_grey(tile: &[u8], depth: Depth) -> bool {
    let n = depth.sample_bytes();
    tile.chunks_exact(4 * n).all(|px| px[..n] == px[n..2 * n] && px[..n] == px[2 * n..3 * n])
}

/// Puts a colour behind the part of a tile that is `inside` the image. Whether any of it shows. Opaque pixels
/// stay exactly as they are.
fn flatten(tile: &mut [u8], (width, height): (u32, u32), depth: Depth, background: [f32; 3]) -> bool {
    let n = depth.sample_bytes();
    let mut shows = false;
    for row in tile.chunks_exact_mut(TILE as usize * 4 * n).take(height as usize) {
        for px in row.chunks_exact_mut(4 * n).take(width as usize) {
            let alpha = get(&px[3 * n..]);
            if alpha >= 1.0 {
                continue;
            }
            shows = true;
            for (sample, behind) in px.chunks_exact_mut(n).zip(background) {
                put(sample, get(sample) * alpha + behind * (1.0 - alpha));
            }
            put(&mut px[3 * n..], 1.0);
        }
    }
    shows
}

fn get(sample: &[u8]) -> f32 {
    match *sample {
        [a] => f32::from(a) / 255.0,
        [a, b] => f32::from(u16::from_ne_bytes([a, b])) / 65535.0,
        [a, b, c, d] => f32::from_ne_bytes([a, b, c, d]),
        _ => unreachable!("samples have 1, 2 or 4 bytes"),
    }
}

fn put(sample: &mut [u8], v: f32) {
    match sample.len() {
        1 => sample[0] = (v * 255.0).round() as u8,
        2 => sample.copy_from_slice(&((v * 65535.0).round() as u16).to_ne_bytes()),
        _ => sample.copy_from_slice(&v.to_ne_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first pixels of a file made from an image of `px`, as numbers from 0 to 1.
    fn made(name: &str, options: ExportOptions, depth: Depth, linear: bool, px: &[[f32; 4]]) -> (EncodeSpec, Vec<[f32; 4]>, bool) {
        let (space, sample) = match depth {
            Depth::U8 => (Space::Srgb, Sample::U8),
            Depth::U16 => (Space::Srgb, Sample::U16),
            Depth::F32 => (Space::LinearSrgb, Sample::F32),
        };
        let to_srgb = ToSrgb::new(space, sample).unwrap();
        let from = Source { width: px.len() as u32, height: 1, depth, colour: &Colour::default(), to_srgb: &to_srgb, linear };
        let plan = Plan::new(Path::new(name), options, &from).unwrap();
        let mut tile = vec![0; depth.tile_bytes()];
        tile.chunks_exact_mut(depth.sample_bytes()).zip(px.as_flattened()).for_each(|(s, v)| put(s, *v));
        let mut out = vec![0; plan.spec.depth.tile_bytes()];
        plan.tile((0, 0), &tile, &mut out).unwrap();
        let samples: Vec<f32> = out.chunks_exact(plan.spec.depth.sample_bytes()).take(px.len() * 4).map(get).collect();
        (plan.spec.clone(), samples.as_chunks().0.to_vec(), plan.was_transparent.into_inner())
    }

    fn near(got: &[[f32; 4]], want: &[[f32; 4]]) {
        let off = got.as_flattened().iter().zip(want.as_flattened()).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(got.len() == want.len() && off <= 0.004, "{got:?} is not {want:?}");
    }

    #[test]
    fn a_background_goes_behind_transparent_parts_only() {
        let options = ExportOptions { quality: None, background: Some([0.0, 0.5, 1.0]) };
        let px = [[1.0, 0.2, 0.0, 1.0], [1.0, 0.2, 0.0, 0.0], [1.0, 0.0, 0.0, 0.5]];
        for depth in [Depth::U8, Depth::U16] {
            let (spec, got, shows) = made("a.jpg", options, depth, false, &px);
            assert_eq!((spec.format, spec.channels, spec.depth), (EncodeFormat::Jpeg { quality: 90 }, Channels::Rgb, Depth::U8));
            near(&got, &[[1.0, 0.2, 0.0, 1.0], [0.0, 0.5, 1.0, 1.0], [0.5, 0.25, 0.5, 1.0]]);
            assert!(shows);
        }
        // The edge of the image is not the edge of the tile.
        assert!(!made("a.jpg", options, Depth::U8, false, &px[..1]).2);
        near(&made("a.jpg", ExportOptions::default(), Depth::U8, false, &px[1..2]).1, &[[1.0; 4]]);
        // Mixed as light in a document that holds light: 0.5 of it is 0.735 in sRGB.
        let blue = ExportOptions { background: Some([0.0, 0.0, 1.0]), ..options };
        near(&made("a.jpg", blue, Depth::F32, true, &px[1..]).1, &[[0.0, 0.0, 1.0, 1.0], [0.735, 0.0, 0.735, 1.0]]);
    }

    #[test]
    fn a_quality_makes_a_webp_lossy() {
        let format = |name, quality| made(name, ExportOptions { quality, background: None }, Depth::U8, false, &[[0.0; 4]]).0.format;
        assert_eq!(format("a.webp", None), EncodeFormat::WebpLossless);
        assert_eq!(format("a.WEBP", Some(80)), EncodeFormat::WebpLossy { quality: 80 });
        assert_eq!(format("a.jpeg", Some(30)), EncodeFormat::Jpeg { quality: 30 });
        assert_eq!((format("a.tiff", None), format("a.png", None)), (EncodeFormat::Tiff, EncodeFormat::Png));
    }
}

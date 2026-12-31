// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Where layers are: moved, scaled, turned and flipped on the canvas. The pixels stay as they were painted
//! (hadal ADR-058), so a layer that was changed many times is resampled once, from those.

use abyss_hadal_port_raster::{Content, Layer, MaskSource, MaskStep, Plane, Sampling, Transform};

type Matrix = [[f64; 3]; 3];

const SAME: Matrix = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// A change of place on the canvas, around a point that stays where it is.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Change {
    /// By whole pixels, which resamples nothing.
    Move([i64; 2]),
    /// By a matrix, and how to resample. `None` keeps the way the layer has.
    Matrix(Matrix, Option<Sampling>),
    /// Back to the size and the direction it was painted in.
    Reset,
}

impl Change {
    pub(crate) fn scale([x, y]: [f64; 2], around: [f64; 2], sampling: Sampling) -> Change {
        Change::Matrix(about(around, [[x, 0.0], [0.0, y]]), Some(sampling))
    }

    /// Clockwise.
    pub(crate) fn rotate(degrees: f64, around: [f64; 2], sampling: Sampling) -> Change {
        Change::Matrix(about(around, turn(degrees)), Some(sampling))
    }

    /// Turns a canvas of `size` clockwise, and moves it so that a new canvas just holds it: also that one's size.
    pub(crate) fn rotate_canvas(size: [u32; 2], degrees: f64, sampling: Sampling) -> (Change, [f64; 2]) {
        let turn = turn(degrees);
        let [w, h] = size.map(f64::from);
        let mut new = [0.0; 2];
        let mut by = [0.0; 2];
        for i in 0..2 {
            let ends = [0.0, turn[i][0] * w, turn[i][1] * h, turn[i][0] * w + turn[i][1] * h];
            let (from, to) = ends.iter().fold((0.0, 0.0), |(a, b), v| (f64::min(a, *v), f64::max(b, *v)));
            // Not a pixel more for a rounding error. What is left over is shared by the two sides.
            new[i] = (to - from - 1e-6).ceil().max(1.0);
            by[i] = (new[i] - (to - from)) / 2.0 - from;
        }
        (Change::Matrix(times(&shift(by[0], by[1]), &about([0.0, 0.0], turn)), Some(sampling)), new)
    }

    /// Swaps left and right around the vertical line at `at`, or else top and bottom around the horizontal one.
    pub(crate) fn flip(horizontal: bool, at: f64) -> Change {
        let (x, y) = if horizontal { (-1.0, 1.0) } else { (1.0, -1.0) };
        Change::Matrix(about([at, at], [[x, 0.0], [0.0, y]]), None)
    }

    /// Changes the place of a layer's pixels and of its painted masks. `false` if it has neither. With `image`
    /// the whole image changes and not only this layer, so `base` follows.
    pub(crate) fn apply(self, layer: &mut Layer, base: &mut Base, image: bool) -> Result<bool, String> {
        let mut any = false;
        if let Content::Pixels { offset, transform, .. } = &mut layer.content {
            self.place(offset, transform, &mut base.pixels, image)?;
            any = true;
        }
        for step in layer.mask.iter_mut().flat_map(|m| &mut m.steps) {
            if let MaskStep::Shape(shape) = step
                && let MaskSource::Painted(p) = &mut shape.source
            {
                self.place(&mut p.offset, &mut p.transform, &mut base.mask, image)?;
                any = true;
            }
        }
        Ok(any)
    }

    fn place(
        self,
        offset: &mut [i32; 2],
        transform: &mut Option<Transform>,
        base: &mut Option<Transform>,
        image: bool,
    ) -> Result<(), String> {
        match self {
            Change::Move(by) => {
                *offset = moved(*offset, by)?;
                return Ok(());
            }
            Change::Reset => *transform = *base,
            Change::Matrix(m, sampling) => {
                let [x, y] = offset.map(f64::from);
                // The port moves by the offset last, so the canvas's matrix has to go before that.
                let m = times(&shift(-x, -y), &times(&m, &shift(x, y)));
                let after = |had: Option<Transform>| Transform {
                    matrix: times(&m, &had.map_or(SAME, |t| t.matrix)),
                    sampling: sampling.or(had.map(|t| t.sampling)).unwrap_or(Sampling::Cubic),
                };
                *transform = Some(after(*transform));
                if image {
                    *base = Some(after(*base));
                }
            }
        }
        if let Some(by) = transform.and_then(|t| whole_move(&t.matrix)) {
            (*offset, *transform) = (moved(*offset, by)?, None);
            // The offset has this move now. A change of the layer alone takes its base along.
            if image || matches!(self, Change::Reset) {
                let [x, y] = by.map(|v| v as f64);
                *base = base.map(|t| Transform { matrix: times(&shift(-x, -y), &t.matrix), ..t });
            }
        }
        base.take_if(|t| whole_move(&t.matrix) == Some([0, 0]));
        Ok(())
    }
}

/// What changes of the whole image did to a layer's pixels and to its mask. A reset goes back to it: past it,
/// the layer would no longer fit the image.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Base {
    pub pixels: Option<Transform>,
    pub mask: Option<Transform>,
}

impl Base {
    pub(crate) fn of(&self, plane: Plane) -> Option<Transform> {
        if plane == Plane::Pixels { self.pixels } else { self.mask }
    }
}

/// The matrix that turns clockwise.
fn turn(degrees: f64) -> [[f64; 2]; 2] {
    let turn = degrees.rem_euclid(360.0);
    // Exact, so that pixels land on pixels.
    let (sin, cos) = match turn {
        0.0 => (0.0, 1.0),
        90.0 => (1.0, 0.0),
        180.0 => (0.0, -1.0),
        270.0 => (-1.0, 0.0),
        _ => turn.to_radians().sin_cos(),
    };
    [[cos, -sin], [sin, cos]]
}

fn moved(offset: [i32; 2], by: [i64; 2]) -> Result<[i32; 2], String> {
    let to = |i: usize| i64::from(offset[i]).checked_add(by[i]).and_then(|v| i32::try_from(v).ok());
    match (to(0), to(1)) {
        (Some(x), Some(y)) => Ok([x, y]),
        _ => Err("that is too far from the canvas".into()),
    }
}

/// How `plane` of a layer is scaled, turned or flipped, if it is.
pub(crate) fn transform_of(layer: &Layer, plane: Plane) -> Option<Transform> {
    match (plane, &layer.content) {
        (Plane::Pixels, Content::Pixels { transform, .. }) => *transform,
        (Plane::Pixels, _) => None,
        (Plane::Mask(id), _) => layer.mask.as_ref()?.steps.iter().find_map(|s| match s {
            MaskStep::Shape(shape) => match shape.source {
                MaskSource::Painted(p) if p.id == id => p.transform,
                _ => None,
            },
            MaskStep::Filter(_) => None,
        }),
    }
}

/// How far a matrix that only moves by whole pixels goes. Turned back, a layer is as it was painted, and can
/// be painted on again. The slack is for rounding: under a thousandth of a pixel across the largest layer.
fn whole_move(m: &Matrix) -> Option<[i64; 2]> {
    let straight = (0..9).filter(|c| c % 3 != 2).all(|c| (m[c / 3][c % 3] - SAME[c / 3][c % 3]).abs() < 1e-10);
    let whole = |v: f64| ((v - v.round()).abs() < 1e-6 && v.abs() < 1e9).then_some(v.round() as i64);
    if straight { Some([whole(m[0][2])?, whole(m[1][2])?]) } else { None }
}

fn shift(x: f64, y: f64) -> Matrix {
    [[1.0, 0.0, x], [0.0, 1.0, y], [0.0, 0.0, 1.0]]
}

fn about([x, y]: [f64; 2], [[a, b], [c, d]]: [[f64; 2]; 2]) -> Matrix {
    [[a, b, x - a * x - b * y], [c, d, y - c * x - d * y], [0.0, 0.0, 1.0]]
}

/// `b` first, then `a`.
fn times(a: &Matrix, b: &Matrix) -> Matrix {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use abyss_hadal_port_raster::{LayerId, Mask};

    fn layer() -> Layer {
        Layer { mask: Some(Mask::plain([-7, 30], 1.0)), ..Layer::new(LayerId(1), Content::pixels([10, 20])) }
    }

    fn placed(l: &Layer, mask: bool) -> ([i32; 2], Option<Transform>) {
        let plane = if mask { Plane::Mask(0) } else { Plane::Pixels };
        (l.offset(plane).unwrap(), transform_of(l, plane))
    }

    /// Where the plane's point `p` is on the canvas.
    fn on_canvas(l: &Layer, mask: bool, [x, y]: [f64; 2]) -> [f64; 2] {
        let (offset, t) = placed(l, mask);
        let m = t.map_or(SAME, |t| t.matrix);
        [0, 1].map(|i| m[i][0] * x + m[i][1] * y + m[i][2] + f64::from(offset[i]))
    }

    fn near(a: [f64; 2], b: [f64; 2]) -> bool {
        (0..2).all(|i| (a[i] - b[i]).abs() < 1e-6)
    }

    #[test]
    fn pixels_and_mask_go_to_the_same_place() {
        // The canvas's point 50, 60 is at 40, 40 of the pixels, and at 57, 30 of the mask.
        let ends = |changes: &[Change]| {
            let mut l = layer();
            changes.iter().for_each(|c| assert!(c.apply(&mut l, &mut Base::default(), false).unwrap()));
            let (a, b) = (on_canvas(&l, false, [40.0, 40.0]), on_canvas(&l, true, [57.0, 30.0]));
            assert!(near(a, b), "{a:?} {b:?}");
            a
        };
        let (around, how) = ([10.0, 20.0], Sampling::Linear);
        assert!(near(ends(&[Change::Move([5, -8])]), [55.0, 52.0]));
        assert!(near(ends(&[Change::scale([2.0, 0.5], around, how)]), [90.0, 40.0]));
        assert!(near(ends(&[Change::rotate(90.0, around, how)]), [-30.0, 60.0]), "clockwise, with y down");
        assert!(near(ends(&[Change::rotate(-270.0, around, how)]), [-30.0, 60.0]));
        assert!(near(ends(&[Change::flip(true, 30.0)]), [10.0, 60.0]));
        assert!(near(ends(&[Change::flip(false, 30.0)]), [50.0, 0.0]));
        // In the order they were made.
        let (scale, turn) = (Change::scale([2.0, 2.0], [0.0, 0.0], how), Change::rotate(90.0, [0.0, 0.0], how));
        assert!(near(ends(&[scale, Change::Move([1, 1]), turn]), [-121.0, 101.0]));
        assert!(near(ends(&[Change::Move([1, 1]), scale, turn]), [-122.0, 102.0]));
    }

    #[test]
    fn changes_that_undo_each_other_leave_no_transform() {
        let how = Sampling::Cubic;
        let around = [33.3, -4.7];
        for changes in [
            vec![Change::rotate(30.0, around, how); 12],
            vec![Change::rotate(17.3, around, how), Change::rotate(-17.3, around, how)],
            vec![Change::scale([3.0, 0.1], around, how), Change::scale([1.0 / 3.0, 10.0], around, how)],
            vec![Change::flip(true, 12.5); 2],
        ] {
            let mut l = layer();
            changes.iter().for_each(|c| assert!(c.apply(&mut l, &mut Base::default(), false).unwrap()));
            assert_eq!(l, layer(), "{changes:?}");
        }
        // Around another point, it is a move.
        let mut l = layer();
        Change::flip(true, 10.0).apply(&mut l, &mut Base::default(), false).unwrap();
        assert!(l.is_resampled(Plane::Pixels) && l.is_resampled(Plane::Mask(0)));
        Change::flip(true, 15.0).apply(&mut l, &mut Base::default(), false).unwrap();
        assert_eq!((placed(&l, false), placed(&l, true)), (([20, 20], None), ([3, 30], None)));
    }

    #[test]
    fn a_reset_keeps_where_it_was_moved_to() {
        let mut l = layer();
        for c in [Change::Move([5, 5]), Change::rotate(45.0, [0.0, 0.0], Sampling::Nearest), Change::Move([1, 0])] {
            c.apply(&mut l, &mut Base::default(), false).unwrap();
        }
        assert_eq!(placed(&l, false).1.unwrap().sampling, Sampling::Nearest);
        Change::flip(true, 0.0).apply(&mut l, &mut Base::default(), false).unwrap();
        assert_eq!(placed(&l, false).1.unwrap().sampling, Sampling::Nearest, "a flip keeps the sampling");
        Change::Reset.apply(&mut l, &mut Base::default(), false).unwrap();
        assert_eq!((placed(&l, false), placed(&l, true)), (([16, 25], None), ([-1, 35], None)));
        assert!(Change::Move([i64::MAX, 0]).apply(&mut l, &mut Base::default(), false).unwrap_err().contains("too far"));
        assert!(!Change::Move([1, 1]).apply(&mut Layer::new(LayerId(1), Content::Fill([0.0; 4])), &mut Base::default(), false).unwrap());
    }

    /// Applies changes of the whole image (`true`) or of the layer alone.
    fn after(changes: &[(Change, bool)]) -> Layer {
        let (mut l, mut base) = (layer(), Base::default());
        changes.iter().for_each(|(c, image)| assert!(c.apply(&mut l, &mut base, *image).unwrap()));
        l
    }

    #[test]
    fn a_reset_goes_back_to_where_the_image_put_the_layer() {
        let how = Sampling::Linear;
        let half = (Change::scale([0.5, 0.5], [0.0, 0.0], how), true);
        let (crop, flip) = ((Change::Move([-20, -30]), true), (Change::flip(true, 50.0), true));
        let (own, reset) = ((Change::rotate(33.0, [7.0, 9.0], how), false), (Change::Reset, false));
        let same = |a: &Layer, b: &Layer| {
            [false, true].iter().all(|m| [[0.0, 0.0], [40.0, 3.0]].iter().all(|p| near(on_canvas(a, *m, *p), on_canvas(b, *m, *p))))
        };
        for image in [vec![half], vec![half, crop], vec![crop, half, flip], vec![flip, flip, crop]] {
            let want = after(&image);
            assert_eq!(after(&[&image[..], &[own, reset]].concat()), want, "{image:?}");
            // Turned before the image changed, too.
            let got = after(&[&[own], &image[..], &[reset]].concat());
            assert!(same(&got, &want), "{image:?}: {got:?}, not {want:?}");
        }
        // Halved and doubled, the image is as before, and so is a layer that was not touched.
        assert_eq!(after(&[half, (Change::scale([2.0, 2.0], [0.0, 0.0], how), true)]), layer());
    }

    #[test]
    fn a_turned_canvas_just_fits() {
        let corners = |degrees, size: [u32; 2]| {
            let (change, new) = Change::rotate_canvas(size, degrees, Sampling::Cubic);
            let Change::Matrix(m, _) = change else { panic!("{change:?}") };
            let [w, h] = size.map(f64::from);
            let at = |x: f64, y: f64| [0, 1].map(|i| m[i][0] * x + m[i][1] * y + m[i][2]);
            (new, [at(0.0, 0.0), at(w, 0.0), at(w, h), at(0.0, h)])
        };
        assert_eq!(corners(90.0, [30, 21]), ([21.0, 30.0], [[21.0, 0.0], [21.0, 30.0], [0.0, 30.0], [0.0, 0.0]]));
        assert_eq!(corners(-180.0, [30, 21]), ([30.0, 21.0], [[30.0, 21.0], [0.0, 21.0], [0.0, 0.0], [30.0, 0.0]]));
        assert_eq!(corners(360.0, [30, 21]).0, [30.0, 21.0]);
        for degrees in [1.0, 45.0, 100.0, 200.0, -13.7] {
            let (new, at) = corners(degrees, [300, 270]);
            for i in 0..2 {
                let (low, high) = at.iter().fold((f64::MAX, f64::MIN), |(a, b), p| (a.min(p[i]), b.max(p[i])));
                assert!(low > -1e-6 && high < new[i] + 1e-6 && new[i] - (high - low) < 1.0, "{degrees}: {low} to {high} on {}", new[i]);
                assert!((low - (new[i] - high)).abs() < 1e-6, "{degrees}: in the middle");
            }
        }
    }
}

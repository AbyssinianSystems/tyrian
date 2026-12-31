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
        let turn = degrees.rem_euclid(360.0);
        // Exact, so that pixels land on pixels.
        let (sin, cos) = match turn {
            0.0 => (0.0, 1.0),
            90.0 => (1.0, 0.0),
            180.0 => (0.0, -1.0),
            270.0 => (-1.0, 0.0),
            _ => turn.to_radians().sin_cos(),
        };
        Change::Matrix(about(around, [[cos, -sin], [sin, cos]]), Some(sampling))
    }

    /// Swaps left and right around the vertical line at `at`, or else top and bottom around the horizontal one.
    pub(crate) fn flip(horizontal: bool, at: f64) -> Change {
        let (x, y) = if horizontal { (-1.0, 1.0) } else { (1.0, -1.0) };
        Change::Matrix(about([at, at], [[x, 0.0], [0.0, y]]), None)
    }

    /// Changes the place of a layer's pixels and of its painted masks. `false` if it has neither.
    pub(crate) fn apply(self, layer: &mut Layer) -> Result<bool, String> {
        let mut any = false;
        if let Content::Pixels { offset, transform, .. } = &mut layer.content {
            self.place(offset, transform)?;
            any = true;
        }
        for step in layer.mask.iter_mut().flat_map(|m| &mut m.steps) {
            if let MaskStep::Shape(shape) = step
                && let MaskSource::Painted(p) = &mut shape.source
            {
                self.place(&mut p.offset, &mut p.transform)?;
                any = true;
            }
        }
        Ok(any)
    }

    fn place(self, offset: &mut [i32; 2], transform: &mut Option<Transform>) -> Result<(), String> {
        match self {
            Change::Move(by) => *offset = moved(*offset, by)?,
            Change::Reset => *transform = None,
            Change::Matrix(m, sampling) => {
                let [x, y] = offset.map(f64::from);
                let had = transform.map_or(SAME, |t| t.matrix);
                // The port moves by the offset last, so the canvas's matrix has to go before that.
                let m = [shift(-x, -y), m, shift(x, y)].into_iter().rfold(had, |right, left| times(&left, &right));
                if let Some(by) = whole_move(&m) {
                    (*offset, *transform) = (moved(*offset, by)?, None);
                } else {
                    let sampling = sampling.or(transform.map(|t| t.sampling)).unwrap_or(Sampling::Cubic);
                    *transform = Some(Transform { matrix: m, sampling });
                }
            }
        }
        Ok(())
    }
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
            changes.iter().for_each(|c| assert!(c.apply(&mut l).unwrap()));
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
            changes.iter().for_each(|c| assert!(c.apply(&mut l).unwrap()));
            assert_eq!(l, layer(), "{changes:?}");
        }
        // Around another point, it is a move.
        let mut l = layer();
        Change::flip(true, 10.0).apply(&mut l).unwrap();
        assert!(l.is_resampled(Plane::Pixels) && l.is_resampled(Plane::Mask(0)));
        Change::flip(true, 15.0).apply(&mut l).unwrap();
        assert_eq!((placed(&l, false), placed(&l, true)), (([20, 20], None), ([3, 30], None)));
    }

    #[test]
    fn a_reset_keeps_where_it_was_moved_to() {
        let mut l = layer();
        for c in [Change::Move([5, 5]), Change::rotate(45.0, [0.0, 0.0], Sampling::Nearest), Change::Move([1, 0])] {
            c.apply(&mut l).unwrap();
        }
        assert_eq!(placed(&l, false).1.unwrap().sampling, Sampling::Nearest);
        Change::flip(true, 0.0).apply(&mut l).unwrap();
        assert_eq!(placed(&l, false).1.unwrap().sampling, Sampling::Nearest, "a flip keeps the sampling");
        Change::Reset.apply(&mut l).unwrap();
        assert_eq!((placed(&l, false), placed(&l, true)), (([16, 25], None), ([-1, 35], None)));
        assert!(Change::Move([i64::MAX, 0]).apply(&mut l).unwrap_err().contains("too far"));
        assert!(!Change::Move([1, 1]).apply(&mut Layer::new(LayerId(1), Content::Fill([0.0; 4]))).unwrap());
    }
}

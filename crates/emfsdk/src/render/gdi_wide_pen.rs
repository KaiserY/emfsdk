//! Widen a classic LOGPEN in destination-device coordinates.
use super::visit_polygon_scanline_spans;

type Point = (f32, f32);

/// Vertices in one quadrant of the six small circular GDI pen shapes, in
/// half pixels. WidenPath/GetPath on a 1/16-pixel logical grid exposes these
/// straight facets even when a segment is shorter than the pen diameter.
const SMALL_QUADRANTS: [&[(u8, u8)]; 6] = [
  &[(1, 0), (0, 1)],
  &[(2, 0), (1, 2)],
  &[(3, 1), (1, 3)],
  &[(4, 1), (3, 3), (1, 4)],
  &[(5, 1), (4, 3), (3, 4), (1, 5)],
  &[(6, 1), (5, 3), (3, 5), (1, 6)],
];

fn pen_outline(diameter: Point) -> Vec<Point> {
  let fixed = [diameter.0, diameter.1].map(|d| (f64::from(d) * 16.0).round());
  let size = ((fixed[0] + 8.0) / 16.0).floor().max(1.0);
  let quadrant: Vec<Point> = if fixed[0] == fixed[1] && size <= 6.0 {
    SMALL_QUADRANTS[size as usize - 1]
      .iter()
      .map(|&(x, y)| (f32::from(x) * 0.5, f32::from(y) * 0.5))
      .collect()
  } else {
    // Wider and anisotropic pens follow the flattened cubic ellipse. Keep
    // the fractional pen until a particular segment realizes its tangent.
    let [rx, ry] = fixed.map(|d| (d * 0.5).ceil().max(1.0));
    let mut steps = 1;
    while steps < 256
      && rx.max(ry) * (1.0 - (std::f64::consts::FRAC_PI_4 / f64::from(steps)).cos()) > 7.0
    {
      steps *= 2;
    }
    let coordinate = |t: f64| {
      const KAPPA: f64 = 0.552_284_749_830_793_6;
      let u = 1.0 - t;
      3.0 * u * u * t * KAPPA + 3.0 * u * t * t + t * t * t
    };
    (0..=steps)
      .map(|i| {
        let t = f64::from(i) / f64::from(steps);
        let x = (rx * coordinate(1.0 - t)).round();
        let y = ry * coordinate(t);
        let y = if 2 * i == steps { y.floor() } else { y.round() };
        (x as f32 / 16.0, y as f32 / 16.0)
      })
      .collect()
  };
  let mut half = quadrant.clone();
  half.extend(quadrant.iter().rev().map(|&(x, y)| (-x, y)));
  half.dedup();
  let mut outline = half.clone();
  outline.extend(half.into_iter().map(|(x, y)| (-x, -y)));
  outline.dedup();
  if outline.first() == outline.last() {
    outline.pop();
  }
  outline
}

fn segment_outline(a: Point, b: Point, pen: &[Point], contour: &mut Vec<Point>) {
  let (dx, dy) = (b.0 - a.0, b.1 - a.1);
  let projection = |&(x, y): &Point| f64::from(dy) * f64::from(x) - f64::from(dx) * f64::from(y);
  let mut tangent = 0;
  for i in 1..pen.len() {
    if projection(&pen[i]) > projection(&pen[tangent]) {
      tangent = i;
    }
  }
  // The widened line uses half-pixel tangent offsets. Its rounded caps keep
  // the intermediate vertices at POINTFIX precision. The shared polygon
  // scanner samples half-integers, so translate GDI's integer centers here.
  contour.clear();
  for (center, start) in [(a, tangent), (b, (tangent + pen.len() / 2) % pen.len())] {
    for step in 0..=pen.len() / 2 {
      let (mut x, mut y) = pen[(start + pen.len() - step) % pen.len()];
      if step == 0 || step == pen.len() / 2 {
        x = (x * 2.0).round() * 0.5;
        y = (y * 2.0).round() * 0.5;
      }
      contour.push((center.0 + x + 0.5, center.1 + y + 0.5));
    }
  }
}

pub(super) fn visit_stroke(
  points: &[Point],
  closed: bool,
  diameter: Point,
  clip: (i32, i32, i32, i32),
  mut visit: impl FnMut(usize, usize, usize),
) {
  if points.len() < 2
    || !diameter.0.is_finite()
    || !diameter.1.is_finite()
    || points.iter().any(|p| !p.0.is_finite() || !p.1.is_finite())
  {
    return;
  }
  let (mut x0, mut y0, mut x1, mut y1) = (points[0].0, points[0].1, points[0].0, points[0].1);
  for &(x, y) in points {
    x0 = x0.min(x);
    y0 = y0.min(y);
    x1 = x1.max(x);
    y1 = y1.max(y);
  }
  let (rx, ry) = (diameter.0 * 0.5 + 1.0, diameter.1 * 0.5 + 1.0);
  let left = ((x0 - rx).floor() as i32).max(clip.0);
  let top = ((y0 - ry).floor() as i32).max(clip.1);
  let right = ((x1 + rx).ceil() as i32).min(clip.2);
  let bottom = ((y1 + ry).ceil() as i32).min(clip.3);
  if left >= right || top >= bottom {
    return;
  }
  let (width, height) = ((right - left) as usize, (bottom - top) as usize);
  let mut coverage = vec![false; width * height];
  let local = |(x, y): Point| {
    (
      ((f64::from(x) * 16.0).round() / 16.0) as f32 - left as f32,
      ((f64::from(y) * 16.0).round() / 16.0) as f32 - top as f32,
    )
  };
  let pen = pen_outline(diameter);
  let mut contour = Vec::with_capacity(pen.len() + 2);
  let mut a = local(points[0]);
  for &next in points[1..].iter().chain(closed.then_some(&points[0])) {
    let b = local(next);
    if a != b {
      segment_outline(a, b, &pen, &mut contour);
      visit_polygon_scanline_spans(&contour, width, height, |y, start, end| {
        coverage[y * width + start..y * width + end].fill(true);
      });
    }
    a = b;
  }
  // Joins overlap the adjoining segments. Apply the ROP once to each
  // covered pixel, including XOR and other destination-dependent modes.
  for (y, row) in coverage.chunks_exact(width).enumerate() {
    let mut x = 0;
    while let Some(offset) = row[x..].iter().position(|v| *v) {
      let start = x + offset;
      x = start
        + row[start..]
          .iter()
          .position(|v| !*v)
          .unwrap_or(width - start);
      visit(top as usize + y, left as usize + start, left as usize + x);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn converted_pen_keeps_native_width_and_round_join_at_a_fractional_origin() {
    // PowerPoint's converted META_RECTANGLE in a 1999 x 1499 raster.
    // Clip through both edges to exercise the scan conversion and union.
    let points = [
      (6.875, 6.0),
      (31.3125, 6.0),
      (31.3125, 26.375),
      (6.875, 26.375),
    ];
    for (diameter, expected) in [
      (
        2.040,
        &[
          (5, 7, 18),
          (6, 6, 18),
          (7, 6, 8),
          (8, 6, 8),
          (9, 6, 8),
          (10, 6, 8),
        ][..],
      ),
      (
        8.161,
        &[
          (2, 7, 18),
          (3, 5, 18),
          (4, 4, 18),
          (5, 4, 18),
          (6, 3, 18),
          (7, 3, 18),
          (8, 3, 18),
          (9, 3, 18),
          (10, 3, 11),
        ][..],
      ),
    ] {
      let mut spans = Vec::new();
      visit_stroke(
        &points,
        true,
        (diameter, diameter),
        (0, 0, 18, 11),
        |y, l, r| spans.push((y, l, r)),
      );
      assert_eq!(spans, expected);
    }
  }
}

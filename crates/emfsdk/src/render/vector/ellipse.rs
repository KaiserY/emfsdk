use std::f32::consts::{FRAC_PI_2, TAU};

use crate::emf::{EmrArc, EmrArcDirection};
use crate::types::{PointL, RectL};

pub(super) enum Segment {
  Full,
  Arc(EmrArc),
  Pie(EmrArc),
}

pub(super) struct Ellipse {
  center: [f32; 2],
  radii: [f32; 2],
}

impl Ellipse {
  pub(super) fn new(bounds: RectL) -> Option<Self> {
    let [left, top, right, bottom] =
      [bounds.left, bounds.top, bounds.right, bounds.bottom].map(|value| value as f32);
    let radii = [(right - left).abs() * 0.5, (bottom - top).abs() * 0.5];
    (radii[0] > 0.0 && radii[1] > 0.0).then_some(Self {
      center: [(left + right) * 0.5, (top + bottom) * 0.5],
      radii,
    })
  }

  pub(super) fn inset(&mut self, inset: f32) -> bool {
    if self.radii.iter().any(|&radius| radius <= inset) {
      return false;
    }
    self.radii[0] -= inset;
    self.radii[1] -= inset;
    true
  }

  fn radial_angle(&self, point: PointL) -> f32 {
    let x = (point.x as f32 - self.center[0]) / self.radii[0];
    let y = (point.y as f32 - self.center[1]) / self.radii[1];
    y.atan2(x)
  }

  pub(super) fn path(
    &self,
    segment: &Segment,
    direction: EmrArcDirection,
    map: impl Fn(f32, f32) -> Option<tiny_skia_path::Point>,
  ) -> Option<tiny_skia_path::Path> {
    let sign = if direction == EmrArcDirection::Clockwise {
      1.0
    } else {
      -1.0
    };
    let (start, sweep) = if let Segment::Arc(arc) | Segment::Pie(arc) = segment {
      let start = self.radial_angle(arc.start);
      let difference = ((self.radial_angle(arc.end) - start) * sign).rem_euclid(TAU);
      (
        start,
        if difference == 0.0 { TAU } else { difference } * sign,
      )
    } else {
      (0.0, TAU * sign)
    };
    // Classic pies are recorded in logical units. Their bounding box
    // excludes the right and bottom edges, and each quadrant terminates
    // a separate cubic before the host scales its integer control points.
    let pie = matches!(segment, Segment::Pie(_));
    let mut center = self.center;
    let mut radii = self.radii;
    if pie {
      for (c, r) in center.iter_mut().zip(&mut radii) {
        *r = r.ceil() - 0.5;
        *c = c.ceil() - 0.5;
      }
    }
    let point = |cos: f32, sin: f32| map(center[0] + radii[0] * cos, center[1] + radii[1] * sin);
    let (mut sin, mut cos) = start.sin_cos();
    let begin = point(cos, sin)?;
    let mut builder = tiny_skia_path::PathBuilder::new();
    builder.move_to(begin.x, begin.y);
    let steps = (sweep.abs() / FRAC_PI_2).ceil().max(1.0);
    let mut angle = start;
    let finish = start + sweep;
    let quadrant = (start * sign / FRAC_PI_2).floor();
    // A full turn starting inside a quadrant spans at most five pieces.
    for index in 1..=5 {
      let mut next = if pie {
        (quadrant + index as f32) * FRAC_PI_2 * sign
      } else {
        start + index as f32 * sweep / steps
      };
      let last = sign * (finish - next) <= f32::EPSILON;
      if last {
        next = finish;
      }
      let control = (4.0 / 3.0) * ((next - angle) / 4.0).tan();
      let (end_sin, end_cos) = next.sin_cos();
      let first = point(cos - control * sin, sin + control * cos)?;
      let second = point(end_cos + control * end_sin, end_sin - control * end_cos)?;
      let end = point(end_cos, end_sin)?;
      builder.cubic_to(first.x, first.y, second.x, second.y, end.x, end.y);
      if last {
        break;
      }
      angle = next;
      (sin, cos) = (end_sin, end_cos);
    }
    if pie {
      let center = map(center[0].floor(), center[1].floor())?;
      builder.line_to(center.x, center.y);
    }
    if !matches!(segment, Segment::Arc(_)) {
      builder.close();
    }
    builder.finish()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn pie_splits_at_quadrants_and_closes_at_the_logical_center() {
    use tiny_skia_path::{PathSegment, Point};
    let bounds = RectL {
      left: 0,
      top: 0,
      right: 100,
      bottom: 100,
    };
    let segment = Segment::Pie(EmrArc {
      box_bounds: bounds,
      start: PointL { x: 90, y: 90 },
      end: PointL { x: 90, y: 10 },
    });
    let path = Ellipse::new(bounds)
      .unwrap()
      .path(&segment, EmrArcDirection::CounterClockwise, |x, y| {
        Some(Point::from_xy(x, y))
      })
      .unwrap();
    let parts = path.segments().collect::<Vec<_>>();
    let [
      PathSegment::MoveTo(_),
      PathSegment::CubicTo(_, _, right),
      PathSegment::CubicTo(_, _, _),
      PathSegment::LineTo(center),
      PathSegment::Close,
    ] = parts[..]
    else {
      panic!("expected two arcs and a radius")
    };
    assert_eq!(right, Point::from_xy(99.0, 49.5));
    assert_eq!(center, Point::from_xy(49.0, 49.0));
  }
}

use std::f32::consts::{FRAC_PI_2, TAU};

use crate::emf::{EmrArc, EmrArcDirection};
use crate::types::{PointL, RectL};

pub(super) enum Segment {
  Full,
  Arc(EmrArc),
  Pie(EmrArc),
}

enum ArcSteps {
  Even,
  Quadrants,
  QuarterTurns,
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
    mut self,
    segment: &Segment,
    direction: EmrArcDirection,
    map: impl Fn(f32, f32) -> Option<tiny_skia_path::Point>,
  ) -> Option<tiny_skia_path::Path> {
    // A classic pie uses one logical ellipse for its two rays and
    // the cubics between them. Even extents lose their last pixel.
    let pie = matches!(segment, Segment::Pie(_));
    if pie {
      for (c, r) in self.center.iter_mut().zip(&mut self.radii) {
        *r = r.ceil() - 0.5;
        *c = c.ceil() - 0.5;
      }
    }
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
    let steps = if pie {
      ArcSteps::Quadrants
    } else {
      ArcSteps::Even
    };
    // The recording stores each control point on the logical grid
    // before the picture transform, including the two radii.
    let project = |x: f32, y: f32| {
      if pie {
        map(x.floor(), y.floor())
      } else {
        map(x, y)
      }
    };
    let mut builder = self.arc(start, sweep, steps, project)?;
    if pie {
      let center = project(self.center[0], self.center[1])?;
      builder.line_to(center.x, center.y);
    }
    if !matches!(segment, Segment::Arc(_)) {
      builder.close();
    }
    builder.finish()
  }

  pub(super) fn plus_pie(
    rect: crate::RectF,
    start: f32,
    sweep: f32,
    map: impl Fn(f32, f32) -> Option<tiny_skia_path::Point>,
  ) -> Option<tiny_skia_path::Path> {
    let radii = [rect.width * 0.5, rect.height * 0.5];
    let ellipse = Self {
      center: [rect.x + radii[0], rect.y + radii[1]],
      radii,
    };
    // GDI+ preserves the fractional center and takes quarter turns
    // from the first ray, with a shorter final cubic when needed.
    let mut builder = ellipse.arc(
      start.to_radians(),
      sweep.to_radians(),
      ArcSteps::QuarterTurns,
      map,
    )?;
    builder.close();
    builder.finish()
  }

  fn arc(
    &self,
    start: f32,
    sweep: f32,
    steps: ArcSteps,
    map: impl Fn(f32, f32) -> Option<tiny_skia_path::Point>,
  ) -> Option<tiny_skia_path::PathBuilder> {
    let Self { center, radii } = self;
    let point = |cos: f32, sin: f32| map(center[0] + radii[0] * cos, center[1] + radii[1] * sin);
    let (mut sin, mut cos) = start.sin_cos();
    let begin = point(cos, sin)?;
    let mut builder = tiny_skia_path::PathBuilder::new();
    if matches!(steps, ArcSteps::QuarterTurns) {
      let origin = map(center[0], center[1])?;
      builder.move_to(origin.x, origin.y);
      builder.line_to(begin.x, begin.y);
    } else {
      builder.move_to(begin.x, begin.y);
    }
    let sign = sweep.signum();
    let count = (sweep.abs() / FRAC_PI_2).ceil().max(1.0);
    let mut angle = start;
    let finish = start + sweep;
    let quadrant = (start * sign / FRAC_PI_2).floor();
    // A full turn starting inside a quadrant spans at most five pieces.
    for index in 1..=5 {
      let mut next = match steps {
        ArcSteps::Even => start + index as f32 * sweep / count,
        ArcSteps::Quadrants => (quadrant + index as f32) * FRAC_PI_2 * sign,
        ArcSteps::QuarterTurns => start + index as f32 * FRAC_PI_2 * sign,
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
    Some(builder)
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
    assert_eq!(right, Point::from_xy(99.0, 49.0));
    assert_eq!(center, Point::from_xy(49.0, 49.0));
  }
}

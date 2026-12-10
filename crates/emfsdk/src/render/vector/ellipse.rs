use std::f32::consts::{FRAC_PI_2, TAU};

use crate::emf::{EmrArc, EmrArcDirection};
use crate::types::{PointL, RectL};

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
    arc: Option<&EmrArc>,
    direction: EmrArcDirection,
    map: impl Fn(f32, f32) -> Option<tiny_skia_path::Point>,
  ) -> Option<tiny_skia_path::Path> {
    let sign = if direction == EmrArcDirection::Clockwise {
      1.0
    } else {
      -1.0
    };
    let (start, sweep) = if let Some(arc) = arc {
      let start = self.radial_angle(arc.start);
      let difference = ((self.radial_angle(arc.end) - start) * sign).rem_euclid(TAU);
      (
        start,
        if difference == 0.0 { TAU } else { difference } * sign,
      )
    } else {
      (0.0, TAU * sign)
    };
    let steps = (sweep.abs() / FRAC_PI_2).ceil().max(1.0) as usize;
    let step = sweep / steps as f32;
    let control = (4.0 / 3.0) * (step / 4.0).tan();
    let point = |cos: f32, sin: f32| {
      map(
        self.center[0] + self.radii[0] * cos,
        self.center[1] + self.radii[1] * sin,
      )
    };
    let (mut sin, mut cos) = start.sin_cos();
    let begin = point(cos, sin)?;
    let mut builder = tiny_skia_path::PathBuilder::new();
    builder.move_to(begin.x, begin.y);
    for index in 1..=steps {
      let (end_sin, end_cos) = (start + index as f32 * step).sin_cos();
      let first = point(cos - control * sin, sin + control * cos)?;
      let second = point(end_cos + control * end_sin, end_sin - control * end_cos)?;
      let end = point(end_cos, end_sin)?;
      builder.cubic_to(first.x, first.y, second.x, second.y, end.x, end.y);
      (sin, cos) = (end_sin, end_cos);
    }
    if arc.is_none() {
      builder.close();
    }
    builder.finish()
  }
}

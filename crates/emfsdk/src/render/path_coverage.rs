//! Coverage for device-space metafile paths.

use tiny_skia_path::{Path, PathSegment, Point};
use vello_cpu::color::palette::css::WHITE;
use vello_cpu::kurbo::{Affine, BezPath, PathEl, flatten};
use vello_cpu::peniko::Fill;
use vello_cpu::{Pixmap, RenderContext, RenderSettings, Resources};

use super::{intersect_rects, visit_path_scanline_spans};

type Extent = (i32, i32, i32, i32);

pub(super) fn visit_antialiased(
  path: &Path,
  rule: Fill,
  clip: Extent,
  mut paint: impl FnMut(i32, i32, u8),
) {
  let bounds = path.bounds();
  let (left, top, right, bottom) = intersect_rects(
    clip,
    (
      bounds.left().floor() as i32,
      bounds.top().floor() as i32,
      bounds.right().ceil() as i32,
      bounds.bottom().ceil() as i32,
    ),
  );
  let path = outline(path);
  let render_settings = RenderSettings {
    num_threads: 0,
    ..RenderSettings::default()
  };
  let mut resources = Resources::new();
  const TILE_SIZE: i32 = 2048;
  for y in (top..bottom).step_by(TILE_SIZE as usize) {
    let height = (bottom - y).min(TILE_SIZE) as u16;
    for x in (left..right).step_by(TILE_SIZE as usize) {
      let width = (right - x).min(TILE_SIZE) as u16;
      let mut context = RenderContext::new_with(width, height, render_settings);
      context.set_transform(Affine::translate((-f64::from(x), -f64::from(y))));
      context.set_fill_rule(rule);
      context.set_paint(WHITE);
      context.fill_path(&path);
      let mut pixels = Pixmap::new(width, height);
      context.flush();
      context.render(&mut pixels, &mut resources);
      for (row, pixels) in pixels.data().chunks_exact(usize::from(width)).enumerate() {
        for (column, pixel) in pixels.iter().enumerate().filter(|(_, pixel)| pixel.a != 0) {
          paint(x + column as i32, y + row as i32, pixel.a);
        }
      }
    }
  }
}

pub(super) fn visit_aliased(
  path: &Path,
  rule: Fill,
  clip: Extent,
  mut paint: impl FnMut(usize, usize, usize),
) {
  let (left, top, right, bottom) = clip;
  if right <= left || bottom <= top {
    return;
  }
  // Keep the GDI pixel-center convention and the shared polygon tie rule.
  // The device curve subdivision only supplies the segments for that scanner.
  let mut contours: Vec<Vec<_>> = Vec::new();
  flatten(outline(path).iter(), 1.0 / 256.0, |element| match element {
    PathEl::MoveTo(p) => contours.push(vec![(p.x as f32, p.y as f32)]),
    PathEl::LineTo(p) => {
      if let Some(contour) = contours.last_mut() {
        contour.push((p.x as f32, p.y as f32));
      }
    }
    PathEl::ClosePath => {}
    PathEl::QuadTo(..) | PathEl::CurveTo(..) => unreachable!("flatten emits only lines"),
  });
  let contours = contours.iter().map(Vec::as_slice).collect::<Vec<_>>();
  visit_path_scanline_spans(
    &contours,
    right as usize,
    bottom as usize,
    rule,
    |y, start, end| {
      let start = start.max(left as usize);
      if y >= top as usize && start < end {
        paint(y, start, end);
      }
    },
  );
}

fn outline(path: &Path) -> BezPath {
  let mut outline = BezPath::new();
  let point = |p: Point| (f64::from(p.x), f64::from(p.y));
  for segment in path.segments() {
    match segment {
      PathSegment::MoveTo(p) => outline.move_to(point(p)),
      PathSegment::LineTo(p) => outline.line_to(point(p)),
      PathSegment::QuadTo(p, q) => outline.quad_to(point(p), point(q)),
      PathSegment::CubicTo(p, q, r) => outline.curve_to(point(p), point(q), point(r)),
      PathSegment::Close => outline.close_path(),
    }
  }
  outline
}

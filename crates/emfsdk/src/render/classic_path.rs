//! Classic GDI records append geometry in device coordinates while a path is
//! open. EndPath selects the completed path. FillPath implicitly closes its
//! figures and applies the brush and polygon fill mode selected at paint time.

use super::EmfPoint;
use crate::common::SdkEnumValue;
use crate::emf::{EmfRecordData as Record, EmfRecordType as Kind};
use crate::types::{PointL, PointS};
use tiny_skia_path::{Path, PathBuilder, Point};

pub(super) fn point_l(p: PointL) -> EmfPoint {
  EmfPoint { x: p.x, y: p.y }
}
pub(super) fn point_s(p: PointS) -> EmfPoint {
  EmfPoint {
    x: i32::from(p.x),
    y: i32::from(p.y),
  }
}

pub(super) fn is_path_control(kind: Kind) -> bool {
  matches!(
    kind,
    Kind::BeginPath | Kind::EndPath | Kind::AbortPath | Kind::CloseFigure | Kind::FillPath
  )
}

// These records affect the DC without emitting ink. The normal playback
// dispatch applies them, including brush and fill-rule changes after EndPath.
pub(super) fn is_state(kind: Kind) -> bool {
  matches!(
    kind,
    Kind::SetWindowOrgEx
      | Kind::SetViewportOrgEx
      | Kind::SetWindowExtEx
      | Kind::SetViewportExtEx
      | Kind::ScaleWindowExtEx
      | Kind::ScaleViewportExtEx
      | Kind::SetWorldTransform
      | Kind::ModifyWorldTransform
      | Kind::SetMapMode
      | Kind::SelectObject
      | Kind::CreateBrushIndirect
      | Kind::CreatePen
      | Kind::ExtCreatePen
      | Kind::DeleteObject
      | Kind::SetPolyfillMode
      | Kind::SetRop2
  )
}

#[derive(Default)]
pub(super) enum PathBracket {
  #[default]
  Empty,
  Open {
    builder: PathBuilder,
    new_figure: bool,
    position: Point,
  },
  Selected(Option<Path>),
}

pub(super) enum Action {
  Consumed,
  Fill(Path),
  Unsupported,
}

impl PathBracket {
  pub(super) fn is_recording(&self) -> bool {
    matches!(self, Self::Open { .. })
  }

  pub(super) fn has_path(&self) -> bool {
    !matches!(self, Self::Empty)
  }

  // A clip implicitly closes every figure. Accept only walks along the
  // four edges of a single rectangle. Counting signed crossings of the
  // right edge also handles coincident figures under either fill rule.
  pub(super) fn take_rect_clip(&mut self, alternate: bool) -> Option<[f32; 4]> {
    use tiny_skia_path::PathSegment;
    let Self::Selected(path) = std::mem::take(self) else {
      return None;
    };
    let Some(path) = path else {
      return Some([0.0; 4]);
    };
    let b = path.bounds();
    let mut winding = 0i64;
    let mut start = None;
    let mut last = None;
    let mut edge = |from: Point, to: Point| {
      if from.x == to.x {
        if from.x == b.right() {
          winding += i64::from(to.y > from.y) - i64::from(to.y < from.y);
        }
      } else if from.y != to.y {
        return None;
      }
      Some(())
    };
    for segment in path.segments() {
      let point = match segment {
        PathSegment::MoveTo(p) => {
          if let Some(previous) = last {
            edge(previous, start?)?;
          }
          start = Some(p);
          p
        }
        PathSegment::LineTo(p) => {
          edge(last?, p)?;
          p
        }
        PathSegment::Close => {
          edge(last?, start?)?;
          start?
        }
        _ => return None,
      };
      if (point.x != b.left() && point.x != b.right())
        || (point.y != b.top() && point.y != b.bottom())
      {
        return None;
      }
      last = Some(point);
    }
    edge(last?, start?)?;
    if winding == 0 || (alternate && winding % 2 == 0) {
      Some([0.0; 4])
    } else {
      Some([b.left(), b.top(), b.right(), b.bottom()])
    }
  }

  pub(super) fn record(
    &mut self,
    record: &Record<'_>,
    current: &mut EmfPoint,
    map: impl Fn(EmfPoint) -> Option<Point>,
  ) -> Action {
    self
      .append(record, current, map)
      .unwrap_or(Action::Unsupported)
  }

  fn append(
    &mut self,
    record: &Record<'_>,
    current: &mut EmfPoint,
    map: impl Fn(EmfPoint) -> Option<Point>,
  ) -> Option<Action> {
    match record {
      Record::BeginPath if !self.is_recording() => {
        let position = map(*current)?;
        *self = Self::Open {
          builder: PathBuilder::new(),
          new_figure: true,
          position,
        };
        return Some(Action::Consumed);
      }
      Record::EndPath if self.is_recording() => {
        let Self::Open { builder, .. } = std::mem::take(self) else {
          unreachable!()
        };
        *self = Self::Selected(builder.finish());
        return Some(Action::Consumed);
      }
      Record::AbortPath => {
        *self = Self::Empty;
        return Some(Action::Consumed);
      }
      Record::FillPath(_) => {
        return Some(match std::mem::take(self) {
          Self::Selected(Some(path)) => Action::Fill(path),
          Self::Selected(None) => Action::Consumed,
          _ => Action::Unsupported,
        });
      }
      _ => {}
    }
    let Self::Open {
      builder,
      new_figure,
      position,
    } = self
    else {
      return Some(Action::Unsupported);
    };
    match record {
      Record::MoveToEx(to) => {
        *current = point_l(to.point);
        *position = map(*current)?;
        *new_figure = true;
      }
      Record::CloseFigure => {
        builder.close();
        // CloseFigure leaves the DC current position at the last authored
        // point. A following LineTo/BezierTo opens a fresh figure there.
        *new_figure = true;
      }
      Record::LineTo(_)
      | Record::PolylineTo(_)
      | Record::PolylineTo16(_)
      | Record::PolyBezierTo(_)
      | Record::PolyBezierTo16(_) => {
        if *new_figure {
          builder.move_to(position.x, position.y);
          *new_figure = false;
        }
        let mut line = |end: EmfPoint| -> Option<()> {
          let p = map(end)?;
          builder.line_to(p.x, p.y);
          *current = end;
          *position = p;
          Some(())
        };
        match record {
          Record::LineTo(to) => line(point_l(to.point))?,
          Record::PolylineTo(to) => {
            for &p in &to.points {
              line(point_l(p))?;
            }
          }
          Record::PolylineTo16(to) => {
            for &p in &to.points {
              line(point_s(p))?;
            }
          }
          Record::PolyBezierTo(to) => {
            append_cubics(builder, &to.points, point_l, &map, current, position)?
          }
          Record::PolyBezierTo16(to) => {
            append_cubics(builder, &to.points, point_s, &map, current, position)?
          }
          _ => unreachable!(),
        }
      }
      _ => return Some(Action::Unsupported),
    }
    Some(Action::Consumed)
  }
}

fn append_cubics<T: Copy>(
  builder: &mut PathBuilder,
  points: &[T],
  convert: fn(T) -> EmfPoint,
  map: &impl Fn(EmfPoint) -> Option<Point>,
  current: &mut EmfPoint,
  position: &mut Point,
) -> Option<()> {
  let (curves, tail) = points.as_chunks::<3>();
  if !tail.is_empty() {
    return None;
  }
  for &[a, b, c] in curves {
    let (a, b) = (map(convert(a))?, map(convert(b))?);
    let end = convert(c);
    let c = map(end)?;
    builder.cubic_to(a.x, a.y, b.x, b.y, c.x, c.y);
    *current = end;
    *position = c;
  }
  Some(())
}

/// Locate the consumer before intercepting geometry. Brackets that feed
/// stroke, clipping or widening retain their existing raster playback.
pub(super) fn is_fill_bracket(data: &[u8], mut pos: usize) -> bool {
  let mut open = true;
  while let Some(header) = data.get(pos..).and_then(|tail| tail.first_chunk::<8>()) {
    let (kind, size) = header.split_at(4);
    let Some(kind) = Kind::from_raw(u32::from_le_bytes(kind.try_into().unwrap())) else {
      return false;
    };
    let size = u32::from_le_bytes(size.try_into().unwrap()) as usize;
    if size < 8 || size > data.len() - pos {
      return false;
    }
    match kind {
      Kind::AbortPath => return true,
      Kind::FillPath => return !open,
      Kind::EndPath if open => open = false,
      Kind::MoveToEx
      | Kind::LineTo
      | Kind::PolylineTo
      | Kind::PolylineTo16
      | Kind::PolyBezierTo
      | Kind::PolyBezierTo16
      | Kind::CloseFigure
        if open => {}
      k if is_state(k) => {}
      _ => return false,
    }
    pos += size;
  }
  false
}

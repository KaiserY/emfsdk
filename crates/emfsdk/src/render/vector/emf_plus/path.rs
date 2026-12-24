//! EMF+ paths in playback coordinates and custom caps in pen-width units.
use tiny_skia_path::{LineCap, LineJoin, Path, PathBuilder, Stroke, Transform};

use super::{
  EmfPlusLineCapType, EmfPlusLineJoinType, EmfPlusPathObject, EmfPlusPathPointType,
  EmfPlusPathPointTypeFlags, MetafileVectorPoint, expanded_path_point_types, line_points,
};
use crate::emfplus::{EmfPlusCustomLineCapData, EmfPlusCustomLineCapObject};

/// Keep the cubic controls. The point flags belong to the endpoint, including
/// the last point of each three-point Bezier segment (MS-EMFPLUS 2.2.1.6).
pub(super) fn path(
  source: &EmfPlusPathObject,
  map: impl Fn([f32; 2]) -> Option<MetafileVectorPoint>,
) -> Option<Path> {
  use EmfPlusPathPointType::{Bezier, Line, Start};
  let points = line_points(&source.points)?;
  let types = expanded_path_point_types(&source.point_types);
  if types.len() != points.len() {
    return None;
  }
  let mut builder = PathBuilder::new();
  let mut controls = [MetafileVectorPoint { x: 0., y: 0. }; 2];
  let mut pending = 0;
  let mut open = false;
  for (xy, ty) in points.into_iter().zip(types) {
    let point = map(xy)?;
    let flags = ty.path_point_flags();
    match ty.path_point_type()? {
      Start if pending == 0 && flags.is_empty() => {
        builder.move_to(point.x, point.y);
        open = true;
      }
      Line if open && pending == 0 => builder.line_to(point.x, point.y),
      Bezier if open && pending < 2 && flags.is_empty() => {
        controls[pending] = point;
        pending += 1;
      }
      Bezier if open && pending == 2 => {
        let [a, b] = controls;
        builder.cubic_to(a.x, a.y, b.x, b.y, point.x, point.y);
        pending = 0;
      }
      _ => return None,
    }
    if flags == EmfPlusPathPointTypeFlags::CLOSE_SUBPATH {
      builder.close();
      open = false;
    } else if !flags.is_empty() {
      return None;
    }
  }
  if pending != 0 {
    return None;
  }
  builder.finish()
}

pub(super) fn round_base(tip: MetafileVectorPoint, [wx, wy]: [f32; 2]) -> Option<Path> {
  PathBuilder::from_oval(tiny_skia_path::Rect::from_xywh(
    tip.x - 0.5 * wx,
    tip.y - 0.5 * wy,
    wx,
    wy,
  )?)
}

// Widen before applying the nonuniform picture transform. The
// resulting fill preserves round ends and joins on open Beziers.
pub(super) fn round_stroke(path: Path, [wx, wy]: [f32; 2]) -> Option<Path> {
  path
    .transform(Transform::from_scale(wx.recip(), wy.recip()))?
    .stroke(
      &Stroke {
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
      },
      8.,
    )?
    .transform(Transform::from_scale(wx, wy))
}

// Cap coordinates use the local normal and tangent. Compute the direction
// before the host stretches the recorded frame. Shorten only the shaft.
pub(super) fn custom_cap(
  object: &EmfPlusCustomLineCapObject,
  tip: &mut MetafileVectorPoint,
  other: MetafileVectorPoint,
  [wx, wy]: [f32; 2],
) -> Option<Path> {
  let EmfPlusCustomLineCapData::Default(cap) = object.parse_cap_data().ok()? else {
    return None;
  };
  if !matches!(
    cap.base_cap_kind()?,
    EmfPlusLineCapType::Flat | EmfPlusLineCapType::Round
  ) || !cap.width_scale.is_finite()
    || cap.width_scale <= 0.
    || !cap.base_inset.is_finite()
    || cap.base_inset < 0.
  {
    return None;
  }
  let data = cap.parse_optional_data().ok()?;
  if !data.trailing_data.is_empty() {
    return None;
  }
  let local = |[x, y]: [f32; 2]| Some(MetafileVectorPoint { x, y });
  let outline = match (data.fill_path, data.line_path) {
    (Some(fill), None) if fill.trailing_data.is_empty() => path(fill.path_data.path()?, local)?,
    (None, Some(line))
      if line.trailing_data.is_empty() && cap.stroke_start_cap == cap.stroke_end_cap =>
    {
      let line_cap = match cap.stroke_start_cap_kind()? {
        EmfPlusLineCapType::Flat => LineCap::Butt,
        EmfPlusLineCapType::Round => LineCap::Round,
        EmfPlusLineCapType::Square => LineCap::Square,
        _ => return None,
      };
      let line_join = match cap.stroke_join_kind()? {
        EmfPlusLineJoinType::Miter => LineJoin::Miter,
        EmfPlusLineJoinType::Round => LineJoin::Round,
        EmfPlusLineJoinType::Bevel => LineJoin::Bevel,
        _ => return None,
      };
      path(line.path_data.path()?, local)?.stroke(
        &Stroke {
          line_cap,
          line_join,
          miter_limit: cap.stroke_miter_limit,
          ..Stroke::default()
        },
        8.,
      )?
    }
    _ => return None,
  };
  let dx = (tip.x - other.x) / wx;
  let dy = (tip.y - other.y) / wy;
  let length = dx.hypot(dy);
  let inset = cap.base_inset * cap.width_scale;
  if !length.is_finite() || length <= inset {
    return None;
  }
  let (x, y) = (dx / length, dy / length);
  let (sx, sy) = (wx * cap.width_scale, wy * cap.width_scale);
  let transform = Transform::from_row(y * sx, -x * sy, x * sx, y * sy, tip.x, tip.y);
  tip.x -= x * wx * inset;
  tip.y -= y * wy * inset;
  outline.transform(transform)
}

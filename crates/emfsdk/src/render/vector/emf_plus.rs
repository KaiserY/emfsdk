//! Ordered EMF+ paths and bitmap layers used by Office OLE previews.

mod path;

use super::MetafileCurveStroke;
use crate::emfplus::EmfPlusCustomLineCapObject;
use std::collections::HashMap;

use crate::emfplus::{
  EmfPlusBrushData, EmfPlusBrushRef, EmfPlusCombineMode, EmfPlusDrawImagePointsData,
  EmfPlusImageData, EmfPlusImageDataType, EmfPlusLineCapType, EmfPlusLineJoinType,
  EmfPlusLineStyle, EmfPlusObjectAssembler, EmfPlusObjectData, EmfPlusPathObject,
  EmfPlusPathPointType, EmfPlusPathPointTypeFlags, EmfPlusPenDataFlags, EmfPlusPointData,
  EmfPlusRecord, EmfPlusRecordData, EmfPlusRecordFlags, EmfPlusRegionNodeData, EmfPlusUnitType,
};
use crate::types::{EmfPlusArgb, RectF};

use super::super::{
  EmfPlaybackGeometry, EmfTransform, RenderOptions,
  bitmap_picture::{emf_plus_bitmap_picture, emf_plus_image_destination, half_pixel_sampling},
  embedded_placeable_wmf_bytes, emf_plus_pie_parameters, emf_plus_rect, expanded_path_point_types,
  multiply_emf_plus_transform, xform_to_transform,
};
use super::{
  EmbeddedWmf, MetafileVectorDraw, MetafileVectorFill, MetafileVectorFillRule,
  MetafileVectorLineCap, MetafileVectorPoint, VectorEmfPlusControl,
};

struct Pen {
  stroke: MetafileCurveStroke,
  caps: [MetafileVectorLineCap; 2],
  custom: [Option<EmfPlusCustomLineCapObject>; 2],
}

#[derive(Clone, Copy)]
struct Graphics {
  transform: EmfTransform,
  clip: Option<[f32; 4]>,
  half_pixel_offset: Option<bool>,
}

pub(super) struct Replay {
  geometry: EmfPlaybackGeometry,
  options: RenderOptions,
  graphics: Graphics,
  saved: Vec<(u32, Graphics)>,
  assembler: EmfPlusObjectAssembler,
  objects: HashMap<u8, EmfPlusObjectData>,
  pending_object: bool,
  depth: usize,
  painted: bool,
  accept_embedded_wmf: bool,
  pub(super) embedded_wmf: Option<EmbeddedWmf>,
}

impl Replay {
  pub(super) fn new(
    geometry: EmfPlaybackGeometry,
    options: RenderOptions,
    accept_embedded_wmf: bool,
  ) -> Self {
    Self {
      geometry,
      options,
      graphics: Graphics {
        transform: EmfTransform::identity(),
        clip: None,
        half_pixel_offset: Some(false),
      },
      saved: Vec::new(),
      assembler: EmfPlusObjectAssembler::default(),
      objects: HashMap::new(),
      pending_object: false,
      depth: 0,
      painted: false,
      accept_embedded_wmf,
      embedded_wmf: None,
    }
  }

  // A GetDC interval may own every visible image in an EMF+ stream.
  // Only confirmed, representable bitmap pairs enter from classic GDI.
  pub(super) fn push_bitmap(
    &mut self,
    operations: &mut Vec<MetafileVectorDraw>,
    picture: super::super::MetafileBitmapPicture,
    clip: Option<[f32; 4]>,
  ) {
    operations.push(MetafileVectorDraw::Bitmap { picture, clip });
    self.painted = true;
  }

  pub(super) fn complete(&self) -> bool {
    (self.painted || self.embedded_wmf.is_some())
      && self.depth == 0
      && self.saved.is_empty()
      && !self.pending_object
  }

  pub(super) fn comment(
    &mut self,
    records: &[EmfPlusRecord],
    operations: &mut Vec<MetafileVectorDraw>,
  ) -> Option<VectorEmfPlusControl> {
    let mut control = VectorEmfPlusControl::default();
    let graphics_start = operations.len();
    for (index, record) in records.iter().enumerate() {
      let data = record.parse_data_relaxed().ok()?;
      if self.depth == 0 && !matches!(data, EmfPlusRecordData::Header(_)) {
        return None;
      }
      match data {
        EmfPlusRecordData::Header(_) => {
          self.depth += 1;
          control.header = true;
        }
        EmfPlusRecordData::Eof => self.depth -= 1,
        EmfPlusRecordData::GetDc if index + 1 == records.len() => control.get_dc = true,
        EmfPlusRecordData::SetPageTransform(page)
          if page.page_scale == 1.0
            && record.flags().page_unit() == Some(EmfPlusUnitType::Pixel) => {}
        EmfPlusRecordData::SetPixelOffsetMode(value) => {
          self.graphics.half_pixel_offset = value.pixel_offset_mode().map(half_pixel_sampling);
        }
        EmfPlusRecordData::SetAntiAliasMode(_)
        | EmfPlusRecordData::SetTextRenderingHint(_)
        | EmfPlusRecordData::SetInterpolationMode(_)
        | EmfPlusRecordData::SetCompositingQuality(_) => {}
        EmfPlusRecordData::SetWorldTransform(transform) => {
          self.graphics.transform = xform_to_transform(transform);
        }
        EmfPlusRecordData::ResetWorldTransform => {
          self.graphics.transform = EmfTransform::identity();
        }
        EmfPlusRecordData::MultiplyWorldTransform(value) => {
          multiply_emf_plus_transform(
            xform_to_transform(value.data),
            value.post_multiply,
            &mut self.graphics.transform,
          );
        }
        EmfPlusRecordData::Save(value) => {
          self.saved.push((value.stack_index, self.graphics));
        }
        EmfPlusRecordData::Restore(value) => {
          let index = self
            .saved
            .iter()
            .rposition(|(id, _)| *id == value.stack_index)?;
          self.graphics = self.saved[index].1;
          self.saved.truncate(index);
        }
        EmfPlusRecordData::Object(fragment) => {
          let object = self.assembler.push_for_playback(fragment).ok()?;
          self.pending_object = object.is_none();
          if let Some((id, object)) = object {
            self.objects.insert(id, object);
          }
        }
        EmfPlusRecordData::ResetClip => self.graphics.clip = None,
        EmfPlusRecordData::SetClipRect(value) => {
          let clip = self.clip_rect(value.clip_rect)?;
          self.set_clip(value.combine_mode_kind()?, Some(clip))?;
        }
        EmfPlusRecordData::SetClipRegion(value) => {
          let EmfPlusObjectData::Region(region) = self.objects.get(&value.object_id)? else {
            return None;
          };
          let nodes = region.parse_region_nodes().ok()?;
          let clip = match &nodes.first()?.data {
            EmfPlusRegionNodeData::Rect(rect) => Some(self.clip_rect(*rect)?),
            EmfPlusRegionNodeData::Infinite => None,
            EmfPlusRegionNodeData::Empty => Some([0.0; 4]),
            _ => return None,
          };
          self.set_clip(value.combine_mode_kind()?, clip)?;
        }
        EmfPlusRecordData::FillRects(value) => {
          let color = self.brush_color(value.brush)?;
          for rect in value.rects {
            let RectF {
              x,
              y,
              width,
              height,
            } = emf_plus_rect(rect);
            if width <= 0.0 || height <= 0.0 {
              return None;
            }
            let points = [
              [x, y],
              [x + width, y],
              [x + width, y + height],
              [x, y + height],
            ];
            operations.push(MetafileVectorDraw::Fill {
              fill: MetafileVectorFill {
                subpaths: vec![self.points(points)?],
                color,
                fill_rule: MetafileVectorFillRule::Winding,
              },
              clip: self.graphics.clip,
              excluded_clip: None,
            });
          }
        }
        EmfPlusRecordData::FillPie(value) => {
          let (rect, start, sweep) = emf_plus_pie_parameters(&value)?;
          if sweep == 0.0 {
            continue;
          }
          let color = self.brush_color(value.brush)?;
          let path = super::ellipse::Ellipse::plus_pie(rect, start, sweep, |x, y| {
            let point = self.map([x, y])?;
            Some(tiny_skia_path::Point::from_xy(point.x, point.y))
          })?;
          operations.push(MetafileVectorDraw::Curve {
            path,
            fill: Some(color),
            stroke: None,
            fill_rule: MetafileVectorFillRule::Alternate,
            clip: self.graphics.clip,
          });
        }
        EmfPlusRecordData::DrawLines(value) => {
          let points = self.points(line_points(&value.points)?)?;
          self.stroke(value.pen_id, vec![points], value.close_shape, operations)?;
        }
        EmfPlusRecordData::DrawPath(value) => {
          let EmfPlusObjectData::Path(path) = self.objects.get(&value.object_id)? else {
            return None;
          };
          let mut open = Vec::new();
          let mut closed = Vec::new();
          let Some(lines) = self.line_subpaths(path) else {
            let pen = self.pen(value.pen_id, true)?;
            let path = path::path(path, |p| self.map(p))?;
            if pen.caps[0] != pen.caps[1] {
              return None;
            }
            let (path, fill, stroke) = match pen.caps[0] {
              MetafileVectorLineCap::Flat => (path, None, Some(pen.stroke)),
              MetafileVectorLineCap::Round => (
                path::round_stroke(path, pen.stroke.width)?,
                Some(pen.stroke.color),
                None,
              ),
              MetafileVectorLineCap::Square => return None,
            };
            operations.push(MetafileVectorDraw::Curve {
              path,
              fill,
              stroke,
              fill_rule: MetafileVectorFillRule::Winding,
              clip: self.graphics.clip,
            });
            continue;
          };
          for (points, is_closed) in lines {
            if is_closed {
              closed.push(points);
            } else {
              open.push(points);
            }
          }
          if !open.is_empty() {
            self.stroke(value.pen_id, open, false, operations)?;
          }
          if !closed.is_empty() {
            self.stroke(value.pen_id, closed, true, operations)?;
          }
        }
        EmfPlusRecordData::FillPath(value) => {
          let EmfPlusObjectData::Path(path) = self.objects.get(&value.object_id)? else {
            return None;
          };
          // PowerPoint records the fill mode in the path object's flag word.
          let fill_rule =
            if path.path_point_flags & u32::from(EmfPlusRecordFlags::WINDING_FILL.bits()) != 0 {
              MetafileVectorFillRule::Winding
            } else {
              MetafileVectorFillRule::Alternate
            };
          let color = self.brush_color(value.brush)?;
          operations.push(if let Some(lines) = self.line_subpaths(path) {
            MetafileVectorDraw::Fill {
              fill: MetafileVectorFill {
                subpaths: lines.into_iter().map(|(points, _)| points).collect(),
                color,
                fill_rule,
              },
              clip: self.graphics.clip,
              excluded_clip: None,
            }
          } else {
            MetafileVectorDraw::Curve {
              path: path::path(path, |p| self.map(p))?,
              fill: Some(color),
              stroke: None,
              fill_rule,
              clip: self.graphics.clip,
            }
          });
        }
        EmfPlusRecordData::DrawImagePoints(value) if !self.options.suppress_bitmap_layers => {
          if self.accept_embedded_wmf
            && let Some(EmfPlusObjectData::Image(image)) = self.objects.get(&value.image_id)
            && image.image_data_type() == Some(EmfPlusImageDataType::Metafile)
          {
            if self.embedded_wmf.is_some() {
              return None;
            }
            self.embedded_wmf = Some(self.embedded_wmf_picture(&value, image)?);
            continue;
          }
          let picture = emf_plus_bitmap_picture(
            &self.objects,
            &value,
            self.graphics.half_pixel_offset?,
            self.options.max_pixels,
            |rect| self.image_rect(rect),
          )?;
          self.push_bitmap(operations, picture, self.graphics.clip);
        }
        _ => return None,
      }
    }
    self.painted |= operations.len() > graphics_start;
    Some(control)
  }

  fn map(&self, [x, y]: [f32; 2]) -> Option<MetafileVectorPoint> {
    let (x, y) = self.graphics.transform.apply_xy(x, y);
    let x = (x - self.geometry.origin_x) * self.geometry.scale_x / self.geometry.width as f32;
    let y = (y - self.geometry.origin_y) * self.geometry.scale_y / self.geometry.height as f32;
    (x.is_finite() && y.is_finite()).then_some(MetafileVectorPoint { x, y })
  }

  fn points(&self, points: impl IntoIterator<Item = [f32; 2]>) -> Option<Vec<MetafileVectorPoint>> {
    points.into_iter().map(|point| self.map(point)).collect()
  }

  fn brush_color(&self, brush: EmfPlusBrushRef) -> Option<[u8; 3]> {
    match brush {
      EmfPlusBrushRef::Color(color) => opaque_rgb(color),
      EmfPlusBrushRef::ObjectId(id) => {
        let EmfPlusObjectData::Brush(brush) = self.objects.get(&u8::try_from(id).ok()?)? else {
          return None;
        };
        let EmfPlusBrushData::Solid(brush) = brush.parse_brush_data_relaxed().ok()? else {
          return None;
        };
        opaque_rgb(brush.solid_color)
      }
    }
  }

  fn line_subpaths(
    &self,
    path: &EmfPlusPathObject,
  ) -> Option<Vec<(Vec<MetafileVectorPoint>, bool)>> {
    let points = self.points(line_points(&path.points)?)?;
    let types = expanded_path_point_types(&path.point_types);
    if points.len() != types.len() {
      return None;
    }
    let starts = types.iter().enumerate().filter_map(|(index, kind)| {
      (kind.path_point_type() == Some(EmfPlusPathPointType::Start)).then_some(index)
    });
    let mut paths = Vec::new();
    let mut start = 0;
    for end in starts.skip(1).chain(std::iter::once(points.len())) {
      let closed = line_subpath_closed(&types[start..end])?;
      paths.push((points[start..end].to_vec(), closed));
      start = end;
    }
    Some(paths)
  }

  fn image_rect(&self, rect: RectF) -> Option<RectF> {
    let transform = self.graphics.transform;
    if transform.m12 != 0.0 || transform.m21 != 0.0 || transform.m11 <= 0.0 || transform.m22 <= 0.0
    {
      return None;
    }
    let origin = self.map([rect.x, rect.y])?;
    Some(RectF {
      x: origin.x,
      y: origin.y,
      width: rect.width * transform.m11 * self.geometry.scale_x / self.geometry.width as f32,
      height: rect.height * transform.m22 * self.geometry.scale_y / self.geometry.height as f32,
    })
  }

  fn embedded_wmf_picture(
    &self,
    value: &EmfPlusDrawImagePointsData,
    image: &crate::emfplus::EmfPlusImageObject,
  ) -> Option<EmbeddedWmf> {
    if self.graphics.clip.is_some() {
      return None;
    }
    let rect = emf_plus_image_destination(&self.objects, value, |rect| self.image_rect(rect))?;
    let EmfPlusImageData::Metafile(metafile) = image.parse_image_data().ok()? else {
      return None;
    };
    let bytes = embedded_placeable_wmf_bytes(&metafile)?;
    let header = crate::wmf::WmfMetafileRef::from_bytes(&bytes)
      .ok()?
      .placeable_header?;
    let width = u32::try_from(i32::from(header.right) - i32::from(header.left)).ok()?;
    let height = u32::try_from(i32::from(header.bottom) - i32::from(header.top)).ok()?;
    if width == 0
      || height == 0
      || value.src_rect
        != (RectF {
          x: 0.0,
          y: 0.0,
          width: width as f32,
          height: height as f32,
        })
    {
      return None;
    }
    Some(EmbeddedWmf {
      data: bytes.into_owned(),
      bounds: [rect.x, rect.y, rect.width, rect.height],
      logical_size: [width, height],
    })
  }

  fn clip_rect(&self, rect: RectF) -> Option<[f32; 4]> {
    let transform = self.graphics.transform;
    if transform.m12 != 0.0 || transform.m21 != 0.0 || rect.width < 0.0 || rect.height < 0.0 {
      return None;
    }
    let a = self.map([rect.x, rect.y])?;
    let b = self.map([rect.x + rect.width, rect.y + rect.height])?;
    Some([a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y)])
  }

  fn set_clip(&mut self, mode: EmfPlusCombineMode, clip: Option<[f32; 4]>) -> Option<()> {
    self.graphics.clip = match mode {
      EmfPlusCombineMode::Replace => clip,
      EmfPlusCombineMode::Intersect => match (self.graphics.clip, clip) {
        (Some(a), Some(b)) => Some([
          a[0].max(b[0]),
          a[1].max(b[1]),
          a[2].min(b[2]),
          a[3].min(b[3]),
        ]),
        (a, b) => a.or(b),
      },
      _ => return None,
    };
    Some(())
  }

  fn stroke(
    &self,
    id: u8,
    mut subpaths: Vec<Vec<MetafileVectorPoint>>,
    closed: bool,
    operations: &mut Vec<MetafileVectorDraw>,
  ) -> Option<()> {
    if subpaths
      .iter()
      .any(|path| path.len() < if closed { 3 } else { 2 })
    {
      return None;
    }
    let pen = self.pen(id, closed || subpaths.iter().any(|path| path.len() > 2))?;
    let MetafileCurveStroke { color, width } = pen.stroke;
    let mut outlines = Vec::new();
    let mut line_cap = pen.caps[0];
    if pen.custom.iter().any(Option::is_some) {
      let [segment] = subpaths.as_mut_slice() else {
        return None;
      };
      let [a, b] = segment.as_mut_slice() else {
        return None;
      };
      // The two caps may have different shapes and insets. Project
      // both from the untrimmed segment and reject overlapping insets.
      let (start, end) = (*a, *b);
      for ((tip, other), cap) in [(&mut *a, end), (&mut *b, start)]
        .into_iter()
        .zip(&pen.custom)
      {
        if let Some(cap) = cap {
          outlines.push(path::custom_cap(cap, tip, other, width)?);
        }
      }
      if (b.x - a.x) * (end.x - start.x) + (b.y - a.y) * (end.y - start.y) <= 0. {
        return None;
      }
      // PDF applies one cap to both ends. A custom cap may have
      // a round base where the opposite end of the shaft is flat.
      if pen.caps[0] != pen.caps[1] {
        use MetafileVectorLineCap::{Flat, Round};
        let tip = match pen.caps {
          [Round, Flat] => a,
          [Flat, Round] => b,
          _ => return None,
        };
        line_cap = Flat;
        outlines.push(path::round_base(*tip, width)?);
      }
    } else if pen.caps[0] != pen.caps[1] {
      return None;
    }
    operations.push(MetafileVectorDraw::Stroke {
      subpaths,
      color,
      width,
      line_cap,
      dotted: false,
      closed,
      interior_clip: None,
      clip: self.graphics.clip,
      excluded_clip: None,
    });
    for path in outlines {
      operations.push(MetafileVectorDraw::Curve {
        path,
        fill: Some(color),
        stroke: None,
        fill_rule: MetafileVectorFillRule::Winding,
        clip: self.graphics.clip,
      });
    }
    Some(())
  }

  fn pen(&self, id: u8, needs_join: bool) -> Option<Pen> {
    let EmfPlusObjectData::Pen(pen) = self.objects.get(&id)? else {
      return None;
    };
    let payload = pen.parse_pen_payload_relaxed().ok()?;
    let pen = payload.pen_data;
    let supported = EmfPlusPenDataFlags::START_CAP
      | EmfPlusPenDataFlags::END_CAP
      | EmfPlusPenDataFlags::JOIN
      // Neither the miter limit nor the dash cap changes a solid
      // stroke with round joins (or one with no joins).
      | EmfPlusPenDataFlags::MITER_LIMIT
      | EmfPlusPenDataFlags::DASHED_LINE_CAP
      | EmfPlusPenDataFlags::LINE_STYLE
      | EmfPlusPenDataFlags::DASHED_LINE_OFFSET
      | EmfPlusPenDataFlags::COMPOUND_LINE
      | EmfPlusPenDataFlags::CUSTOM_START_CAP
      | EmfPlusPenDataFlags::CUSTOM_END_CAP;
    let optional = &pen.optional_data;
    if !(pen.flags() - supported).is_empty()
      || pen.pen_unit_kind() != Some(EmfPlusUnitType::World)
      || !pen.trailing_data.is_empty()
      || optional.line_style.is_some()
        && optional.line_style_kind() != Some(EmfPlusLineStyle::Solid)
      || optional.dash_offset.is_some_and(|offset| offset != 0.0)
      || optional
        .compound_line_data
        .as_ref()
        .is_some_and(|bands| bands.compound_line_data != [0.0, 1.0])
      || needs_join && optional.join_kind() != Some(EmfPlusLineJoinType::Round)
    {
      return None;
    }
    let start = optional
      .custom_start_cap_data
      .as_ref()
      .map(|data| data.parse_custom_start_cap())
      .transpose()
      .ok()?;
    let end = optional
      .custom_end_cap_data
      .as_ref()
      .map(|data| data.parse_custom_end_cap())
      .transpose()
      .ok()?;
    let cap = |raw, kind, object: &Option<EmfPlusCustomLineCapObject>| {
      let kind = match (raw, kind, object) {
        (None, _, None) => EmfPlusLineCapType::Flat,
        (_, Some(EmfPlusLineCapType::Custom), Some(object)) if !needs_join => {
          let crate::emfplus::EmfPlusCustomLineCapData::Default(data) =
            object.parse_cap_data().ok()?
          else {
            return None;
          };
          data.base_cap_kind()?
        }
        (_, Some(kind), None) => kind,
        _ => return None,
      };
      Some(match kind {
        EmfPlusLineCapType::Flat => MetafileVectorLineCap::Flat,
        EmfPlusLineCapType::Round => MetafileVectorLineCap::Round,
        EmfPlusLineCapType::Square => MetafileVectorLineCap::Square,
        _ => return None,
      })
    };
    let caps = [
      cap(optional.start_cap, optional.start_cap_kind(), &start)?,
      cap(optional.end_cap, optional.end_cap_kind(), &end)?,
    ];
    let transform = self.graphics.transform;
    if transform.m12 != 0.0 || transform.m21 != 0.0 {
      return None;
    }
    let width = [
      pen.pen_width * transform.m11.abs() * self.geometry.scale_x / self.geometry.width as f32,
      pen.pen_width * transform.m22.abs() * self.geometry.scale_y / self.geometry.height as f32,
    ];
    if width
      .iter()
      .any(|width| !width.is_finite() || *width <= 0.0)
    {
      return None;
    }
    let EmfPlusBrushData::Solid(brush) = payload.brush_object?.parse_brush_data_relaxed().ok()?
    else {
      return None;
    };
    Some(Pen {
      stroke: MetafileCurveStroke {
        color: opaque_rgb(brush.solid_color)?,
        width,
      },
      caps,
      custom: [start, end],
    })
  }
}

fn line_points(points: &EmfPlusPointData) -> Option<Vec<[f32; 2]>> {
  Some(match points {
    EmfPlusPointData::Float(points) => points.iter().map(|point| [point.x, point.y]).collect(),
    EmfPlusPointData::Compressed(points) => points
      .iter()
      .map(|point| [point.x.into(), point.y.into()])
      .collect(),
    EmfPlusPointData::Relative(_) => return None,
  })
}

fn line_subpath_closed(types: &[crate::emfplus::EmfPlusPathPointTypeValue]) -> Option<bool> {
  let (first, rest) = types.split_first()?;
  let (last, middle) = rest.split_last()?;
  if first.path_point_type() != Some(EmfPlusPathPointType::Start)
    || !first.path_point_flags().is_empty()
    || last.path_point_type() != Some(EmfPlusPathPointType::Line)
    || middle.iter().any(|point| {
      point.path_point_type() != Some(EmfPlusPathPointType::Line)
        || !point.path_point_flags().is_empty()
    })
  {
    return None;
  }
  match last.path_point_flags() {
    flags if flags.is_empty() => Some(false),
    EmfPlusPathPointTypeFlags::CLOSE_SUBPATH => Some(true),
    _ => None,
  }
}

fn opaque_rgb(color: EmfPlusArgb) -> Option<[u8; 3]> {
  (color.alpha == 255).then_some([color.red, color.green, color.blue])
}

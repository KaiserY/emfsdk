//! PowerPoint's vector-only placeable WMF playback.

use super::{
  MetafileVectorDraw, MetafileVectorFillRule, MetafileVectorLineCap, RenderOptions,
  VectorInterpreter, WmfMetafileRef,
};
use tiny_skia_path::{LineCap, LineJoin, PathBuilder, Stroke, Transform};

pub(super) fn realize_frame(
  interpreter: &mut VectorInterpreter,
  metafile: &WmfMetafileRef<'_>,
  options: RenderOptions,
) -> Option<[f32; 2]> {
  let header = metafile.placeable_header.as_ref()?;
  let device = options.wmf_conversion_profile?;
  if header.inch == 0
    || device.dpi.contains(&0)
    || device.device_millimeters.contains(&0)
    || device.device_pixels.contains(&0)
  {
    return None;
  }
  // SetWinMetaFileBits converts the placeable frame to hundredths of
  // a millimeter. The PDF form keeps that physical origin and rounds up
  // its bounds to hundredths of a point. The viewport uses whole display
  // pixels instead. The WMF window origin is independent of both.
  let axis = |i: usize, near: i16, far: i16| {
    let mm100 = |v: i16| (f64::from(v) * 2540. / f64::from(header.inch)).round();
    let scale =
      f64::from(device.device_pixels[i]) / (100. * f64::from(device.device_millimeters[i]));
    let pitch = 72. / f64::from(device.dpi[i]);
    let pixels = (mm100(far) - mm100(near)) * scale;
    let viewport = pixels.round();
    if !(1.0..=f64::from(i32::MAX)).contains(&viewport) {
      return None;
    }
    let size = (pixels * pitch * 100.).ceil() / 100.;
    Some((
      (mm100(near) * scale) as f32,
      viewport as i32,
      (size / pitch) as f32,
      size as f32,
    ))
  };
  let (left, w, sx, width) = axis(0, header.left, header.right)?;
  let (top, h, sy, height) = axis(1, header.top, header.bottom)?;
  let map = &mut interpreter.graphics.mapping;
  map.viewport_org_x = left.round_ties_even() as i32;
  map.viewport_org_y = top.round_ties_even() as i32;
  map.playback_origin_x = left;
  map.playback_origin_y = top;
  map.viewport_ext_x = w;
  map.viewport_ext_y = h;
  map.surface_width = sx;
  map.surface_height = sy;
  interpreter.office_emf_picture_frame = true;
  let size = [width, height];
  interpreter.hairline_width = Some(size.map(|extent| 0.14 / extent));
  Some(size)
}

// PowerPoint strokes thin pens in the form. Wider GDI pens become filled
// outlines before scaling the picture. PDF viewers otherwise enforce a
// device-pixel minimum, making downscaled line work visibly heavier.
pub(super) fn realize_pens(operations: &mut [MetafileVectorDraw], [w, h]: [f32; 2]) {
  for op in operations {
    let MetafileVectorDraw::Stroke {
      subpaths,
      color,
      width,
      line_cap,
      dotted: false,
      closed,
      interior_clip: None,
      clip,
      excluded_clip: None,
    } = op
    else {
      continue;
    };
    let diameter = (width[1] * h).max(0.14);
    *line_cap = MetafileVectorLineCap::Round;
    *width = [diameter / w, diameter / h];
    if diameter <= 1.0 {
      continue;
    }
    let mut builder = PathBuilder::new();
    for path in subpaths {
      let Some((first, rest)) = path.split_first() else {
        continue;
      };
      builder.move_to(first.x * w, first.y * h);
      for point in rest {
        builder.line_to(point.x * w, point.y * h);
      }
      if *closed {
        builder.close()
      }
    }
    let pen = Stroke {
      width: diameter,
      line_cap: LineCap::Round,
      line_join: LineJoin::Round,
      ..Default::default()
    };
    if let Some(path) = builder
      .finish()
      .and_then(|path| path.stroke(&pen, 1.))
      .and_then(|path| path.transform(Transform::from_scale(w.recip(), h.recip())))
    {
      *op = MetafileVectorDraw::Curve {
        path,
        fill: Some(*color),
        fill_rule: MetafileVectorFillRule::Winding,
        stroke: None,
        clip: *clip,
      };
    }
  }
}

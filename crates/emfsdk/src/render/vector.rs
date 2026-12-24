//! Strict vector lifting for classic solid-fill metafile streams.
//!
//! This interpreter is intentionally all-or-nothing. It returns a scene only
//! when every record that can paint is either representable as a solid closed
//! path or was explicitly suppressed after an independent layer extractor
//! lifted it. Callers retain the complete raster replay for every other
//! metafile. That keeps vector output faithful without treating a partially
//! understood record stream as complete.

use super::classic_path::{point_l, point_s};
use super::text_layer::EmfPlusPlayback;
use std::collections::HashMap;

use crate::common::SdkEnumValue;
use crate::emf::{
  EmfRecordData, EmfRecordType, EmrArcDirection, EmrComment, EmrMapMode,
  EmrModifyWorldTransformMode, EmrPenLineStyle, EmrPenType, EmrPolygonFillMode, EmrPublicComment,
  EmrStockObject, ExtTextOutOptions,
};
use crate::emfplus::EmfPlusRecordData;
use crate::types::{ColorRef, PointL, PointS, RectL, SizeL};
use crate::wmf::{
  WmfBinaryRasterOperation, WmfBrushStyle, WmfMapMode, WmfMetafileRef, WmfPenLineStyle,
  WmfPolyFillMode, WmfRecordData, WmfTernaryRasterOperationCode,
};

use super::{
  EmfPoint, EmfTransform, MetafileTextRun, RenderError, RenderOptions, RenderResult,
  emf_gdiplus_playback_geometry, extract_wmf_text_runs, is_emf, link_powerpoint_wmf_fonts,
  looks_like_metafile, nonzero_mapping_extent, scale_wmf_extent, wmf_initial_window,
  xform_to_transform,
};

mod ellipse;
mod emf_plus;
mod powerpoint;
mod word_pen;

/// The polygon fill rule active when a metafile path was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetafileVectorFillRule {
  /// Odd crossings fill a point (`ALTERNATE`).
  Alternate,
  /// Any nonzero winding count fills a point (`WINDING`).
  Winding,
}

/// A point normalized to the metafile playback surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MetafileVectorPoint {
  pub x: f32,
  pub y: f32,
}

/// One GDI fill operation.
///
/// All subpaths remain in one operation so `PolyPolygon` holes keep the
/// record's `ALTERNATE` or `WINDING` semantics.
#[derive(Clone, Debug, PartialEq)]
pub struct MetafileVectorFill {
  pub subpaths: Vec<Vec<MetafileVectorPoint>>,
  pub color: [u8; 3],
  pub fill_rule: MetafileVectorFillRule,
}

/// One solid brush application. Bracketed GDI paths preserve their Bézier
/// controls and subpath boundaries through PDF export.
#[derive(Clone, Debug, PartialEq)]
pub enum MetafileFillOperation {
  Polygon(MetafileVectorFill),
  Path {
    path: tiny_skia_path::Path,
    color: [u8; 3],
    fill_rule: MetafileVectorFillRule,
  },
}

/// A completely representable classic EMF/WMF solid-fill scene.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetafileVectorScene {
  pub fills: Vec<MetafileVectorFill>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetafileVectorLineCap {
  Flat,
  Round,
  Square,
}

/// An ordered metafile operation, including its device-space clipping.
#[derive(Clone, Debug, PartialEq)]
pub enum MetafileVectorDraw {
  /// An eight-by-eight DIB tile, top row first, MSB at the left.
  /// A set bit selects the foreground stored in the fill.
  Pattern {
    fill: MetafileVectorFill,
    rows: [u8; 8],
    device_pixels: [u32; 2],
    background: [u8; 3],
    clip: Option<[f32; 4]>,
    excluded_clip: Option<[f32; 4]>,
  },
  Fill {
    fill: MetafileVectorFill,
    clip: Option<[f32; 4]>,
    /// A rectangular hole inside the DC clip.
    excluded_clip: Option<[f32; 4]>,
  },
  Stroke {
    subpaths: Vec<Vec<MetafileVectorPoint>>,
    color: [u8; 3],
    /// Pen diameter along the two normalized playback axes.
    width: [f32; 2],
    line_cap: MetafileVectorLineCap,
    /// Alternate one pen width of ink with one pen width of space.
    dotted: bool,
    closed: bool,
    /// Clip a doubled inside-frame outline to the interiors of its subpaths.
    interior_clip: Option<MetafileVectorFillRule>,
    clip: Option<[f32; 4]>,
    /// A rectangular hole inside the DC clip.
    excluded_clip: Option<[f32; 4]>,
  },
  Curve {
    path: tiny_skia_path::Path,
    fill: Option<[u8; 3]>,
    fill_rule: MetafileVectorFillRule,
    stroke: Option<MetafileCurveStroke>,
    clip: Option<[f32; 4]>,
  },
  Bitmap {
    picture: super::MetafileBitmapPicture,
    clip: Option<[f32; 4]>,
  },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MetafileCurveStroke {
  pub color: [u8; 3],
  /// Pen diameter along the two normalized playback axes.
  pub width: [f32; 2],
}

/// A complete classic solid-brush/cosmetic-pen fixed-output drawing.
///
/// Kept separate from the established fill-only scene so existing callers
/// retain their completeness and raster-fallback contract.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetafileVectorDrawing {
  pub operations: Vec<MetafileVectorDraw>,
}

/// Vector operations and the insertion point of each selected-font text record.
/// Clip bounds are normalized to the same picture frame as the operations.
#[derive(Clone, Debug, PartialEq)]
pub struct MetafileTextDrawing {
  pub drawing: MetafileVectorDrawing,
  pub text: Vec<MetafileTextPlacement>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetafileTextPlacement {
  pub preceding_operations: usize,
  pub clip: Option<[f32; 4]>,
}

pub struct PowerPointEmbeddedWmfDrawing {
  /// Origin and extent in the enclosing EMF+ picture's normalized coordinates.
  pub bounds: [f32; 4],
  pub logical_size: [u32; 2],
  pub drawing: MetafileTextDrawing,
  pub runs: Vec<MetafileTextRun>,
}

struct EmbeddedWmf {
  data: Vec<u8>,
  bounds: [f32; 4],
  logical_size: [u32; 2],
}

/// Consecutive vector operations or a source bitmap in metafile playback order.
#[derive(Clone, Debug, PartialEq)]
pub enum MetafilePictureLayer {
  Drawing(MetafileVectorDrawing),
  Bitmap(super::MetafileBitmapPicture),
}

/// Preserve the order of paths and SRCCOPY bitmaps in a Word fixed-output
/// picture. Text can be separated only when it follows all visible graphics.
pub fn extract_word_wmf_picture_layers(
  data: &[u8],
  options: RenderOptions,
) -> RenderResult<Option<Vec<MetafilePictureLayer>>> {
  use crate::wmf::WmfRecordFunction as F;
  if !options.office.word_vector_pens
    || !crate::wmf::looks_like_wmf(data)
    || options.monochrome_dib_palette_override.is_some()
  {
    return Ok(None);
  }
  let source = WmfMetafileRef::from_bytes(data)?;
  let mut bitmap = false;
  let mut other_paint = false;
  for record in source.records() {
    match record.normalized_function_kind() {
      Some(F::StretchDib) => bitmap = true,
      Some(F::Polygon | F::PolyPolygon | F::Polyline | F::LineTo | F::TextOut | F::ExtTextOut) => {
        other_paint = true
      }
      _ => {}
    }
    if bitmap && other_paint {
      break;
    }
  }
  if !bitmap || !other_paint || crate::wmf::embedded_emf(source)?.is_some() {
    return Ok(None);
  }
  let mut layers = Vec::new();
  let Some(mut interpreter) =
    extract_wmf_interpreter(source, options, WmfVectorMode::Picture, Some(&mut layers))
      .map_err(RenderError::from)?
  else {
    return Ok(None);
  };
  flush_picture_drawing(&mut interpreter, &mut layers);
  Ok(Some(layers))
}

/// Preserve classic EMF vectors and opaque full-source SRCCOPY bitmaps in
/// playback order on the fractional reference-device frame.
pub fn extract_classic_emf_picture_layers(
  data: &[u8],
  options: RenderOptions,
) -> RenderResult<Option<Vec<MetafilePictureLayer>>> {
  emf_picture_layers(data, options, EmfVectorMode::Picture)
}

/// Word places floating classic EMF pictures on the physical recording
/// frame. Keep complete paths and opaque DIBs in their original paint order.
pub fn extract_word_emf_picture_layers(
  data: &[u8],
  options: RenderOptions,
) -> RenderResult<Option<Vec<MetafilePictureLayer>>> {
  emf_picture_layers(data, options, EmfVectorMode::WordPicture)
}

fn emf_picture_layers(
  data: &[u8],
  options: RenderOptions,
  mode: EmfVectorMode<'_>,
) -> RenderResult<Option<Vec<MetafilePictureLayer>>> {
  if !is_emf(data)
    || options.lifted.bitmaps
    || options.lifted.text
    || options.lifted.solid_pattern_rects
    || options.monochrome_dib_palette_override.is_some()
  {
    return Ok(None);
  }
  let picture = super::EmfPicture::from_bytes(data).map_err(RenderError::from)?;
  if mode == EmfVectorMode::Picture && !picture.content.has_stretch_dib {
    return Ok(None);
  }
  let mut layers = Vec::new();
  let Some(mut interpreter) =
    play_emf(picture, options, mode, Some(&mut layers)).map_err(RenderError::from)?
  else {
    return Ok(None);
  };
  flush_picture_drawing(&mut interpreter, &mut layers);
  for layer in &mut layers {
    if let MetafilePictureLayer::Drawing(drawing) = layer {
      for operation in &mut drawing.operations {
        let (MetafileVectorDraw::Pattern { clip, .. }
        | MetafileVectorDraw::Fill { clip, .. }
        | MetafileVectorDraw::Stroke { clip, .. }
        | MetafileVectorDraw::Curve { clip, .. }
        | MetafileVectorDraw::Bitmap { clip, .. }) = operation;
        let [left, top, right, bottom] = clip.unwrap_or([0.0, 0.0, 1.0, 1.0]);
        *clip = Some([left.max(0.0), top.max(0.0), right.min(1.0), bottom.min(1.0)]);
      }
    }
  }
  Ok(Some(layers))
}

fn flush_picture_drawing(
  interpreter: &mut VectorInterpreter,
  layers: &mut Vec<MetafilePictureLayer>,
) {
  if let Some(operations) = &mut interpreter.drawing
    && !operations.is_empty()
  {
    layers.push(MetafilePictureLayer::Drawing(MetafileVectorDrawing {
      operations: std::mem::take(operations),
    }));
  }
}

/// A vector prefix followed by the remaining WMF playback in source order.
///
/// The residual metafile retains fonts, colours, DC state and original text
/// records. It contains no graphics already lifted into `drawing`.
#[derive(Clone, Debug, PartialEq)]
pub struct MetafileVectorPrefix {
  pub drawing: MetafileVectorDrawing,
  pub residual_metafile: Vec<u8>,
}

/// Lift a complete classic EMF drawing after independent layers were removed.
///
/// This is the fixed-output path for solid fills, one-device-pixel pens and
/// rectangular DC clips. Under the Word fixed-output profile, classic WMF
/// solid pens retain their logical widths and flat caps. Unsupported paint,
/// pen styles, destination operations and non-rectangular clips still reject
/// the entire scene. EMF+ retains its established path.
pub fn extract_metafile_vector_drawing_with_options(
  data: &[u8],
  content_type: Option<&str>,
  options: RenderOptions,
) -> RenderResult<Option<MetafileVectorDrawing>> {
  if !looks_like_metafile(data, content_type) {
    return Ok(None);
  }
  let embedded;
  let data = if is_emf(data) {
    data
  } else {
    let source = WmfMetafileRef::from_bytes(data)?;
    embedded = crate::wmf::embedded_emf(source)?;
    let Some(embedded) = &embedded else {
      return if options.office.word_vector_pens {
        let mode = if options.lifted.text
          && supported_wmf_text(source, options, WmfTextOutput::AfterGraphics)
        {
          WmfVectorMode::BeforeText
        } else {
          WmfVectorMode::Drawing
        };
        extract_wmf_interpreter(source, options, mode, None)
          .map(|interpreter| interpreter.map(VectorInterpreter::into_drawing))
          .map_err(RenderError::from)
      } else {
        Ok(None)
      };
    };
    &embedded.data
  };
  extract_emf_interpreter(data, options, EmfVectorMode::Drawing, None)
    .map(|interpreter| interpreter.map(VectorInterpreter::into_drawing))
    .map_err(RenderError::from)
}

/// Recover the complete vector paint of a standalone PowerPoint WMF picture.
pub fn extract_powerpoint_wmf_picture_drawing(
  data: &[u8],
  options: RenderOptions,
) -> RenderResult<Option<MetafileVectorDrawing>> {
  if !crate::wmf::looks_like_wmf(data) {
    return Ok(None);
  }
  let source = WmfMetafileRef::from_bytes(data)?;
  if crate::wmf::embedded_emf(source)?.is_some() {
    return Ok(None);
  }
  extract_wmf_interpreter(source, options, WmfVectorMode::PowerPointPicture, None)
    .map(|interpreter| interpreter.map(VectorInterpreter::into_drawing))
    .map_err(RenderError::from)
}

/// Split the leading Word WMF graphics at the first text record.
///
/// Text stays in the existing renderer, including opaque backgrounds, clipping,
/// LOGFONT widths and GDI font realization. The residual retains later
/// graphics in sequence with the text. The complete stream must use
/// destination-independent drawing before it can be split across surfaces.
pub fn extract_metafile_vector_prefix_with_options(
  data: &[u8],
  content_type: Option<&str>,
  options: RenderOptions,
) -> RenderResult<Option<MetafileVectorPrefix>> {
  use crate::wmf::WmfRecordFunction as F;
  if !options.office.word_vector_pens || !looks_like_metafile(data, content_type) || is_emf(data) {
    return Ok(None);
  }
  let source = WmfMetafileRef::from_bytes(data)?;
  if crate::wmf::embedded_emf(source)?.is_some() {
    return Ok(None);
  }
  let Some(first_text) = source.records().position(|record| {
    matches!(
      record.normalized_function_kind(),
      Some(F::TextOut | F::ExtTextOut)
    )
  }) else {
    return Ok(None);
  };
  let Some(interpreter) = extract_wmf_interpreter(source, options, WmfVectorMode::Prefix, None)
    .map_err(RenderError::from)?
  else {
    return Ok(None);
  };
  let operations = interpreter.drawing.unwrap_or_default();
  if operations.is_empty() {
    return Ok(None);
  }
  let mut residual = crate::wmf::WmfMetafile {
    placeable_header: source.placeable_header,
    header: source.header,
    records: source
      .records()
      .enumerate()
      .filter_map(|(index, record)| {
        if index >= first_text {
          return Some(record.into_owned());
        }
        match record.normalized_function_kind() {
          Some(F::Polygon | F::PolyPolygon | F::Polyline) => None,
          Some(F::LineTo) => {
            // LineTo updates the DC current position; deleting it would move
            // a later TA_UPDATECP text run. MoveTo retains that state change.
            let mut record = record.into_owned();
            record.function = F::MoveTo.raw();
            Some(record)
          }
          _ => Some(record.into_owned()),
        }
      })
      .collect(),
    trailing_data: source.trailing_data().to_vec(),
  };
  residual.header.file_size_words = residual
    .computed_file_size_words()
    .map_err(|err| RenderError::from(err.to_string()))?;
  residual.header.max_record_words = residual
    .computed_max_record_words()
    .map_err(|err| RenderError::from(err.to_string()))?;
  Ok(Some(MetafileVectorPrefix {
    drawing: MetafileVectorDrawing { operations },
    residual_metafile: residual
      .to_bytes()
      .map_err(|err| RenderError::from(err.to_string()))?,
  }))
}

/// Extracts a vector scene using the metafile's self-contained playback
/// geometry.
pub fn extract_metafile_vector_scene(
  data: &[u8],
  content_type: Option<&str>,
) -> RenderResult<Option<MetafileVectorScene>> {
  extract_metafile_vector_scene_with_options(data, content_type, RenderOptions::default())
}

/// Extracts a vector scene when the entire remaining visible stream is a
/// supported classic solid-fill subset.
///
/// `Ok(None)` is a normal completeness fallback, not a malformed-file error.
/// Suppression options are accepted only for records whose visible output is
/// independently lifted; a cosmetic line may disappear with its following
/// `PATCOPY` rectangle only when their one-device-pixel geometry and color
/// prove that the later opaque rectangle completely covers the line.
/// For non-placeable WMF streams, `options.wmf.external_header` supplies the
/// same `METAFILEPICT` playback rectangle used by raster replay.
pub fn extract_metafile_vector_scene_with_options(
  data: &[u8],
  content_type: Option<&str>,
  options: RenderOptions,
) -> RenderResult<Option<MetafileVectorScene>> {
  let Some(operations) = extract_metafile_fill_operations(data, content_type, options)? else {
    return Ok(None);
  };
  let fills = operations
    .into_iter()
    .map(|operation| match operation {
      MetafileFillOperation::Polygon(fill) => Some(fill),
      MetafileFillOperation::Path { .. } => None,
    })
    .collect::<Option<Vec<_>>>();
  Ok(fills.map(|fills| MetafileVectorScene { fills }))
}

/// Returns a placeable WMF's normalized solid fills and the sampling scale
/// for the image effect's transparent printer bitmap.
pub fn extract_wmf_effect_vector_scene(
  data: &[u8],
  options: RenderOptions,
  destination: [u32; 2],
) -> RenderResult<Option<(MetafileVectorScene, [f32; 2])>> {
  let Ok(metafile) = WmfMetafileRef::from_bytes(data) else {
    return Ok(None);
  };
  if metafile.placeable_header.is_none()
    || options.wmf.conversion_profile.is_none()
    || !matches!(crate::wmf::embedded_emf(metafile), Ok(None))
  {
    return Ok(None);
  }
  let (mapping, _) = VectorMapping::wmf(&metafile, options);
  // GDI+ addresses both the source and destination by their terminal
  // sample centers when drawing to a bitmap. The vector scene retains
  // normalized coordinates over the full inclusive source extent.
  let scale = |source: f32, target: u32| {
    source * target.saturating_sub(1).max(1) as f32 / (source - 1.0).max(1.0)
  };
  let playback_scale = [
    scale(mapping.surface_width, destination[0]),
    scale(mapping.surface_height, destination[1]),
  ];
  extract_metafile_vector_scene_with_options(data, None, options)
    .map(|scene| scene.map(|scene| (scene, playback_scale)))
}

pub(super) fn map_effect_bitmap(
  metafile: &WmfMetafileRef<'_>,
  options: RenderOptions,
  state: &mut super::WmfSolidRectState,
) -> Option<()> {
  // Translated frames also need fractional playback origins. Leave
  // those to the interpreter until the bitmap state can retain them.
  let header = metafile.placeable_header.as_ref()?;
  if header.left != 0 || header.top != 0 {
    return None;
  }
  let (mapping, pixels) = VectorMapping::wmf(metafile, options);
  pixels?;
  state.viewport_ext_x = mapping.viewport_ext_x;
  state.viewport_ext_y = mapping.viewport_ext_y;
  state.natural_width = (mapping.surface_width - 1.).max(1.);
  state.natural_height = (mapping.surface_height - 1.).max(1.);
  Some(())
}

/// Extract a complete solid-fill stream, including classic EMF path brackets.
/// Coordinates use the same normalized playback surface for polygons and curves.
pub fn extract_metafile_fill_operations(
  data: &[u8],
  content_type: Option<&str>,
  options: RenderOptions,
) -> RenderResult<Option<Vec<MetafileFillOperation>>> {
  if !looks_like_metafile(data, content_type) {
    return Ok(None);
  }
  let result = if is_emf(data) {
    extract_emf_interpreter(data, options, EmfVectorMode::Fills, None)
  } else {
    let source = WmfMetafileRef::from_bytes(data)?;
    match crate::wmf::embedded_emf(source) {
      Ok(Some(embedded)) => {
        extract_emf_interpreter(&embedded.data, options, EmfVectorMode::Fills, None)
      }
      _ => extract_wmf_interpreter(source, options, WmfVectorMode::Scene, None),
    }
  };
  result
    .map(|state| state.map(|state| state.fills))
    .map_err(RenderError::from)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VectorBrush {
  Pattern {
    foreground: [u8; 3],
    background: [u8; 3],
    rows: [u8; 8],
    device_pixels: [u32; 2],
  },
  Solid([u8; 3]),
  Null,
  Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VectorPen {
  Null,
  SolidCosmetic([u8; 3]),
  DottedCosmetic([u8; 3]),
  Hairline([u8; 3]),
  Logical {
    color: [u8; 3],
    width: u16,
    inside_frame: bool,
  },
  Word(word_pen::Pen),
  Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VectorObject {
  Monochrome {
    rows: [u8; 8],
    device_pixels: [u32; 2],
  },
  Brush(VectorBrush),
  Pen(VectorPen),
  Other,
}

#[derive(Clone, Copy, Debug)]
struct VectorMapping {
  surface_width: f32,
  surface_height: f32,
  playback_origin_x: f32,
  playback_origin_y: f32,
  playback_scale_x: f32,
  playback_scale_y: f32,
  window_org_x: i32,
  window_org_y: i32,
  window_ext_x: i32,
  window_ext_y: i32,
  viewport_org_x: i32,
  viewport_org_y: i32,
  viewport_ext_x: i32,
  viewport_ext_y: i32,
  world_transform: EmfTransform,
  map_mode: EmrMapMode,
}

struct WmfVectorAxis {
  far_mm100: i32,
  frame_origin: f32,
  surface: f32,
  viewport_origin: i32,
  viewport: i32,
}

fn wmf_vector_axes(
  origin: [f64; 2],
  extent: [f64; 2],
  inch: u32,
  pixels: [u32; 2],
  millimeters: [u32; 2],
) -> [WmfVectorAxis; 2] {
  let mm100_per_pixel: [f64; 2] =
    std::array::from_fn(|axis| f64::from(millimeters[axis]) * 100.0 / f64::from(pixels[axis]));
  let pixel_scale: [f64; 2] =
    std::array::from_fn(|axis| 2540.0 / (f64::from(inch) * mm100_per_pixel[axis]));
  let mut device_origin: [f64; 2] = std::array::from_fn(|axis| origin[axis] * pixel_scale[axis]);
  let mut device_extent: [f64; 2] = std::array::from_fn(|axis| extent[axis] * pixel_scale[axis]);
  // Native conversion keeps logical coordinates as device coordinates
  // when either realized dimension is below 20 pixels. This is a joint
  // boundary, not an independent scale clamp on each axis.
  if device_extent.iter().any(|value| *value < 20.0) {
    device_origin = origin;
    device_extent = extent;
  }
  let frame_origin: [f64; 2] = std::array::from_fn(|axis| {
    (device_origin[axis] * mm100_per_pixel[axis]).round_ties_even() / mm100_per_pixel[axis]
  });
  std::array::from_fn(|i| {
    // The recorded frame addresses the last pixel. Vector playback
    // restores the inclusive endpoint while preserving the fractional origin.
    let far = ((device_origin[i] + device_extent[i] - 1.) * mm100_per_pixel[i]).round_ties_even();
    WmfVectorAxis {
      far_mm100: far as i32,
      frame_origin: frame_origin[i] as f32,
      surface: (far / mm100_per_pixel[i] - frame_origin[i] + 1.).max(1.) as f32,
      viewport_origin: device_origin[i].round_ties_even() as i32,
      viewport: device_extent[i].round_ties_even().max(1.0) as i32,
    }
  })
}

impl super::WmfImageReference {
  // A placeable picture with a single bitmap uses the same inclusive
  // recording frame as paths. Keep the source DIB at its own resolution.
  pub(super) fn bitmap_viewport_scale(
    self,
    header: crate::wmf::WmfPlaceableHeader,
  ) -> Option<[f32; 2]> {
    if header.inch == 0
      || header.right <= 0
      || header.bottom <= 0
      || self.device_pixels.contains(&0)
      || self.device_millimeters.contains(&0)
    {
      return None;
    }
    let axes = wmf_vector_axes(
      [0.; 2],
      [f64::from(header.right), f64::from(header.bottom)],
      u32::from(header.inch),
      self.device_pixels,
      self.device_millimeters,
    );
    Some(axes.map(|a| a.viewport as f32 / a.surface))
  }

  /// Inclusive far corner in hundredths of a millimetre and viewport
  /// extent in pixels for a vector control with an implicit placeable frame.
  pub fn control_vector_frame(self, logical_size: [u32; 2]) -> Option<([i32; 2], [i32; 2])> {
    if self.fallback_units_per_inch == 0
      || self.device_pixels.contains(&0)
      || self.device_millimeters.contains(&0)
      || logical_size.contains(&0)
    {
      return None;
    }
    let axes = wmf_vector_axes(
      [0.; 2],
      logical_size.map(f64::from),
      self.fallback_units_per_inch,
      self.device_pixels,
      self.device_millimeters,
    );
    Some((
      axes.each_ref().map(|a| a.far_mm100),
      axes.map(|a| a.viewport),
    ))
  }
}

impl VectorMapping {
  fn emf(geometry: super::EmfPlaybackGeometry) -> Self {
    Self {
      surface_width: geometry.width.max(1) as f32,
      surface_height: geometry.height.max(1) as f32,
      playback_origin_x: geometry.origin_x,
      playback_origin_y: geometry.origin_y,
      playback_scale_x: geometry.scale_x,
      playback_scale_y: geometry.scale_y,
      window_org_x: 0,
      window_org_y: 0,
      window_ext_x: geometry.width as i32,
      window_ext_y: geometry.height as i32,
      viewport_org_x: 0,
      viewport_org_y: 0,
      viewport_ext_x: geometry.width as i32,
      viewport_ext_y: geometry.height as i32,
      map_mode: EmrMapMode::Text,
      world_transform: EmfTransform::identity(),
    }
  }

  fn wmf(metafile: &WmfMetafileRef<'_>, options: RenderOptions) -> (Self, Option<[f32; 2]>) {
    let (window_org_x, window_org_y, window_ext_x, window_ext_y) =
      wmf_initial_window(metafile, options.wmf.external_header);
    let surface_width = window_ext_x.unsigned_abs().max(1) as f32;
    let surface_height = window_ext_y.unsigned_abs().max(1) as f32;
    Self {
      surface_width,
      surface_height,
      playback_origin_x: 0.0,
      playback_origin_y: 0.0,
      playback_scale_x: 1.0,
      playback_scale_y: 1.0,
      window_org_x,
      window_org_y,
      window_ext_x: nonzero_mapping_extent(window_ext_x),
      window_ext_y: nonzero_mapping_extent(window_ext_y),
      viewport_org_x: 0,
      viewport_org_y: 0,
      viewport_ext_x: surface_width as i32,
      viewport_ext_y: surface_height as i32,
      map_mode: EmrMapMode::Anisotropic,
      world_transform: EmfTransform::identity(),
    }
    .with_wmf_conversion(metafile, options)
  }

  fn with_wmf_conversion(
    mut self,
    metafile: &WmfMetafileRef<'_>,
    options: RenderOptions,
  ) -> (Self, Option<[f32; 2]>) {
    let (Some(header), Some(profile)) = (
      metafile.placeable_header.as_ref(),
      options.wmf.conversion_profile,
    ) else {
      return (self, None);
    };
    if header.inch == 0
      || header.right <= header.left
      || header.bottom <= header.top
      || profile.device_pixels.contains(&0)
      || profile.device_millimeters.contains(&0)
    {
      return (self, None);
    }

    // Word lifts placeable WMF paths through GdipConvertToEmfPlus. The
    // reference DC's physical resolution realizes both the original origin
    // and extent; its logical DPI is not the Device/Millimeters ratio.
    let origin = [f64::from(header.left), f64::from(header.top)];
    let extent = [
      f64::from(header.bounding_box_width()),
      f64::from(header.bounding_box_height()),
    ];
    let axes = wmf_vector_axes(
      origin,
      extent,
      u32::from(header.inch),
      profile.device_pixels,
      profile.device_millimeters,
    );
    self.surface_width = axes[0].surface;
    self.surface_height = axes[1].surface;
    self.playback_origin_x = axes[0].frame_origin;
    self.playback_origin_y = axes[1].frame_origin;
    self.viewport_org_x = axes[0].viewport_origin;
    self.viewport_org_y = axes[1].viewport_origin;
    self.viewport_ext_x = axes[0].viewport;
    self.viewport_ext_y = axes[1].viewport;
    let form_pixels = [
      self.viewport_ext_x as f32 + 1.0,
      self.viewport_ext_y as f32 + 1.0,
    ];
    (self, Some(form_pixels))
  }

  fn map_point(self, point: EmfPoint) -> Option<MetafileVectorPoint> {
    self.map_xy(point.x as f32, point.y as f32)
  }

  fn map_xy(self, x: f32, y: f32) -> Option<MetafileVectorPoint> {
    let (x, y) = self.world_transform.apply_xy(x, y);
    let [scale_x, scale_y] = self.page_scale();
    let x = ((self.viewport_org_x as f32 + (x - self.window_org_x as f32) * scale_x
      - self.playback_origin_x)
      * self.playback_scale_x)
      / self.surface_width;
    let y = ((self.viewport_org_y as f32 + (y - self.window_org_y as f32) * scale_y
      - self.playback_origin_y)
      * self.playback_scale_y)
      / self.surface_height;
    (x.is_finite() && y.is_finite()).then_some(MetafileVectorPoint { x, y })
  }

  fn page_scale(self) -> [f32; 2] {
    [
      self.viewport_ext_x as f32 / nonzero_mapping_extent(self.window_ext_x) as f32,
      self.viewport_ext_y as f32 / nonzero_mapping_extent(self.window_ext_y) as f32,
    ]
  }

  fn offset_to_pixel_center(self, mut point: MetafileVectorPoint) -> MetafileVectorPoint {
    point.x += 0.5 * self.playback_scale_x / self.surface_width;
    point.y += 0.5 * self.playback_scale_y / self.surface_height;
    point
  }

  fn map_device_point(self, point: EmfPoint, centered: bool) -> Option<MetafileVectorPoint> {
    let point = self.map_point(point)?;
    // Classic polygon/line playback addresses device pixel centers. Its
    // outer endpoint is separate from the inclusive GDI+ header surface.
    // Rectangle records retain their explicit inclusive box below.
    let offset = if centered { 0.5 } else { 0.0 };
    let x = (point.x * self.surface_width + offset) / (self.surface_width - 1.0);
    let y = (point.y * self.surface_height + offset) / (self.surface_height - 1.0);
    (x.is_finite() && y.is_finite()).then_some(MetafileVectorPoint { x, y })
  }

  fn map_clip_rect(self, rect: crate::types::RectL) -> Option<[f32; 4]> {
    let points = [
      EmfPoint {
        x: rect.left,
        y: rect.top,
      },
      EmfPoint {
        x: rect.right,
        y: rect.top,
      },
      EmfPoint {
        x: rect.right,
        y: rect.bottom,
      },
      EmfPoint {
        x: rect.left,
        y: rect.bottom,
      },
    ];
    let mapped = points.map(|point| self.map_point(point));
    let [Some(a), Some(b), Some(c), Some(d)] = mapped else {
      return None;
    };
    if !((a.y == b.y && b.x == c.x && c.y == d.y && d.x == a.x)
      || (a.x == b.x && b.y == c.y && c.x == d.x && d.y == a.y))
    {
      return None;
    }
    Some([a.x.min(c.x), a.y.min(c.y), a.x.max(c.x), a.y.max(c.y)])
  }

  fn reset_for_emf_device_context(mut self) -> Self {
    let width = self.surface_width.max(1.0).round() as i32;
    let height = self.surface_height.max(1.0).round() as i32;
    self.window_org_x = 0;
    self.window_org_y = 0;
    self.window_ext_x = width;
    self.window_ext_y = height;
    self.viewport_org_x = 0;
    self.viewport_org_y = 0;
    self.viewport_ext_x = width;
    self.viewport_ext_y = height;
    self.map_mode = EmrMapMode::Text;
    self.world_transform = EmfTransform::identity();
    self
  }

  fn is_identity_device_mapping(self) -> bool {
    let width = self.surface_width.max(1.0).round() as i32;
    let height = self.surface_height.max(1.0).round() as i32;
    self.window_org_x == 0
      && self.window_org_y == 0
      && self.window_ext_x == width
      && self.window_ext_y == height
      && self.viewport_org_x == 0
      && self.viewport_org_y == 0
      && self.viewport_ext_x == width
      && self.viewport_ext_y == height
      && self.world_transform.m11 == 1.0
      && self.world_transform.m12 == 0.0
      && self.world_transform.m21 == 0.0
      && self.world_transform.m22 == 1.0
      && self.world_transform.dx == 0.0
      && self.world_transform.dy == 0.0
  }
}

#[derive(Clone, Copy, Debug)]
struct VectorGraphicsState {
  mapping: VectorMapping,
  brush: VectorBrush,
  mono_colors: [[u8; 3]; 2],
  pen: VectorPen,
  binary_raster_operation: Option<WmfBinaryRasterOperation>,
  fill_rule: MetafileVectorFillRule,
  arc_direction: EmrArcDirection,
  current_pos: EmfPoint,
  clip: Option<[f32; 4]>,
  excluded_clip: Option<[f32; 4]>,
}

struct VectorInterpreter {
  graphics: VectorGraphicsState,
  saved: Vec<VectorGraphicsState>,
  fills: Vec<MetafileFillOperation>,
  drawing: Option<Vec<MetafileVectorDraw>>,
  word_pens: Option<word_pen::State>,
  wmf_mode: Option<WmfVectorMode>,
  wmf_form_pixels: Option<[f32; 2]>,
  hairline_width: Option<[f32; 2]>,
  recording_grid_cap: Option<MetafileVectorLineCap>,
  office_emf_picture_frame: bool,
  text: Vec<MetafileTextPlacement>,
  embedded_wmf: Option<EmbeddedWmf>,
}

impl VectorInterpreter {
  // Office picture forms carry the rectangular clip on the bitmap draw.
  // Keep the selected DC region intact for subsequent paints. Other
  // hosts and exclusion regions still require raster playback.
  fn picture_bitmap_state(&self) -> (VectorGraphicsState, Option<[f32; 4]>) {
    let mut graphics = self.graphics;
    let clip = if self.office_emf_picture_frame {
      graphics.clip.take()
    } else {
      None
    };
    (graphics, clip)
  }

  fn new(mapping: VectorMapping) -> Self {
    Self {
      graphics: VectorGraphicsState {
        mapping,
        // Win32 initializes a memory DC with WHITE_BRUSH and BLACK_PEN.
        brush: VectorBrush::Solid([255; 3]),
        mono_colors: [[0; 3], [255; 3]],
        pen: VectorPen::SolidCosmetic([0; 3]),
        binary_raster_operation: Some(WmfBinaryRasterOperation::CopyPen),
        fill_rule: MetafileVectorFillRule::Alternate,
        arc_direction: EmrArcDirection::CounterClockwise,
        current_pos: EmfPoint { x: 0, y: 0 },
        clip: None,
        excluded_clip: None,
      },
      saved: Vec::new(),
      fills: Vec::new(),
      drawing: None,
      word_pens: None,
      wmf_mode: None,
      wmf_form_pixels: None,
      hairline_width: None,
      recording_grid_cap: None,
      office_emf_picture_frame: false,
      text: Vec::new(),
      embedded_wmf: None,
    }
  }

  fn into_drawing(self) -> MetafileVectorDrawing {
    MetafileVectorDrawing {
      operations: self.drawing.unwrap_or_default(),
    }
  }

  fn save(&mut self) {
    self.saved.push(self.graphics);
  }

  fn restore_latest(&mut self) -> bool {
    let Some(graphics) = self.saved.pop() else {
      return false;
    };
    self.graphics = graphics;
    true
  }

  fn emit_polygon(&mut self, points: &[EmfPoint]) -> bool {
    let polygon = points.to_vec();
    self.emit_polygons(std::slice::from_ref(&polygon), false)
  }

  fn emit_wmf_rectangle(&mut self, left: i32, top: i32, right: i32, bottom: i32) -> bool {
    self.emit_polygons(
      &[vec![
        EmfPoint { x: left, y: top },
        EmfPoint { x: right, y: top },
        EmfPoint {
          x: right,
          y: bottom,
        },
        EmfPoint { x: left, y: bottom },
      ]],
      true,
    )
  }

  fn emit_recorded_wmf_rectangle(&mut self, rect: RectL) -> bool {
    // SetWinMetaFileBits records the exclusive corner one device pixel
    // inwards. Rectangle coordinates are already edges, even for a cosmetic
    // outline. Only open line segments need the half-pixel center offset.
    let map = self.graphics.mapping;
    let [sx, sy] = map.page_scale();
    let right = super::wmf_rectangle_far_edge(rect.right, map.window_org_x, sx);
    let bottom = super::wmf_rectangle_far_edge(rect.bottom, map.window_org_y, sy);
    if right < rect.left || bottom < rect.top {
      return false;
    }
    let (Some(a), Some(b)) = (
      map.map_xy(rect.left as f32, rect.top as f32),
      map.map_xy(right as f32, bottom as f32),
    ) else {
      return false;
    };
    self.emit_mapped_polygons(
      vec![vec![
        a,
        MetafileVectorPoint { x: b.x, y: a.y },
        b,
        MetafileVectorPoint { x: a.x, y: b.y },
      ]],
      true,
    )
  }

  fn emit_polygons(&mut self, polygons: &[Vec<EmfPoint>], bounded_primitive: bool) -> bool {
    // Polygon and PolyPolygon both stroke their contours after filling. A
    // visible pen therefore makes a fill-only PDF scene incomplete.
    if self.drawing.is_none() && self.graphics.pen != VectorPen::Null {
      return false;
    }
    if self.graphics.brush == VectorBrush::Unsupported {
      return false;
    }
    if self.drawing.is_none() && self.graphics.brush == VectorBrush::Null {
      return true;
    }
    let mut subpaths = Vec::with_capacity(polygons.len());
    for polygon in polygons {
      if polygon.len() < 2 {
        continue;
      }
      let mut mapped = Vec::with_capacity(polygon.len());
      for point in polygon {
        let point = if self.drawing.is_some() {
          self.map_drawing_point(*point)
        } else {
          self.graphics.mapping.map_point(*point)
        };
        let Some(point) = point else {
          return false;
        };
        mapped.push(point);
      }
      subpaths.push(mapped);
    }
    self.emit_mapped_polygons(subpaths, bounded_primitive)
  }

  // Picture playback offsets a one-pixel LOGPEN to the centre of
  // each cell. Wide logical pens and EXTLOGPEN hairlines keep both
  // endpoints on the authored coordinates and use flat caps.
  fn edge_pen(&self) -> bool {
    matches!(self.graphics.pen, VectorPen::Hairline(_))
      || (self.recording_grid_cap.is_some()
        && matches!(self.graphics.pen, VectorPen::Logical { width: 2.., .. }))
  }

  fn map_drawing_point(&self, point: EmfPoint) -> Option<MetafileVectorPoint> {
    if self.office_emf_picture_frame {
      return self.graphics.mapping.map_point(point);
    }
    if self.recording_grid_cap.is_some() {
      let mapping = self.graphics.mapping;
      let point = mapping.map_point(point)?;
      return Some(if self.graphics.pen == VectorPen::Null || self.edge_pen() {
        point
      } else {
        mapping.offset_to_pixel_center(point)
      });
    }
    if self.wmf_mode.is_some() {
      if matches!(
        self.graphics.pen,
        VectorPen::Logical {
          width: 1,
          inside_frame: false,
          ..
        }
      ) {
        if let Some([width, height]) = self.wmf_form_pixels {
          // The picture form already contains its far pixel. Only hairlines
          // need the half-pixel shift. Shrinking the denominator again makes
          // their endpoints diverge from adjoining wide strokes.
          let mut point = self.graphics.mapping.map_point(point)?;
          point.x += 0.5 / width;
          point.y += 0.5 / height;
          Some(point)
        } else {
          self.graphics.mapping.map_device_point(point, true)
        }
      } else {
        self.graphics.mapping.map_point(point)
      }
    } else {
      self
        .graphics
        .mapping
        .map_device_point(point, self.graphics.pen != VectorPen::Null)
    }
  }

  fn cosmetic_pen_width(&self) -> [f32; 2] {
    let mapping = self.graphics.mapping;
    if self.recording_grid_cap.is_some() {
      // The placeable wrapper plays the embedded paths on the GDI logical
      // grid. Width 0 and width 1 both realize one cell on that grid.
      let [x, y] = mapping.page_scale();
      [
        x.abs() * mapping.playback_scale_x / mapping.surface_width,
        y.abs() * mapping.playback_scale_y / mapping.surface_height,
      ]
    } else {
      [1.0 / mapping.surface_width, 1.0 / mapping.surface_height]
    }
  }

  fn classic_device_point(&self, point: EmfPoint) -> Option<EmfPoint> {
    let mapping = self.graphics.mapping;
    let p = mapping.map_point(point)?;
    Some(EmfPoint {
      x: super::gdi_device_coordinate(
        p.x * mapping.surface_width / mapping.playback_scale_x + mapping.playback_origin_x,
      ) as i32,
      y: super::gdi_device_coordinate(
        p.y * mapping.surface_height / mapping.playback_scale_y + mapping.playback_origin_y,
      ) as i32,
    })
  }

  fn emit_classic_pixel(&mut self, point: EmfPoint, color: [u8; 3]) -> bool {
    // MS-EMF EMR_SETPIXELV. This is one recording-device pixel and
    // uses its own color independently of the selected pen. In a slide
    // picture the endpoint uses the same pixel centres and projecting
    // caps as the preceding LineTo, including the lower-right corner.
    let Some(pixel) = self.classic_device_point(point) else {
      return false;
    };
    let Some(drawing) = &mut self.drawing else {
      return false;
    };
    let mapping = self.graphics.mapping;
    let dx = mapping.playback_scale_x / mapping.surface_width;
    let dy = mapping.playback_scale_y / mapping.surface_height;
    let line_cap = self
      .recording_grid_cap
      .unwrap_or(MetafileVectorLineCap::Flat);
    let center = if line_cap == MetafileVectorLineCap::Square {
      0.5
    } else {
      0.0
    };
    let x = (pixel.x as f32 + center - mapping.playback_origin_x) * dx;
    let y = (pixel.y as f32 + 0.5 - mapping.playback_origin_y) * dy;
    drawing.push(MetafileVectorDraw::Stroke {
      subpaths: vec![vec![
        MetafileVectorPoint { x, y },
        MetafileVectorPoint { x: x + dx, y },
      ]],
      color,
      width: [dx, dy],
      closed: false,
      interior_clip: None,
      line_cap,
      dotted: false,
      clip: self.graphics.clip,
      excluded_clip: self.graphics.excluded_clip,
    });
    true
  }

  fn emit_classic_device_line(&mut self, start: EmfPoint, end: EmfPoint) -> bool {
    let mapping = self.graphics.mapping;
    // A cosmetic LineTo addresses device pixel centres and excludes the final
    // pixel. Resolve the endpoints on the recording grid before host scaling.
    let (Some(start), Some(end)) = (
      self.classic_device_point(start),
      self.classic_device_point(end),
    ) else {
      return false;
    };
    let Some(last) = word_pen::line_endpoint(start, end) else {
      return true;
    };
    let points = [start, last].map(|p| MetafileVectorPoint {
      x: (p.x as f32 + 0.5 - mapping.playback_origin_x) * mapping.playback_scale_x
        / mapping.surface_width,
      y: (p.y as f32 + 0.5 - mapping.playback_origin_y) * mapping.playback_scale_y
        / mapping.surface_height,
    });
    self.emit_mapped_stroke(vec![points.to_vec()], false, false)
  }

  fn emit_classic_dotted_line(
    &mut self,
    start: EmfPoint,
    end: EmfPoint,
    color: [u8; 3],
    width: [f32; 2],
  ) -> bool {
    if self.graphics.binary_raster_operation != Some(WmfBinaryRasterOperation::CopyPen) {
      return false;
    }
    let mapping = self.graphics.mapping;
    let (Some(start), Some(end)) = (mapping.map_point(start), mapping.map_point(end)) else {
      return false;
    };
    let Some(drawing) = &mut self.drawing else {
      return false;
    };
    // Office writes the cosmetic dotted pen at the recording corners.
    drawing.push(MetafileVectorDraw::Stroke {
      subpaths: vec![vec![start, end]],
      color,
      width,
      line_cap: MetafileVectorLineCap::Flat,
      dotted: true,
      closed: false,
      interior_clip: None,
      clip: self.graphics.clip,
      excluded_clip: self.graphics.excluded_clip,
    });
    true
  }

  fn emit_wmf_line(&mut self, start: EmfPoint, end: EmfPoint) -> bool {
    let narrow = matches!(
      self.graphics.pen,
      VectorPen::Logical {
        width: 1,
        inside_frame: false,
        ..
      }
    );
    let end = if narrow {
      let Some(end) = word_pen::line_endpoint(start, end) else {
        return true;
      };
      end
    } else {
      end
    };
    self.emit_wmf_segment(start, end, narrow)
  }

  fn emit_wmf_segment(&mut self, start: EmfPoint, end: EmfPoint, square: bool) -> bool {
    let supported = self.emit_polyline(&[start, end]);
    if supported
      && square
      && let Some(MetafileVectorDraw::Stroke { line_cap, .. }) =
        self.drawing.as_mut().and_then(|ops| ops.last_mut())
    {
      *line_cap = MetafileVectorLineCap::Square;
    }
    supported
  }

  fn emit_mapped_polygons(
    &mut self,
    subpaths: Vec<Vec<MetafileVectorPoint>>,
    bounded_primitive: bool,
  ) -> bool {
    if subpaths.is_empty() {
      return true;
    }
    if self.drawing.is_none() {
      if let VectorBrush::Solid(color) = self.graphics.brush {
        self
          .fills
          .push(MetafileFillOperation::Polygon(MetafileVectorFill {
            subpaths,
            color,
            fill_rule: self.graphics.fill_rule,
          }));
      }
      return true;
    }
    let fill = |color| MetafileVectorFill {
      subpaths: subpaths.clone(),
      color,
      fill_rule: self.graphics.fill_rule,
    };
    let clip = self.graphics.clip;
    let excluded_clip = self.graphics.excluded_clip;
    if let Some(drawing) = &mut self.drawing {
      match self.graphics.brush {
        VectorBrush::Solid(color) => drawing.push(MetafileVectorDraw::Fill {
          fill: fill(color),
          clip,
          excluded_clip,
        }),
        VectorBrush::Pattern {
          foreground,
          background,
          rows,
          device_pixels,
        } => drawing.push(MetafileVectorDraw::Pattern {
          device_pixels,
          fill: fill(foreground),
          rows,
          background,
          clip,
          excluded_clip,
        }),
        VectorBrush::Null => {}
        VectorBrush::Unsupported => return false,
      }
    }
    self.emit_mapped_stroke(subpaths, true, bounded_primitive)
  }

  fn emit_mapped_stroke(
    &mut self,
    subpaths: Vec<Vec<MetafileVectorPoint>>,
    closed: bool,
    bounded_primitive: bool,
  ) -> bool {
    if self.word_pens.is_some() {
      return word_pen::mapped_stroke(self, subpaths, closed);
    }
    // PowerPoint's converted WMF picture uses the MS-WMF bounding-rectangle
    // rule. The ordered Word chart output clips the closed polygons as well.
    let interior_clip = (closed
      && (bounded_primitive || self.wmf_mode != Some(WmfVectorMode::PowerPointPicture))
      && matches!(
        self.graphics.pen,
        VectorPen::Logical {
          inside_frame: true,
          ..
        }
      ))
    .then_some(self.graphics.fill_rule);
    let (color, width) = match self.graphics.pen {
      VectorPen::Null => return true,
      VectorPen::SolidCosmetic(color) => (color, self.cosmetic_pen_width()),
      VectorPen::Hairline(color) => {
        let Some(width) = self.hairline_width else {
          return false;
        };
        (color, width)
      }
      VectorPen::Logical { color, width, .. } => {
        let width = f32::from(width) * if interior_clip.is_some() { 2.0 } else { 1.0 };
        (color, self.logical_pen_width(width))
      }
      VectorPen::DottedCosmetic(_) | VectorPen::Word(_) | VectorPen::Unsupported => return false,
    };
    if self.graphics.binary_raster_operation != Some(WmfBinaryRasterOperation::CopyPen) {
      return false;
    }
    let edge_pen = self.edge_pen();
    let Some(drawing) = &mut self.drawing else {
      return false;
    };
    drawing.push(MetafileVectorDraw::Stroke {
      subpaths,
      color,
      width,
      closed,
      interior_clip,
      line_cap: if closed || self.wmf_mode.is_some() || edge_pen {
        MetafileVectorLineCap::Flat
      } else {
        self
          .recording_grid_cap
          .unwrap_or(MetafileVectorLineCap::Square)
      },
      dotted: false,
      clip: self.graphics.clip,
      excluded_clip: self.graphics.excluded_clip,
    });
    true
  }

  fn logical_pen_width(&self, width: f32) -> [f32; 2] {
    let mapping = self.graphics.mapping;
    [
      (width * mapping.viewport_ext_x as f32 / mapping.window_ext_x as f32
        * mapping.playback_scale_x
        / mapping.surface_width)
        .abs(),
      (width * mapping.viewport_ext_y as f32 / mapping.window_ext_y as f32
        * mapping.playback_scale_y
        / mapping.surface_height)
        .abs(),
    ]
  }

  fn emit_polyline(&mut self, points: &[EmfPoint]) -> bool {
    if self.graphics.pen == VectorPen::Null || points.len() < 2 {
      return true;
    }
    let Some(mapped) = points
      .iter()
      .map(|point| self.map_drawing_point(*point))
      .collect::<Option<Vec<_>>>()
    else {
      return false;
    };
    self.emit_mapped_stroke(vec![mapped], false, false)
  }

  fn emit_ellipse(&mut self, bounds: RectL, segment: ellipse::Segment) -> bool {
    let word = self.word_pens.is_some();
    if self.graphics.excluded_clip.is_some()
      || (word && (!matches!(segment, ellipse::Segment::Full) || self.recording_grid_cap.is_none()))
    {
      return false;
    }
    let mapping = self.graphics.mapping;
    let fill = if matches!(segment, ellipse::Segment::Arc(_)) {
      None
    } else {
      match self.graphics.brush {
        VectorBrush::Unsupported | VectorBrush::Pattern { .. } => return false,
        VectorBrush::Null => None,
        VectorBrush::Solid(color) => Some(color),
      }
    };
    let mut inset = 0.0;
    let stroke = match self.graphics.pen {
      _ if word => {
        let Some(stroke) = word_pen::curve(self) else {
          return false;
        };
        stroke
      }
      VectorPen::Null => None,
      VectorPen::SolidCosmetic(color) => Some(MetafileCurveStroke {
        color,
        width: self.cosmetic_pen_width(),
      }),
      VectorPen::Logical {
        color,
        width,
        inside_frame,
      } if !inside_frame
        || (matches!(segment, ellipse::Segment::Full)
          && matches!(
            self.wmf_mode,
            Some(WmfVectorMode::PowerPointPicture | WmfVectorMode::OrderedText)
          )) =>
      {
        let width = f32::from(width);
        if inside_frame {
          inset = width / 2.0;
        }
        Some(MetafileCurveStroke {
          color,
          width: self.logical_pen_width(width),
        })
      }
      _ => return false,
    };
    if fill.is_none() && stroke.is_none() {
      return true;
    }
    if self.graphics.binary_raster_operation != Some(WmfBinaryRasterOperation::CopyPen) {
      return false;
    }
    let Some(mut ellipse) = ellipse::Ellipse::new(bounds) else {
      return true;
    };
    if !ellipse.inset(inset) {
      return false;
    }
    let center_arc =
      matches!(segment, ellipse::Segment::Arc(_)) && self.recording_grid_cap.is_some();
    let Some(path) = ellipse.path(&segment, self.graphics.arc_direction, |x, y| {
      // Word emits the four ellipse cubics on integral GDI logical
      // coordinates before mapping them into the picture form.
      let (x, y) = if word {
        (x.round(), y.round())
      } else if matches!(segment, ellipse::Segment::Full) && self.recording_grid_cap.is_some() {
        (x.floor(), y.floor())
      } else {
        (x, y)
      };
      let mut point = mapping.map_xy(x, y)?;
      if center_arc {
        point = mapping.offset_to_pixel_center(point);
      }
      Some(tiny_skia_path::Point::from_xy(point.x, point.y))
    }) else {
      return false;
    };
    let Some(drawing) = &mut self.drawing else {
      return false;
    };
    drawing.push(MetafileVectorDraw::Curve {
      path,
      fill,
      fill_rule: MetafileVectorFillRule::Winding,
      stroke,
      clip: self.graphics.clip,
    });
    true
  }

  fn emit_rectangle(&mut self, rect: crate::types::RectL) -> bool {
    if self.word_pens.is_some() {
      return word_pen::rectangle(self, rect);
    }
    if self.graphics.brush == VectorBrush::Unsupported {
      return false;
    }
    // EMR_RECTANGLE stores the two edges. Only the device fill
    // extractor expands an inclusive pixel range at the far corner.
    let extra = i32::from(self.recording_grid_cap.is_none() && !self.edge_pen());
    let Some(right) = rect.right.checked_add(extra) else {
      return false;
    };
    let Some(bottom) = rect.bottom.checked_add(extra) else {
      return false;
    };
    let points = [
      EmfPoint {
        x: rect.left,
        y: rect.top,
      },
      EmfPoint {
        x: right,
        y: rect.top,
      },
      EmfPoint {
        x: right,
        y: bottom,
      },
      EmfPoint {
        x: rect.left,
        y: bottom,
      },
    ];
    let Some(mapped) = points
      .into_iter()
      .map(|point| self.graphics.mapping.map_point(point))
      .collect::<Option<Vec<_>>>()
    else {
      return false;
    };
    self.emit_mapped_polygons(vec![mapped], true)
  }

  fn emit_patcopy(&mut self, value: &crate::emf::EmrBitBlt) -> bool {
    // A zero-area destination consumes no samples. Excel emits these records
    // for empty grid segments alongside its visible PATCOPY rectangles.
    if value.raster_operation_code() == WmfTernaryRasterOperationCode::PATCOPY
      && value.bitmap.is_none()
      && (value.dest_size.cx == 0 || value.dest_size.cy == 0)
    {
      return true;
    }
    if !is_lifted_emf_solid_patcopy(value, self.graphics.brush) {
      return false;
    }
    let (Some(right), Some(bottom)) = (
      value.dest.x.checked_add(value.dest_size.cx),
      value.dest.y.checked_add(value.dest_size.cy),
    ) else {
      return false;
    };
    let Some([left, top, right, bottom]) =
      self.graphics.mapping.map_clip_rect(crate::types::RectL {
        left: value.dest.x,
        top: value.dest.y,
        right,
        bottom,
      })
    else {
      return false;
    };
    let VectorBrush::Solid(color) = self.graphics.brush else {
      return false;
    };
    let Some(operations) = &mut self.drawing else {
      return false;
    };
    operations.push(MetafileVectorDraw::Fill {
      fill: MetafileVectorFill {
        subpaths: vec![vec![
          MetafileVectorPoint { x: left, y: top },
          MetafileVectorPoint { x: right, y: top },
          MetafileVectorPoint {
            x: right,
            y: bottom,
          },
          MetafileVectorPoint { x: left, y: bottom },
        ]],
        color,
        fill_rule: MetafileVectorFillRule::Winding,
      },
      clip: self.graphics.clip,
      excluded_clip: self.graphics.excluded_clip,
    });
    true
  }

  fn intersect_clip(&mut self, rect: crate::types::RectL) -> bool {
    let Some(clip) = self.clip_with_rect(rect) else {
      return false;
    };
    self.graphics.clip = Some(clip);
    true
  }

  fn clip_with_rect(&self, rect: RectL) -> Option<[f32; 4]> {
    Some(self.intersect_edges(self.graphics.mapping.map_clip_rect(rect)?))
  }

  fn intersect_edges(&self, mut clip: [f32; 4]) -> [f32; 4] {
    if let Some(previous) = self.graphics.clip {
      clip = [
        previous[0].max(clip[0]),
        previous[1].max(clip[1]),
        previous[2].min(clip[2]),
        previous[3].min(clip[3]),
      ];
    }
    clip
  }

  fn exclude_clip(&mut self, rect: RectL) -> bool {
    let Some(hole) = self.graphics.mapping.map_clip_rect(rect) else {
      return false;
    };
    let outer = self.graphics.clip.unwrap_or([0.0, 0.0, 1.0, 1.0]);
    if hole[0] >= outer[2] || hole[1] >= outer[3] || hole[2] <= outer[0] || hole[3] <= outer[1] {
      return true;
    }
    if self
      .graphics
      .excluded_clip
      .is_some_and(|previous| previous != hole)
    {
      return false;
    }
    self.graphics.clip = Some(outer);
    self.graphics.excluded_clip = Some(hole);
    true
  }
}

struct VectorEmfDeviceContextBridge {
  graphics: VectorGraphicsState,
  saved: Vec<VectorGraphicsState>,
  objects: HashMap<u32, VectorObject>,
}

fn begin_vector_emf_device_context(
  interpreter: &mut VectorInterpreter,
  objects: &mut HashMap<u32, VectorObject>,
) -> VectorEmfDeviceContextBridge {
  let bridge = VectorEmfDeviceContextBridge {
    graphics: interpreter.graphics,
    saved: std::mem::take(&mut interpreter.saved),
    objects: std::mem::take(objects),
  };
  interpreter.graphics = VectorGraphicsState {
    mapping: interpreter.graphics.mapping.reset_for_emf_device_context(),
    brush: VectorBrush::Unsupported,
    mono_colors: [[0; 3], [255; 3]],
    pen: VectorPen::SolidCosmetic([0; 3]),
    binary_raster_operation: Some(WmfBinaryRasterOperation::CopyPen),
    fill_rule: MetafileVectorFillRule::Alternate,
    arc_direction: EmrArcDirection::CounterClockwise,
    current_pos: EmfPoint { x: 0, y: 0 },
    clip: None,
    excluded_clip: None,
  };
  bridge
}

fn end_vector_emf_device_context(
  bridge: VectorEmfDeviceContextBridge,
  interpreter: &mut VectorInterpreter,
  objects: &mut HashMap<u32, VectorObject>,
) {
  interpreter.graphics = bridge.graphics;
  interpreter.saved = bridge.saved;
  *objects = bridge.objects;
}

#[derive(Clone, Copy, Debug, Default)]
struct VectorEmfPlusControl {
  header: bool,
  get_dc: bool,
}

fn nonpainting_emf_plus_control(
  records: &[crate::emfplus::EmfPlusRecord],
) -> Result<Option<VectorEmfPlusControl>, String> {
  let mut control = VectorEmfPlusControl::default();
  for record in records {
    let parsed = record
      .as_ref()
      .parse_data_relaxed()
      .map_err(|error| error.to_string())?;
    match parsed {
      EmfPlusRecordData::Header(_) => control.header = true,
      EmfPlusRecordData::GetDc => control.get_dc = true,
      EmfPlusRecordData::Eof
      | EmfPlusRecordData::SetPixelOffsetMode(_)
      | EmfPlusRecordData::SetAntiAliasMode(_)
      | EmfPlusRecordData::SetCompositingQuality(_)
      | EmfPlusRecordData::SetPageTransform(_)
      | EmfPlusRecordData::SetInterpolationMode(_)
      | EmfPlusRecordData::SetWorldTransform(_) => {}
      _ => return Ok(None),
    }
  }
  Ok(Some(control))
}

fn is_lifted_emf_solid_patcopy(value: &crate::emf::EmrBitBlt, brush: VectorBrush) -> bool {
  matches!(brush, VectorBrush::Solid(_))
    && value.raster_operation_code() == WmfTernaryRasterOperationCode::PATCOPY
    && value.bitmap.is_none()
    && value.dest_size.cx > 0
    && value.dest_size.cy > 0
}

fn emf_line_is_covered_by_following_patcopy(
  start: EmfPoint,
  end: EmfPoint,
  graphics: VectorGraphicsState,
  value: &crate::emf::EmrBitBlt,
) -> bool {
  let (VectorPen::SolidCosmetic(pen_color), VectorBrush::Solid(brush_color)) =
    (graphics.pen, graphics.brush)
  else {
    return false;
  };
  if pen_color != brush_color
    || graphics.binary_raster_operation != Some(WmfBinaryRasterOperation::CopyPen)
    || !graphics.mapping.is_identity_device_mapping()
    || !is_lifted_emf_solid_patcopy(value, graphics.brush)
  {
    return false;
  }

  let horizontal = start.y == end.y
    && end.x > start.x
    && value.dest.x == start.x
    && value.dest.y == start.y
    && value.dest_size.cx == end.x - start.x
    && value.dest_size.cy == 1;
  let vertical = start.x == end.x
    && end.y > start.y
    && value.dest.x == start.x
    && value.dest.y == start.y
    && value.dest_size.cx == 1
    && value.dest_size.cy == end.y - start.y;
  horizontal || vertical
}

fn emf_line_can_be_covered_by_patcopy(
  start: EmfPoint,
  end: EmfPoint,
  graphics: VectorGraphicsState,
) -> bool {
  matches!(graphics.pen, VectorPen::SolidCosmetic(_))
    && graphics.binary_raster_operation == Some(WmfBinaryRasterOperation::CopyPen)
    && graphics.mapping.is_identity_device_mapping()
    && ((start.y == end.y && end.x > start.x) || (start.x == end.x && end.y > start.y))
}

/// Recover ordered classic EMF graphics and text for fixed-output Office pictures.
pub fn extract_office_emf_text_drawing(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileTextDrawing> {
  extract_classic_emf_text_drawing(data, options, ClassicTextHost::Picture).or_else(|| {
    // Excel can print the GDI presentation of Dual pictures, including
    // nested document previews whose EMF+ images are themselves metafiles.
    if !options.office.picture_frame {
      return None;
    }
    extract_emf_plus_text_drawing(data, options, EmfPlusPlayback::DualFallback)
  })
}

/// Preserve the caption and the original DIB of a recorded Office control
/// in their drawing order. Unsupported raster operations fall back as a unit.
pub fn extract_office_control_emf_text_drawing(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileTextDrawing> {
  extract_classic_emf_text_drawing(data, options, ClassicTextHost::Control)
}

fn extract_classic_emf_text_drawing(
  data: &[u8],
  options: RenderOptions,
  host: ClassicTextHost,
) -> Option<MetafileTextDrawing> {
  if options.monochrome_dib_palette_override.is_some() {
    return None;
  }
  let clips =
    super::text_layer::powerpoint_text_clips(data, options.office.word_logical_font_metrics)?;
  extract_ordered_emf_drawing(
    data,
    options,
    EmfVectorMode::OfficeText {
      clips: &clips,
      host,
    },
  )
}

fn extract_ordered_emf_drawing(
  data: &[u8],
  options: RenderOptions,
  mode: EmfVectorMode<'_>,
) -> Option<MetafileTextDrawing> {
  let state = extract_emf_interpreter(data, options, mode, None).ok()??;
  let operations = state.drawing?;
  if state.embedded_wmf.is_some() || (operations.is_empty() && state.text.is_empty()) {
    return None;
  }
  Some(MetafileTextDrawing {
    drawing: MetafileVectorDrawing { operations },
    text: state.text,
  })
}

impl super::EmfPicture<'_> {
  /// Recover a complete text-free drawing using the Office picture mapping.
  /// Return None if any operation requires a different playback path.
  pub fn office_drawing(
    self,
    options: RenderOptions,
  ) -> RenderResult<Option<MetafileVectorDrawing>> {
    if self.has_emf_plus()
      || self.content.has_text
      || self.content.has_stretch_dib
      || options.monochrome_dib_palette_override.is_some()
      || options.lifted.text
      || options.lifted.solid_pattern_rects
      || options.lifted.bitmaps
    {
      return Ok(None);
    }
    play_emf(self, options, EmfVectorMode::OfficePicture, None)
      .map(|state| {
        state
          .map(VectorInterpreter::into_drawing)
          .filter(|d| !d.operations.is_empty())
      })
      .map_err(RenderError::from)
  }

  pub fn fill_operations(
    self,
    options: RenderOptions,
  ) -> RenderResult<Option<Vec<MetafileFillOperation>>> {
    play_emf(self, options, EmfVectorMode::Fills, None)
      .map(|state| state.map(|s| s.fills))
      .map_err(RenderError::from)
  }

  /// Recover a complete vector WMF drawn as the sole image in an EMF+ stream.
  pub fn powerpoint_embedded_wmf(
    self,
    options: RenderOptions,
  ) -> Option<PowerPointEmbeddedWmfDrawing> {
    if !self.has_emf_plus() || options.monochrome_dib_palette_override.is_some() {
      return None;
    }
    let signature = crate::wmf::PLACEABLE_KEY.to_le_bytes();
    let source = self.file;
    if !source
      .records()
      .filter_map(|record| record.emf_plus_payload())
      .any(|bytes| {
        bytes
          .windows(signature.len())
          .any(|window| window == signature)
      })
    {
      return None;
    }
    let state = play_emf(self, options, EmfVectorMode::PowerPointEmbeddedWmf, None).ok()??;
    if !state.drawing?.is_empty() || !state.text.is_empty() {
      return None;
    }
    let embedded = state.embedded_wmf?;
    let options = RenderOptions {
      wmf: crate::render::WmfOptions {
        external_header: None,
        conversion_profile: None,
        ..options.wmf
      },
      office: crate::render::OfficePlayback {
        word_vector_pens: true,
        ..options.office
      },
      ..options
    };
    let drawing = ordered_wmf_text_drawing(&embedded.data, options, WmfTextOutput::Interleaved)?;
    let mut runs = extract_wmf_text_runs(&embedded.data, options);
    link_powerpoint_wmf_fonts(&mut runs, options.wmf.ansi_code_page);
    (drawing.text.len() == runs.len()).then_some(PowerPointEmbeddedWmfDrawing {
      bounds: embedded.bounds,
      logical_size: embedded.logical_size,
      drawing,
      runs,
    })
  }
}

/// Recover ordered graphics and text of a PowerPoint OLE picture.
pub fn extract_powerpoint_emf_text_drawing(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileTextDrawing> {
  extract_powerpoint_emf_drawing(data, options, false)
}

fn extract_powerpoint_emf_drawing(
  data: &[u8],
  options: RenderOptions,
  emf_in_wmf: bool,
) -> Option<MetafileTextDrawing> {
  let host = if emf_in_wmf {
    ClassicTextHost::EmbeddedWmf
  } else {
    ClassicTextHost::Picture
  };
  extract_classic_emf_text_drawing(data, options, host)
    .or_else(|| extract_emf_plus_text_drawing(data, options, EmfPlusPlayback::GetDc))
}

/// Recover ordered EMF+ graphics and classic text from a Word document preview.
pub fn extract_word_emf_plus_text_drawing(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileTextDrawing> {
  // The Word document recorder brackets images with SaveDC and RestoreDC
  // across GetDC intervals. Its classic object handles are continuous too.
  extract_emf_plus_text_drawing(data, options, EmfPlusPlayback::RetainDc)
}

fn extract_emf_plus_text_drawing(
  data: &[u8],
  options: RenderOptions,
  playback: EmfPlusPlayback,
) -> Option<MetafileTextDrawing> {
  if options.monochrome_dib_palette_override.is_some()
    || !super::text_layer::can_lift_emf_plus_text(
      data,
      options.office.word_logical_font_metrics,
      playback,
    )
  {
    return None;
  }
  extract_ordered_emf_drawing(data, options, EmfVectorMode::EmfPlusText(playback))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ClassicTextHost {
  Picture,
  EmbeddedWmf,
  Control,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum EmfVectorMode<'a> {
  Fills,
  Drawing,
  Picture,
  WordPicture,
  OfficePicture,
  OfficeText {
    clips: &'a [usize],
    host: ClassicTextHost,
  },
  EmfPlusText(EmfPlusPlayback),
  PowerPointEmbeddedWmf,
}

fn emf_bitmap_picture(
  graphics: VectorGraphicsState,
  dest: PointL,
  size: SizeL,
  source: impl FnOnce() -> Option<(Vec<u8>, [u32; 2])>,
) -> Option<super::MetafileBitmapPicture> {
  let mapping = graphics.mapping;
  if graphics.clip.is_some()
    || graphics.excluded_clip.is_some()
    || mapping.world_transform.m12 != 0.0
    || mapping.world_transform.m21 != 0.0
  {
    return None;
  }
  let start = mapping.map_point(point_l(dest))?;
  let end = mapping.map_point(EmfPoint {
    x: dest.x.checked_add(size.cx)?,
    y: dest.y.checked_add(size.cy)?,
  })?;
  let width = (end.x - start.x).abs();
  let height = (end.y - start.y).abs();
  if width <= 0.0 || height <= 0.0 {
    return None;
  }
  let (data, source_size) = source()?;
  Some(super::MetafileBitmapPicture {
    bitmap: super::MetafileBitmapLayer {
      data,
      content_type: "image/png",
      x: start.x.min(end.x),
      y: start.y.min(end.y),
      width,
      height,
      flip_horizontal: end.x < start.x,
      flip_vertical: end.y < start.y,
    },
    source_size,
    half_pixel_offset: false,
  })
}

fn extract_emf_interpreter(
  data: &[u8],
  options: RenderOptions,
  mode: EmfVectorMode<'_>,
  picture_layers: Option<&mut Vec<MetafilePictureLayer>>,
) -> Result<Option<VectorInterpreter>, String> {
  let picture = super::EmfPicture::from_bytes(data).map_err(|e| e.to_string())?;
  play_emf(picture, options, mode, picture_layers)
}

fn play_emf(
  picture: super::EmfPicture<'_>,
  options: RenderOptions,
  mode: EmfVectorMode<'_>,
  mut picture_layers: Option<&mut Vec<MetafilePictureLayer>>,
) -> Result<Option<VectorInterpreter>, String> {
  let metafile = picture.file;
  let data = metafile.record_bytes();
  let drawing = mode != EmfVectorMode::Fills;
  let classic_text = matches!(mode, EmfVectorMode::OfficeText { .. });
  let control = matches!(
    mode,
    EmfVectorMode::OfficeText {
      host: ClassicTextHost::Control,
      ..
    }
  );
  let dual = mode == EmfVectorMode::EmfPlusText(EmfPlusPlayback::DualFallback);
  let plus_recording = matches!(
    mode,
    EmfVectorMode::EmfPlusText(_) | EmfVectorMode::PowerPointEmbeddedWmf
  );
  let retain_dc = dual || mode == EmfVectorMode::EmfPlusText(EmfPlusPlayback::RetainDc);
  let ordered = classic_text || plus_recording;
  let mut clips = match mode {
    EmfVectorMode::OfficeText { clips, .. } => clips,
    _ => &[],
  }
  .iter()
  .copied()
  .peekable();
  // A palette sends the picture through classic GDI conversion, including
  // pixel-center lines and the excluded last pixel of the recording grid.
  // The host still places the graphic on the inclusive GDI+ form.
  let office_emf_picture_frame = (mode == EmfVectorMode::OfficePicture
    && !picture.content.has_palette)
    || ((classic_text || dual) && options.office.picture_frame);
  let word_picture = mode == EmfVectorMode::WordPicture;
  let text_form = office_emf_picture_frame && picture.content.has_text;
  let geometry = if word_picture || (classic_text && !office_emf_picture_frame) || text_form {
    super::emf_playback_geometry(data)?
  } else {
    emf_gdiplus_playback_geometry(data)?
  };
  let mut plus = (plus_recording && !dual).then(|| {
    emf_plus::Replay::new(
      geometry,
      options,
      mode == EmfVectorMode::PowerPointEmbeddedWmf,
    )
  });
  let mut mapping = VectorMapping::emf(geometry);
  if mode == EmfVectorMode::Picture {
    let Some(bounds) = super::metafile_image_bounds(data) else {
      return Ok(None);
    };
    [
      mapping.playback_origin_x,
      mapping.playback_origin_y,
      mapping.surface_width,
      mapping.surface_height,
    ] = bounds.source;
  }
  let mut interpreter = VectorInterpreter::new(mapping);
  interpreter.office_emf_picture_frame = office_emf_picture_frame;
  interpreter.hairline_width = classic_text
    .then(|| super::metafile_physical_size(data, Some("image/emf")))
    .flatten()
    .map(|size| [0.14 / size.width_pt, 0.14 / size.height_pt]);
  // Text-bearing Office pictures play paths on the same recording grid
  // as their glyph origins. The host already includes the final pixel.
  if classic_text && !control && !office_emf_picture_frame {
    interpreter.recording_grid_cap = Some(
      if !options.office.word_vector_pens
        && matches!(
          mode,
          EmfVectorMode::OfficeText {
            host: ClassicTextHost::Picture,
            ..
          }
        )
      {
        MetafileVectorLineCap::Square
      } else {
        MetafileVectorLineCap::Flat
      },
    );
  }
  if drawing {
    interpreter.drawing = Some(Vec::new());
    if options.office.word_vector_pens || mode == EmfVectorMode::OfficePicture {
      interpreter.word_pens =
        super::metafile_physical_size(data, Some("image/emf")).and_then(word_pen::State::new);
    }
  }
  let mut objects = HashMap::<u32, VectorObject>::new();
  let mut saw_eof = false;
  let mut path = super::classic_path::PathBracket::default();
  let mut saw_intersect_clip = false;
  let decomposed_stream = options.lifted.text && options.lifted.solid_pattern_rects;
  let mut emf_plus_playback = false;
  let mut emf_device_context = None;
  let mut get_dc = false;
  let mut pending_line = None;
  let mut preceding_patcopy = None;
  let mut records = metafile.records().enumerate();
  while let Some((index, record)) = records.next() {
    if super::is_empty_emf_spool_comment(record) {
      continue;
    }
    let record_type = record.record_type;
    let record_data = record.data;
    let record = record.parse_data().map_err(|error| error.to_string())?;
    let background = preceding_patcopy.take();
    let is_emf_plus_comment = matches!(&record, EmfRecordData::Comment(EmrComment::EmfPlus { .. }));
    if dual && is_emf_plus_comment {
      continue;
    }
    if is_emf_plus_comment {
      get_dc = false;
      if !retain_dc && let Some(bridge) = emf_device_context.take() {
        end_vector_emf_device_context(bridge, &mut interpreter, &mut objects);
      }
    }
    if emf_plus_playback
      && !get_dc
      && !is_emf_plus_comment
      && !matches!(&record, EmfRecordData::Eof(_))
    {
      continue;
    }
    if pending_line.is_some()
      && !matches!(
        &record,
        EmfRecordData::SelectObject(_) | EmfRecordData::BitBlt(_)
      )
    {
      return Ok(None);
    }
    if path.has_path() && matches!(record, EmfRecordData::SaveDc | EmfRecordData::RestoreDc(_)) {
      return Ok(None);
    }
    let kind = EmfRecordType::from_raw(record_type);
    if (path.is_recording() && !kind.is_some_and(super::classic_path::is_state))
      || kind.is_some_and(super::classic_path::is_path_control)
    {
      if drawing && !word_picture && !office_emf_picture_frame {
        return Ok(None);
      }
      let mapping = interpreter.graphics.mapping;
      let action = path.record(&record, &mut interpreter.graphics.current_pos, |p| {
        let point = mapping.map_point(p)?;
        Some(tiny_skia_path::Point::from_xy(point.x, point.y))
      });
      match action {
        super::classic_path::Action::Consumed => continue,
        super::classic_path::Action::Fill(outline) => {
          if interpreter.graphics.binary_raster_operation != Some(WmfBinaryRasterOperation::CopyPen)
          {
            return Ok(None);
          }
          match interpreter.graphics.brush {
            VectorBrush::Unsupported | VectorBrush::Pattern { .. } => return Ok(None),
            VectorBrush::Solid(color) if drawing => {
              let Some(drawing) = &mut interpreter.drawing else {
                return Ok(None);
              };
              if interpreter.graphics.excluded_clip.is_some() {
                return Ok(None);
              }
              let bounds = outline.bounds();
              if interpreter.graphics.clip.is_some_and(|[l, t, r, b]| {
                l >= r
                  || t >= b
                  || bounds.right() <= l
                  || bounds.bottom() <= t
                  || bounds.left() >= r
                  || bounds.top() >= b
              }) {
                continue;
              }
              drawing.push(MetafileVectorDraw::Curve {
                path: outline,
                fill: Some(color),
                fill_rule: interpreter.graphics.fill_rule,
                stroke: None,
                clip: interpreter.graphics.clip,
              });
            }
            VectorBrush::Solid(color) => interpreter.fills.push(MetafileFillOperation::Path {
              path: outline,
              color,
              fill_rule: interpreter.graphics.fill_rule,
            }),
            VectorBrush::Null => {}
          }
          continue;
        }
        super::classic_path::Action::Unsupported => return Ok(None),
      }
    }
    let supported = match record {
      EmfRecordData::Header(_) => true,
      EmfRecordData::Eof(_) => {
        saw_eof = true;
        true
      }
      EmfRecordData::SetWindowOrgEx(value) => {
        interpreter.graphics.mapping.window_org_x = value.origin.x;
        interpreter.graphics.mapping.window_org_y = value.origin.y;
        true
      }
      EmfRecordData::SetViewportOrgEx(value) => {
        interpreter.graphics.mapping.viewport_org_x = value.origin.x;
        interpreter.graphics.mapping.viewport_org_y = value.origin.y;
        true
      }
      EmfRecordData::SetWindowExtEx(_)
      | EmfRecordData::SetViewportExtEx(_)
      | EmfRecordData::ScaleWindowExtEx(_)
      | EmfRecordData::ScaleViewportExtEx(_)
      | EmfRecordData::SetMapMode(_) => {
        let mapping = &mut interpreter.graphics.mapping;
        let extents = super::emf_mapping::Extents {
          mode: mapping.map_mode,
          window: [mapping.window_ext_x, mapping.window_ext_y],
          viewport: [mapping.viewport_ext_x, mapping.viewport_ext_y],
        }
        .record_payload(data, record_type, record_data);
        mapping.map_mode = extents.mode;
        [mapping.window_ext_x, mapping.window_ext_y] = extents.window;
        [mapping.viewport_ext_x, mapping.viewport_ext_y] = extents.viewport;
        true
      }
      EmfRecordData::SetPolyFillMode(value) => {
        let Some(rule) = emf_fill_rule(value.polygon_fill_mode_kind()) else {
          return Ok(None);
        };
        interpreter.graphics.fill_rule = rule;
        true
      }
      EmfRecordData::SetRop2(value) => {
        interpreter.graphics.binary_raster_operation = value.binary_raster_operation_kind();
        interpreter.graphics.binary_raster_operation.is_some()
      }
      EmfRecordData::SaveDc => {
        interpreter.save();
        true
      }
      EmfRecordData::RestoreDc(value) => value.saved_dc == -1 && interpreter.restore_latest(),
      EmfRecordData::SetWorldTransform(value) => {
        interpreter.graphics.mapping.world_transform = xform_to_transform(value.transform);
        true
      }
      EmfRecordData::ModifyWorldTransform(value) => {
        let transform = xform_to_transform(value.transform);
        let current = interpreter.graphics.mapping.world_transform;
        let Some(updated) = (match value.mode_kind() {
          Some(EmrModifyWorldTransformMode::Identity) => Some(EmfTransform::identity()),
          Some(EmrModifyWorldTransformMode::LeftMultiply) => Some(transform.multiply(current)),
          Some(EmrModifyWorldTransformMode::RightMultiply) => Some(current.multiply(transform)),
          Some(EmrModifyWorldTransformMode::Set) => Some(transform),
          None => None,
        }) else {
          return Ok(None);
        };
        interpreter.graphics.mapping.world_transform = updated;
        true
      }
      EmfRecordData::CreatePen(mut value) => {
        value.color = picture.content.resolve(value.color);
        // MS-EMF LogPen defines the width by Width.x alone. Some
        // producers duplicate it in Width.y, which GDI ignores.
        let pen = if interpreter.word_pens.is_some() {
          word_pen::classic_pen(&value, get_dc || dual)
        } else {
          match value.pen_line_style_kind() {
            Some(EmrPenLineStyle::Null) => VectorPen::Null,
            Some(EmrPenLineStyle::Dot)
              if classic_text && value.width.x == 0 && value.color.reserved == 0 =>
            {
              VectorPen::DottedCosmetic(color(value.color))
            }
            Some(EmrPenLineStyle::Solid)
              if value.pen_type_kind() == Some(EmrPenType::Cosmetic)
                && (value.width.x == 0 || (drawing && value.width.x == 1))
                && value.pen_reserved_bits() == 0 =>
            {
              VectorPen::SolidCosmetic(color(value.color))
            }
            Some(EmrPenLineStyle::Solid)
              if classic_text
                && value.width.x > 1
                && value.width.x <= i32::from(u16::MAX)
                && value.pen_style == 0
                && value.color.reserved == 0 =>
            {
              VectorPen::Logical {
                color: color(value.color),
                width: value.width.x as u16,
                inside_frame: false,
              }
            }
            _ => VectorPen::Unsupported,
          }
        };
        objects.insert(value.object_index, VectorObject::Pen(pen));
        true
      }
      EmfRecordData::ExtCreatePen(mut value) => {
        value.color = picture.content.resolve(value.color);
        objects.insert(
          value.object_index,
          VectorObject::Pen(if interpreter.word_pens.is_some() {
            word_pen::extended_pen(&value)
          } else if classic_text
            && value.pen_style == 0
            && value.width == 1
            && value.brush_style_kind() == Some(WmfBrushStyle::Solid)
            && value.color.reserved == 0
            && value.style_entries.is_empty()
          {
            // EXTLOGPEN cosmetic lines are PDF hairlines at recording
            // corners, unlike the pixel-centred LOGPEN of EMR_CREATEPEN.
            VectorPen::Hairline(color(value.color))
          } else if value.pen_line_style_kind() == Some(EmrPenLineStyle::Null) {
            VectorPen::Null
          } else {
            VectorPen::Unsupported
          }),
        );
        true
      }
      EmfRecordData::CreateBrushIndirect(value) => {
        objects.insert(
          value.object_index,
          VectorObject::Brush(match value.brush_style_kind() {
            Some(WmfBrushStyle::Solid) => {
              VectorBrush::Solid(color(picture.content.resolve(value.color)))
            }
            Some(WmfBrushStyle::Null) => VectorBrush::Null,
            _ => VectorBrush::Unsupported,
          }),
        );
        true
      }
      EmfRecordData::ExtCreateFontIndirectW(value) => {
        objects.insert(value.object_index, VectorObject::Other);
        true
      }
      EmfRecordData::SelectObject(value) => {
        select_emf_object(value.object_index, &objects, &mut interpreter)
      }
      EmfRecordData::DeleteObject(value) => {
        objects.remove(&value.object_index);
        true
      }
      EmfRecordData::MoveToEx(value) => {
        interpreter.graphics.current_pos = point_l(value.point);
        true
      }
      EmfRecordData::SetPixelV(value) if classic_text && value.color.reserved == 0 => {
        interpreter.emit_classic_pixel(point_l(value.pixel), color(value.color))
      }
      EmfRecordData::LineTo(value) => {
        let start = interpreter.graphics.current_pos;
        let end = point_l(value.point);
        let supported = if interpreter.graphics.pen == VectorPen::Null {
          true
        } else if let VectorPen::DottedCosmetic(color) = interpreter.graphics.pen {
          interpreter
            .hairline_width
            .is_some_and(|width| interpreter.emit_classic_dotted_line(start, end, color, width))
        } else if interpreter.edge_pen() {
          interpreter.emit_polyline(&[start, end])
        } else if interpreter.word_pens.is_some() {
          word_pen::line(&mut interpreter, start, end)
        } else if ordered {
          interpreter.emit_classic_device_line(start, end)
        } else if drawing {
          interpreter.emit_polyline(&[start, end])
        } else if options.lifted.solid_pattern_rects
          && emf_line_can_be_covered_by_patcopy(start, end, interpreter.graphics)
        {
          pending_line = Some((start, end, interpreter.graphics));
          true
        } else {
          false
        };
        interpreter.graphics.current_pos = end;
        supported
      }
      EmfRecordData::Polyline(value) if drawing => {
        let points = value.points.into_iter().map(point_l).collect::<Vec<_>>();
        interpreter.emit_polyline(&points)
      }
      EmfRecordData::Polyline16(value) if drawing => {
        let points = value.points.into_iter().map(point_s).collect::<Vec<_>>();
        interpreter.emit_polyline(&points)
      }
      EmfRecordData::Polyline(_) | EmfRecordData::Polyline16(_) => {
        interpreter.graphics.pen == VectorPen::Null
      }
      EmfRecordData::PolylineTo(value) => {
        if let Some(point) = value.points.last().copied() {
          interpreter.graphics.current_pos = point_l(point);
        }
        interpreter.graphics.pen == VectorPen::Null
      }
      EmfRecordData::PolylineTo16(value) => {
        if let Some(point) = value.points.last().copied() {
          interpreter.graphics.current_pos = point_s(point);
        }
        interpreter.graphics.pen == VectorPen::Null
      }
      EmfRecordData::PolyPolyline(_) | EmfRecordData::PolyPolyline16(_) => {
        interpreter.graphics.pen == VectorPen::Null
      }
      EmfRecordData::Polygon(value) => {
        let points = value.points.into_iter().map(point_l).collect::<Vec<_>>();
        interpreter.emit_polygon(&points)
      }
      EmfRecordData::Polygon16(value) => {
        let points = value.points.into_iter().map(point_s).collect::<Vec<_>>();
        interpreter.emit_polygon(&points)
      }
      EmfRecordData::PolyPolygon(value) => {
        let polygons = split_emf_polygons_l(&value.counts, &value.points);
        interpreter.emit_polygons(&polygons, false)
      }
      EmfRecordData::PolyPolygon16(value) => {
        let polygons = split_emf_polygons_s(&value.counts, &value.points);
        interpreter.emit_polygons(&polygons, false)
      }
      EmfRecordData::Rectangle(value) if drawing => interpreter.emit_rectangle(value.bounds),
      EmfRecordData::Arc(value) if ordered => {
        interpreter.emit_ellipse(value.box_bounds, ellipse::Segment::Arc(value))
      }
      EmfRecordData::Pie(value) if classic_text => {
        interpreter.emit_ellipse(value.box_bounds, ellipse::Segment::Pie(value))
      }
      EmfRecordData::Ellipse(value) if ordered => {
        interpreter.emit_ellipse(value.bounds, ellipse::Segment::Full)
      }
      EmfRecordData::IntersectClipRect(value) if classic_text => {
        if clips.next_if_eq(&index).is_none() {
          true
        } else if value.rect.left >= value.rect.right || value.rect.top >= value.rect.bottom {
          interpreter.graphics.clip = Some([0.0; 4]);
          true
        } else {
          interpreter.intersect_clip(value.rect)
        }
      }
      EmfRecordData::IntersectClipRect(value) if drawing => interpreter.intersect_clip(value.rect),
      EmfRecordData::ExcludeClipRect(value) if classic_text => interpreter.exclude_clip(value.rect),
      EmfRecordData::SetIcmMode(value) if retain_dc => {
        value.icm_mode_kind() == Some(crate::emf::EmrIcmMode::Off)
      }
      EmfRecordData::SetMetaRgn if ordered => {
        interpreter.graphics.clip.is_none() && interpreter.graphics.excluded_clip.is_none()
      }
      EmfRecordData::SetLayout(value) if ordered => value.layout_mode == 0,
      EmfRecordData::IntersectClipRect(_) if decomposed_stream => {
        saw_intersect_clip = true;
        true
      }
      EmfRecordData::SelectClipPath(value) if office_emf_picture_frame => {
        use crate::emf::EmrRegionMode;
        let alternate = interpreter.graphics.fill_rule == MetafileVectorFillRule::Alternate;
        let Some(bounds) = path.take_rect_clip(alternate) else {
          return Ok(None);
        };
        let clip = match value.region_mode_kind() {
          Some(EmrRegionMode::Copy) => bounds,
          Some(EmrRegionMode::And) if interpreter.graphics.excluded_clip.is_none() => {
            interpreter.intersect_edges(bounds)
          }
          _ => return Ok(None),
        };
        interpreter.graphics.clip = Some(clip);
        interpreter.graphics.excluded_clip = None;
        true
      }
      // An empty selected region suppresses all ink and still consumes the path.
      EmfRecordData::StrokePath(_)
        if office_emf_picture_frame
          && interpreter
            .graphics
            .clip
            .is_some_and(|[l, t, r, b]| l >= r || t >= b) =>
      {
        matches!(
          std::mem::take(&mut path),
          super::classic_path::PathBracket::Selected(_)
        )
      }
      EmfRecordData::ExtSelectClipRgn(value) => {
        if let Some(region) = super::emf_mapping::copied_rectangle(&value) {
          let mapping = interpreter.graphics.mapping;
          interpreter.graphics.clip = region.map(|rect| {
            super::emf_mapping::device_edges(
              rect,
              [mapping.playback_origin_x, mapping.playback_origin_y],
              [
                mapping.playback_scale_x / mapping.surface_width,
                mapping.playback_scale_y / mapping.surface_height,
              ],
            )
          });
          interpreter.graphics.excluded_clip = None;
          true
        } else {
          false
        }
      }
      EmfRecordData::ExtTextOutW(value)
        if mode == EmfVectorMode::PowerPointEmbeddedWmf
          && !value.text.options.contains(ExtTextOutOptions::OPAQUE)
          && value
            .text
            .text
            .as_str()
            .is_ok_and(|text| text.trim().is_empty()) =>
      {
        true
      }
      EmfRecordData::ExtTextOutW(value) if ordered => {
        // Ordered text validation requires authored advances for each nonempty string.
        let text = value
          .text
          .text
          .as_str()
          .map_err(|error| error.to_string())?;
        if !value.text.dx.is_empty() && !text.trim().is_empty() {
          if interpreter.graphics.excluded_clip.is_some() {
            return Ok(None);
          }
          let clip = if matches!(mode, EmfVectorMode::EmfPlusText(_))
            && value.text.options.contains(ExtTextOutOptions::CLIPPED)
          {
            let Some(edges) = value
              .text
              .rectangle
              .and_then(|rect| interpreter.clip_with_rect(rect))
            else {
              return Ok(None);
            };
            Some(edges)
          } else {
            interpreter.graphics.clip
          };
          interpreter.text.push(MetafileTextPlacement {
            preceding_operations: interpreter.drawing.as_ref().map_or(0, Vec::len),
            clip,
          });
        }
        true
      }
      EmfRecordData::ExtTextOutA(_)
      | EmfRecordData::ExtTextOutW(_)
      | EmfRecordData::PolyTextOutA(_)
      | EmfRecordData::PolyTextOutW(_)
        if options.lifted.text =>
      {
        true
      }
      EmfRecordData::StretchDiBits(mask)
        if retain_dc
          && get_dc
          && mask.raster_operation_code() == WmfTernaryRasterOperationCode::SRCPAINT =>
      {
        let Some((_, color)) = records.next() else {
          return Ok(None);
        };
        let EmfRecordData::StretchDiBits(color) =
          color.parse_data().map_err(|error| error.to_string())?
        else {
          return Ok(None);
        };
        let mut graphics = interpreter.graphics;
        let clip = graphics.clip.take();
        let Some(picture) = emf_bitmap_picture(graphics, mask.dest, mask.dest_size, || {
          super::bitmap_picture::word_masked_stretch_dib(&mask, &color, options.max_pixels)
        }) else {
          return Ok(None);
        };
        let (Some(replay), Some(operations)) = (&mut plus, &mut interpreter.drawing) else {
          return Ok(None);
        };
        replay.push_bitmap(operations, picture, clip);
        true
      }
      EmfRecordData::StretchDiBits(value)
        if picture_layers.is_some() || control || office_emf_picture_frame =>
      {
        use super::bitmap_picture::ClassicEmfBitmapSource;
        let source = if word_picture {
          ClassicEmfBitmapSource::Covering
        } else {
          ClassicEmfBitmapSource::Exact
        };
        let (graphics, clip) = interpreter.picture_bitmap_state();
        let Some(mut bitmap) = emf_bitmap_picture(graphics, value.dest, value.dest_size, || {
          super::bitmap_picture::classic_emf_full_source_bitmap(&value, options.max_pixels, source)
        }) else {
          return Ok(None);
        };
        if word_picture {
          bitmap.clip_to_dib(&value);
        }
        if let Some(layers) = picture_layers.as_deref_mut() {
          flush_picture_drawing(&mut interpreter, layers);
          layers.push(MetafilePictureLayer::Bitmap(bitmap));
        } else if let Some(operations) = &mut interpreter.drawing {
          operations.push(MetafileVectorDraw::Bitmap {
            picture: bitmap,
            clip,
          });
        } else {
          return Ok(None);
        }
        true
      }
      EmfRecordData::AlphaBlend(value) if ordered => {
        let (graphics, clip) = interpreter.picture_bitmap_state();
        // Office samples the DIB in storage order before mapping the picture
        // onto the page. Reversing the rows before reduction shifts the ink.
        let bottom_up = office_emf_picture_frame
          && value.bitmap.as_ref().is_some_and(|bitmap| {
            bitmap
              .dib_info()
              .is_ok_and(|info| !info.header.is_top_down())
          });
        let Some(mut picture) = emf_bitmap_picture(graphics, value.dest, value.dest_size, || {
          super::bitmap_picture::classic_emf_alpha_bitmap(&value, options.max_pixels, bottom_up)
        }) else {
          return Ok(None);
        };
        picture.bitmap.flip_vertical ^= bottom_up;
        interpreter
          .drawing
          .as_mut()
          .unwrap()
          .push(MetafileVectorDraw::Bitmap { picture, clip });
        true
      }
      EmfRecordData::BitBlt(mask)
        if classic_text
          && mask.raster_operation_code() == WmfTernaryRasterOperationCode::SRCAND =>
      {
        let Some((_, color)) = records.next() else {
          return Ok(None);
        };
        let EmfRecordData::StretchDiBits(color) =
          color.parse_data().map_err(|error| error.to_string())?
        else {
          return Ok(None);
        };
        let background = background
          .filter(|&(dest, size, _)| dest == mask.dest && size == mask.dest_size)
          .map(|(_, _, color)| color);
        let Some(picture) =
          emf_bitmap_picture(interpreter.graphics, color.dest, color.dest_size, || {
            super::bitmap_picture::classic_emf_masked_bitmap(
              &mask,
              &color,
              background,
              options.max_pixels,
            )
          })
        else {
          return Ok(None);
        };
        interpreter
          .drawing
          .as_mut()
          .unwrap()
          .push(MetafileVectorDraw::Bitmap {
            picture,
            clip: None,
          });
        true
      }
      // ROP3 D leaves the destination unchanged.
      EmfRecordData::BitBlt(value)
        if ordered && value.raster_operation_code() == WmfTernaryRasterOperationCode::D =>
      {
        true
      }
      EmfRecordData::BitBlt(value) if ordered || picture_layers.is_some() => {
        let emitted = interpreter.emit_patcopy(&value);
        if emitted && let VectorBrush::Solid(color) = interpreter.graphics.brush {
          preceding_patcopy = Some((value.dest, value.dest_size, color));
        }
        emitted
      }
      EmfRecordData::BitBlt(value) if options.lifted.solid_pattern_rects => {
        if let Some((start, end, mut graphics)) = pending_line.take() {
          graphics.brush = interpreter.graphics.brush;
          emf_line_is_covered_by_following_patcopy(start, end, graphics, &value)
        } else {
          is_lifted_emf_solid_patcopy(&value, interpreter.graphics.brush)
        }
      }
      EmfRecordData::Comment(EmrComment::EmfPlus {
        records,
        emf_plus_trailing_data,
        ..
      }) if decomposed_stream || ordered => {
        let control = if let Some(replay) = &mut plus {
          if !emf_plus_trailing_data.is_empty() {
            return Ok(None);
          }
          let Some(operations) = &mut interpreter.drawing else {
            return Ok(None);
          };
          replay.comment(&records, operations)
        } else {
          nonpainting_emf_plus_control(&records)?
        };
        match control {
          Some(control) => {
            emf_plus_playback |= control.header;
            get_dc = emf_plus_playback && control.get_dc;
            if get_dc && emf_device_context.is_none() {
              emf_device_context = Some(begin_vector_emf_device_context(
                &mut interpreter,
                &mut objects,
              ));
            }
            true
          }
          None => false,
        }
      }
      EmfRecordData::Comment(EmrComment::EmfPlus { .. }) => false,
      EmfRecordData::Comment(EmrComment::Public {
        comment: EmrPublicComment::MultiFormats(_),
        ..
      }) if office_emf_picture_frame => true,
      EmfRecordData::Comment(
        EmrComment::Public {
          comment:
            EmrPublicComment::WindowsMetafile(_)
            | EmrPublicComment::BeginGroup(_)
            | EmrPublicComment::EndGroup,
          ..
        }
        | EmrComment::PrivateData { .. }
        | EmrComment::EmfSpool { .. }
        | EmrComment::Raw { .. },
      ) => true,
      // These state records cannot affect the accepted solid-brush/null-pen
      // polygon subset. Text, bitmap, region, path, and escape records are
      // deliberately absent and force raster fallback below.
      EmfRecordData::SetBrushOrgEx(_)
      | EmfRecordData::SetMapperFlags(_)
      | EmfRecordData::SetBkMode(_)
      | EmfRecordData::SetStretchBltMode(_)
      | EmfRecordData::SetTextAlign(_)
      | EmfRecordData::SetColorAdjustment(_)
      | EmfRecordData::SetTextColor(_)
      | EmfRecordData::SetBkColor(_)
      | EmfRecordData::CreatePalette(_)
      | EmfRecordData::SelectPalette(_)
      | EmfRecordData::ResizePalette(_)
      | EmfRecordData::RealizePalette
      | EmfRecordData::SetMiterLimit(_)
      | EmfRecordData::SetTextJustification(_) => true,
      EmfRecordData::SetArcDirection(value) => {
        let Some(direction) = value.arc_direction_kind() else {
          return Ok(None);
        };
        interpreter.graphics.arc_direction = direction;
        true
      }
      _ => false,
    };
    if !supported {
      return Ok(None);
    }
    if saw_eof {
      break;
    }
  }

  if path.is_recording()
    || pending_line.is_some()
    || (saw_intersect_clip && !interpreter.fills.is_empty())
    || plus.as_ref().is_some_and(|replay| !replay.complete())
  {
    return Ok(None);
  }
  interpreter.embedded_wmf = plus.and_then(|replay| replay.embedded_wmf);
  Ok(saw_eof.then_some(interpreter))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WmfVectorMode {
  Scene,
  Drawing,
  PowerPointPicture,
  BeforeText,
  Prefix,
  OrderedText,
  Picture,
}

#[derive(Clone, Copy)]
enum WmfLiftObject {
  Font(Option<WmfLiftFont>),
  Palette,
  Other,
}

#[derive(Clone, Copy)]
struct WmfLiftFont {
  charset: u8,
  explicit_width: bool,
}

#[derive(Clone, Copy)]
struct WmfLiftTextState {
  font: Option<WmfLiftFont>,
  alignment: u16,
  transparent: bool,
  direct_color: bool,
  anisotropic: bool,
  needs_position: bool,
  word_picture: bool,
}

impl WmfLiftTextState {
  fn admits(&mut self, text: &[u8], dx: &[i16], output: WmfTextOutput) -> bool {
    // Word can record TA_UPDATECP labels without Dx. The graphics
    // interpreter skips text, so require a fresh MoveTo before another
    // record can consume the updated position.
    // A top-aligned Word preview also uses TA_UPDATECP when it
    // supplies the complete advance array along with the glyphs.
    let relative =
      self.word_picture && (self.alignment == 25 || (self.alignment == 1 && !dx.is_empty()));
    if relative {
      if self.needs_position {
        return false;
      }
      self.needs_position = true;
    }
    let left = self.alignment == 24
      || relative
      || (output == WmfTextOutput::PowerPoint
        && (self.alignment == 0 || (matches!(self.alignment, 1 | 25) && !dx.is_empty())));
    if !(left && self.transparent && self.direct_color && self.anisotropic)
      || text.is_empty()
      || text.iter().any(|byte| *byte < 32)
    {
      return false;
    }
    let Some(font) = self.font else {
      return false;
    };
    // PowerPoint carries LOGFONT width separately from the authored Dx
    // advances, both for absolute positions and TA_UPDATECP records.
    if font.explicit_width && !dx.is_empty() && output != WmfTextOutput::PowerPoint {
      return false;
    }
    match font.charset {
      0..=2 => dx.is_empty() || dx.len() == text.len(),
      // Validate non-default character sets at use, including single-byte
      // Windows code pages such as Baltic. The selected LOGFONT supplies
      // the code page for TextOut and ExtTextOutA. The
      // extractor can carry decoded characters with natural advances. A
      // DBCS byte-indexed dx array requires a separate advance conversion.
      charset => {
        dx.is_empty()
          && crate::string::SdkEncoding::WmfCharset(charset)
            .decode(text)
            .is_ok()
      }
    }
  }
}

/// A complete graphics prefix followed by selected-font, transparent text.
///
/// MS-WMF's object table and DC lifetimes apply to font selection too. The
/// existing extractor represents baseline-left, negative-height text; its
/// remaining color, clipping, decoration, spacing and bitmap-font cases stay
/// conservative. No later graphics may move in front of the lifted text.
pub(super) fn word_wmf_text_can_be_lifted(data: &[u8], options: RenderOptions) -> bool {
  WmfMetafileRef::from_bytes(data)
    .is_ok_and(|source| supported_wmf_text(source, options, WmfTextOutput::AfterGraphics))
}

/// Recover a complete source-ordered picture only if every paint and every
/// text record can be represented, including clipping at each text record.
pub fn extract_word_wmf_text_drawing(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileTextDrawing> {
  ordered_wmf_text_drawing(data, options, WmfTextOutput::Interleaved)
}

/// Placeable WMF and classic EMF may both interleave graphics and text.
/// Preserve the order of shapes, axes, labels, and each run's active clip.
pub fn extract_powerpoint_text_drawing(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileTextDrawing> {
  if super::is_emf(data) {
    extract_powerpoint_emf_text_drawing(data, options)
  } else {
    ordered_wmf_text_drawing(data, options, WmfTextOutput::PowerPoint)
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WmfTextOutput {
  AfterGraphics,
  Interleaved,
  PowerPoint,
}

fn ordered_wmf_text_drawing(
  data: &[u8],
  options: RenderOptions,
  output: WmfTextOutput,
) -> Option<MetafileTextDrawing> {
  if !crate::wmf::looks_like_wmf(data) || options.monochrome_dib_palette_override.is_some() {
    return None;
  }
  let source = WmfMetafileRef::from_bytes(data).ok()?;
  if let Some(emf) = crate::wmf::embedded_emf(source).ok()? {
    return (output == WmfTextOutput::PowerPoint)
      .then(|| extract_powerpoint_emf_drawing(&emf.data, options, true))
      .flatten();
  }
  if !supported_wmf_text(source, options, output) {
    return None;
  }
  let state = extract_wmf_interpreter(source, options, WmfVectorMode::OrderedText, None).ok()??;
  let operations = state.drawing?;
  if output == WmfTextOutput::PowerPoint {
    if state.text.is_empty() && operations.is_empty() {
      return None;
    }
  } else if state.text.is_empty() || operations.is_empty() {
    return None;
  }
  Some(MetafileTextDrawing {
    drawing: MetafileVectorDrawing { operations },
    text: state.text,
  })
}

// An empty text record has no corresponding run. ExtTextOut can still
// paint a rectangle with ETO_OPAQUE, even when its character count is zero.
fn wmf_text_noop(record: &WmfRecordData) -> bool {
  match record {
    WmfRecordData::TextOut(text) => text.string.is_empty(),
    WmfRecordData::ExtTextOut(text) => {
      text.string.is_empty() && text.dx.is_empty() && text.options.is_empty()
    }
    _ => false,
  }
}

// MS-WMF 2.3.6.32 defines a zero-byte POSTSCRIPT_IGNORE. Older producers
// store the driver toggle as a WORD. Accept only Boolean values in picture
// playback and keep strict record parsing and the editable bytes intact.
fn supported_wmf_text(
  source: WmfMetafileRef<'_>,
  options: RenderOptions,
  output: WmfTextOutput,
) -> bool {
  let ordered = output != WmfTextOutput::AfterGraphics;
  let picture_window = output == WmfTextOutput::PowerPoint
    && source.placeable_header.is_none()
    && options
      .wmf
      .image_reference
      .and_then(|r| r.picture_frame(&source))
      .is_some();
  if (output != WmfTextOutput::PowerPoint && !options.office.word_vector_pens)
    || (!picture_window
      && !source
        .placeable_header
        .is_some_and(|h| h.inch != 0 && h.right > h.left && h.bottom > h.top))
  {
    return false;
  }
  let mut dc = WmfLiftTextState {
    font: None,
    alignment: 0,
    transparent: false,
    direct_color: true,
    anisotropic: true,
    needs_position: false,
    word_picture: output == WmfTextOutput::Interleaved
      && options.wmf.image_reference.is_some()
      && options.wmf.conversion_profile.is_some(),
  };
  let mut saved = Vec::new();
  let mut objects = vec![None; source.header.number_of_objects as usize];
  let mut text_seen = false;
  let mut bitmap_seen = false;
  let mut recorded_preview = false;
  let mut eof = false;
  for record in source.records() {
    let Ok(record) = record.parse_data() else {
      return false;
    };
    match record {
      WmfRecordData::SetRelabs(_) => continue,
      WmfRecordData::Escape(value)
        if output == WmfTextOutput::PowerPoint && value.post_script_ignore().is_some() =>
      {
        continue;
      }
      WmfRecordData::Eof(_) => {
        eof = true;
        break;
      }
      WmfRecordData::SaveDc => saved.push(dc),
      WmfRecordData::RestoreDc(value) => {
        let Some(previous) = super::restore_wmf_saved_dc(&mut saved, value.value) else {
          return false;
        };
        dc = previous;
      }
      WmfRecordData::SetMapMode(value) => {
        dc.anisotropic = value.map_mode_kind() == Some(WmfMapMode::Anisotropic);
      }
      // A bottom-up WMF may have a negative logical height and a positive
      // recording frame. Keep the sign in the mapping for both paths and
      // labels. A reflected viewport is a separate operation.
      WmfRecordData::SetWindowExt(value)
        if output == WmfTextOutput::PowerPoint
          && options.wmf.image_reference.is_some()
          && value.x > 0
          && value.y < 0 => {}
      WmfRecordData::SetWindowExt(value) | WmfRecordData::SetViewportExt(value)
        if value.x <= 0 || value.y <= 0 =>
      {
        return false;
      }
      WmfRecordData::ScaleWindowExt(value) | WmfRecordData::ScaleViewportExt(value)
        if value.x_num <= 0 || value.y_num <= 0 || value.x_denom <= 0 || value.y_denom <= 0 =>
      {
        return false;
      }
      WmfRecordData::MoveTo(_) => dc.needs_position = false,
      WmfRecordData::LineTo(_) if dc.needs_position => return false,
      WmfRecordData::SetTextAlign(value) => dc.alignment = value.value,
      // PowerPoint records the EPS screen preview on the same inclusive
      // picture DC as text, including half-pixel origins for hairlines.
      WmfRecordData::Escape(value)
        if output == WmfTextOutput::PowerPoint
          && value.escape_kind() == Some(crate::wmf::WmfMetafileEscape::PostScriptData) =>
      {
        recorded_preview = options.wmf.image_reference.is_some();
      }
      WmfRecordData::SetBkMode(value) => dc.transparent = value.value == 1,
      // COLORREF RGB and PALETTERGB both carry the requested RGB components.
      // PALETTEINDEX needs an active logical palette to resolve its color.
      WmfRecordData::SetTextColor(value) => dc.direct_color = matches!(value.color.reserved, 0 | 2),
      WmfRecordData::SetTextCharExtra(value) if value.value != 0 => return false,
      WmfRecordData::SetTextJustification(value) if value.break_extra != 0 => return false,
      // MS-WMF 2.3.5.18 uses bit zero to request a device-aspect match
      // during font selection. Word's fixed-output DC realizes the same
      // outline and placement for both settings. The selected LOGFONT and
      // the text records below still determine whether we can lift the run.
      WmfRecordData::SetMapperFlags(flags) if flags.value > 1 => return false,
      WmfRecordData::CreateFontIndirect(font) => {
        // The Word conversion records the selected LOGFONT's average width
        // in the glyph advances. Ordered output can keep those advances on
        // each side of a drawing operation (e.g. tall equation delimiters).
        let converted = options.wmf.conversion_profile.is_some();
        let explicit_width = output == WmfTextOutput::PowerPoint
          || (converted && output == WmfTextOutput::Interleaved);
        // A PowerPoint picture frame maps even a small logical em to
        // printer units, as in the exponent labels on logarithmic axes.
        let scaled = converted
          || (output == WmfTextOutput::PowerPoint && options.wmf.image_reference.is_some());
        let supported = (font.height <= -7 || (font.height < 0 && scaled))
          && (font.width == 0 || (font.width > 0 && explicit_width))
          && font.orientation == font.escapement
          && (font.escapement == 0 || (output == WmfTextOutput::PowerPoint
            && matches!(font.escapement.rem_euclid(3600), 900 | 2700)))
          && font.underline == 0
          && font.strike_out == 0
          // MetafileTextRun carries a bold flag rather than arbitrary weights.
          && matches!(font.weight, 0 | 400 | 700)
          && font.face_name.first().is_some_and(|b| *b != 0);
        insert_wmf_object(
          &mut objects,
          WmfLiftObject::Font(supported.then_some(WmfLiftFont {
            charset: super::wmf_text_charset(super::wmf_face_name(&font), font.char_set),
            explicit_width: font.width != 0,
          })),
        );
      }
      WmfRecordData::CreatePenIndirect(_)
      | WmfRecordData::CreateBrushIndirect(_)
      | WmfRecordData::CreatePatternBrush(_)
      | WmfRecordData::CreateRegion(_)
      | WmfRecordData::DibCreatePatternBrush(_) => {
        insert_wmf_object(&mut objects, WmfLiftObject::Other)
      }
      WmfRecordData::SelectObject(value) => {
        match objects.get(value.index as usize).copied().flatten() {
          Some(WmfLiftObject::Font(font)) => dc.font = font,
          Some(WmfLiftObject::Other | WmfLiftObject::Palette) => {}
          None => return false,
        }
      }
      WmfRecordData::DeleteObject(value) => {
        if let Some(slot) = objects.get_mut(value.index as usize) {
          *slot = None;
        }
      }
      WmfRecordData::CreatePalette(_) => insert_wmf_object(&mut objects, WmfLiftObject::Palette),
      // Selecting a logical palette switches PowerPoint to the inclusive
      // picture DC even for artwork without text. Creating or realizing a
      // palette alone leaves the fractional GDI+ frame in place.
      WmfRecordData::SelectPalette(value)
        if output == WmfTextOutput::PowerPoint
          && source.placeable_header.is_some()
          && options.wmf.image_reference.is_some()
          && matches!(
            objects.get(value.index as usize),
            Some(Some(WmfLiftObject::Palette))
          ) =>
      {
        recorded_preview = true;
      }
      _ if wmf_text_noop(&record) => continue,
      WmfRecordData::TextOut(value) => {
        if !dc.admits(&value.string, &[], output) {
          return false;
        }
        text_seen = true;
      }
      WmfRecordData::ExtTextOut(value) => {
        let clipped = (output == WmfTextOutput::PowerPoint || dc.word_picture)
          && value.options == crate::wmf::WmfExtTextOutOptions::CLIPPED
          && value.rectangle.is_some();
        if (!value.options.is_empty() && !clipped) || !dc.admits(&value.string, &value.dx, output) {
          return false;
        }
        text_seen = true;
      }
      WmfRecordData::LineTo(_)
      | WmfRecordData::Polyline(_)
      | WmfRecordData::Polygon(_)
      | WmfRecordData::PolyPolygon(_)
        if text_seen && !ordered =>
      {
        return false;
      }
      WmfRecordData::StretchDib(_) => {
        // PowerPoint keeps the bitmap in the drawing operation stream.
        // Word's separate graphics prefix must still end before any text.
        if output != WmfTextOutput::PowerPoint && (text_seen || ordered) {
          return false;
        }
        bitmap_seen = true;
      }
      _ => {}
    }
  }
  eof
    && (text_seen || recorded_preview)
    && (ordered
      || matches!(
        extract_wmf_interpreter(
          source,
          RenderOptions {
            lifted: crate::render::LiftedLayers {
              text: true,
              ..options.lifted
            },
            ..options
          },
          if bitmap_seen {
            WmfVectorMode::Picture
          } else {
            WmfVectorMode::BeforeText
          },
          None
        ),
        Ok(Some(_))
      ))
}

// MS-WMF META_DIBCREATEPATTERNBRUSH with a two-color, 8x8 DIB. Decode
// through the raster reader so palette colors and row direction agree.
fn wmf_pattern(
  value: &crate::wmf::WmfDibCreatePatternBrushRecord,
  file: &WmfMetafileRef<'_>,
  options: RenderOptions,
  control: bool,
) -> Option<VectorObject> {
  // A pattern repeats in device pixels across the original picture form.
  // Use the same frame as the ordered geometry and text players.
  let device_pixels = if let Some(reference) = options.wmf.image_reference {
    reference.picture_frame(file)?.form_size_pixels
  } else {
    let profile = options.wmf.conversion_profile?;
    let (width, height) = super::wmf_conversion_physical_frame(file, options)?;
    let bounds = super::image_bounds_from_frame(
      [0, 0, width as i32, height as i32],
      profile.device_pixels.map(|n| n as i32),
      profile.device_millimeters.map(|n| n as i32),
    )?;
    [bounds.pixels[2] as u32, bounds.pixels[3] as u32]
  };
  let mono = control && value.style_kind() == Some(WmfBrushStyle::Pattern);
  if !(mono
    || matches!(
      value.style_kind(),
      Some(WmfBrushStyle::DibPattern | WmfBrushStyle::DibPatternPt | WmfBrushStyle::DibPattern8x8)
    ))
    || value.color_usage_kind()? != super::DibColorUsage::RgbColors
  {
    return None;
  }
  let dib = value.device_independent_bitmap().ok()?;
  let header = &dib.info.header;
  if header.width() != 8
    || header.height().unsigned_abs() != 8
    || header.bit_count() != 1
    || header.compression_kind()? != super::BitmapCompression::Rgb
  {
    return None;
  }
  if mono {
    // MS-WMF 2.3.4.8 distinguishes a device BS_PATTERN from a DIB
    // brush. The palette entry nearest white supplies the background
    // bits, with the first entry winning an equal-distance tie.
    let crate::bitmap::DibColorTable::RgbQuads { entries, .. } = dib
      .info
      .parse_color_table(super::DibColorUsage::RgbColors)
      .ok()?
    else {
      return None;
    };
    let [a, b] = entries.as_slice() else {
      return None;
    };
    let distance = |c: &crate::bitmap::RgbQuad| {
      [c.red, c.green, c.blue]
        .map(|v| u32::from(255 - v).pow(2))
        .iter()
        .sum::<u32>()
    };
    let invert = if distance(a) <= distance(b) { 255 } else { 0 };
    let bits = dib.bits.get(..32)?;
    let rows = std::array::from_fn(|y| {
      let row = if header.height() > 0 { 7 - y } else { y };
      bits[row * 4] ^ invert
    });
    return Some(VectorObject::Monochrome {
      rows,
      device_pixels,
    });
  }
  let image =
    super::device_independent_bitmap_to_rgb(&dib, super::DibColorUsage::RgbColors, None).ok()??;
  let (pixels, []) = image.rgb.as_chunks::<3>() else {
    return None;
  };
  let (scanlines, []) = pixels.as_chunks::<8>() else {
    return None;
  };
  let scanlines: &[_; 8] = scanlines.try_into().ok()?;
  let foreground = scanlines[0][0];
  let mut background = None;
  let mut rows = [0u8; 8];
  for (row, pixels) in rows.iter_mut().zip(scanlines) {
    for (column, &pixel) in pixels.iter().enumerate() {
      if pixel == foreground {
        *row |= 0x80 >> column;
      } else if pixel != *background.get_or_insert(pixel) {
        return None;
      }
    }
  }
  Some(VectorObject::Brush(match background {
    Some(background) => VectorBrush::Pattern {
      device_pixels,
      foreground,
      background,
      rows,
    },
    None => VectorBrush::Solid(foreground),
  }))
}

fn wmf_rect_l(rect: crate::wmf::WmfRectRecord) -> crate::types::RectL {
  crate::types::RectL {
    left: i32::from(rect.left),
    top: i32::from(rect.top),
    right: i32::from(rect.right),
    bottom: i32::from(rect.bottom),
  }
}

fn extract_wmf_interpreter(
  metafile: WmfMetafileRef<'_>,
  options: RenderOptions,
  mode: WmfVectorMode,
  mut picture_layers: Option<&mut Vec<MetafilePictureLayer>>,
) -> Result<Option<VectorInterpreter>, String> {
  // A picture DC already maps the original logical window into the
  // inclusive recording surface. Keep the conversion profile for text
  // advances without applying the placeable origin again to its paths.
  let recorded_picture =
    mode == WmfVectorMode::OrderedText && options.wmf.image_reference.is_some();
  let mapping_options = if recorded_picture {
    RenderOptions {
      wmf: crate::render::WmfOptions {
        conversion_profile: None,
        ..options.wmf
      },
      ..options
    }
  } else {
    options
  };
  let (mapping, form_pixels) = VectorMapping::wmf(&metafile, mapping_options);
  let mut interpreter = VectorInterpreter::new(mapping);
  let powerpoint_picture = mode == WmfVectorMode::PowerPointPicture || recorded_picture;
  let control = mode == WmfVectorMode::PowerPointPicture
    && options.wmf.image_reference.is_some()
    && metafile.placeable_header.is_none();
  let vector_frame = if mode == WmfVectorMode::PowerPointPicture {
    powerpoint::realize_frame(&mut interpreter, &metafile, options)
  } else {
    None
  };
  if mode == WmfVectorMode::OrderedText
    && let Some(frame) = options
      .wmf
      .image_reference
      .and_then(|r| r.picture_frame(&metafile))
  {
    if metafile.placeable_header.is_none() {
      // The original window maps directly to the picture surface.
      interpreter.office_emf_picture_frame = true;
    } else if let Some([w, h]) = frame.viewport_pixels() {
      let mapping = &mut interpreter.graphics.mapping;
      mapping.surface_width = w as f32;
      mapping.surface_height = h as f32;
      mapping.viewport_ext_x = w;
      mapping.viewport_ext_y = h;
    }
    interpreter.wmf_form_pixels = Some(frame.form_size_pixels.map(|px| px as f32));
    // A cosmetic zero-width pen occupies one unit in the intermediate
    // recording DC. The fixed-output writer applies its hairline minimum.
    interpreter.hairline_width = Some(std::array::from_fn(|i| {
      (f64::from(frame.form_size_pixels[i])
        * f64::from(frame.viewport_scale[i])
        * super::WmfControlFrame::RECORD_UNITS_PER_PIXEL)
        .recip() as f32
    }));
  }
  if mode == WmfVectorMode::Drawing
    && let Some(pixels) = form_pixels
  {
    if options.office.picture_frame {
      // The converted GDI+ image retains the fractional placeable origin
      // and uses the same path coordinates for filled and stroked geometry.
      interpreter.office_emf_picture_frame = true;
    } else {
      // The binary picture form already accounts for the origin in its
      // logical window. Center only the hairlines on its inclusive grid.
      let mapping = &mut interpreter.graphics.mapping;
      mapping.playback_origin_x = mapping.viewport_org_x as f32;
      mapping.playback_origin_y = mapping.viewport_org_y as f32;
      interpreter.wmf_form_pixels = Some(pixels);
    }
  }
  // Word and PowerPoint use the same GDI+ path conventions for a
  // placeable picture. Binary presentations keep their local recording DC.
  let picture_size = vector_frame.or_else(|| {
    let header = metafile.placeable_header?;
    (mode == WmfVectorMode::Drawing
      && options.office.picture_frame
      && header.inch != 0
      && header.left < header.right
      && header.top < header.bottom)
      .then(|| {
        let pt = 72.0 / f32::from(header.inch);
        [
          f32::from(header.right.abs_diff(header.left)) * pt,
          f32::from(header.bottom.abs_diff(header.top)) * pt,
        ]
      })
  });
  if let Some(size) = picture_size {
    interpreter.hairline_width = Some(size.map(|extent| 0.14 / extent));
  }
  let drawing = mode != WmfVectorMode::Scene;
  if drawing {
    interpreter.drawing = Some(Vec::new());
    interpreter.wmf_mode = Some(mode);
    interpreter.graphics.pen = VectorPen::Logical {
      color: [0; 3],
      width: 1,
      inside_frame: false,
    };
  }
  let mut objects = vec![None; metafile.header.number_of_objects as usize];
  let mut saw_eof = false;
  let mut text_seen = false;
  let mut prefix_len = None;

  for record in metafile.records() {
    if (matches!(
      mode,
      WmfVectorMode::BeforeText | WmfVectorMode::Prefix | WmfVectorMode::OrderedText
    ) || (mode == WmfVectorMode::Picture && options.lifted.text))
      && matches!(
        record.normalized_function_kind(),
        Some(crate::wmf::WmfRecordFunction::TextOut | crate::wmf::WmfRecordFunction::ExtTextOut)
      )
    {
      if mode == WmfVectorMode::OrderedText {
        let text = record.parse_data().map_err(|err| err.to_string())?;
        if wmf_text_noop(&text) {
          continue;
        }
        if interpreter.graphics.excluded_clip.is_some() {
          return Ok(None);
        }
        // ETO_CLIPPED is local to a single text record. Combine it with
        // the active clip without changing the DC for subsequent records.
        let clip = if let WmfRecordData::ExtTextOut(text) = text
          && text
            .options
            .contains(crate::wmf::WmfExtTextOutOptions::CLIPPED)
        {
          let Some(r) = text.rectangle else {
            return Ok(None);
          };
          let Some(clip) = interpreter.clip_with_rect(RectL {
            left: i32::from(r.left),
            top: i32::from(r.top),
            right: i32::from(r.right),
            bottom: i32::from(r.bottom),
          }) else {
            return Ok(None);
          };
          Some(clip)
        } else {
          interpreter.graphics.clip
        };
        interpreter.text.push(MetafileTextPlacement {
          preceding_operations: interpreter.drawing.as_ref().map_or(0, Vec::len),
          clip,
        });
      }
      if mode == WmfVectorMode::Prefix && !text_seen {
        prefix_len = interpreter.drawing.as_ref().map(Vec::len);
      }
      text_seen = true;
      continue;
    }
    // [MS-WMF] 2.3.5.21 reserves SETRELABS and requires players to ignore
    // it. Historical producers retain a WORD parameter. Do not feed that
    // unused payload through the unit-variant decoder or discard its bytes
    // from the editable metafile model.
    let record = record.parse_data().map_err(|error| error.to_string())?;
    if matches!(&record, WmfRecordData::SetRelabs(_))
      || matches!(&record, WmfRecordData::Escape(value) if powerpoint_picture && value.post_script_ignore().is_some())
    {
      continue;
    }
    if interpreter.graphics.binary_raster_operation == Some(WmfBinaryRasterOperation::Nop) {
      // EPS previews establish their bounds with R2_NOP and a rectangle.
      // That operation leaves the pixels and current point unchanged.
      match record {
        WmfRecordData::Rectangle(_) => continue,
        WmfRecordData::SetRop2(_) => {}
        _ => return Ok(None),
      }
    }
    if mode == WmfVectorMode::Picture
      && text_seen
      && matches!(
        record,
        WmfRecordData::Polygon(_)
          | WmfRecordData::PolyPolygon(_)
          | WmfRecordData::LineTo(_)
          | WmfRecordData::Polyline(_)
          | WmfRecordData::StretchDib(_)
      )
    {
      return Ok(None);
    }
    let supported = match record {
      WmfRecordData::Eof(_) => {
        saw_eof = true;
        true
      }
      WmfRecordData::SaveDc => {
        interpreter.save();
        true
      }
      WmfRecordData::RestoreDc(level) => {
        let Some(graphics) = super::restore_wmf_saved_dc(&mut interpreter.saved, level.value)
        else {
          return Ok(None);
        };
        interpreter.graphics = graphics;
        true
      }
      WmfRecordData::IntersectClipRect(rect)
        if matches!(
          mode,
          WmfVectorMode::Drawing
            | WmfVectorMode::PowerPointPicture
            | WmfVectorMode::Prefix
            | WmfVectorMode::OrderedText
        ) =>
      {
        interpreter.intersect_clip(wmf_rect_l(rect))
      }
      WmfRecordData::ExcludeClipRect(rect)
        if matches!(mode, WmfVectorMode::Prefix | WmfVectorMode::OrderedText) =>
      {
        interpreter.graphics.clip.is_some() && interpreter.exclude_clip(wmf_rect_l(rect))
      }
      WmfRecordData::SetWindowOrg(value) => {
        interpreter.graphics.mapping.window_org_x = i32::from(value.x);
        interpreter.graphics.mapping.window_org_y = i32::from(value.y);
        true
      }
      WmfRecordData::SetWindowExt(value) => {
        interpreter.graphics.mapping.window_ext_x = nonzero_mapping_extent(i32::from(value.x));
        interpreter.graphics.mapping.window_ext_y = nonzero_mapping_extent(i32::from(value.y));
        true
      }
      WmfRecordData::SetViewportOrg(value) => {
        interpreter.graphics.mapping.viewport_org_x = i32::from(value.x);
        interpreter.graphics.mapping.viewport_org_y = i32::from(value.y);
        true
      }
      WmfRecordData::SetViewportExt(value) => {
        interpreter.graphics.mapping.viewport_ext_x = nonzero_mapping_extent(i32::from(value.x));
        interpreter.graphics.mapping.viewport_ext_y = nonzero_mapping_extent(i32::from(value.y));
        true
      }
      WmfRecordData::OffsetWindowOrg(value) => {
        interpreter.graphics.mapping.window_org_x = interpreter
          .graphics
          .mapping
          .window_org_x
          .saturating_add(i32::from(value.x));
        interpreter.graphics.mapping.window_org_y = interpreter
          .graphics
          .mapping
          .window_org_y
          .saturating_add(i32::from(value.y));
        true
      }
      WmfRecordData::OffsetViewportOrg(value) => {
        interpreter.graphics.mapping.viewport_org_x = interpreter
          .graphics
          .mapping
          .viewport_org_x
          .saturating_add(i32::from(value.x));
        interpreter.graphics.mapping.viewport_org_y = interpreter
          .graphics
          .mapping
          .viewport_org_y
          .saturating_add(i32::from(value.y));
        true
      }
      WmfRecordData::ScaleWindowExt(value) => {
        interpreter.graphics.mapping.window_ext_x = nonzero_mapping_extent(scale_wmf_extent(
          interpreter.graphics.mapping.window_ext_x,
          value.x_num,
          value.x_denom,
        ));
        interpreter.graphics.mapping.window_ext_y = nonzero_mapping_extent(scale_wmf_extent(
          interpreter.graphics.mapping.window_ext_y,
          value.y_num,
          value.y_denom,
        ));
        true
      }
      WmfRecordData::ScaleViewportExt(value) => {
        interpreter.graphics.mapping.viewport_ext_x = nonzero_mapping_extent(scale_wmf_extent(
          interpreter.graphics.mapping.viewport_ext_x,
          value.x_num,
          value.x_denom,
        ));
        interpreter.graphics.mapping.viewport_ext_y = nonzero_mapping_extent(scale_wmf_extent(
          interpreter.graphics.mapping.viewport_ext_y,
          value.y_num,
          value.y_denom,
        ));
        true
      }
      WmfRecordData::SetMapMode(value) => matches!(
        WmfMapMode::from_raw(value.value),
        Some(WmfMapMode::Text | WmfMapMode::Anisotropic)
      ),
      WmfRecordData::SetPolyFillMode(value) => {
        let Some(rule) = wmf_fill_rule(WmfPolyFillMode::from_raw(value.value)) else {
          return Ok(None);
        };
        interpreter.graphics.fill_rule = rule;
        true
      }
      WmfRecordData::CreatePenIndirect(value) => {
        // [MS-WMF] 2.2.1.4 defines only Width.X. Some producers repeat
        // it in Width.Y, which does not change the selected pen.
        insert_wmf_object(
          &mut objects,
          VectorObject::Pen(
            if value.pen.pen_line_style_kind() == Some(WmfPenLineStyle::Null) {
              VectorPen::Null
            } else if interpreter.hairline_width.is_some()
              && value.pen.width.x == 0
              && matches!(value.pen.color_ref.reserved, 0 | 2)
              // Keep the authored zero distinct from a one-unit stroke
              // on picture frames with a known output hairline.
              && (value.pen.pen_line_style_kind() == Some(WmfPenLineStyle::InsideFrame)
                || (picture_size.is_some() && value.pen.pen_line_style_kind() == Some(WmfPenLineStyle::Solid)))
            {
              VectorPen::Hairline(color(value.pen.color_ref))
            } else if drawing
              && matches!(value.pen.color_ref.reserved, 0 | 2)
              && (value.pen.pen_style == WmfPenLineStyle::Solid.raw()
                || (value.pen.pen_style == WmfPenLineStyle::InsideFrame.raw()
                  && value.pen.width.x != 0
                  && matches!(
                    mode,
                    WmfVectorMode::PowerPointPicture
                      | WmfVectorMode::Prefix
                      | WmfVectorMode::BeforeText
                      | WmfVectorMode::OrderedText
                  )))
            {
              // Word's WMF conversion realizes a zero-width pen as one
              // logical unit, before either picture axis is transformed.
              // This differs from the standalone GDI cosmetic pixel.
              VectorPen::Logical {
                color: color(value.pen.color_ref),
                width: value.pen.width.x.unsigned_abs().max(1),
                inside_frame: value.pen.pen_style == WmfPenLineStyle::InsideFrame.raw(),
              }
            } else {
              VectorPen::Unsupported
            },
          ),
        );
        true
      }
      WmfRecordData::CreateBrushIndirect(value) => {
        insert_wmf_object(
          &mut objects,
          VectorObject::Brush(match value.brush_style_kind() {
            Some(WmfBrushStyle::Solid) if matches!(value.color_ref.reserved, 0 | 2) => {
              VectorBrush::Solid(color(value.color_ref))
            }
            Some(WmfBrushStyle::Null) => VectorBrush::Null,
            _ => VectorBrush::Unsupported,
          }),
        );
        true
      }
      WmfRecordData::SetTextColor(value) | WmfRecordData::SetBkColor(value) if control => {
        let background = matches!(record, WmfRecordData::SetBkColor(_));
        interpreter.graphics.mono_colors[usize::from(background)] = color(value.color);
        matches!(value.color.reserved, 0 | 2)
      }
      WmfRecordData::DibCreatePatternBrush(value)
        if control || mode == WmfVectorMode::OrderedText =>
      {
        insert_wmf_object(
          &mut objects,
          wmf_pattern(&value, &metafile, options, control)
            .unwrap_or(VectorObject::Brush(VectorBrush::Unsupported)),
        );
        true
      }
      WmfRecordData::CreatePatternBrush(_) | WmfRecordData::DibCreatePatternBrush(_) => {
        insert_wmf_object(&mut objects, VectorObject::Brush(VectorBrush::Unsupported));
        true
      }
      WmfRecordData::CreateFontIndirect(_)
      | WmfRecordData::CreatePalette(_)
      | WmfRecordData::CreateRegion(_) => {
        insert_wmf_object(&mut objects, VectorObject::Other);
        true
      }
      WmfRecordData::SelectObject(value) => {
        select_wmf_object(value.index, &mut objects, &mut interpreter)
      }
      WmfRecordData::DeleteObject(value) => {
        if let Some(slot) = objects.get_mut(value.index as usize) {
          *slot = None;
        }
        true
      }
      WmfRecordData::MoveTo(value) => {
        interpreter.graphics.current_pos = EmfPoint {
          x: i32::from(value.x),
          y: i32::from(value.y),
        };
        true
      }
      WmfRecordData::SetPixel(value)
        if mode == WmfVectorMode::OrderedText
          && powerpoint_picture
          && matches!(value.color.reserved, 0 | 2) =>
      {
        // PowerPoint records a unit horizontal mark with square caps in
        // its picture DC. Neither the pen nor the current point changes.
        let start = EmfPoint {
          x: i32::from(value.x),
          y: i32::from(value.y),
        };
        let pen = interpreter.graphics.pen;
        interpreter.graphics.pen = VectorPen::Logical {
          color: color(value.color),
          width: 1,
          inside_frame: false,
        };
        let emitted = interpreter.emit_wmf_segment(
          start,
          EmfPoint {
            x: start.x + 1,
            ..start
          },
          true,
        );
        interpreter.graphics.pen = pen;
        emitted
      }
      WmfRecordData::LineTo(value) => {
        let start = interpreter.graphics.current_pos;
        let end = EmfPoint {
          x: i32::from(value.x),
          y: i32::from(value.y),
        };
        let supported = if picture_size.is_some() {
          // GDI+ strokes the full segment, including the supplied endpoint.
          interpreter.emit_polyline(&[start, end])
        } else if drawing {
          interpreter.emit_wmf_line(start, end)
        } else {
          interpreter.graphics.pen == VectorPen::Null
        };
        interpreter.graphics.current_pos = end;
        supported
      }
      WmfRecordData::Polyline(value) if drawing => {
        let points = value.points.into_iter().map(point_s).collect::<Vec<_>>();
        interpreter.emit_polyline(&points)
      }
      WmfRecordData::Polyline(_) => interpreter.graphics.pen == VectorPen::Null,
      WmfRecordData::Polygon(value) => {
        let points = value.points.into_iter().map(point_s).collect::<Vec<_>>();
        interpreter.emit_polygon(&points)
      }
      WmfRecordData::PolyPolygon(value) => {
        let polygons = split_wmf_polygons(&value.points_per_polygon, &value.points);
        interpreter.emit_polygons(&polygons, false)
      }
      WmfRecordData::RoundRect(rect) if mode == WmfVectorMode::OrderedText => {
        interpreter.emit_polygons(&[super::wmf_round_rect_points(rect)], true)
      }
      WmfRecordData::Pie(value)
        if mode == WmfVectorMode::OrderedText && interpreter.wmf_form_pixels.is_some() =>
      {
        let box_bounds = RectL {
          left: i32::from(value.left),
          top: i32::from(value.top),
          right: i32::from(value.right),
          bottom: i32::from(value.bottom),
        };
        let arc = crate::emf::EmrArc {
          box_bounds,
          start: PointL {
            x: i32::from(value.x_radial_1),
            y: i32::from(value.y_radial_1),
          },
          end: PointL {
            x: i32::from(value.x_radial_2),
            y: i32::from(value.y_radial_2),
          },
        };
        interpreter.emit_ellipse(box_bounds, ellipse::Segment::Pie(arc))
      }
      WmfRecordData::Pie(value) if mode == WmfVectorMode::OrderedText => {
        interpreter.emit_polygons(&[super::wmf_arc_points(value, true)], true)
      }
      WmfRecordData::Arc(value) if mode == WmfVectorMode::OrderedText => {
        interpreter.emit_polyline(&super::wmf_arc_points(value, false))
      }
      WmfRecordData::Ellipse(rect)
        if matches!(
          mode,
          WmfVectorMode::PowerPointPicture | WmfVectorMode::OrderedText
        ) =>
      {
        interpreter.emit_ellipse(wmf_rect_l(rect), ellipse::Segment::Full)
      }
      WmfRecordData::PatBlt(value)
        if (mode == WmfVectorMode::PowerPointPicture
          || (mode == WmfVectorMode::OrderedText && options.wmf.image_reference.is_some()))
          && value.raster_operation_code() == WmfTernaryRasterOperationCode::PATCOPY
          && (matches!(interpreter.graphics.brush, VectorBrush::Solid(_))
            || (control && matches!(interpreter.graphics.brush, VectorBrush::Pattern { .. }))) =>
      {
        if value.width == 0 || value.height == 0 {
          continue;
        }
        // PowerPoint clip art uses PATCOPY for the canvas and spreadsheet
        // rules use narrow strips. Neither draws the selected pen.
        let left = i32::from(value.x_left);
        let top = i32::from(value.y_left);
        let right = left + i32::from(value.width);
        let bottom = top + i32::from(value.height);
        let pen = std::mem::replace(&mut interpreter.graphics.pen, VectorPen::Null);
        let painted = interpreter.emit_wmf_rectangle(left, top, right, bottom);
        interpreter.graphics.pen = pen;
        painted
      }
      // Rectangle paints its interior and outline with the selected brush
      // and pen. With both null there is no output or current-position change.
      WmfRecordData::Rectangle(rect)
        if matches!(
          mode,
          WmfVectorMode::Drawing | WmfVectorMode::PowerPointPicture | WmfVectorMode::OrderedText
        ) =>
      {
        let rect = wmf_rect_l(rect);
        if rect.right <= rect.left || rect.bottom <= rect.top {
          return Ok(None);
        }
        if mode == WmfVectorMode::OrderedText
          && interpreter.wmf_form_pixels.is_some()
          && !interpreter.office_emf_picture_frame
        {
          interpreter.emit_recorded_wmf_rectangle(rect)
        } else {
          // The WMF picture converter excludes the right and bottom edges
          // in logical units before mapping the rectangle into the form.
          let offset = i32::from(
            picture_size.is_some()
              || mode == WmfVectorMode::OrderedText
                && (interpreter.office_emf_picture_frame
                  || matches!(
                    interpreter.graphics.pen,
                    VectorPen::Logical {
                      inside_frame: true,
                      ..
                    }
                  )),
          );
          interpreter.emit_wmf_rectangle(
            rect.left,
            rect.top,
            rect.right - offset,
            rect.bottom - offset,
          )
        }
      }
      WmfRecordData::Rectangle(_) if mode == WmfVectorMode::Prefix && text_seen => true,
      WmfRecordData::Rectangle(_) => {
        interpreter.graphics.brush == VectorBrush::Null
          && interpreter.graphics.pen == VectorPen::Null
      }
      WmfRecordData::StretchDib(value)
        if mode == WmfVectorMode::Picture
          || (mode == WmfVectorMode::OrderedText
            && !options.lifted.bitmaps
            && interpreter.graphics.excluded_clip.is_none()) =>
      {
        let Some(source) = wmf_copy_bitmap(&value) else {
          return Ok(None);
        };
        if picture_layers.is_some() || mode == WmfVectorMode::OrderedText {
          let map = interpreter.graphics.mapping;
          let origin = EmfPoint {
            x: i32::from(value.x_dest),
            y: i32::from(value.y_dest),
          };
          let end = EmfPoint {
            x: origin.x + i32::from(value.dest_width),
            y: origin.y + i32::from(value.dest_height),
          };
          let (Some(a), Some(b)) = (map.map_point(origin), map.map_point(end)) else {
            return Ok(None);
          };
          let size = [source.width as u32, source.height as u32];
          let data = super::rgb_to_png(&source.rgb, size[0], size[1])?;
          let picture = super::MetafileBitmapPicture {
            bitmap: super::MetafileBitmapLayer {
              data,
              content_type: "image/png",
              x: a.x.min(b.x),
              y: a.y.min(b.y),
              width: (b.x - a.x).abs(),
              height: (b.y - a.y).abs(),
              flip_horizontal: b.x < a.x,
              flip_vertical: b.y < a.y,
            },
            source_size: size,
            half_pixel_offset: false,
          };
          if let Some(layers) = picture_layers.as_deref_mut() {
            flush_picture_drawing(&mut interpreter, layers);
            layers.push(MetafilePictureLayer::Bitmap(picture));
          } else {
            interpreter
              .drawing
              .as_mut()
              .unwrap()
              .push(MetafileVectorDraw::Bitmap {
                picture,
                clip: interpreter.graphics.clip,
              });
          }
        }
        true
      }
      // MS-WMF 2.1.1.17 GETTECHNOLOGY queries the playback device. Its
      // return value cannot change an already-recorded drawing operation.
      WmfRecordData::Escape(value)
        if value.escape_function == crate::wmf::WmfMetafileEscape::GetTechnology.raw()
          && value.escape_data.is_empty() =>
      {
        true
      }
      // MFCOMMENT can carry producer metadata without painting. A valid
      // embedded EMF has already taken precedence in the public extractor;
      // retain the strict fallback for an unconsumed EMF comment instead of
      // silently treating its alternative drawing as ordinary metadata.
      WmfRecordData::Escape(value)
        if value.escape_function == crate::wmf::WmfMetafileEscape::MetaFile.raw()
          && !value
            .escape_data
            .starts_with(&crate::wmf::WMF_EMF_COMMENT_IDENTIFIER.to_le_bytes()) =>
      {
        true
      }
      // A non-PostScript DC renders the accompanying WMF preview. Leave
      // the printer's opaque PostScript data entirely out of PDF playback.
      WmfRecordData::Escape(value)
        if powerpoint_picture
          && matches!(
            value.escape_kind(),
            Some(
              crate::wmf::WmfMetafileEscape::PostScriptData
                | crate::wmf::WmfMetafileEscape::PostScriptIgnore
            )
          ) =>
      {
        true
      }
      WmfRecordData::SetRop2(value) if drawing => {
        interpreter.graphics.binary_raster_operation =
          WmfBinaryRasterOperation::from_raw(value.value);
        interpreter.graphics.binary_raster_operation == Some(WmfBinaryRasterOperation::CopyPen)
          || (powerpoint_picture
            && interpreter.graphics.binary_raster_operation == Some(WmfBinaryRasterOperation::Nop))
      }
      // These records only affect output kinds that this strict stream does
      // not accept. Keeping them allows ordinary producer/DC setup while any
      // later text, bitmap, region, or stroked primitive still falls back.
      WmfRecordData::SetBkMode(_)
      | WmfRecordData::SetRop2(_)
      | WmfRecordData::SetStretchBltMode(_)
      | WmfRecordData::SetTextAlign(_)
      | WmfRecordData::SetTextCharExtra(_)
      | WmfRecordData::SetMapperFlags(_)
      | WmfRecordData::SetTextJustification(_)
      | WmfRecordData::SetBkColor(_)
      | WmfRecordData::SetTextColor(_)
      | WmfRecordData::SelectPalette(_)
      | WmfRecordData::RealizePalette => true,
      _ => false,
    };
    if !supported {
      return Ok(None);
    }
    if saw_eof {
      break;
    }
  }

  if let (Some(length), Some(operations)) = (prefix_len, &mut interpreter.drawing) {
    operations.truncate(length);
  }
  if let (Some(frame), Some(operations)) = (picture_size, &mut interpreter.drawing) {
    powerpoint::realize_pens(operations, frame);
  }
  Ok(saw_eof.then_some(interpreter))
}

fn wmf_copy_bitmap(value: &crate::wmf::WmfStretchDibRecord) -> Option<super::RasterPixels> {
  use super::DibColorUsage;
  if value.raster_operation_code() != WmfTernaryRasterOperationCode::SRCCOPY
    || value.color_usage_kind() != Some(DibColorUsage::RgbColors)
    || value.src_width <= 0
    || value.src_height <= 0
    || value.dest_width == 0
    || value.dest_height == 0
  {
    return None;
  }
  super::wmf_dib_source_rect(
    &value.dib,
    DibColorUsage::RgbColors,
    (value.x_src, value.y_src, value.src_width, value.src_height),
  )
}

fn select_emf_object(
  index: u32,
  objects: &HashMap<u32, VectorObject>,
  interpreter: &mut VectorInterpreter,
) -> bool {
  let object = match EmrStockObject::from_raw(index) {
    Some(EmrStockObject::WhiteBrush) => VectorObject::Brush(VectorBrush::Solid([255; 3])),
    Some(EmrStockObject::LtGrayBrush) => VectorObject::Brush(VectorBrush::Solid([192; 3])),
    Some(EmrStockObject::GrayBrush) => VectorObject::Brush(VectorBrush::Solid([128; 3])),
    Some(EmrStockObject::DkGrayBrush) => VectorObject::Brush(VectorBrush::Solid([64; 3])),
    Some(EmrStockObject::BlackBrush) => VectorObject::Brush(VectorBrush::Solid([0; 3])),
    Some(EmrStockObject::NullBrush) => VectorObject::Brush(VectorBrush::Null),
    Some(EmrStockObject::WhitePen) => VectorObject::Pen(VectorPen::SolidCosmetic([255; 3])),
    Some(EmrStockObject::BlackPen) => VectorObject::Pen(VectorPen::SolidCosmetic([0; 3])),
    Some(EmrStockObject::NullPen) => VectorObject::Pen(VectorPen::Null),
    Some(
      EmrStockObject::OemFixedFont
      | EmrStockObject::AnsiFixedFont
      | EmrStockObject::AnsiVarFont
      | EmrStockObject::SystemFont
      | EmrStockObject::DeviceDefaultFont
      | EmrStockObject::DefaultPalette
      | EmrStockObject::SystemFixedFont
      | EmrStockObject::DefaultGuiFont,
    ) => VectorObject::Other,
    Some(EmrStockObject::DcBrush | EmrStockObject::DcPen) => return false,
    None => {
      let Some(object) = objects.get(&index).copied() else {
        return false;
      };
      object
    }
  };
  select_object(object, interpreter);
  true
}

fn select_wmf_object(
  index: u16,
  objects: &mut [Option<VectorObject>],
  interpreter: &mut VectorInterpreter,
) -> bool {
  let Some(Some(object)) = objects.get_mut(index as usize) else {
    return false;
  };
  // A monochrome brush captures the DC colors when first selected.
  if let VectorObject::Monochrome {
    rows,
    device_pixels,
  } = *object
  {
    // Set bits denote the light palette entry, which selects the
    // background color. Vector tiles call the set-bit color foreground.
    let [text, paper] = interpreter.graphics.mono_colors;
    *object = VectorObject::Brush(VectorBrush::Pattern {
      rows,
      device_pixels,
      foreground: paper,
      background: text,
    });
  }
  select_object(*object, interpreter);
  true
}

fn select_object(object: VectorObject, interpreter: &mut VectorInterpreter) {
  match object {
    VectorObject::Brush(brush) => interpreter.graphics.brush = brush,
    VectorObject::Pen(pen) => interpreter.graphics.pen = pen,
    VectorObject::Other | VectorObject::Monochrome { .. } => {}
  }
}

fn insert_wmf_object<T>(objects: &mut Vec<Option<T>>, object: T) {
  if let Some(slot) = objects.iter_mut().find(|slot| slot.is_none()) {
    *slot = Some(object);
  } else {
    objects.push(Some(object));
  }
}

fn split_emf_polygons_l(counts: &[u32], points: &[PointL]) -> Vec<Vec<EmfPoint>> {
  split_polygons(counts.iter().map(|count| *count as usize), points, point_l)
}

fn split_emf_polygons_s(counts: &[u32], points: &[PointS]) -> Vec<Vec<EmfPoint>> {
  split_polygons(counts.iter().map(|count| *count as usize), points, point_s)
}

fn split_wmf_polygons(counts: &[u16], points: &[PointS]) -> Vec<Vec<EmfPoint>> {
  split_polygons(counts.iter().map(|count| *count as usize), points, point_s)
}

fn split_polygons<T: Copy>(
  counts: impl IntoIterator<Item = usize>,
  points: &[T],
  convert: fn(T) -> EmfPoint,
) -> Vec<Vec<EmfPoint>> {
  let mut cursor = 0usize;
  let mut polygons = Vec::new();
  for count in counts {
    let end = cursor.saturating_add(count).min(points.len());
    polygons.push(points[cursor..end].iter().copied().map(convert).collect());
    cursor = end;
  }
  polygons
}

fn color(color: ColorRef) -> [u8; 3] {
  [color.red, color.green, color.blue]
}

fn emf_fill_rule(rule: Option<EmrPolygonFillMode>) -> Option<MetafileVectorFillRule> {
  match rule {
    Some(EmrPolygonFillMode::Alternate) => Some(MetafileVectorFillRule::Alternate),
    Some(EmrPolygonFillMode::Winding) => Some(MetafileVectorFillRule::Winding),
    None => None,
  }
}

fn wmf_fill_rule(rule: Option<WmfPolyFillMode>) -> Option<MetafileVectorFillRule> {
  match rule {
    Some(WmfPolyFillMode::Alternate) => Some(MetafileVectorFillRule::Alternate),
    Some(WmfPolyFillMode::Winding) => Some(MetafileVectorFillRule::Winding),
    None => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::render::{LiftedLayers, OfficePlayback, WmfConversionProfile, WmfOptions};
  use crate::wmf::WmfPlaceableHeader;

  #[test]
  fn set_pixel_uses_one_device_cell_and_preserves_the_current_position() {
    let mapping = VectorMapping::emf(crate::render::EmfPlaybackGeometry {
      width: 16,
      height: 32,
      origin_x: 1.,
      origin_y: 2.,
      scale_x: 2.,
      scale_y: 1.,
    });
    let mut interpreter = VectorInterpreter::new(mapping);
    interpreter.drawing = Some(Vec::new());
    interpreter.graphics.pen = VectorPen::Null;
    interpreter.graphics.clip = Some([0., 0., 0.5, 0.5]);
    assert!(interpreter.emit_classic_pixel(EmfPoint { x: 3, y: 5 }, [1, 2, 3]));
    let pos = interpreter.graphics.current_pos;
    assert_eq!((pos.x, pos.y), (0, 0));
    let drawing = interpreter.into_drawing();
    let [
      MetafileVectorDraw::Stroke {
        subpaths,
        color,
        width,
        clip,
        ..
      },
    ] = drawing.operations.as_slice()
    else {
      panic!("expected one pixel stroke");
    };
    assert_eq!(*color, [1, 2, 3]);
    assert_eq!(*width, [2. / 16., 1. / 32.]);
    assert_eq!(*clip, Some([0., 0., 0.5, 0.5]));
    assert_eq!(subpaths[0][0].x, 4. / 16.);
    assert_eq!(subpaths[0][1].x, 6. / 16.);
    assert_eq!(subpaths[0][0].y, 3.5 / 32.);
  }

  #[test]
  fn picture_line_and_set_pixel_use_adjacent_centres_and_square_caps() {
    let mapping = VectorMapping::emf(crate::render::EmfPlaybackGeometry {
      width: 16,
      height: 16,
      origin_x: 0.,
      origin_y: 0.,
      scale_x: 1.,
      scale_y: 1.,
    });
    let mut interpreter = VectorInterpreter::new(mapping);
    interpreter.recording_grid_cap = Some(MetafileVectorLineCap::Square);
    interpreter.drawing = Some(Vec::new());
    let end = EmfPoint { x: 9, y: 3 };
    assert!(interpreter.emit_classic_device_line(EmfPoint { x: 1, y: 3 }, end));
    assert!(interpreter.emit_classic_pixel(end, [0; 3]));
    let drawing = interpreter.into_drawing();
    assert_eq!(drawing.operations.len(), 2);
    for (op, [start, finish]) in drawing.operations.iter().zip([[1.5, 8.5], [9.5, 10.5]]) {
      let MetafileVectorDraw::Stroke {
        subpaths, line_cap, ..
      } = op
      else {
        panic!("expected a stroke")
      };
      assert_eq!(*line_cap, MetafileVectorLineCap::Square);
      assert_eq!(subpaths[0][0].x, start / 16.);
      assert_eq!(subpaths[0][1].x, finish / 16.);
    }
  }

  fn word_vector_options() -> RenderOptions {
    let mut options = RenderOptions::default();
    options.office.word_vector_pens = true;
    options
  }

  fn word_wmf_primitives(pen_style: u16, width: i16) -> crate::wmf::WmfMetafile {
    use crate::wmf::*;
    let bytes = [
      1, 0, 9, 0, 0, 3, 12, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0,
    ];
    let mut source = WmfMetafile::from_bytes(&bytes).unwrap();
    source.header.number_of_objects = 2;
    let points = vec![
      PointS { x: 1, y: 2 },
      PointS { x: 9, y: 2 },
      PointS { x: 5, y: 18 },
    ];
    source.records = vec![
      WmfRecordData::SetWindowExt(WmfPointRecord { x: 10, y: 20 })
        .to_record()
        .unwrap(),
      WmfRecordData::CreatePenIndirect(WmfCreatePenIndirectRecord {
        pen: WmfPenObject {
          pen_style,
          width: PointS { x: width, y: 0 },
          ..Default::default()
        },
        trailing_data: Vec::new(),
      })
      .to_record()
      .unwrap(),
      WmfRecordData::CreateBrushIndirect(WmfLogBrushObject {
        brush_style: WmfBrushStyle::Solid.raw(),
        color_ref: ColorRef {
          red: 255,
          ..Default::default()
        },
        brush_hatch: 0,
      })
      .to_record()
      .unwrap(),
      WmfRecordData::SelectObject(WmfObjectIndexRecord { index: 0 })
        .to_record()
        .unwrap(),
      WmfRecordData::SelectObject(WmfObjectIndexRecord { index: 1 })
        .to_record()
        .unwrap(),
      WmfRecordData::Polygon(WmfPolyPointsRecord {
        points: points.clone(),
      })
      .to_record()
      .unwrap(),
      WmfRecordData::Polyline(WmfPolyPointsRecord { points })
        .to_record()
        .unwrap(),
      WmfRecordData::Eof(WmfEofRecord::default())
        .to_record()
        .unwrap(),
    ];
    source
  }

  fn word_wmf_selected_text() -> crate::wmf::WmfMetafile {
    use crate::wmf::*;
    let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), 1);
    let mut header = WmfPlaceableHeader {
      key: PLACEABLE_KEY,
      handle: 0,
      left: 0,
      top: 0,
      right: 10,
      bottom: 20,
      inch: 1440,
      reserved: 0,
      checksum: 0,
    };
    header.refresh_checksum();
    source.placeable_header = Some(header);
    source.header.number_of_objects = 4;
    source.records.pop();
    let font = |name: &[u8], height, char_set| {
      let mut face_name = [0; 32];
      face_name[..name.len()].copy_from_slice(name);
      WmfRecordData::CreateFontIndirect(WmfFontObject {
        height,
        width: 0,
        escapement: 0,
        orientation: 0,
        weight: 400,
        italic: 0,
        underline: 0,
        strike_out: 0,
        char_set,
        out_precision: 4,
        clip_precision: 0,
        quality: 0,
        pitch_and_family: 0,
        face_name,
        face_name_bytes: 32,
      })
      .to_record()
      .unwrap()
    };
    source.records.extend([
      font(b"Arial", -12, 0),
      WmfRecordData::SelectObject(WmfObjectIndexRecord { index: 2 })
        .to_record()
        .unwrap(),
      WmfRecordData::SetBkMode(WmfU16Record {
        value: 1,
        reserved: Vec::new(),
      })
      .to_record()
      .unwrap(),
      WmfRecordData::SetTextAlign(WmfU16Record {
        value: 24,
        reserved: Vec::new(),
      })
      .to_record()
      .unwrap(),
      WmfRecordData::TextOut(WmfTextOutRecord {
        string: b"A".to_vec(),
        string_padding: vec![0],
        x_start: 2,
        y_start: 7,
      })
      .to_record()
      .unwrap(),
      font(b"Symbol", -8, 2),
      WmfRecordData::SelectObject(WmfObjectIndexRecord { index: 3 })
        .to_record()
        .unwrap(),
      WmfRecordData::ExtTextOut(WmfExtTextOutRecord {
        x: 6,
        y: 9,
        string_length: 2,
        options: WmfExtTextOutOptions::empty(),
        rectangle: None,
        string: b"BB".to_vec(),
        string_padding: Vec::new(),
        dx: vec![1, 2],
        trailing_data: Vec::new(),
      })
      .to_record()
      .unwrap(),
      WmfRecordData::Eof(WmfEofRecord::default())
        .to_record()
        .unwrap(),
    ]);
    source
  }

  #[test]
  fn empty_wmf_text_keeps_run_order_and_rejects_opaque_rectangles() {
    use crate::wmf::*;
    let mut source = word_wmf_selected_text();
    let at = source.records.len() - 2;
    let WmfRecordData::ExtTextOut(mut text) = source.records[at].parse_data().unwrap() else {
      panic!()
    };
    text.string_length = 0;
    text.string.clear();
    text.dx.clear();
    source.records.insert(
      at,
      WmfRecordData::ExtTextOut(text.clone()).to_record().unwrap(),
    );
    let options = RenderOptions::default();
    let bytes = source.to_bytes().unwrap();
    let drawing = extract_powerpoint_text_drawing(&bytes, options).unwrap();
    assert_eq!(drawing.text.len(), 2);
    assert_eq!(
      drawing.text.len(),
      crate::render::extract_wmf_text_runs(&bytes, options).len()
    );
    text.options = WmfExtTextOutOptions::OPAQUE;
    text.rectangle = Some(WmfRectObject {
      left: 1,
      top: 1,
      right: 10,
      bottom: 10,
    });
    source.records[at] = WmfRecordData::ExtTextOut(text).to_record().unwrap();
    assert!(extract_powerpoint_text_drawing(&source.to_bytes().unwrap(), options).is_none());
  }

  #[test]
  fn wmf_pattern_keeps_palette_and_row_order_before_small_outline_text() {
    use crate::render::tests::{bitmap_info, wmf_conversion_test_profile};
    use crate::wmf::*;
    let mut source = word_wmf_selected_text();
    let mut target = bitmap_info(8, 8, 1, 0);
    target.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]);
    for row in 0..8 {
      target.extend_from_slice(&[1 << row, 0, 0, 0]);
    }
    source.records[2] = WmfRecordData::DibCreatePatternBrush(WmfDibCreatePatternBrushRecord {
      style: WmfBrushStyle::DibPattern.raw(),
      color_usage: 0,
      target,
    })
    .to_record()
    .unwrap();
    let picture_bytes = source.to_bytes().unwrap();
    let WmfRecordData::CreateFontIndirect(mut font) = source.records[7].parse_data().unwrap()
    else {
      panic!()
    };
    font.height = -6;
    source.records[7] = WmfRecordData::CreateFontIndirect(font).to_record().unwrap();
    let bytes = source.to_bytes().unwrap();
    let mut options = word_vector_options();
    assert!(extract_word_wmf_text_drawing(&bytes, options).is_none());
    options.wmf.conversion_profile = Some(wmf_conversion_test_profile());
    let ordered = extract_word_wmf_text_drawing(&bytes, options).unwrap();
    let MetafileVectorDraw::Pattern {
      rows,
      background,
      fill,
      ..
    } = &ordered.drawing.operations[0]
    else {
      panic!()
    };
    assert_eq!(*rows, [128, 64, 32, 16, 8, 4, 2, 1]);
    assert_eq!(fill.color, [6, 5, 4]);
    assert_eq!(*background, [3, 2, 1]);
    assert_eq!(ordered.text.len(), 2);

    let profile = wmf_conversion_test_profile();
    let reference = crate::render::WmfImageReference {
      device_pixels: profile.device_pixels,
      device_millimeters: profile.device_millimeters,
      fallback_units_per_inch: profile.display_units_per_inch(),
      alpha_from_scratch_dc: false,
    };
    let picture = extract_powerpoint_text_drawing(
      &picture_bytes,
      RenderOptions {
        wmf: WmfOptions {
          image_reference: Some(reference),
          ..Default::default()
        },
        ..Default::default()
      },
    )
    .unwrap();
    let MetafileVectorDraw::Pattern {
      rows: tile,
      device_pixels,
      ..
    } = &picture.drawing.operations[0]
    else {
      panic!()
    };
    let file = WmfMetafileRef::from_bytes(&picture_bytes).unwrap();
    assert_eq!(
      *device_pixels,
      reference.picture_frame(&file).unwrap().form_size_pixels
    );
    assert_eq!(tile, rows);
    assert_eq!(picture.text.len(), 2);
  }

  #[test]
  fn word_wmf_paths_and_dib_retain_paint_order_before_colored_text() {
    use crate::wmf::*;
    let mut source = word_wmf_selected_text();
    let bitmap = WmfRecordData::StretchDib(WmfStretchDibRecord {
      raster_operation: 0x00cc_0020,
      color_usage: 0,
      src_width: 1,
      src_height: 1,
      x_src: 0,
      y_src: 0,
      dest_width: -4,
      dest_height: 8,
      x_dest: 9,
      y_dest: 2,
      // A BITMAPCOREHEADER and one padded 24-bit BGR scanline.
      dib: vec![12, 0, 0, 0, 1, 0, 1, 0, 1, 0, 24, 0, 23, 19, 7, 0],
    })
    .to_record()
    .unwrap();
    source.records.insert(6, bitmap.clone());
    let color = ColorRef {
      red: 255,
      green: 204,
      blue: 102,
      reserved: 2,
    };
    let set_color = WmfRecordData::SetTextColor(WmfColorRecord { color })
      .to_record()
      .unwrap();
    source
      .records
      .insert(12, WmfRecordData::SaveDc.to_record().unwrap());
    source.records.insert(13, set_color);
    source.records.insert(
      15,
      WmfRecordData::RestoreDc(WmfI16Record { value: -1 })
        .to_record()
        .unwrap(),
    );
    let options = RenderOptions {
      lifted: LiftedLayers {
        text: true,
        ..Default::default()
      },
      office: OfficePlayback {
        word_vector_pens: true,
        ..Default::default()
      },
      ..Default::default()
    };
    let bytes = source.to_bytes().unwrap();
    assert!(word_wmf_text_can_be_lifted(&bytes, options));
    let layers = extract_word_wmf_picture_layers(&bytes, options)
      .unwrap()
      .unwrap();
    let [
      MetafilePictureLayer::Drawing(before),
      MetafilePictureLayer::Bitmap(picture),
      MetafilePictureLayer::Drawing(after),
    ] = layers.as_slice()
    else {
      panic!("unexpected layer order");
    };
    assert_eq!(before.operations.len(), 2);
    assert_eq!(after.operations.len(), 1);
    assert_eq!(picture.source_size, [1, 1]);
    assert!(picture.bitmap.flip_horizontal);
    assert!(!picture.bitmap.flip_vertical);
    assert_eq!(
      image::load_from_memory(&picture.bitmap.data)
        .unwrap()
        .to_rgb8()
        .as_raw(),
      &[7, 19, 23]
    );
    let runs = super::super::extract_metafile_text_runs(&bytes, Some("image/wmf"));
    assert_eq!(
      runs.iter().map(|r| r.color).collect::<Vec<_>>(),
      [[255, 204, 102], [0, 0, 0]]
    );
    assert!(
      extract_word_wmf_picture_layers(
        &bytes,
        RenderOptions {
          lifted: LiftedLayers {
            text: false,
            ..options.lifted
          },
          ..options
        }
      )
      .unwrap()
      .is_none()
    );
    source.records.insert(source.records.len() - 1, bitmap);
    let occluded = source.to_bytes().unwrap();
    assert!(!word_wmf_text_can_be_lifted(&occluded, options));
    let ordered = extract_powerpoint_text_drawing(&occluded, RenderOptions::default()).unwrap();
    assert_eq!(ordered.text.len(), 2);
    assert!(matches!(
      &ordered.drawing.operations[2],
      MetafileVectorDraw::Bitmap { .. }
    ));
    assert!(matches!(
      ordered.drawing.operations.last(),
      Some(MetafileVectorDraw::Bitmap { .. })
    ));
    assert_eq!(
      ordered.text.last().unwrap().preceding_operations,
      ordered.drawing.operations.len() - 1
    );
    assert!(
      extract_word_wmf_picture_layers(&occluded, options)
        .unwrap()
        .is_none()
    );
  }

  #[test]
  fn word_wmf_selected_font_text_preserves_complete_graphics_prefix() {
    let source = word_wmf_selected_text();
    let bytes = source.to_bytes().unwrap();
    let options = RenderOptions {
      lifted: LiftedLayers {
        text: true,
        ..Default::default()
      },
      office: OfficePlayback {
        word_vector_pens: true,
        ..Default::default()
      },
      ..Default::default()
    };
    assert!(super::super::metafile_text_can_be_lifted_with_options(
      &bytes,
      Some("image/wmf"),
      options
    ));
    assert!(!super::super::metafile_text_can_be_lifted(
      &bytes,
      Some("image/wmf")
    ));
    let expected = extract_metafile_vector_drawing_with_options(
      &word_wmf_primitives(WmfPenLineStyle::Solid.raw(), 1)
        .to_bytes()
        .unwrap(),
      Some("image/wmf"),
      options,
    )
    .unwrap()
    .unwrap();
    let drawing = extract_metafile_vector_drawing_with_options(&bytes, Some("image/wmf"), options)
      .unwrap()
      .unwrap();
    assert_eq!(drawing, expected);
    let runs = super::super::extract_metafile_text_runs(&bytes, Some("image/wmf"));
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].font_family.as_deref(), Some("Arial"));
    assert_eq!(runs[1].font_family.as_deref(), Some("Symbol"));
    assert!(runs[0].font_size.unwrap() > runs[1].font_size.unwrap());
    assert_eq!(runs[1].advances.as_ref().unwrap().len(), 2);
  }

  #[test]
  fn word_wmf_selected_text_accepts_the_defined_font_mapper_flags() {
    use crate::wmf::*;
    let options = word_vector_options();
    for (value, admitted) in [(0, true), (1, true), (2, false), (3, false)] {
      let mut source = word_wmf_selected_text();
      source.records.insert(
        0,
        WmfRecordData::SetMapperFlags(WmfU32Record { value })
          .to_record()
          .unwrap(),
      );
      assert_eq!(
        word_wmf_text_can_be_lifted(&source.to_bytes().unwrap(), options),
        admitted
      );
    }
  }

  #[test]
  fn selected_wmf_text_checks_the_code_page_before_lifting() {
    use crate::wmf::*;
    let options = word_vector_options();
    for (charset, name, valid) in [
      (186, "Arial", true),
      (99, "Arial", false),
      (160, "Arial", false),
      (160, "MT Extra", true),
      (160, "Symbol", true),
    ] {
      let mut source = word_wmf_selected_text();
      let WmfRecordData::CreateFontIndirect(mut font) = source.records[7].parse_data().unwrap()
      else {
        panic!("expected a logical font")
      };
      font.char_set = charset;
      font.face_name.fill(0);
      font.face_name[..name.len()].copy_from_slice(name.as_bytes());
      font.face_name_bytes = 32;
      source.records[7] = WmfRecordData::CreateFontIndirect(font).to_record().unwrap();
      assert_eq!(
        word_wmf_text_can_be_lifted(&source.to_bytes().unwrap(), options),
        valid
      );
    }
  }

  #[test]
  fn word_wmf_selected_text_decodes_dbcs_with_natural_advances() {
    use crate::wmf::*;
    let options = word_vector_options();
    let mut source = word_wmf_selected_text();
    let WmfRecordData::CreateFontIndirect(mut font) = source.records[7].parse_data().unwrap()
    else {
      panic!("expected a logical font");
    };
    font.char_set = 134;
    source.records[7] = WmfRecordData::CreateFontIndirect(font).to_record().unwrap();
    let mut text = WmfExtTextOutRecord {
      x: 2,
      y: 7,
      string_length: 2,
      options: WmfExtTextOutOptions::empty(),
      rectangle: None,
      string: vec![0xd6, 0xd0],
      string_padding: Vec::new(),
      dx: Vec::new(),
      trailing_data: Vec::new(),
    };
    source.records[11] = WmfRecordData::ExtTextOut(text.clone()).to_record().unwrap();
    source.records.insert(
      12,
      WmfRecordData::Escape(WmfEscapeRecord {
        escape_function: WmfMetafileEscape::GetTechnology.raw(),
        escape_data: Vec::new(),
        padding: Vec::new(),
      })
      .to_record()
      .unwrap(),
    );
    let bytes = source.to_bytes().unwrap();
    assert!(word_wmf_text_can_be_lifted(&bytes, options));
    let runs = super::super::extract_metafile_text_runs(&bytes, Some("image/wmf"));
    assert_eq!(runs[0].text, "中");
    text.dx = vec![1, 2];
    source.records[11] = WmfRecordData::ExtTextOut(text.clone()).to_record().unwrap();
    assert!(!word_wmf_text_can_be_lifted(
      &source.to_bytes().unwrap(),
      options
    ));
    text.dx.clear();
    text.string = vec![0x81, 0x30];
    source.records[11] = WmfRecordData::ExtTextOut(text).to_record().unwrap();
    assert!(!word_wmf_text_can_be_lifted(
      &source.to_bytes().unwrap(),
      options
    ));
  }

  #[test]
  fn word_wmf_selected_text_keeps_dc_and_reused_font_handle_owners() {
    use crate::wmf::*;
    let mut source = word_wmf_selected_text();
    let reused_font = source.records[7].clone();
    // The second font is already selected, so the first font can be deleted
    // before its slot2 is reused. The saved DC independently owns font3.
    source.records.splice(
      14..14,
      [
        WmfRecordData::DeleteObject(WmfObjectIndexRecord { index: 2 })
          .to_record()
          .unwrap(),
        WmfRecordData::SaveDc.to_record().unwrap(),
        WmfRecordData::SetBkMode(WmfU16Record {
          value: 2,
          reserved: Vec::new(),
        })
        .to_record()
        .unwrap(),
        WmfRecordData::RestoreDc(WmfI16Record { value: -1 })
          .to_record()
          .unwrap(),
        reused_font,
        WmfRecordData::SelectObject(WmfObjectIndexRecord { index: 2 })
          .to_record()
          .unwrap(),
      ],
    );
    assert!(word_wmf_text_can_be_lifted(
      &source.to_bytes().unwrap(),
      word_vector_options()
    ));
  }

  #[test]
  fn word_wmf_explicit_width_requires_converted_natural_advances() {
    use crate::wmf::WmfRecordData;
    let options = word_vector_options();
    let converted = RenderOptions {
      wmf: WmfOptions {
        conversion_profile: Some(OFFICE_WMF_DEVICE),
        ..options.wmf
      },
      ..options
    };
    // The first font draws TextOut. The second has an ExtTextOut Dx array.
    for index in [7, 12] {
      let mut source = word_wmf_selected_text();
      let WmfRecordData::CreateFontIndirect(mut font) = source.records[index].parse_data().unwrap()
      else {
        panic!("expected a selected font")
      };
      font.width = 4;
      source.records[index] = WmfRecordData::CreateFontIndirect(font).to_record().unwrap();
      let data = source.to_bytes().unwrap();
      assert!(extract_word_wmf_text_drawing(&data, options).is_none());
      assert_eq!(
        extract_word_wmf_text_drawing(&data, converted).is_some(),
        index == 7
      );
      assert!(extract_powerpoint_text_drawing(&data, converted).is_some());
    }
  }

  #[test]
  fn word_picture_relative_text_needs_a_known_graphics_position() {
    use crate::wmf::*;
    let options = RenderOptions {
      wmf: WmfOptions {
        conversion_profile: Some(OFFICE_WMF_DEVICE),
        ..powerpoint_wmf_options().wmf
      },
      office: OfficePlayback {
        word_vector_pens: true,
        ..powerpoint_wmf_options().office
      },
      ..powerpoint_wmf_options()
    };
    let mut source = word_wmf_selected_text();
    source.records[10] = WmfRecordData::SetTextAlign(WmfU16Record {
      value: 25,
      reserved: Vec::new(),
    })
    .to_record()
    .unwrap();
    let move_to = WmfRecordData::MoveTo(WmfPointRecord { x: 3, y: 7 })
      .to_record()
      .unwrap();
    let line_to = WmfRecordData::LineTo(WmfPointRecord { x: 8, y: 8 })
      .to_record()
      .unwrap();
    let drawing =
      |source: &WmfMetafile| extract_word_wmf_text_drawing(&source.to_bytes().unwrap(), options);
    // Both records depend on the current point. The second would pick up
    // the first advance in GDI, whereas the path player has skipped it.
    source.records.insert(11, move_to.clone());
    assert!(drawing(&source).is_none());
    source.records.insert(15, move_to);
    assert_eq!(drawing(&source).unwrap().text.len(), 2);
    source.records.insert(13, line_to);
    assert!(drawing(&source).is_none());
  }

  #[test]
  fn word_wmf_text_drawing_places_a_clipped_label_before_later_paint() {
    use crate::wmf::*;
    let options = word_vector_options();
    let mut source = word_wmf_selected_text();
    let clip = WmfRectRecord {
      left: 1,
      top: 2,
      right: 8,
      bottom: 12,
    };
    source.records.splice(
      11..11,
      [
        WmfRecordData::SaveDc,
        WmfRecordData::IntersectClipRect(clip),
      ]
      .into_iter()
      .map(|record| record.to_record().unwrap()),
    );
    source.records.splice(
      14..14,
      [
        WmfRecordData::RestoreDc(WmfI16Record { value: -1 }),
        WmfRecordData::LineTo(WmfPointRecord { x: 8, y: 16 }),
      ]
      .into_iter()
      .map(|record| record.to_record().unwrap()),
    );
    let layers = extract_word_wmf_text_drawing(&source.to_bytes().unwrap(), options).unwrap();
    assert_eq!(
      layers.text,
      [
        MetafileTextPlacement {
          preceding_operations: 3,
          clip: Some([0.1, 0.1, 0.8, 0.6])
        },
        MetafileTextPlacement {
          preceding_operations: 4,
          clip: None
        },
      ]
    );
    source.records.insert(
      13,
      WmfRecordData::ExcludeClipRect(clip).to_record().unwrap(),
    );
    assert!(extract_word_wmf_text_drawing(&source.to_bytes().unwrap(), options).is_none());
  }

  #[test]
  fn word_wmf_clipped_top_aligned_text_requires_recorded_advances() {
    use crate::wmf::*;
    let options = RenderOptions {
      wmf: WmfOptions {
        conversion_profile: Some(OFFICE_WMF_DEVICE),
        ..powerpoint_wmf_options().wmf
      },
      office: OfficePlayback {
        word_vector_pens: true,
        ..powerpoint_wmf_options().office
      },
      ..powerpoint_wmf_options()
    };
    let mut source = word_wmf_selected_text();
    source.records.truncate(10);
    source.records.push(
      WmfRecordData::MoveTo(WmfPointRecord { x: 2, y: 4 })
        .to_record()
        .unwrap(),
    );
    source.records.push(
      WmfRecordData::SetTextAlign(WmfU16Record {
        value: 1,
        reserved: Vec::new(),
      })
      .to_record()
      .unwrap(),
    );
    let mut text = WmfExtTextOutRecord {
      x: 2,
      y: 4,
      string_length: 2,
      options: WmfExtTextOutOptions::CLIPPED,
      rectangle: Some(WmfRectObject {
        left: 1,
        top: 2,
        right: 8,
        bottom: 12,
      }),
      string: b"AB".to_vec(),
      string_padding: Vec::new(),
      dx: vec![1, 2],
      trailing_data: Vec::new(),
    };
    let draw = |text: &WmfExtTextOutRecord| {
      let mut file = source.clone();
      file
        .records
        .push(WmfRecordData::ExtTextOut(text.clone()).to_record().unwrap());
      file.records.push(
        WmfRecordData::Eof(WmfEofRecord::default())
          .to_record()
          .unwrap(),
      );
      extract_word_wmf_text_drawing(&file.to_bytes().unwrap(), options)
    };
    let drawing = draw(&text).unwrap();
    assert_eq!(drawing.text.len(), 1);
    assert!(drawing.text[0].clip.is_some());
    text.dx.clear();
    assert!(draw(&text).is_none());
  }

  #[test]
  fn word_wmf_selected_text_rejects_occlusion_and_unrepresented_text_modes() {
    use crate::wmf::*;
    let options = RenderOptions {
      lifted: LiftedLayers {
        text: true,
        ..Default::default()
      },
      office: OfficePlayback {
        word_vector_pens: true,
        ..Default::default()
      },
      ..Default::default()
    };
    let check = |source: WmfMetafile| {
      let bytes = source.to_bytes().unwrap();
      assert!(!word_wmf_text_can_be_lifted(&bytes, options));
      assert!(
        extract_metafile_vector_drawing_with_options(&bytes, Some("image/wmf"), options)
          .unwrap()
          .is_none()
      );
    };
    let mut later_paint = word_wmf_selected_text();
    later_paint.records.insert(
      later_paint.records.len() - 1,
      WmfRecordData::LineTo(WmfPointRecord { x: 8, y: 16 })
        .to_record()
        .unwrap(),
    );
    check(later_paint);
    for (index, replacement) in [
      (
        9,
        WmfRecordData::SetBkMode(WmfU16Record {
          value: 2,
          reserved: Vec::new(),
        }),
      ),
      (
        10,
        WmfRecordData::SetTextAlign(WmfU16Record {
          value: 25,
          reserved: Vec::new(),
        }),
      ),
      (
        10,
        WmfRecordData::SetTextColor(WmfColorRecord {
          color: ColorRef {
            red: 255,
            ..Default::default()
          },
        }),
      ),
    ] {
      let mut source = word_wmf_selected_text();
      source.records[index] = replacement.to_record().unwrap();
      check(source);
    }
    for kind in 0..6 {
      let mut source = word_wmf_selected_text();
      let WmfRecordData::CreateFontIndirect(mut font) = source.records[7].parse_data().unwrap()
      else {
        panic!("selected font")
      };
      match kind {
        0 => font.height = 4,
        1 => font.width = 1,
        2 => font.underline = 1,
        3 => font.escapement = 900,
        4 => font.height = -4,
        _ => font.weight = 500,
      }
      source.records[7] = WmfRecordData::CreateFontIndirect(font).to_record().unwrap();
      check(source);
    }
  }

  #[test]
  fn powerpoint_records_placeable_vectors_only_with_a_selected_palette() {
    use crate::wmf::*;
    let mut source = word_wmf_primitives(WmfPenLineStyle::InsideFrame.raw(), 2);
    source.placeable_header = word_wmf_selected_text().placeable_header;
    source.header.number_of_objects = 3;
    let picture = |file: &WmfMetafile| {
      extract_powerpoint_text_drawing(&file.to_bytes().unwrap(), powerpoint_wmf_options())
    };
    source.records.insert(
      5,
      WmfRecordData::CreatePalette(WmfPaletteObject {
        start: 0x0300,
        entries: vec![WmfPaletteEntry {
          red: 255,
          green: 0,
          blue: 0,
          values: 0,
        }],
      })
      .to_record()
      .unwrap(),
    );
    source
      .records
      .insert(6, WmfRecordData::RealizePalette.to_record().unwrap());
    assert!(picture(&source).is_none());
    let select = |index| {
      WmfRecordData::SelectPalette(WmfObjectIndexRecord { index })
        .to_record()
        .unwrap()
    };
    source.records.insert(6, select(1));
    assert!(picture(&source).is_none());
    source.records[6] = select(2);
    let recorded = picture(&source).unwrap();
    assert!(recorded.text.is_empty());
    assert!(recorded.drawing.operations.iter().any(|op| matches!(
      op,
      MetafileVectorDraw::Stroke {
        interior_clip: Some(_),
        ..
      }
    )));
  }

  #[test]
  fn recorded_wmf_rectangle_uses_edges_and_excludes_one_device_pixel() {
    let mut mapping = wmf_mapping([0, 0], [2501, 1779], 300, false);
    mapping.viewport_ext_x = 1167;
    mapping.viewport_ext_y = 830;
    let mut player = VectorInterpreter::new(mapping);
    player.graphics.brush = VectorBrush::Solid([1, 2, 3]);
    player.graphics.pen = VectorPen::Logical {
      color: [0; 3],
      width: 1,
      inside_frame: false,
    };
    player.drawing = Some(Vec::new());
    player.wmf_mode = Some(WmfVectorMode::OrderedText);
    player.wmf_form_pixels = Some([1168., 831.]);
    assert!(player.emit_recorded_wmf_rectangle(RectL {
      left: 504,
      top: 1218,
      right: 660,
      bottom: 1595
    }));
    let ops = player.drawing.unwrap();
    let MetafileVectorDraw::Stroke { subpaths, .. } = &ops[1] else {
      panic!()
    };
    assert_eq!(subpaths[0][0], mapping.map_xy(504., 1218.).unwrap());
    assert_eq!(subpaths[0][2], mapping.map_xy(658., 1593.).unwrap());
  }

  fn powerpoint_wmf_options() -> RenderOptions {
    RenderOptions {
      wmf: WmfOptions {
        image_reference: Some(crate::render::WmfImageReference {
          device_pixels: OFFICE_WMF_DEVICE.device_pixels,
          device_millimeters: OFFICE_WMF_DEVICE.device_millimeters,
          fallback_units_per_inch: OFFICE_WMF_DEVICE.display_units_per_inch(),
          alpha_from_scratch_dc: false,
        }),
        ..Default::default()
      },
      ..Default::default()
    }
  }

  #[test]
  fn powerpoint_ordered_wmf_distinguishes_zero_width_pen_styles() {
    use crate::wmf::WmfPenLineStyle;
    let width = |style: WmfPenLineStyle| {
      let mut source = word_wmf_selected_text();
      source.records[1] = word_wmf_primitives(style.raw(), 0).records.swap_remove(1);
      let bytes = source.to_bytes().unwrap();
      let drawing = extract_powerpoint_text_drawing(&bytes, powerpoint_wmf_options())
        .unwrap()
        .drawing;
      let MetafileVectorDraw::Stroke { width, .. } = &drawing.operations[2] else {
        panic!("expected an open stroke")
      };
      width[0]
    };
    assert!((width(WmfPenLineStyle::Solid) - 0.1).abs() < 1e-6);
    assert!(width(WmfPenLineStyle::InsideFrame) < 0.1);
  }

  #[test]
  fn powerpoint_bottom_up_wmf_records_setpixel_without_changing_the_pen() {
    use crate::wmf::*;
    let mut source = word_wmf_selected_text();
    let header = source.placeable_header.as_mut().unwrap();
    header.inch = 72;
    header.refresh_checksum();
    source.records.splice(
      0..1,
      [
        WmfRecordData::SetWindowExt(WmfPointRecord { x: 10, y: -20 }),
        WmfRecordData::SetWindowOrg(WmfPointRecord { x: 0, y: 20 }),
      ]
      .map(|r| r.to_record().unwrap()),
    );
    source.records.insert(
      6,
      WmfRecordData::SetPixel(WmfSetPixelRecord {
        color: ColorRef {
          blue: 187,
          ..Default::default()
        },
        x: 3,
        y: 5,
      })
      .to_record()
      .unwrap(),
    );
    let source = source.to_bytes().unwrap();
    let picture = extract_powerpoint_text_drawing(&source, powerpoint_wmf_options()).unwrap();
    assert_eq!(picture.text.len(), 2);
    let MetafileVectorDraw::Stroke {
      subpaths,
      color,
      line_cap,
      ..
    } = &picture.drawing.operations[0]
    else {
      panic!("expected a SetPixel mark");
    };
    assert_eq!(*color, [0, 0, 187]);
    assert_eq!(*line_cap, MetafileVectorLineCap::Square);
    let [a, b] = subpaths[0].as_slice() else {
      panic!("expected one segment")
    };
    assert!(a.y > 0.75 && a.y == b.y);
    assert!((b.x - a.x - 0.1).abs() < 1e-6);
    assert!(matches!(
      picture.drawing.operations[2],
      MetafileVectorDraw::Stroke {
        color: [0, 0, 0],
        ..
      }
    ));
  }

  #[test]
  fn powerpoint_eps_preview_keeps_only_the_wmf_paint() {
    use crate::wmf::*;
    let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), 1);
    let extract = |source: &WmfMetafile| {
      extract_powerpoint_wmf_picture_drawing(&source.to_bytes().unwrap(), RenderOptions::default())
        .unwrap()
    };
    let expected = extract(&source).unwrap();
    let operation = |rop: WmfBinaryRasterOperation| {
      WmfRecordData::SetRop2(WmfU16Record {
        value: rop.raw(),
        reserved: Vec::new(),
      })
    };
    let extras = [
      operation(WmfBinaryRasterOperation::Nop),
      WmfRecordData::Rectangle(WmfRectRecord {
        left: 0,
        top: 0,
        right: 10,
        bottom: 20,
      }),
      operation(WmfBinaryRasterOperation::CopyPen),
      WmfRecordData::Escape(WmfEscapeRecord {
        escape_function: WmfMetafileEscape::PostScriptData.raw(),
        escape_data: vec![2, 0, b'%', b'!'],
        padding: Vec::new(),
      }),
    ];
    source
      .records
      .splice(5..5, extras.map(|record| record.to_record().unwrap()));
    source.records.insert(
      8,
      WmfRecord::new(WmfRecordFunction::Escape.raw(), vec![0x26, 0, 2, 0, 1, 0]),
    );
    assert_eq!(extract(&source).unwrap().operations, expected.operations);
    let preview =
      extract_powerpoint_text_drawing(&source.to_bytes().unwrap(), powerpoint_wmf_options())
        .unwrap();
    assert!(preview.text.is_empty());
    assert_eq!(preview.drawing.operations.len(), expected.operations.len());
    source.records.remove(7);
    assert!(extract(&source).is_none());
  }

  #[test]
  fn powerpoint_control_patcopy_uses_the_active_palette_and_the_converted_frame() {
    use crate::wmf::*;
    let options = powerpoint_wmf_options();
    let (far, viewport) = options
      .wmf
      .image_reference
      .unwrap()
      .control_vector_frame([39, 214])
      .unwrap();
    assert_eq!(viewport, [39, 215]);
    assert_eq!(far, [695, 3892]);
    let mut source = word_wmf_primitives(0, 1);
    let mut target = crate::render::tests::bitmap_info(8, 8, 1, 0);
    target.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0]);
    for row in 0..8 {
      target.extend_from_slice(&[1 << row, 0, 0, 0]);
    }
    let paint = WmfRecordData::PatBlt(WmfPatBltRecord {
      raster_operation: WmfTernaryRasterOperationCode::PATCOPY.canonical_raw(),
      height: 20,
      width: 10,
      x_left: 0,
      y_left: 0,
    });
    let mut color = WmfColorRecord::default();
    color.color.red = 192;
    source.records = [
      WmfRecordData::SetWindowExt(WmfPointRecord { x: 39, y: 214 }),
      WmfRecordData::DibCreatePatternBrush(WmfDibCreatePatternBrushRecord {
        style: WmfBrushStyle::Pattern.raw(),
        color_usage: 0,
        target,
      }),
      WmfRecordData::SetTextColor(color),
      WmfRecordData::SelectObject(WmfObjectIndexRecord { index: 0 }),
      WmfRecordData::SetTextColor(WmfColorRecord::default()),
      paint.clone(),
      WmfRecordData::SelectObject(WmfObjectIndexRecord { index: 0 }),
      paint,
    ]
    .into_iter()
    .map(|r| r.to_record().unwrap())
    .chain(source.records.pop())
    .collect();
    let bytes = source.to_bytes().unwrap();
    let drawing = extract_powerpoint_wmf_picture_drawing(&bytes, options)
      .unwrap()
      .unwrap();
    assert_eq!(drawing.operations.len(), 2);
    for op in &drawing.operations {
      let MetafileVectorDraw::Pattern {
        rows,
        device_pixels,
        background,
        fill,
        ..
      } = op
      else {
        panic!()
      };
      assert_eq!(*device_pixels, [39, 214]);
      assert_eq!(*rows, [128, 64, 32, 16, 8, 4, 2, 1]);
      assert_eq!(fill.color, [255; 3]);
      assert_eq!(*background, [192, 0, 0]);
    }
  }

  #[test]
  fn powerpoint_wmf_canvas_uses_the_brush_and_retains_the_zero_width_pen() {
    use crate::wmf::{WmfPatBltRecord, WmfRecordData};
    let mut source = word_wmf_primitives(WmfPenLineStyle::InsideFrame.raw(), 0);
    source.placeable_header = Some(
      WmfPlaceableHeader {
        key: crate::wmf::PLACEABLE_KEY,
        handle: 0,
        left: -4,
        top: -4,
        right: 4819,
        bottom: 2208,
        inch: 1440,
        reserved: 0,
        checksum: 0,
      }
      .with_computed_checksum(),
    );
    let canvas = |raster_operation| {
      WmfRecordData::PatBlt(WmfPatBltRecord {
        raster_operation,
        height: 20,
        width: 10,
        x_left: 0,
        y_left: 0,
      })
      .to_record()
      .unwrap()
    };
    source.records.insert(
      5,
      canvas(WmfTernaryRasterOperationCode::PATCOPY.canonical_raw()),
    );
    let extract = |source: &crate::wmf::WmfMetafile| {
      extract_powerpoint_wmf_picture_drawing(
        &source.to_bytes().unwrap(),
        RenderOptions {
          wmf: WmfOptions {
            conversion_profile: Some(OFFICE_WMF_DEVICE),
            ..Default::default()
          },
          ..Default::default()
        },
      )
      .unwrap()
    };
    let drawing = extract(&source).unwrap();
    assert!(matches!(
      drawing.operations.as_slice(),
      [
        MetafileVectorDraw::Fill { .. },
        MetafileVectorDraw::Fill { .. },
        MetafileVectorDraw::Stroke {
          closed: true,
          interior_clip: None,
          ..
        },
        MetafileVectorDraw::Stroke { closed: false, .. },
      ]
    ));
    let MetafileVectorDraw::Stroke { width, .. } = &drawing.operations[2] else {
      unreachable!()
    };
    assert!((width[0] * 241.04 - 0.14).abs() < 1.0e-6);
    assert!((width[1] * 110.58 - 0.14).abs() < 1.0e-6);
    source.records[5] = canvas(WmfTernaryRasterOperationCode::PATINVERT.canonical_raw());
    assert!(extract(&source).is_none());
  }

  #[test]
  fn word_wmf_rectangle_keeps_the_selected_brush_and_pen_before_polylines() {
    use crate::wmf::{WmfRecordData, WmfRectRecord};
    let options = word_vector_options();
    for (pen, expected) in [
      (WmfPenLineStyle::Solid, Some(3)),
      (WmfPenLineStyle::Null, Some(1)),
      (WmfPenLineStyle::Dash, None),
    ] {
      let mut source = word_wmf_primitives(pen.raw(), 1);
      source.records[5] = WmfRecordData::Rectangle(WmfRectRecord {
        left: 1,
        top: 2,
        right: 9,
        bottom: 18,
      })
      .to_record()
      .unwrap();
      let bytes = source.to_bytes().unwrap();
      let drawing =
        extract_metafile_vector_drawing_with_options(&bytes, Some("image/wmf"), options).unwrap();
      assert_eq!(drawing.as_ref().map(|d| d.operations.len()), expected);
      if let Some(drawing) = drawing {
        assert!(matches!(
          drawing.operations[0],
          MetafileVectorDraw::Fill { .. }
        ));
        if pen == WmfPenLineStyle::Solid {
          assert!(matches!(
            drawing.operations[1],
            MetafileVectorDraw::Stroke { closed: true, .. }
          ));
          assert!(matches!(
            drawing.operations[2],
            MetafileVectorDraw::Stroke { closed: false, .. }
          ));
        }
      }
    }
  }

  #[test]
  fn word_wmf_vector_drawing_keeps_fill_stroke_order_and_logical_pen_axes() {
    for width in [0, 1, 2, -2] {
      let source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), width);
      let bytes = source.to_bytes().unwrap();
      // Standalone playback retains its strict fallback. The observed Word
      // conversion is selected explicitly, independently of raster GDI.
      assert!(
        extract_metafile_vector_drawing_with_options(
          &bytes,
          Some("image/wmf"),
          RenderOptions::default()
        )
        .unwrap()
        .is_none()
      );
      let drawing = extract_metafile_vector_drawing_with_options(
        &bytes,
        Some("image/wmf"),
        word_vector_options(),
      )
      .unwrap()
      .unwrap();
      assert_eq!(drawing.operations.len(), 3);
      let MetafileVectorDraw::Fill { fill, .. } = &drawing.operations[0] else {
        panic!("fill precedes its outline")
      };
      assert_eq!(fill.color, [255, 0, 0]);
      let expected_point = if width.unsigned_abs() <= 1 {
        MetafileVectorPoint {
          x: 1.5 / 9.0,
          y: 2.5 / 19.0,
        }
      } else {
        MetafileVectorPoint { x: 0.1, y: 0.1 }
      };
      assert_eq!(fill.subpaths[0][0], expected_point);
      for (operation, expected_closed) in drawing.operations[1..].iter().zip([true, false]) {
        let MetafileVectorDraw::Stroke {
          width: actual_width,
          line_cap,
          closed,
          subpaths,
          ..
        } = operation
        else {
          panic!("missing outline or polyline")
        };
        assert_eq!(*closed, expected_closed);
        assert_eq!(*line_cap, MetafileVectorLineCap::Flat);
        let nominal = f32::from(width.unsigned_abs().max(1));
        assert_eq!(*actual_width, [nominal / 10.0, nominal / 20.0]);
        assert_eq!(subpaths[0][0], fill.subpaths[0][0]);
      }
    }
  }

  #[test]
  fn wmf_vector_playback_ignores_reserved_relabs_without_changing_raw_roundtrip() {
    let source = word_wmf_primitives(WmfPenLineStyle::Null.raw(), 0);
    let expected =
      extract_metafile_vector_scene(&source.to_bytes().unwrap(), Some("image/wmf")).unwrap();
    for payload in [vec![], vec![1, 0], vec![0xAA, 0xBB, 0xCC, 0xDD]] {
      let mut variant = source.clone();
      variant.records.insert(
        0,
        crate::wmf::WmfRecord::new(crate::wmf::WmfRecordFunction::SetRelabs.raw(), payload),
      );
      let bytes = variant.to_bytes().unwrap();
      assert_eq!(
        crate::wmf::WmfMetafile::from_bytes(&bytes)
          .unwrap()
          .to_bytes()
          .unwrap(),
        bytes
      );
      assert_eq!(
        extract_metafile_vector_scene(&bytes, Some("image/wmf")).unwrap(),
        expected
      );
    }
  }

  #[test]
  fn word_wmf_line_to_keeps_narrow_excluded_endpoint_and_wide_flat_endpoint() {
    use crate::wmf::*;
    for width in [0, 1, 2] {
      let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), width);
      source.records.splice(
        5..7,
        [
          WmfRecordData::MoveTo(WmfPointRecord { x: 1, y: 2 })
            .to_record()
            .unwrap(),
          WmfRecordData::LineTo(WmfPointRecord { x: 9, y: 2 })
            .to_record()
            .unwrap(),
        ],
      );
      let drawing = extract_metafile_vector_drawing_with_options(
        &source.to_bytes().unwrap(),
        Some("image/wmf"),
        word_vector_options(),
      )
      .unwrap()
      .unwrap();
      assert_eq!(drawing.operations.len(), 1);
      let MetafileVectorDraw::Stroke {
        subpaths, line_cap, ..
      } = &drawing.operations[0]
      else {
        panic!("missing line")
      };
      if width <= 1 {
        assert_eq!(*line_cap, MetafileVectorLineCap::Square);
        assert_eq!(
          subpaths[0][1],
          MetafileVectorPoint {
            x: 8.5 / 9.0,
            y: 2.5 / 19.0
          }
        );
      } else {
        assert_eq!(*line_cap, MetafileVectorLineCap::Flat);
        assert_eq!(subpaths[0][1], MetafileVectorPoint { x: 0.9, y: 0.1 });
      }
    }
  }

  #[test]
  fn wmf_pen_ignores_the_unused_width_y_component() {
    let options = word_vector_options();
    let draw = |source: &crate::wmf::WmfMetafile| {
      extract_metafile_vector_drawing_with_options(
        &source.to_bytes().unwrap(),
        Some("image/wmf"),
        options,
      )
      .unwrap()
      .unwrap()
    };
    for width in [0, 2] {
      let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), width);
      let expected = draw(&source);
      let WmfRecordData::CreatePenIndirect(mut pen) = source.records[1].parse_data().unwrap()
      else {
        unreachable!()
      };
      pen.pen.width.y = 2;
      source.records[1] = WmfRecordData::CreatePenIndirect(pen).to_record().unwrap();
      assert_eq!(draw(&source), expected);
    }
  }

  #[test]
  fn word_wmf_vector_drawing_rejects_incomplete_text_pens_and_destination_ops() {
    use crate::wmf::*;
    let options = word_vector_options();
    let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), 0);
    let mut dashed = word_wmf_primitives(WmfPenLineStyle::Dash.raw(), 1);
    assert!(
      extract_metafile_vector_drawing_with_options(
        &dashed.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .is_none()
    );
    dashed.records[1] = WmfRecord::new(
      WmfRecordFunction::CreatePenIndirect.raw(),
      vec![0, 1, 1, 0, 0, 0, 0, 0, 0, 0],
    );
    assert!(
      extract_metafile_vector_drawing_with_options(
        &dashed.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .is_none()
    );
    source.records.insert(
      5,
      WmfRecordData::SetRop2(WmfU16Record {
        value: WmfBinaryRasterOperation::XorPen.raw(),
        reserved: Vec::new(),
      })
      .to_record()
      .unwrap(),
    );
    assert!(
      extract_metafile_vector_drawing_with_options(
        &source.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .is_none()
    );
    source.records.remove(5);
    source.records.insert(
      7,
      WmfRecord::new(
        WmfRecordFunction::TextOut.raw(),
        vec![1, 0, b'X', 0, 2, 0, 1, 0],
      ),
    );
    assert!(
      extract_metafile_vector_drawing_with_options(
        &source.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .is_none()
    );
  }

  #[test]
  fn word_wmf_inside_frame_clips_the_polygon_outline_and_leaves_open_lines_flat() {
    use crate::wmf::*;
    let mut source = word_wmf_primitives(WmfPenLineStyle::InsideFrame.raw(), 1);
    source.records.insert(
      7,
      WmfRecord::new(
        WmfRecordFunction::TextOut.raw(),
        vec![1, 0, b'X', 0, 2, 0, 1, 0],
      ),
    );
    source.records.insert(
      6,
      WmfRecordData::RestoreDc(WmfI16Record { value: -1 })
        .to_record()
        .unwrap(),
    );
    source.records.splice(
      5..5,
      [
        WmfRecordData::SaveDc,
        WmfRecordData::IntersectClipRect(WmfRectRecord {
          left: 0,
          top: 0,
          right: 10,
          bottom: 20,
        }),
        WmfRecordData::ExcludeClipRect(WmfRectRecord {
          left: 4,
          top: 4,
          right: 6,
          bottom: 10,
        }),
      ]
      .into_iter()
      .map(|record| record.to_record().unwrap()),
    );
    let prefix = extract_metafile_vector_prefix_with_options(
      &source.to_bytes().unwrap(),
      Some("image/wmf"),
      word_vector_options(),
    )
    .unwrap()
    .unwrap();
    let [
      MetafileVectorDraw::Fill {
        fill,
        excluded_clip: Some(hole),
        ..
      },
      MetafileVectorDraw::Stroke {
        width: closed_width,
        interior_clip: Some(rule),
        ..
      },
      MetafileVectorDraw::Stroke {
        width: open_width,
        line_cap: MetafileVectorLineCap::Flat,
        interior_clip: None,
        excluded_clip: None,
        ..
      },
    ] = prefix.drawing.operations.as_slice()
    else {
      panic!("expected fill, inset outline and open polyline")
    };
    assert_eq!(*hole, [0.4, 0.2, 0.6, 0.5]);
    assert_eq!(*rule, fill.fill_rule);
    assert_eq!(*open_width, [0.1, 0.05]);
    assert_eq!(*closed_width, [0.2, 0.1]);
  }

  #[test]
  fn word_wmf_vector_prefix_preserves_text_records_fonts_colours_and_current_position() {
    use crate::wmf::*;
    let options = word_vector_options();
    let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), 0);
    let line = WmfRecordData::LineTo(WmfPointRecord { x: 8, y: 16 })
      .to_record()
      .unwrap();
    source.records.insert(7, line);
    let text = WmfRecord::new(
      WmfRecordFunction::TextOut.raw(),
      vec![1, 0, b'X', 0, 2, 0, 1, 0],
    );
    let white = WmfRecordData::SetTextColor(WmfColorRecord {
      color: ColorRef {
        red: 255,
        green: 255,
        blue: 255,
        reserved: 0,
      },
    })
    .to_record()
    .unwrap();
    let update_cp = WmfRecordData::SetTextAlign(WmfU16Record {
      value: 1,
      reserved: Vec::new(),
    })
    .to_record()
    .unwrap();
    let expected_drawing = extract_metafile_vector_drawing_with_options(
      &source.to_bytes().unwrap(),
      Some("image/wmf"),
      options,
    )
    .unwrap()
    .unwrap();
    source
      .records
      .splice(8..8, [white.clone(), update_cp.clone(), text.clone()]);
    let bytes = source.to_bytes().unwrap();
    assert!(
      extract_metafile_vector_drawing_with_options(&bytes, Some("image/wmf"), options)
        .unwrap()
        .is_none()
    );
    let prefix = extract_metafile_vector_prefix_with_options(&bytes, Some("image/wmf"), options)
      .unwrap()
      .unwrap();
    assert_eq!(prefix.drawing, expected_drawing);
    let residual = WmfMetafile::from_bytes(&prefix.residual_metafile).unwrap();
    assert_eq!(
      residual.header.file_size_words,
      residual.computed_file_size_words().unwrap()
    );
    assert_eq!(
      residual.header.max_record_words,
      residual.computed_max_record_words().unwrap()
    );
    assert_eq!(
      &residual.records[residual.records.len() - 4..residual.records.len() - 1],
      &[white, update_cp, text]
    );
    assert!(residual.records.iter().all(|r| !matches!(
      r.normalized_function_kind(),
      Some(
        WmfRecordFunction::Polygon
          | WmfRecordFunction::PolyPolygon
          | WmfRecordFunction::Polyline
          | WmfRecordFunction::LineTo
      )
    )));
    assert!(residual.records.iter().any(|r| matches!(
      r.parse_data(),
      Ok(WmfRecordData::MoveTo(WmfPointRecord { x: 8, y: 16 }))
    )));
    assert_eq!(WmfMetafile::from_bytes(&bytes).unwrap(), source);
  }

  #[test]
  fn word_wmf_vector_prefix_keeps_interleaved_paint_and_rejects_incomplete_graphics() {
    use crate::wmf::*;
    let options = word_vector_options();
    let text = WmfRecord::new(
      WmfRecordFunction::TextOut.raw(),
      vec![1, 0, b'X', 0, 2, 0, 1, 0],
    );
    let source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), 0);
    assert!(
      extract_metafile_vector_prefix_with_options(
        &source.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .is_none()
    );
    let mut interleaved = source.clone();
    interleaved.records.insert(6, text.clone());
    let prefix = extract_metafile_vector_prefix_with_options(
      &interleaved.to_bytes().unwrap(),
      Some("image/wmf"),
      options,
    )
    .unwrap()
    .unwrap();
    let residual = WmfMetafile::from_bytes(&prefix.residual_metafile).unwrap();
    assert!(residual.records.ends_with(&interleaved.records[6..]));
    let mut graphics = source.clone();
    graphics.records.remove(6);
    assert_eq!(
      prefix.drawing,
      extract_metafile_vector_drawing_with_options(
        &graphics.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .unwrap()
    );
    let mut dashed = word_wmf_primitives(WmfPenLineStyle::Dash.raw(), 0);
    dashed.records.insert(7, text.clone());
    assert!(
      extract_metafile_vector_prefix_with_options(
        &dashed.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .is_none()
    );
    let mut destination = source;
    destination.records.insert(7, text);
    destination.records.insert(
      8,
      WmfRecordData::SetRop2(WmfU16Record {
        value: WmfBinaryRasterOperation::XorPen.raw(),
        reserved: Vec::new(),
      })
      .to_record()
      .unwrap(),
    );
    assert!(
      extract_metafile_vector_prefix_with_options(
        &destination.to_bytes().unwrap(),
        Some("image/wmf"),
        options
      )
      .unwrap()
      .is_none()
    );
    assert!(
      extract_metafile_vector_prefix_with_options(
        &destination.to_bytes().unwrap(),
        Some("image/wmf"),
        RenderOptions::default()
      )
      .unwrap()
      .is_none()
    );
  }

  const OFFICE_WMF_DEVICE: WmfConversionProfile = WmfConversionProfile {
    dpi: [140, 140],
    device_pixels: [3840, 2160],
    device_millimeters: [697, 392],
    initial_system_font: None,
  };

  #[test]
  fn placeable_picture_excludes_rectangle_edges_but_keeps_line_endpoints() {
    use crate::wmf::{WmfPointRecord, WmfRecordData, WmfRectRecord};
    let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), 1);
    source.placeable_header = Some(
      WmfPlaceableHeader {
        key: crate::wmf::PLACEABLE_KEY,
        handle: 0,
        left: 0,
        top: 0,
        right: 10,
        bottom: 20,
        inch: 100,
        reserved: 0,
        checksum: 0,
      }
      .with_computed_checksum(),
    );
    source.records.splice(
      5..7,
      [
        WmfRecordData::Rectangle(WmfRectRecord {
          left: 1,
          top: 2,
          right: 9,
          bottom: 18,
        })
        .to_record()
        .unwrap(),
        WmfRecordData::MoveTo(WmfPointRecord { x: 1, y: 2 })
          .to_record()
          .unwrap(),
        WmfRecordData::LineTo(WmfPointRecord { x: 9, y: 2 })
          .to_record()
          .unwrap(),
      ],
    );
    let bytes = source.to_bytes().unwrap();
    let mut options = RenderOptions::default();
    options.office.picture_frame = true;
    options.office.word_vector_pens = true;
    options.wmf.conversion_profile = Some(OFFICE_WMF_DEVICE);
    for drawing in [
      extract_metafile_vector_drawing_with_options(&bytes, Some("image/wmf"), options),
      extract_powerpoint_wmf_picture_drawing(&bytes, options),
    ] {
      let drawing = drawing.unwrap().unwrap();
      let MetafileVectorDraw::Fill { fill, .. } = &drawing.operations[0] else {
        panic!()
      };
      let MetafileVectorDraw::Stroke {
        subpaths, line_cap, ..
      } = drawing.operations.last().unwrap()
      else {
        panic!()
      };
      assert_eq!(*line_cap, MetafileVectorLineCap::Round);
      let rect = &fill.subpaths[0];
      let line = &subpaths[0];
      assert_eq!(line[0], rect[0]);
      assert!((rect[2].x / line[1].x - 8.0 / 9.0).abs() < 1e-5);
      assert!((rect[2].y / line[0].y - 17.0 / 2.0).abs() < 1e-5);
    }
  }

  #[test]
  fn converted_word_wmf_centers_hairlines_without_stretching_their_extent() {
    let path = |width, office_emf_picture_frame| {
      let mut source = word_wmf_primitives(WmfPenLineStyle::Solid.raw(), width);
      source.placeable_header = Some(
        WmfPlaceableHeader {
          key: crate::wmf::PLACEABLE_KEY,
          handle: 0,
          left: 0,
          top: 2,
          right: 1440,
          bottom: 2882,
          inch: 1440,
          reserved: 0,
          checksum: 0,
        }
        .with_computed_checksum(),
      );
      let drawing = extract_metafile_vector_drawing_with_options(
        &source.to_bytes().unwrap(),
        Some("image/wmf"),
        RenderOptions {
          wmf: WmfOptions {
            conversion_profile: Some(OFFICE_WMF_DEVICE),
            ..Default::default()
          },
          office: OfficePlayback {
            picture_frame: office_emf_picture_frame,
            word_vector_pens: true,
            ..Default::default()
          },
          ..Default::default()
        },
      )
      .unwrap()
      .unwrap();
      let MetafileVectorDraw::Fill { fill, .. } = &drawing.operations[0] else {
        panic!("missing polygon")
      };
      fill.subpaths[0].clone()
    };
    let wide = path(2, false);
    assert!(wide[0].y.abs() < 1e-6);
    let picture = path(2, true);
    assert!(picture[0].y < 0.0);
    for width in [0, 1] {
      assert_eq!(path(width, true), picture);
      for (a, b) in path(width, false).iter().zip(&wide) {
        assert!((a.x - b.x - 0.5 / 141.0).abs() < 1e-6);
        assert!((a.y - b.y - 0.5 / 281.0).abs() < 1e-6);
      }
    }
  }

  fn wmf_mapping(origin: [i16; 2], extent: [i16; 2], inch: u16, office: bool) -> VectorMapping {
    // A complete empty WMF; the placeable header is independent of paint.
    let bytes = [
      1, 0, 9, 0, 0, 3, 12, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0,
    ];
    let mut metafile = WmfMetafileRef::from_bytes(&bytes).unwrap();
    metafile.placeable_header = Some(
      WmfPlaceableHeader {
        key: crate::wmf::PLACEABLE_KEY,
        handle: 0,
        left: origin[0],
        top: origin[1],
        right: origin[0] + extent[0],
        bottom: origin[1] + extent[1],
        inch,
        reserved: 0,
        checksum: 0,
      }
      .with_computed_checksum(),
    );
    VectorMapping::wmf(
      &metafile,
      RenderOptions {
        wmf: WmfOptions {
          conversion_profile: office.then_some(OFFICE_WMF_DEVICE),
          ..Default::default()
        },
        ..RenderOptions::default()
      },
    )
    .0
  }

  #[test]
  fn wmf_vector_scene_conversion_preserves_native_frame_phase() {
    // Actual GdipConvertToEmfPlus frame/viewport observations. The final
    // translated case also matches Word Range.EnhMetaFileBits' image object.
    for (origin, extent, inch, frame, viewport, viewport_origin) in [
      ([0, 0], [50, 30], 94, [0, 0, 1333, 792], [74, 45], [0, 0]),
      (
        [17, 34],
        [50, 30],
        94,
        [459, 919, 1792, 1711],
        [74, 45],
        [25, 51],
      ),
      (
        [-17, -34],
        [50, 30],
        94,
        [-459, -919, 874, -126],
        [74, 45],
        [-25, -51],
      ),
      (
        [17, 34],
        [4069, 2441],
        1000,
        [43, 86, 10360, 6268],
        [569, 342],
        [2, 5],
      ),
      (
        [792, 516],
        [4069, 3431],
        1000,
        [2012, 1311, 12329, 10007],
        [569, 480],
        [111, 72],
      ),
    ] {
      let mapping = wmf_mapping(origin, extent, inch, true);
      assert_eq!(
        [mapping.viewport_org_x, mapping.viewport_org_y],
        viewport_origin
      );
      assert_eq!([mapping.viewport_ext_x, mapping.viewport_ext_y], viewport);
      for (axis, start, size) in [
        (0, mapping.playback_origin_x, mapping.surface_width),
        (1, mapping.playback_origin_y, mapping.surface_height),
      ] {
        let mm100_per_pixel = [69700.0 / 3840.0, 39200.0 / 2160.0][axis];
        assert!((f64::from(start) * mm100_per_pixel - f64::from(frame[axis])).abs() < 0.001);
        assert!(
          ((f64::from(start) + f64::from(size) - 1.0) * mm100_per_pixel
            - f64::from(frame[axis + 2]))
          .abs()
            < 0.001
        );
      }
      let logical = wmf_mapping(origin, extent, inch, false);
      assert_eq!(logical.surface_width, f32::from(extent[0]));
      assert_eq!(logical.surface_height, f32::from(extent[1]));
      assert_eq!(logical.playback_origin_x, 0.0);
      assert_eq!(logical.viewport_org_x, 0);
    }
  }

  #[test]
  fn wmf_vector_scene_conversion_small_surface_boundary_is_joint() {
    // Both axes must reach 20 reference pixels before physical scaling is
    // selected. These frame-left values distinguish even unit-scale paths.
    for (extent, inch, frame_left) in [
      ([20, 20], 139, 311),
      ([21, 20], 139, 311),
      ([21, 20], 140, 309),
      ([20, 21], 140, 309),
      ([21, 22], 140, 308),
      ([13, 7], 94, 309),
      ([50, 30], 1000, 309),
    ] {
      let mapping = wmf_mapping([17, 34], extent, inch, true);
      assert!(
        (f64::from(mapping.playback_origin_x) * (69700.0 / 3840.0) - f64::from(frame_left)).abs()
          < 0.001
      );
      assert_eq!([mapping.viewport_org_x, mapping.viewport_org_y], [17, 34]);
      assert_eq!(mapping.viewport_ext_x, i32::from(extent[0]));
      assert_eq!(mapping.viewport_ext_y, i32::from(extent[1]));
    }
  }
}

//! Complete metafile bitmap pictures with their recorded source samples and placement.

use std::collections::HashMap;
use std::io::Cursor;

use crate::emf::{
  EmfMetafileRef, EmfRecordData, EmrAlphaBlend, EmrBitBlt, EmrBlendOperation, EmrComment,
  EmrPublicComment, EmrStretchDiBits,
};
use crate::emfplus::{
  EmfPlusBitmapPayload, EmfPlusDrawImagePointsData, EmfPlusImageData, EmfPlusObjectAssembler,
  EmfPlusObjectData, EmfPlusPixelOffsetMode, EmfPlusPointData, EmfPlusRecordData, EmfPlusUnitType,
};
use crate::types::{PointF, PointL, RectF, XForm};

use super::{MetafileBitmapLayer, RenderOptions, emf_gdiplus_playback_geometry, is_emf};

/// A complete bitmap picture and the sampling state active at its draw record.
#[derive(Clone, Debug, PartialEq)]
pub struct MetafileBitmapPicture {
  pub bitmap: MetafileBitmapLayer,
  pub source_size: [u32; 2],
  pub half_pixel_offset: bool,
}

/// Extract the single full-source SRCCOPY in a classic PowerPoint EMF picture.
/// PowerPoint maps the recording device onto an inclusive, fractional frame
/// before cropping the picture. A public WindowsMetafile comment holds a
/// compatibility copy; the classic EMF bitmap supplies the visible samples.
pub fn extract_powerpoint_emf_bitmap_picture(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileBitmapPicture> {
  if !is_emf(data) {
    return None;
  }
  super::EmfPicture::from_bytes(data)
    .ok()?
    .powerpoint_bitmap(options)
}

impl super::EmfPicture<'_> {
  /// Extract a single SRCCOPY picture, preserving the original source samples.
  pub fn powerpoint_bitmap(self, options: RenderOptions) -> Option<MetafileBitmapPicture> {
    use crate::emf::EmrMapMode;
    use crate::types::PointL;
    if !self.content.has_stretch_dib
      || self.has_emf_plus()
      || options.lifted.bitmaps
      || options.monochrome_dib_palette_override.is_some()
    {
      return None;
    }
    let file = self.file;
    let data = file.record_bytes();
    let mut extents = super::emf_mapping::Extents {
      mode: EmrMapMode::Text,
      window: [1; 2],
      viewport: [1; 2],
    };
    let mut window = PointL::default();
    let mut viewport = PointL::default();
    let mut bitmap = None;
    for record in file.records() {
      match record.parse_data().ok()? {
        EmfRecordData::SetMapMode(_)
        | EmfRecordData::SetWindowExtEx(_)
        | EmfRecordData::SetViewportExtEx(_)
        | EmfRecordData::ScaleWindowExtEx(_)
        | EmfRecordData::ScaleViewportExtEx(_) => {
          extents = extents.record_payload(data, record.record_type, record.data);
        }
        EmfRecordData::SetWindowOrgEx(value) => window = value.origin,
        EmfRecordData::SetViewportOrgEx(value) => viewport = value.origin,
        EmfRecordData::StretchDiBits(value) if bitmap.is_none() => {
          bitmap = Some((value, extents, window, viewport));
        }
        EmfRecordData::Header(_)
        | EmfRecordData::Eof(_)
        | EmfRecordData::SelectObject(_)
        | EmfRecordData::SelectPalette(_)
        | EmfRecordData::SetStretchBltMode(_)
        | EmfRecordData::Comment(EmrComment::Public {
          comment:
            EmrPublicComment::WindowsMetafile(_)
            | EmrPublicComment::BeginGroup(_)
            | EmrPublicComment::EndGroup,
          ..
        }) => {}
        EmfRecordData::ExtSelectClipRgn(region)
          if super::emf_mapping::copied_rectangle(&region) == Some(None) => {}
        _ => return None,
      }
    }
    let (value, extents, window, viewport) = bitmap?;
    let [origin_x, origin_y, frame_w, frame_h] = super::metafile_image_bounds(data)?.source;
    let (sx, sy) = super::emf_window_viewport_scale(
      extents.mode,
      extents.window[0],
      extents.window[1],
      extents.viewport[0],
      extents.viewport[1],
    );
    let dest_width = value.dest_size.cx as f32 * sx;
    let dest_height = value.dest_size.cy as f32 * sy;
    if dest_width <= 0.0 || dest_height <= 0.0 {
      return None;
    }
    let (png, source_size) =
      classic_emf_full_source_bitmap(&value, None, ClassicEmfBitmapSource::Covering)?;
    let mut picture = MetafileBitmapPicture {
      bitmap: MetafileBitmapLayer {
        data: png,
        content_type: "image/png",
        x: (viewport.x as f32 + (value.dest.x as f32 - window.x as f32) * sx - origin_x) / frame_w,
        y: (viewport.y as f32 + (value.dest.y as f32 - window.y as f32) * sy - origin_y) / frame_h,
        width: dest_width / frame_w,
        height: dest_height / frame_h,
        flip_horizontal: false,
        flip_vertical: false,
      },
      source_size,
      half_pixel_offset: false,
    };
    picture.clip_to_dib(&value);
    Some(picture)
  }
}

impl MetafileBitmapPicture {
  /// A source extending past a bottom-up DIB preserves its stretch and
  /// lower-left corner. Project only the available samples onto the page.
  pub(super) fn clip_to_dib(&mut self, record: &EmrStretchDiBits) {
    let bitmap = &mut self.bitmap;
    let width = bitmap.width * (self.source_size[0] as f32 / record.source.width as f32);
    let height = bitmap.height * (self.source_size[1] as f32 / record.source.height as f32);
    if bitmap.flip_horizontal {
      bitmap.x += bitmap.width - width;
    }
    if !bitmap.flip_vertical {
      bitmap.y += bitmap.height - height;
    }
    bitmap.width = width;
    bitmap.height = height;
  }
}

pub(super) enum ClassicEmfBitmapSource {
  Exact,
  Covering,
}

pub(super) fn classic_emf_full_source_bitmap(
  value: &EmrStretchDiBits,
  max_pixels: Option<u32>,
  source: ClassicEmfBitmapSource,
) -> Option<(Vec<u8>, [u32; 2])> {
  use crate::wmf::WmfTernaryRasterOperationCode;

  if value.raster_operation_code() != WmfTernaryRasterOperationCode::SRCCOPY {
    return None;
  }
  let (pixels, size) = classic_emf_full_source_pixels(value, max_pixels, source)?;
  Some((super::rgb_to_png(&pixels.rgb, size[0], size[1]).ok()?, size))
}

fn classic_emf_full_source_pixels(
  value: &EmrStretchDiBits,
  max_pixels: Option<u32>,
  source: ClassicEmfBitmapSource,
) -> Option<(super::RasterPixels, [u32; 2])> {
  use crate::bitmap::DibColorUsage;

  if value.color_usage_kind() != Some(DibColorUsage::RgbColors)
    || value.source.x != 0
    || value.source.y != 0
  {
    return None;
  }
  let dib = value.bitmap.device_independent_bitmap().ok()?;
  let requested_size = [
    u32::try_from(value.source.width).ok()?,
    u32::try_from(value.source.height).ok()?,
  ];
  let dib_height = dib.info.header.height();
  let source_size = [
    dib.info.header.width().unsigned_abs(),
    dib_height.unsigned_abs(),
  ];
  let fits = match source {
    ClassicEmfBitmapSource::Exact => requested_size == source_size,
    ClassicEmfBitmapSource::Covering => {
      requested_size[0] >= source_size[0]
        && (requested_size[1] == source_size[1]
          || (dib_height > 0 && requested_size[1] > source_size[1]))
    }
  };
  if !fits
    || source_size.contains(&0)
    || max_pixels.is_some_and(|limit| source_size[0].saturating_mul(source_size[1]) > limit)
  {
    return None;
  }
  let pixels =
    super::device_independent_bitmap_to_rgb(&dib, DibColorUsage::RgbColors, None).ok()??;
  Some((pixels, source_size))
}

/// Word can wrap each half of a transparent bitmap in its own classic
/// EMF. A full-frame DIB still applies its ROP to the parent surface.
pub(super) fn embedded_emf_raster_op(
  data: &[u8],
) -> Option<(
  super::RasterPixels,
  crate::wmf::WmfTernaryRasterOperationCode,
)> {
  use crate::wmf::WmfTernaryRasterOperationCode as Rop;
  let file = EmfMetafileRef::from_bytes(data).ok()?;
  let mut records = file.records();
  let EmfRecordData::Header(header) = records.next()?.parse_data().ok()? else {
    return None;
  };
  let mut image = None;
  for record in records {
    match record.parse_data().ok()? {
      EmfRecordData::SetBkMode(_)
      | EmfRecordData::SetBkColor(_)
      | EmfRecordData::SetTextColor(_) => {}
      EmfRecordData::StretchDiBits(value) if image.is_none() => {
        let rop = value.raster_operation_code();
        let b = header.bounds;
        if !matches!(rop, Rop::SRCPAINT | Rop::SRCAND | Rop::SRCINVERT)
          || b.left != value.dest.x
          || b.top != value.dest.y
          || b.right.checked_sub(b.left)?.checked_add(1)? != value.dest_size.cx
          || b.bottom.checked_sub(b.top)?.checked_add(1)? != value.dest_size.cy
        {
          return None;
        }
        let (pixels, _) =
          classic_emf_full_source_pixels(&value, None, ClassicEmfBitmapSource::Exact)?;
        image = Some((pixels, rop));
      }
      EmfRecordData::Eof(_) => return image,
      _ => return None,
    }
  }
  None
}

/// Extract the ink of one classic StretchDIBits layer nested in a Word
/// printer EMF+. Fixed output prints SRCPAINT as white coverage and SRCAND
/// as black coverage. A source pixel that leaves the destination unchanged
/// is transparent. The ordinary GDI renderer retains the full bitwise ROP.
///
/// The source is a full EMF in device coordinates, including the origin of
/// its inclusive bounds. A crop, XOR operation or mixed drawing needs replay.
pub fn extract_word_emf_rop_mask(data: &[u8], source: RectF) -> Option<Vec<u8>> {
  use crate::wmf::WmfTernaryRasterOperationCode as Rop;
  let file = EmfMetafileRef::from_bytes(data).ok()?;
  let EmfRecordData::Header(header) = file.records().next()?.parse_data().ok()? else {
    return None;
  };
  let b = header.bounds;
  if source.x.round() != b.left as f32
    || source.y.round() != b.top as f32
    || (source.x + source.width).round() != b.right.checked_add(1)? as f32
    || (source.y + source.height).round() != b.bottom.checked_add(1)? as f32
  {
    return None;
  }
  let (pixels, op) = embedded_emf_raster_op(data)?;
  let (ink, transparent) = match op {
    Rop::SRCPAINT if super::is_binary_monochrome_raster(&pixels) => (255, 0),
    Rop::SRCAND => (0, 255),
    _ => return None,
  };
  let mut rgba = Vec::with_capacity((pixels.rgb.len() / 3).checked_mul(4)?);
  for &rgb in pixels.rgb.as_chunks::<3>().0 {
    let alpha = if rgb == [transparent; 3] { 0 } else { 255 };
    rgba.extend_from_slice(&[ink, ink, ink, alpha]);
  }
  super::rgba_to_png(
    &rgba,
    pixels.width.try_into().ok()?,
    pixels.height.try_into().ok()?,
  )
  .ok()
}

/// A printer GetDC can contain the two halves of one transparent image.
/// (dst | mask) & source preserves dst at black mask pixels only if the
/// corresponding source is white. Keep the mask on the original DIB grid.
pub(super) fn word_masked_stretch_dib(
  mask: &EmrStretchDiBits,
  color: &EmrStretchDiBits,
  max_pixels: Option<u32>,
) -> Option<(Vec<u8>, [u32; 2])> {
  use crate::wmf::WmfTernaryRasterOperationCode as Rop;
  if mask.raster_operation_code() != Rop::SRCPAINT
    || color.raster_operation_code() != Rop::SRCAND
    || mask.dest != color.dest
    || mask.dest_size != color.dest_size
    || mask.source != color.source
    || mask.bitmap.dib_info().ok()?.header.bit_count() != 1
  {
    return None;
  }
  let decode =
    |value| classic_emf_full_source_pixels(value, max_pixels, ClassicEmfBitmapSource::Exact);
  let (mask, size) = decode(mask)?;
  let (source, _) = decode(color)?;
  if !super::is_binary_monochrome_raster(&mask)
    || mask
      .rgb
      .as_chunks::<3>()
      .0
      .iter()
      .zip(source.rgb.as_chunks::<3>().0)
      .any(|(m, &rgb)| m[0] == 0 && rgb != [255; 3])
  {
    return None;
  }
  let pair = super::MaskedBitmapPair {
    source,
    mask,
    alpha_is_mask_value: true,
  };
  Some((pair.to_png()?, size))
}

/// Lift the recorded color and mask of a matching SRCAND/SRCPAINT pair.
pub(super) fn classic_emf_masked_bitmap(
  mask: &EmrBitBlt,
  color: &EmrStretchDiBits,
  background: Option<[u8; 3]>,
  max_pixels: Option<u32>,
) -> Option<(Vec<u8>, [u32; 2])> {
  use crate::bitmap::DibColorUsage;
  use crate::wmf::WmfTernaryRasterOperationCode;

  let identity = XForm {
    m11: 1.0,
    m22: 1.0,
    ..XForm::default()
  };
  if color.raster_operation_code() != WmfTernaryRasterOperationCode::SRCPAINT
    || mask.dest != color.dest
    || mask.dest_size != color.dest_size
    || mask.source != PointL::default()
    || mask.xform_source != identity
    || mask.color_usage_kind() != Some(DibColorUsage::RgbColors)
  {
    return None;
  }
  let mask = mask.bitmap.as_ref()?.device_independent_bitmap().ok()?;
  let header = &mask.info.header;
  if header.bit_count() != 1
    || header.width() != color.source.width
    || header.height().unsigned_abs() != color.source.height as u32
    || color.dest_size.cx != color.source.width
    || color.dest_size.cy != color.source.height
  {
    return None;
  }
  let (color, size) =
    classic_emf_full_source_pixels(color, max_pixels, ClassicEmfBitmapSource::Exact)?;
  let mask =
    super::device_independent_bitmap_to_rgb(&mask, DibColorUsage::RgbColors, None).ok()??;
  let mut rgba = Vec::with_capacity(color.width * color.height * 4);
  for (&rgb, &and_mask) in color
    .rgb
    .as_chunks::<3>()
    .0
    .iter()
    .zip(mask.rgb.as_chunks::<3>().0)
  {
    // A black mask replaces the destination. A white mask and black source
    // preserve it. A colored palette entry also preserves an identical fill.
    let alpha = match and_mask {
      [0, 0, 0] => 255,
      value if rgb == [0; 3] && (value == [255; 3] || Some(value) == background) => 0,
      _ => return None,
    };
    rgba.extend([rgb[0], rgb[1], rgb[2], alpha]);
  }
  let png = super::raster_pixels_to_png(&rgba, size[0], size[1], image::ColorType::Rgba8).ok()?;
  Some((png, size))
}

#[cfg(test)]
#[cfg(test)]
fn test_dib_pair(depth: u16, palette: &[u8], bits: &[u8]) -> crate::emf::EmrBitmapBuffer {
  let mut info = vec![0; 40];
  info[0..4].copy_from_slice(&40u32.to_le_bytes());
  info[4..8].copy_from_slice(&2i32.to_le_bytes());
  info[8..12].copy_from_slice(&1i32.to_le_bytes());
  info[12..14].copy_from_slice(&1u16.to_le_bytes());
  info[14..16].copy_from_slice(&depth.to_le_bytes());
  info.extend_from_slice(palette);
  crate::emf::EmrBitmapBuffer {
    undefined_space_before_bitmap_info: Vec::new(),
    bitmap_info: info,
    undefined_space_before_bitmap_bits: Vec::new(),
    bitmap_bits: bits.to_vec(),
  }
}

#[test]
fn word_stretch_dib_mask_requires_an_unchanged_destination() {
  let mask = EmrStretchDiBits {
    bounds: Default::default(),
    dest: PointL::default(),
    dest_size: crate::types::SizeL { cx: 17, cy: 5 },
    source: crate::emf::BitmapSourceBounds {
      x: 0,
      y: 0,
      width: 2,
      height: 1,
    },
    raster_operation: 0x00ee_0086,
    color_usage: 0,
    bitmap: test_dib_pair(1, &[0, 0, 0, 0, 255, 255, 255, 0], &[0x80, 0, 0, 0]),
    padding: Vec::new(),
  };
  let mut source = EmrStretchDiBits {
    raster_operation: 0x0088_00c6,
    bitmap: test_dib_pair(24, &[], &[3, 2, 1, 255, 255, 255, 0, 0]),
    ..mask.clone()
  };
  let (png, size) = word_masked_stretch_dib(&mask, &source, None).unwrap();
  assert_eq!(size, [2, 1]);
  assert_eq!(
    image::load_from_memory(&png).unwrap().to_rgba8().as_raw(),
    &[1, 2, 3, 255, 255, 255, 255, 0]
  );
  assert!(word_masked_stretch_dib(&mask, &source, Some(1)).is_none());
  source.dest.x = 1;
  assert!(word_masked_stretch_dib(&mask, &source, None).is_none());
  source.dest.x = 0;
  source.bitmap.bitmap_bits[3] = 127;
  assert!(word_masked_stretch_dib(&mask, &source, None).is_none());
}

#[test]
fn classic_emf_masked_bitmap_requires_its_colored_destination() {
  use crate::emf::BitmapSourceBounds;
  use crate::types::{ColorRef, RectL, SizeL};

  let mask = EmrBitBlt {
    bounds: RectL::default(),
    dest: PointL::default(),
    dest_size: SizeL { cx: 2, cy: 1 },
    raster_operation: 0x0088_00c6,
    source: PointL::default(),
    xform_source: XForm {
      m11: 1.0,
      m22: 1.0,
      ..XForm::default()
    },
    background_color_source: ColorRef::default(),
    color_usage: 0,
    bitmap: Some(test_dib_pair(
      1,
      &[0, 0, 0, 0, 200, 220, 240, 0],
      &[0x40, 0, 0, 0],
    )),
    padding: Vec::new(),
  };
  let color = EmrStretchDiBits {
    bounds: mask.bounds,
    dest: mask.dest,
    source: BitmapSourceBounds {
      x: 0,
      y: 0,
      width: 2,
      height: 1,
    },
    color_usage: 0,
    raster_operation: 0x00ee_0086,
    dest_size: mask.dest_size,
    bitmap: test_dib_pair(24, &[], &[3, 2, 1, 0, 0, 0, 0, 0]),
    padding: Vec::new(),
  };
  assert!(classic_emf_masked_bitmap(&mask, &color, None, None).is_none());
  assert!(classic_emf_masked_bitmap(&mask, &color, Some([240, 220, 200]), Some(1)).is_none());
  let (png, size) = classic_emf_masked_bitmap(&mask, &color, Some([240, 220, 200]), None)
    .expect("a matching background permits a binary mask");
  assert_eq!(size, [2, 1]);
  assert_eq!(
    image::load_from_memory(&png).unwrap().to_rgba8().as_raw(),
    &[1, 2, 3, 255, 0, 0, 0, 0]
  );
}

pub(super) fn classic_emf_alpha_bitmap(
  value: &EmrAlphaBlend,
  max_pixels: Option<u32>,
  bottom_up: bool,
) -> Option<(Vec<u8>, [u32; 2])> {
  if value.blend_function.blend_operation_kind() != Some(EmrBlendOperation::SourceOver)
    || value.dest_size.cx <= 0
    || value.dest_size.cy <= 0
    || value.xform_source.m12 != 0.0
    || value.xform_source.m21 != 0.0
  {
    return None;
  }
  let source = super::emf_alpha_blend_raster(value, max_pixels).ok()??;
  let width = u32::try_from(source.pixels.width).ok()?;
  let height = u32::try_from(source.pixels.height).ok()?;
  let constant = u32::from(value.blend_function.source_constant_alpha);
  let mut rgba = Vec::with_capacity(source.pixels.width * source.pixels.height * 4);
  let rgb = source.pixels.rgb.as_chunks::<3>().0;
  for y in 0..source.pixels.height {
    let y = if bottom_up {
      source.pixels.height - 1 - y
    } else {
      y
    };
    let start = y * source.pixels.width;
    for (x, rgb) in rgb[start..start + source.pixels.width].iter().enumerate() {
      // MS-EMF's source-alpha DIB channels are already premultiplied. PNG
      // stores straight RGB. Carry SourceConstantAlpha only in its alpha plane.
      let alpha = source
        .source_alpha
        .as_ref()
        .map_or(255, |plane| plane[start + x]);
      let alpha = u32::from(alpha);
      rgba.extend(rgb.iter().map(|&channel| {
        (u32::from(channel) * 255 + alpha / 2)
          .checked_div(alpha)
          .unwrap_or(0)
          .min(255) as u8
      }));
      rgba.push(((alpha * constant + 127) / 255) as u8);
    }
  }
  let png = super::raster_pixels_to_png(&rgba, width, height, image::ColorType::Rgba8).ok()?;
  Some((png, [width, height]))
}

/// Extract a complete EMF+ picture or one overscanning opaque full-source WMF bitmap.
///
/// A covering WMF SRCCOPY can extend beyond the viewport. Its returned source
/// samples and normalized rectangle stay intact; callers clip to that viewport.
/// Word's paired monochrome mask and color WMF pictures retain both source
/// planes. Opaque exact-viewport WMF sources use the separate full-bitmap route
/// and its established playback-frame placement.
///
/// The returned rectangle is normalized to the GDI+ metafile playback surface.
/// Source pixels remain intact, including their alpha channel. This is not an
/// independent-layer extractor: any other visible paint, clip, effect, source
/// crop or unsupported transform rejects the entire picture. In EMF+ Dual,
/// classic fallback records are ignored only outside `GetDC` intervals.
pub fn extract_metafile_bitmap_picture_with_options(
  data: &[u8],
  options: RenderOptions,
) -> Option<MetafileBitmapPicture> {
  if !is_emf(data) {
    return super::extract_wmf_bitmap_picture_with_options(
      data,
      options,
      super::WmfBitmapViewport::Word,
    );
  }
  if options.lifted.bitmaps || options.monochrome_dib_palette_override.is_some() {
    return None;
  }
  let file = EmfMetafileRef::from_bytes(data).ok()?;
  let surface = emf_gdiplus_playback_geometry(data).ok()?;
  let mut header = false;
  let mut eof = false;
  let mut get_dc = false;
  let mut pixel_units = false;
  let mut half_pixel_offset = false;
  let mut assembler = EmfPlusObjectAssembler::default();
  let mut objects = HashMap::new();
  let mut picture = None;
  for record in file.records() {
    match record.parse_data().ok()? {
      EmfRecordData::Header(_) | EmfRecordData::Eof(_) => {}
      EmfRecordData::Comment(EmrComment::EmfPlus { records, .. }) => {
        for record in records {
          if eof {
            return None;
          }
          get_dc = false;
          match record.as_ref().parse_data_relaxed().ok()? {
            EmfPlusRecordData::Header(_) if !header => header = true,
            _ if !header => return None,
            EmfPlusRecordData::Eof => eof = true,
            EmfPlusRecordData::GetDc => get_dc = true,
            EmfPlusRecordData::Object(fragment) => {
              if let Some((id, object)) = assembler.push_for_playback(fragment).ok()? {
                objects.insert(id, object);
              }
            }
            EmfPlusRecordData::SetPageTransform(value) => {
              pixel_units = record.flags & 0xff == 2 && value.page_scale == 1.0;
            }
            EmfPlusRecordData::SetWorldTransform(value)
              if value
                == (XForm {
                  m11: 1.0,
                  m22: 1.0,
                  ..XForm::default()
                }) => {}
            EmfPlusRecordData::SetPixelOffsetMode(value) => {
              half_pixel_offset = half_pixel_sampling(value.pixel_offset_mode()?);
            }
            EmfPlusRecordData::ResetWorldTransform
            | EmfPlusRecordData::SetAntiAliasMode(_)
            | EmfPlusRecordData::SetInterpolationMode(_)
            | EmfPlusRecordData::SetCompositingQuality(_) => {}
            EmfPlusRecordData::DrawImagePoints(value) if pixel_units => {
              let layer =
                emf_plus_bitmap_picture(&objects, &value, half_pixel_offset, None, |r| {
                  Some(RectF {
                    x: (r.x - surface.origin_x) / surface.width as f32,
                    y: (r.y - surface.origin_y) / surface.height as f32,
                    width: r.width / surface.width as f32,
                    height: r.height / surface.height as f32,
                  })
                })?;
              if picture.replace(layer).is_some() {
                return None;
              }
            }
            _ => return None,
          }
        }
      }
      EmfRecordData::Comment(EmrComment::Public {
        comment: EmrPublicComment::BeginGroup(_) | EmrPublicComment::EndGroup,
        ..
      }) => {}
      // [MS-EMFPLUS] GetDC ends at the next EMF+ record. Do not mistake a
      // Dual stream's redundant classic bitmap for a second visible picture.
      _ if header && !get_dc => {}
      _ => return None,
    }
  }
  assembler.finish().ok()?;
  (header && eof).then_some(picture).flatten()
}

fn image_points(points: &EmfPlusPointData) -> Option<[PointF; 3]> {
  if points.len() != 3 {
    return None;
  }
  let mut result = [PointF { x: 0.0, y: 0.0 }; 3];
  match points {
    EmfPlusPointData::Float(points) => result.copy_from_slice(points),
    EmfPlusPointData::Compressed(points) => {
      for (out, point) in result.iter_mut().zip(points) {
        *out = PointF {
          x: f32::from(point.x),
          y: f32::from(point.y),
        };
      }
    }
    EmfPlusPointData::Relative(_) => return None,
  }
  Some(result)
}

pub(super) fn half_pixel_sampling(mode: EmfPlusPixelOffsetMode) -> bool {
  matches!(
    mode,
    EmfPlusPixelOffsetMode::HighQuality | EmfPlusPixelOffsetMode::Half
  )
}

pub(super) fn emf_plus_bitmap_picture(
  objects: &HashMap<u8, EmfPlusObjectData>,
  value: &EmfPlusDrawImagePointsData,
  half_pixel_offset: bool,
  max_pixels: Option<u32>,
  map: impl Fn(RectF) -> Option<RectF>,
) -> Option<MetafileBitmapPicture> {
  let RectF {
    x,
    y,
    width,
    height,
  } = emf_plus_image_destination(objects, value, map)?;
  let EmfPlusObjectData::Image(image) = objects.get(&value.image_id)? else {
    return None;
  };
  let EmfPlusImageData::Bitmap(bitmap) = image.parse_image_data().ok()? else {
    return None;
  };
  let EmfPlusBitmapPayload::Compressed(bitmap) = bitmap.parse_bitmap_data().ok()? else {
    return None;
  };
  let format = image::guess_format(&bitmap.compressed_image_data).ok()?;
  let content_type = match format {
    image::ImageFormat::Png => "image/png",
    image::ImageFormat::Jpeg => "image/jpeg",
    _ => return None,
  };
  let (source_width, source_height) =
    image::ImageReader::with_format(Cursor::new(&bitmap.compressed_image_data), format)
      .into_dimensions()
      .ok()?;
  // Half pixel sampling shifts the source sample centers by half a pixel.
  // A source window starting at -0.5 already covers the entire shifted plane.
  let centered = half_pixel_offset && value.src_rect.x == -0.5 && value.src_rect.y == -0.5;
  let source_origin = if centered { -0.5 } else { 0.0 };
  if source_width == 0
    || source_height == 0
    || max_pixels.is_some_and(|limit| source_width.saturating_mul(source_height) > limit)
    || value.src_rect
      != (RectF {
        x: source_origin,
        y: source_origin,
        width: source_width as f32,
        height: source_height as f32,
      })
  {
    return None;
  }
  Some(MetafileBitmapPicture {
    source_size: [source_width, source_height],
    half_pixel_offset: half_pixel_offset && !centered,
    bitmap: MetafileBitmapLayer {
      data: bitmap.compressed_image_data,
      content_type,
      x,
      y,
      width,
      height,
      flip_horizontal: false,
      flip_vertical: false,
    },
  })
}

pub(super) fn emf_plus_image_destination(
  objects: &HashMap<u8, EmfPlusObjectData>,
  value: &EmfPlusDrawImagePointsData,
  map: impl Fn(RectF) -> Option<RectF>,
) -> Option<RectF> {
  if value.apply_effect || value.src_unit_kind() != Some(EmfPlusUnitType::Pixel) {
    return None;
  }
  let [origin, right, bottom] = image_points(&value.points)?;
  if origin.y != right.y || origin.x != bottom.x {
    return None;
  }
  let rect = map(RectF {
    x: origin.x,
    y: origin.y,
    width: right.x - origin.x,
    height: bottom.y - origin.y,
  })?;
  let RectF {
    x,
    y,
    width,
    height,
  } = rect;
  if ![x, y, width, height].into_iter().all(f32::is_finite) || width <= 0.0 || height <= 0.0 {
    return None;
  }
  if value.image_attributes_id != u32::MAX {
    let EmfPlusObjectData::ImageAttributes(attributes) =
      objects.get(&u8::try_from(value.image_attributes_id).ok()?)?
    else {
      return None;
    };
    // Full-source pictures need no edge tiling. Keep clamp/color policies
    // outside this path rather than discarding a potentially visible border.
    if attributes.wrap_mode > 3 || attributes.object_clamp != 0 {
      return None;
    }
  }
  Some(rect)
}

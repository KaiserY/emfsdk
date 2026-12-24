//! Classic GDI ClearType hinting for static TrueType glyphs.
//!
//! GDI uses a virtual horizontal grid, selective delta filtering and an optional
//! compatible-width pass. See README.md for native controls and the boundary
//! between the private interpreter and Skrifa.
mod composite;
mod hint;

use super::{TinySkiaGlyphPathCollector, TinySkiaPath, TinySkiaPathBuilder};
use skrifa::raw::tables::glyf::outline::{PathContourStart, outline_to_path};
use skrifa::raw::{
  FontRef, TableProvider,
  tables::glyf::{CompositeGlyphFlags, Glyph, PointFlags},
  types::{F26Dot6, Fixed, Point, Tag},
};
use skrifa::{
  GlyphId, MetadataProvider,
  instance::{LocationRef, Size},
};
use std::{collections::HashMap, sync::Arc};

/// Orientation reported to TrueType bytecode by the Windows font scaler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum FontOrientation {
  #[default]
  Horizontal,
  Vertical,
  Oblique,
}

impl FontOrientation {
  pub(super) fn from_device_rotation(degrees: f32, ppem: f32) -> Self {
    // Native GETINFO readback at 12–67 ppem: a transformed em component
    // smaller than 1/16 device pixel is still treated as axis-aligned.
    let (sin, cos) = f64::from(degrees.rem_euclid(360.0)).to_radians().sin_cos();
    let ppem = f64::from(ppem);
    if sin.abs() * ppem < 1.0 / 16.0 {
      Self::Horizontal
    } else if cos.abs() * ppem < 1.0 / 16.0 {
      Self::Vertical
    } else {
      Self::Oblique
    }
  }
}

#[derive(Clone, Copy, Debug, Default)]
struct Target {
  orientation: FontOrientation,
  cleartype: bool,
  grayscale: bool,
  symmetric: bool,
  compatible_widths: bool,
}
impl Target {
  fn is_rotated(self) -> bool {
    self.orientation == FontOrientation::Oblique
  }
}

struct Outlines<'a> {
  font: FontRef<'a>,
  fpgm: &'a [u8],
  prep: &'a [u8],
  max_function_defs: u16,
  max_instruction_defs: u16,
  max_twilight_points: u16,
  max_stack_elements: u16,
  max_storage: u16,
}
impl<'a> Outlines<'a> {
  fn new(font: &FontRef<'a>) -> Option<Self> {
    // Composite and variation execution stays with the existing scaler until
    // its component/variation contracts have native controls of their own.
    if font.fvar().is_ok() {
      return None;
    }
    font.glyf().ok()?;
    font.loca(None).ok()?;
    let maxp = font.maxp().ok()?;
    Some(Self {
      font: font.clone(),
      fpgm: font
        .table_data(Tag::new(b"fpgm"))
        .map_or(&[], |d| d.as_bytes()),
      prep: font
        .table_data(Tag::new(b"prep"))
        .map_or(&[], |d| d.as_bytes()),
      max_function_defs: maxp.max_function_defs().unwrap_or_default(),
      max_instruction_defs: maxp.max_instruction_defs().unwrap_or_default(),
      max_twilight_points: maxp
        .max_twilight_points()
        .unwrap_or_default()
        .saturating_add(4),
      max_stack_elements: maxp
        .max_stack_elements()
        .unwrap_or_default()
        .saturating_add(32),
      max_storage: maxp.max_storage().unwrap_or_default(),
    })
  }
}

/// Cached horizontal device advances for static TrueType fonts in GDI Natural mode.
///
/// This measures at an integer pixel height with no transform or font simulation.
/// It does not shape text, add character spacing, or apply line justification.
/// Composites can inherit an untransformed component with
/// `USE_MY_METRICS`. Instructed composites with offset-positioned, unit-axis
/// reflected children and their own metrics execute their parent program after
/// their children. Other composites, unsupported fonts and interpreter errors
/// return `None`;
/// callers must keep their existing fallback for those cases.
pub struct GdiNaturalMetrics {
  data: Arc<[u8]>,
  face_index: u32,
  hinting: GdiHinting,
  advances: HashMap<u32, Option<i32>>,
}

impl GdiNaturalMetrics {
  /// Prepares the font's control programs once for the specified pixel height.
  pub fn new(data: Arc<[u8]>, face_index: u32, ppem: u16) -> Option<Self> {
    let font = FontRef::from_index(&data, face_index).ok()?;
    // DirectWrite GDI Natural reports asymmetric smoothing, integer origin
    // positioning, and natural widths. Raster rendering selects its own mode.
    let hinting = GdiHinting::new(
      &font,
      f32::from(ppem),
      false,
      false,
      FontOrientation::Horizontal,
    )?;
    Some(Self {
      data,
      face_index,
      hinting,
      advances: HashMap::new(),
    })
  }

  /// Returns a glyph's hinted whole-pixel advance, including zero-width glyphs.
  pub fn glyph_advance_px(&mut self, glyph_id: u32) -> Option<i32> {
    if let Some(advance) = self.advances.get(&glyph_id) {
      return *advance;
    }
    let font = FontRef::from_index(&self.data, self.face_index).ok()?;
    let advance = self
      .hinting
      .natural_advance(&font, GlyphId::new(glyph_id), 0)
      .map(|advance| advance.round().to_i32());
    self.advances.insert(glyph_id, advance);
    advance
  }
}

/// A TrueType control point after grid fitting and before outline expansion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GdiOutlinePoint {
  /// Horizontal position in 1/64 pixel units, relative to the glyph origin.
  pub x: i32,
  /// Vertical position in 1/64 pixel units, positive above the baseline.
  pub y: i32,
  pub on_curve: bool,
  pub end_of_contour: bool,
}

/// Static TrueType control points on a Windows device grid.
///
/// Unlike a path, the output retains the original control points. This lets
/// a consumer apply synthesized weight before inserting implicit midpoints.
pub struct GdiOutlineScaler {
  data: Arc<dyn AsRef<[u8]> + Send + Sync>,
  face_index: u32,
  hinting: GdiHinting,
}

impl GdiOutlineScaler {
  /// Use the GDI monochrome grid, e.g. before synthesizing bold outlines.
  pub fn monochrome(
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    face_index: u32,
    ppem: u16,
  ) -> Option<Self> {
    Self::new(data, face_index, f32::from(ppem), Target::default())
  }

  /// Use symmetric smoothing with natural widths and fractional horizontal placement.
  pub fn natural_symmetric(
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    face_index: u32,
    ppem: f32,
  ) -> Option<Self> {
    Self::new(
      data,
      face_index,
      ppem,
      Target {
        cleartype: true,
        symmetric: true,
        grayscale: true,
        ..Target::default()
      },
    )
  }

  fn new(
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    face_index: u32,
    ppem: f32,
    target: Target,
  ) -> Option<Self> {
    let font = FontRef::from_index(data.as_ref().as_ref(), face_index).ok()?;
    let hinting = GdiHinting::with_target(&font, ppem, target)?;
    Some(Self {
      data,
      face_index,
      hinting,
    })
  }

  /// Returns no outline for unsupported composites or a failed glyph program.
  pub fn glyph_points(
    &self,
    glyph_id: u32,
  ) -> Option<impl ExactSizeIterator<Item = GdiOutlinePoint> + use<>> {
    let font = FontRef::from_index(self.data.as_ref().as_ref(), self.face_index).ok()?;
    let glyph = self
      .hinting
      .hint_natural_composite(&font, GlyphId::new(glyph_id), 0)?;
    let mut ends = glyph.contours.into_iter().peekable();
    Some(glyph.points.into_iter().zip(glyph.flags).enumerate().map(
      move |(index, (point, flags))| GdiOutlinePoint {
        x: point.x.to_bits().saturating_sub(glyph.shift.to_bits()),
        y: point.y.to_bits(),
        on_curve: flags.is_on_curve(),
        end_of_contour: ends.next_if(|end| usize::from(*end) == index).is_some(),
      },
    ))
  }
}

struct HintedGlyph {
  points: Vec<Point<F26Dot6>>,
  flags: Vec<PointFlags>,
  contours: Vec<u16>,
  shift: F26Dot6,
  advance: F26Dot6,
}

pub(super) struct GdiHinting {
  instance: hint::HintInstance,
  monochrome: Option<hint::HintInstance>,
  ppem: f32,
  scale: Fixed,
  native_point_scaling: bool,
  bold_design_units: i32,
}
// A gasp range can disable grid fitting without changing how the font
// realizes its physical em. Apply head bit 3 before either outline path.
pub(super) fn outline_ppem(flags: skrifa::raw::tables::head::Flags, ppem: f32) -> f32 {
  if flags.contains(skrifa::raw::tables::head::Flags::FORCE_INTEGER_PPEM) {
    F26Dot6::from_f64(f64::from(ppem)).round().to_f32()
  } else {
    ppem
  }
}

fn scale_outline_point(value: i32, scale: Fixed) -> F26Dot6 {
  let product = i64::from(value) * i64::from(scale.to_bits());
  F26Dot6::from_bits(((product + 0x8000) >> 16) as i32)
}

impl GdiHinting {
  pub(super) fn new(
    font: &FontRef<'_>,
    ppem: f32,
    symmetric: bool,
    compatible_widths: bool,
    orientation: FontOrientation,
  ) -> Option<Self> {
    Self::with_target(
      font,
      ppem,
      Target {
        orientation,
        cleartype: true,
        grayscale: false,
        symmetric,
        compatible_widths: compatible_widths && orientation == FontOrientation::Horizontal,
      },
    )
  }

  fn with_target(font: &FontRef<'_>, ppem: f32, target: Target) -> Option<Self> {
    if !ppem.is_finite() || ppem <= 0.0 || ppem > u16::MAX as f32 {
      return None;
    }
    let outlines = Outlines::new(font)?;
    let head = font.head().ok()?;
    let upem = head.units_per_em();
    if upem == 0 {
      return None;
    }
    let ppem = outline_ppem(head.flags(), ppem);
    let scale = Fixed::from_bits((ppem * 64.0) as i32) / Fixed::from_bits(i32::from(upem));
    let rounded_ppem = ((scale * Fixed::from_bits(i32::from(upem))).to_bits() + 32) >> 6;
    let configure =
      |target| hint::HintInstance::new(&outlines, scale.to_bits(), rounded_ppem, target);
    let instance = configure(target).ok()?;
    let monochrome = target
      .compatible_widths
      .then(|| configure(Target::default()))
      .transpose()
      .ok()?;
    instance.is_enabled().then_some(Self {
      instance,
      monochrome,
      ppem,
      scale,
      native_point_scaling: !target.cleartype || target.grayscale,
      bold_design_units: i32::from(upem / 50),
    })
  }

  pub(super) fn draw(
    &self,
    font: &FontRef<'_>,
    id: GlyphId,
    synthetic_bold: bool,
  ) -> Option<TinySkiaPath> {
    let glyf = font.glyf().ok()?;
    let loca = font.loca(None).ok()?;
    let Glyph::Simple(glyph) = loca.get_glyf(id, &glyf).ok()?? else {
      return None;
    };
    if glyph.instructions().is_empty() {
      return None;
    }
    let mut hinted = self.hint_simple(font, id, synthetic_bold)?;
    // Apply the phantom shift before computing off-curve midpoints in F26.6.
    for point in &mut hinted.points {
      point.x -= hinted.shift;
    }
    let mut builder = TinySkiaPathBuilder::new();
    if !outline_to_path(
      &hinted.points,
      &hinted.flags,
      &hinted.contours,
      PathContourStart::ScanBackward,
      &mut TinySkiaGlyphPathCollector {
        builder: &mut builder,
      },
    ) {
      return None;
    }
    builder.finish()
  }

  fn natural_advance(&self, font: &FontRef<'_>, id: GlyphId, depth: usize) -> Option<F26Dot6> {
    // Bound malformed/cyclic component graphs just as the outline scaler does.
    if depth > 32 {
      return None;
    }
    let glyf = font.glyf().ok()?;
    let loca = font.loca(None).ok()?;
    if let Some(Glyph::Composite(glyph)) = loca.get_glyf(id, &glyf).ok()? {
      let mut metrics_component = None;
      for component in glyph.components() {
        if component
          .flags
          .contains(CompositeGlyphFlags::USE_MY_METRICS)
        {
          if metrics_component.is_some() || component.transform != Default::default() {
            return None;
          }
          metrics_component = Some(component.glyph);
        }
      }
      // DirectWrite keeps the selected child's hinted advance even when
      // the parent program moves its own phantom points. Placement affects
      // the outline only, so a width query can skip the parent entirely.
      if let Some(component) = metrics_component {
        return self.natural_advance(font, component, depth + 1);
      }
      return self
        .hint_natural_composite(font, id, depth)
        .map(|glyph| glyph.advance);
    }
    self.hint_simple(font, id, false).map(|glyph| glyph.advance)
  }

  fn hint_simple(
    &self,
    font: &FontRef<'_>,
    id: GlyphId,
    synthetic_bold: bool,
  ) -> Option<HintedGlyph> {
    let glyf = font.glyf().ok()?;
    let loca = font.loca(None).ok()?;
    let glyph = loca.get_glyf(id, &glyf).ok()?;
    let instructions = match &glyph {
      Some(Glyph::Simple(glyph)) => glyph.instructions(),
      None => &[], // Empty glyphs still have horizontal metric phantom points.
      Some(Glyph::Composite(_)) => return None,
    };
    let outlines = Outlines::new(font)?;
    let glyphs = font.outline_glyphs();
    let outline = glyphs.get(id)?;
    let unscaled = outline
      .with_scaled_glyf_outline(Size::unscaled(), LocationRef::default(), None, |o| {
        // The public scaler has already applied the left phantom shift. The VM
        // consumes coordinates before that shift; apply it once after hinting.
        let shift = o.phantom_points[0].x;
        let mut points: Vec<_> = o
          .points
          .iter()
          .map(|p| Point::new((p.x + shift).to_i32(), p.y.to_i32()))
          .collect();
        points.extend(o.phantom_points.iter().map(|p| p.map(F26Dot6::to_i32)));
        Ok(points)
      })
      .ok()?;
    let (mut scaled, mut flags, contours, phantom) = outline
      .with_scaled_glyf_outline(Size::new(self.ppem), LocationRef::default(), None, |o| {
        let shift = o.phantom_points[0].x;
        let points: Vec<_> = o
          .points
          .iter()
          .map(|p| Point::new(p.x + shift, p.y))
          .collect();
        Ok((
          points,
          o.flags.to_vec(),
          o.contours.to_vec(),
          o.phantom_points,
        ))
      })
      .ok()?;
    if flags.iter().any(|f| f.is_off_curve_cubic()) {
      return None;
    }
    let count = scaled.len();
    scaled.extend_from_slice(&phantom);
    flags.resize(scaled.len(), PointFlags::default());
    if self.native_point_scaling {
      // The Windows outline scaler rounds signed half ties toward +infinity.
      // A one-unit difference at a negative half pixel can move an entire
      // contour after MDAP and IUP (SimSun at 251, Times Bold at 48 ppem).
      for (dst, src) in scaled.iter_mut().zip(&unscaled) {
        *dst = src.map(|v| scale_outline_point(v, self.scale));
      }
    }
    let mut scratch = hint::Scratch::default();
    let mut input = hint::HintOutline {
      glyph_id: id,
      compatible_advance: None,
      unscaled: &unscaled,
      scaled: &mut scaled,
      flags: &mut flags,
      contours: &contours,
      bytecode: instructions,
      is_composite: false,
    };
    if let Some(mono) = &self.monochrome {
      // The monochrome pass contributes only the advance. Natural widths
      // skip this pass and never need a second copy of the points or flags.
      let mut measured = hint::HintOutline {
        scaled: &mut input.scaled.to_vec(),
        flags: &mut input.flags.to_vec(),
        ..input
      };
      mono.hint(&outlines, &mut measured, &mut scratch).ok()?;
      let hinted = measured.scaled[count + 1].x - measured.scaled[count].x;
      input.compatible_advance = Some(if synthetic_bold {
        // GDI adds a pixel after hinting, but adds 1/50 em in whole design
        // units before scaling the linear advance used by IUP[X].
        let design = unscaled[count + 1].x - unscaled[count].x + self.bold_design_units;
        hint::CompatibleAdvance {
          linear: F26Dot6::from_bits((self.scale * Fixed::from_bits(design)).to_bits()),
          hinted: hinted + F26Dot6::ONE,
        }
      } else {
        hint::CompatibleAdvance {
          linear: phantom[1].x - phantom[0].x,
          hinted,
        }
      });
    }
    let shift = self
      .instance
      .hint(&outlines, &mut input, &mut scratch)
      .ok()?;
    let advance = scaled[count + 1].x - scaled[count].x;
    scaled.truncate(count);
    flags.truncate(count);
    Some(HintedGlyph {
      points: scaled,
      flags,
      contours,
      shift,
      advance,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn natural_symmetric_reports_grayscale_and_fractional_origins() {
    let data = Arc::new(include_bytes!("../testdata/cleartype-getinfo.ttf").to_vec());
    let scaler = GdiOutlineScaler::natural_symmetric(data.clone(), 0, 64.).unwrap();
    let font = FontRef::new(data.as_ref()).unwrap();
    // DirectWrite grayscale mode 7, selectors 64 through 4096.
    for (index, enabled) in [true, false, false, false, true, true, true]
      .into_iter()
      .enumerate()
    {
      let id = font
        .charmap()
        .map(char::from(33 + 6 + index as u8))
        .unwrap();
      let points = scaler.glyph_points(id.to_u32()).unwrap();
      let top = points.map(|p| p.y).max().unwrap();
      assert_eq!(
        top,
        if enabled { 7 * 64 } else { 5 * 64 },
        "selector {}",
        64 << index
      );
    }
  }

  #[test]
  fn outline_scaling_keeps_native_negative_half_ties() {
    let scale = Fixed::from_bits(251 * 64) / Fixed::from_bits(256);
    assert_eq!(scale_outline_point(-26, scale).to_bits(), -1631);
    assert_eq!(scale_outline_point(26, scale).to_bits(), 1632);
    let scale = Fixed::from_bits(48 * 64) / Fixed::from_bits(2048);
    assert_eq!(scale_outline_point(-3, scale).to_bits(), -4);
  }

  #[test]
  fn unhinted_symmetric_text_keeps_the_physical_em_policy() {
    use skrifa::raw::tables::head::Flags;
    // Native ExtTextOut on identical outlines at 4px high with gasp 0xA.
    // Only the force-integer font groups the fractional X sizes at 23/24.
    for width in [23.0_f32, 23.125, 23.25, 23.375, 23.5, 23.625, 23.75, 24.0] {
      assert_eq!(outline_ppem(Flags::empty(), width), width);
      assert_eq!(
        outline_ppem(Flags::FORCE_INTEGER_PPEM, width),
        width.round()
      );
    }
  }

  #[test]
  fn gdi_orientation_uses_the_transformed_em_for_near_axis_angles() {
    use FontOrientation::*;
    for (angle, ppem, expected) in [
      (0.1, 33.0, Horizontal),
      (0.1, 39.0, Oblique),
      (0.2, 12.0, Horizontal),
      (0.3, 12.0, Oblique),
      (89.9, 33.0, Vertical),
      (89.9, 39.0, Oblique),
      (-90.0, 39.0, Vertical),
      (180.0, 39.0, Horizontal),
      (225.0, 39.0, Oblique),
    ] {
      assert_eq!(FontOrientation::from_device_rotation(angle, ppem), expected);
    }
  }

  #[test]
  #[ignore]
  fn dump_external_gdi_hint_points() {
    use std::fmt::Write;
    let data = std::fs::read(std::env::var("EMFSDK_HINT_FONT").unwrap()).unwrap();
    let font = FontRef::new(&data).unwrap();
    let ppem: f32 = std::env::var("EMFSDK_HINT_PPEM").unwrap().parse().unwrap();
    let hinting = GdiHinting::new(&font, ppem, false, true, FontOrientation::Horizontal).unwrap();
    let mut output = String::new();
    for glyph in std::env::var("EMFSDK_HINT_GLYPHS").unwrap().split(',') {
      let glyph: u32 = glyph.parse().unwrap();
      let hinted = hinting
        .hint_simple(&font, GlyphId::new(glyph), false)
        .unwrap();
      for (index, point) in hinted.points.iter().enumerate() {
        writeln!(
          output,
          "{glyph},{index},{},{},{}",
          point.x.to_bits(),
          point.y.to_bits(),
          hinted.shift.to_bits()
        )
        .unwrap();
      }
    }
    std::fs::write(std::env::var("EMFSDK_HINT_OUTPUT").unwrap(), output).unwrap();
  }

  #[test]
  fn natural_advances_match_directwrite() {
    let data: Arc<[u8]> = Arc::from(include_bytes!("../testdata/natural-advances.ttf").as_slice());
    let mut instances = HashMap::new();
    for line in include_str!("../testdata/natural-advances.txt")
      .lines()
      .filter(|l| !l.starts_with('#'))
    {
      let values: Vec<u32> = line
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
      let ppem = values[0] as u16;
      let metrics = instances
        .entry(ppem)
        .or_insert_with(|| GdiNaturalMetrics::new(data.clone(), 0, ppem).unwrap());
      assert_eq!(
        metrics.glyph_advance_px(values[1]),
        Some(values[2] as i32),
        "ppem {ppem}, glyph {}",
        values[1]
      );
      assert_eq!(metrics.glyph_advance_px(values[1]), Some(values[2] as i32));
    }
    assert_eq!(instances.len(), 8);
    assert!(
      instances
        .values()
        .all(|instance| instance.advances.len() == 84)
    );
    assert!(GdiNaturalMetrics::new(data, 0, 0).is_none());
  }

  #[test]
  fn natural_composite_advances_inherit_native_component_metrics() {
    let data: Arc<[u8]> =
      Arc::from(include_bytes!("../testdata/natural-composites.ttf").as_slice());
    let mut instances = HashMap::new();
    for line in include_str!("../testdata/natural-composites.txt")
      .lines()
      .filter(|l| !l.starts_with('#'))
    {
      let values: Vec<i32> = line
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
      let ppem = values[0] as u16;
      let metrics = instances
        .entry(ppem)
        .or_insert_with(|| GdiNaturalMetrics::new(data.clone(), 0, ppem).unwrap());
      let expected = (values[2] >= 0).then_some(values[2]);
      assert_eq!(
        metrics.glyph_advance_px(values[1] as u32),
        expected,
        "ppem {ppem}, glyph {}",
        values[1]
      );
    }
  }

  #[test]
  fn natural_composite_programs_match_native_gdi() {
    let data: Arc<[u8]> =
      Arc::from(include_bytes!("../testdata/natural-composite-programs.ttf").as_slice());
    let mut instances = HashMap::new();
    let mut count = 0;
    for line in include_str!("../testdata/natural-composite-programs.txt")
      .lines()
      .filter(|line| !line.starts_with('#'))
    {
      let values: Vec<i32> = line
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
      let metrics = instances
        .entry(values[0] as u16)
        .or_insert_with(|| GdiNaturalMetrics::new(data.clone(), 0, values[0] as u16).unwrap());
      assert_eq!(
        metrics.glyph_advance_px(values[1] as u32),
        Some(values[2]),
        "ppem {}, glyph {}",
        values[0],
        values[1]
      );
      count += 1;
    }
    assert_eq!(count, 384);
  }

  #[test]
  fn natural_composite_phantoms_match_native_readback() {
    let data: Arc<[u8]> =
      Arc::from(include_bytes!("../testdata/natural-composite-phantoms.ttf").as_slice());
    let mut instances = HashMap::new();
    let mut count = 0;
    for line in include_str!("../testdata/natural-composite-phantoms.txt")
      .lines()
      .filter(|line| !line.starts_with('#'))
    {
      let values: Vec<i32> = line
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
      let metrics = instances
        .entry(values[0] as u16)
        .or_insert_with(|| GdiNaturalMetrics::new(data.clone(), 0, values[0] as u16).unwrap());
      assert_eq!(
        metrics.glyph_advance_px(values[1] as u32),
        Some(values[2]),
        "ppem {}, glyph {}",
        values[0],
        values[1]
      );
      count += 1;
    }
    assert_eq!(count, 32);
  }

  #[test]
  fn inline_delta_function_signatures_match_native_gdi() {
    let face = FontRef::new(include_bytes!("../testdata/cleartype-inline-delta.ttf")).unwrap();
    let mut count = 0;
    for line in include_str!("../testdata/cleartype-inline-delta.txt")
      .lines()
      .filter(|line| !line.starts_with('#'))
    {
      let values: Vec<i32> = line
        .split_whitespace()
        .map(|value| value.parse().unwrap())
        .collect();
      let glyph = face
        .charmap()
        .map(char::from_u32(0xe000 + values[0] as u32).unwrap())
        .unwrap();
      let hinting = GdiHinting::new(
        &face,
        64.0,
        false,
        values[1] == 5,
        FontOrientation::Horizontal,
      )
      .unwrap();
      let path = hinting.draw(&face, glyph, false).unwrap();
      // Each owned program encodes its final X coordinate into a one-pixel
      // vertical marker. The expected marker was read from native GDI pixels.
      assert_eq!(
        (path.bounds().bottom() * 64.0) as i32,
        values[2] + 64,
        "glyph {}, quality {}",
        values[0],
        values[1]
      );
      count += 1;
    }
    assert_eq!(count, 160);
  }

  #[test]
  fn compatible_width_points_match_native_gdi() {
    check_native_points(
      include_bytes!("../testdata/cleartype-compatible-widths.ttf"),
      include_str!("../testdata/cleartype-compatible-widths.txt"),
    );
  }

  #[test]
  fn synthetic_bold_compatible_width_matches_gdi_coordinate_readback() {
    let face = FontRef::new(include_bytes!(
      "../testdata/cleartype-compatible-widths.ttf"
    ))
    .unwrap();
    // This glyph links its first point to the right phantom and then runs IUP[X].
    let id = face.charmap().map('\u{e002}').unwrap();
    for (ppem, regular, bold, natural) in [
      (9_u16, 56, 94, 41),
      (14, 52, 91, 65),
      (20, 114, 143, 96),
      (27, 107, 135, 127),
      (28, 108, 136, 134),
      (29, 106, 134, 137),
      (36, 163, 178, 168),
      (42, 226, 229, 200),
      (48, 220, 224, 227),
      (49, 216, 220, 229),
      (50, 219, 222, 237),
    ] {
      for (compatible, simulated, expected) in [
        (true, false, regular),
        (true, true, bold),
        (false, true, natural),
      ] {
        let hinting = GdiHinting::new(
          &face,
          f32::from(ppem),
          true,
          compatible,
          FontOrientation::Horizontal,
        )
        .unwrap();
        let path = hinting.draw(&face, id, simulated).unwrap();
        assert_eq!(
          (path.points()[0].x * 64.0) as i32,
          expected,
          "{ppem} ppem, compatible {compatible}, simulated {simulated}"
        );
      }
    }
  }

  #[test]
  fn compatible_stem_points_match_native_gdi() {
    check_native_points(
      include_bytes!("../testdata/cleartype-compatible-stems.ttf"),
      include_str!("../testdata/cleartype-compatible-stems.txt"),
    );
  }

  #[test]
  fn projection_and_bearing_points_match_native_gdi() {
    check_native_points(
      include_bytes!("../testdata/cleartype-projection.ttf"),
      include_str!("../testdata/cleartype-projection.txt"),
    );
  }

  fn check_native_points(font: &[u8], expectations: &str) {
    let face = FontRef::new(font).unwrap();
    let mut failures = Vec::new();
    for line in expectations.lines().filter(|l| !l.starts_with('#')) {
      let mut fields = line.split_whitespace();
      let index: u32 = fields.next().unwrap().parse().unwrap();
      let quality: u8 = fields.next().unwrap().parse().unwrap();
      let name = fields.next().unwrap();
      let expected: Vec<i32> = fields.map(|v| v.parse().unwrap()).collect();
      let id = face
        .charmap()
        .map(char::from_u32(0xe000 + index).unwrap())
        .unwrap();
      let hinting =
        GdiHinting::new(&face, 64.0, true, quality == 5, FontOrientation::Horizontal).unwrap();
      let path = hinting.draw(&face, id, false).unwrap();
      let actual: Vec<i32> = path.points()[..8]
        .iter()
        .map(|p| (p.x * 64.0) as i32)
        .collect();
      if actual != expected {
        failures.push(format!(
          "{name}, GDI quality {quality}: {actual:?} != {expected:?}"
        ));
      }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
  }
}

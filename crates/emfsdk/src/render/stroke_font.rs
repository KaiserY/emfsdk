//! GDI vector fonts stored as Windows 2.x FONT resources, not OpenType outlines.
//! Read only the bounded resource data. Never load the containing module.
use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;

fn word(data: &[u8], offset: usize) -> Option<usize> {
  Some(usize::from(u16::from_le_bytes(
    data.get(offset..)?.first_chunk().copied()?,
  )))
}

fn dword(data: &[u8], offset: usize) -> Option<usize> {
  u32::from_le_bytes(data.get(offset..)?.first_chunk().copied()?)
    .try_into()
    .ok()
}

// The NE resource table groups NAMEINFO records by type. Offsets and
// lengths are in alignment units relative to the start of the .fon file.
fn font_resource(file: &[u8]) -> Option<&[u8]> {
  file.starts_with(b"MZ").then_some(())?;
  let ne = file.get(dword(file, 0x3c)?..)?;
  ne.starts_with(b"NE").then_some(())?;
  let table = ne.get(word(ne, 36)?..word(ne, 38)?)?;
  let shift = word(table, 0)?;
  if shift > 16 {
    return None;
  }
  let mut types = table.get(2..)?;
  loop {
    let kind = word(types, 0)?;
    if kind == 0 {
      return None;
    }
    let count = word(types, 2)?;
    let entries = types.get(8..)?;
    if kind == 0x8008 && count > 0 {
      let offset = word(entries, 0)? << shift;
      let size = word(entries, 2)? << shift;
      return file.get(offset..)?.get(..size);
    }
    types = entries.get(count * 12..)?;
  }
}

pub struct StrokeFont {
  data: Box<[u8]>,
  bits: usize,
  height: u16,
  ascent: u16,
  internal_leading: u16,
}

impl StrokeFont {
  fn parse(font: &[u8]) -> Option<Self> {
    // Version 1, vector outlines, proportional 4-byte character table.
    if word(font, 0)? != 0x100 || word(font, 66)? != 1 || word(font, 86)? != 0 {
      return None;
    }
    let font = font.get(..dword(font, 2)?)?;
    let height = word(font, 88)? as u16;
    let ascent = word(font, 74)? as u16;
    let internal_leading = word(font, 76)? as u16;
    let bits = dword(font, 113)?;
    if height <= internal_leading
      || ascent > height
      || internal_leading > ascent
      || bits < 117
      || bits >= font.len()
      || font[95] > font[96]
    {
      return None;
    }
    Some(Self {
      data: font.into(),
      bits,
      height,
      ascent,
      internal_leading,
    })
  }

  /// Height above the baseline excluding internal leading, in ems.
  pub fn ink_ascent(&self) -> f32 {
    f32::from(self.ascent - self.internal_leading) / self.em()
  }

  fn em(&self) -> f32 {
    f32::from(self.height - self.internal_leading)
  }

  pub(super) fn metrics(&self, height: i32) -> (f32, f32, f32) {
    let em = if height < 0 {
      height.unsigned_abs() as f32
    } else {
      (height as f32 * self.em() / f32::from(self.height))
        .round()
        .max(1.0)
    };
    let scale = em / self.em();
    (
      em,
      (scale * f32::from(self.ascent)).round(),
      (scale * f32::from(self.height - self.ascent)).round(),
    )
  }

  /// Rasterize single-byte GDI cells whose character orientation is 90
  /// degrees inside the device surface. Return the surface turned to the
  /// upward baseline, so the picture player needs no extra transform.
  pub fn upward_glyphs(
    &self,
    text: &str,
    advances: &[f32],
    em_pixels: f32,
    color: [u8; 3],
  ) -> Option<(Vec<u8>, [u32; 2])> {
    if !text.is_ascii()
      || text.is_empty()
      || text.len() != advances.len()
      || !(1.0..=4096.0).contains(&em_pixels)
      || !advances.iter().all(|d| d.is_finite() && *d >= 0.0)
    {
      return None;
    }
    let scale = em_pixels / self.em();
    let descent = f32::from(self.height - self.ascent) * scale;
    // Include half an em for overhanging strokes at the end of the line.
    let length = (advances.iter().sum::<f32>() + em_pixels * 0.5).round() as i32;
    let depth = em_pixels.ceil() as i32;
    if length <= 0 || length.checked_mul(depth)? > 4_194_304 {
      return None;
    }
    let mut rgba = vec![0; (length * depth * 4) as usize];
    let mut cursor = 0.0;
    for (code, advance) in text.bytes().zip(advances) {
      let mut previous = None;
      self.visit_glyph(code, |start, x, y| {
        let u = cursor + (f32::from(self.ascent) + 1.0 + y as f32) * scale;
        let v = descent - x as f32 * scale;
        let pt = (u.round(), v.round());
        if !start && let Some(origin) = previous {
          super::gdi_line::visit_cosmetic_line(origin, pt, (0, 0, length, depth), |u, v| {
            let i = (((length - 1 - u) * depth + v) * 4) as usize;
            rgba[i..i + 3].copy_from_slice(&color);
            rgba[i + 3] = 255;
          });
        }
        previous = Some(pt);
      })?;
      cursor += advance;
    }
    let size = [depth as u32, length as u32];
    Some((super::rgba_to_png(&rgba, size[0], size[1]).ok()?, size))
  }

  /// Walk a single-byte character's pen strokes. The pen-up marker only
  /// starts a new contour, it does not reset the relative coordinates.
  fn visit_glyph(&self, code: u8, mut point: impl FnMut(bool, i32, i32)) -> Option<u16> {
    if code > self.data[96] {
      return None;
    }
    let entry = 117 + 4 * usize::from(code.checked_sub(self.data[95])?);
    let mut bytes = self
      .data
      .get(self.bits..)?
      .get(word(&self.data, entry)?..word(&self.data, entry + 4)?)?
      .iter()
      .copied();
    let (mut x, mut y) = (0, 0);
    while let Some(dx) = bytes.next() {
      let moveto = dx == 0x80;
      let dx = if moveto { bytes.next()? } else { dx };
      x += i32::from(dx as i8);
      y += i32::from(bytes.next()? as i8);
      point(moveto, x, y);
    }
    Some(word(&self.data, entry + 2)? as u16)
  }
}

fn windows_directory() -> Option<PathBuf> {
  if let Some(dir) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
    return Some(PathBuf::from(dir));
  }
  // WSL imports the Windows system directory on PATH.
  std::env::var_os("WSL_DISTRO_NAME")?;
  std::env::split_paths(&std::env::var_os("PATH")?).find_map(|path| {
    let dir = path.parent()?;
    (path.is_absolute()
      && path.file_name()?.eq_ignore_ascii_case("system32")
      && dir.file_name()?.eq_ignore_ascii_case("windows"))
    .then(|| dir.to_owned())
  })
}

/// Look up an installed GDI stroke face. Never use a document-supplied
/// family as a path. Missing faces fall back to normal font substitution.
pub fn system_face(name: &str) -> Option<&'static StrokeFont> {
  static MODERN: OnceLock<Option<StrokeFont>> = OnceLock::new();
  static ROMAN: OnceLock<Option<StrokeFont>> = OnceLock::new();
  static SCRIPT: OnceLock<Option<StrokeFont>> = OnceLock::new();
  let (cache, file) = if name.eq_ignore_ascii_case("Modern") {
    (&MODERN, "modern.fon")
  } else if name.eq_ignore_ascii_case("Roman") {
    (&ROMAN, "roman.fon")
  } else if name.eq_ignore_ascii_case("Script") {
    (&SCRIPT, "script.fon")
  } else {
    return None;
  };
  cache
    .get_or_init(|| {
      let path = windows_directory()?.join("Fonts").join(file);
      let mut buffer = Vec::new();
      std::fs::File::open(path)
        .ok()?
        .take(65536)
        .read_to_end(&mut buffer)
        .ok()?;
      StrokeFont::parse(font_resource(&buffer)?)
    })
    .as_ref()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn font_resource_alignment_and_pen_up_use_relative_offsets() {
    let mut file = [0u8; 400];
    file[..2].copy_from_slice(b"MZ");
    file[60] = 64;
    let ne = &mut file[64..];
    ne[..2].copy_from_slice(b"NE");
    ne[36] = 64;
    ne[38] = 88;
    let table = &mut ne[64..];
    table[0] = 4;
    table[2..4].copy_from_slice(&0x8008u16.to_le_bytes());
    table[4] = 1;
    table[10] = 16;
    table[12] = 9;
    let data = &mut file[256..];
    data[1] = 1;
    data[2] = 144;
    data[66] = 1;
    data[74] = 25;
    data[76] = 4;
    data[88] = 32;
    data[95] = b'A';
    data[96] = b'A';
    data[113] = 128;
    data[119] = 10;
    data[121] = 10;
    data[128..138].copy_from_slice(&[128, 3, 1, 0, 8, 128, 2, 254, 253, 1]);
    assert!(font_resource(&file[..399]).is_none());
    let face = StrokeFont::parse(font_resource(&file).unwrap()).unwrap();
    assert_eq!(face.metrics(-9), (9., 8., 2.));
    assert_eq!(face.metrics(32), (28., 25., 7.));
    let mut points = Vec::new();
    assert_eq!(
      face.visit_glyph(b'A', |m, x, y| points.push((m, x, y))),
      Some(10)
    );
    assert_eq!(
      points,
      [(true, 3, 1), (false, 3, 9), (true, 5, 7), (false, 2, 8)]
    );
    let (png, size) = face
      .upward_glyphs("AA", &[20., 20.], 28., [4, 5, 6])
      .unwrap();
    assert_eq!(size, [28, 54]);
    let rendered = image::load_from_memory(&png).unwrap().to_rgba8();
    assert_eq!(rendered.get_pixel(4, 24).0, [4, 5, 6, 255]);
    assert_eq!(rendered.get_pixel(4, 4).0, [4, 5, 6, 255]);
    assert!(face.upward_glyphs("B", &[10.], 28., [0; 3]).is_none());
    assert!(face.upward_glyphs("A", &[f32::MAX], 28., [0; 3]).is_none());
    assert!(StrokeFont::parse(&file[256..365]).is_none());
  }
}

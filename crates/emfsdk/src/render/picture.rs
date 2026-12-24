//! Immutable source facts shared by extraction and replay. Coordinates, fonts and
//! output decisions depend on the host and are deliberately kept out of this view.

use super::{EMR_COMMENT, EMR_EXT_TEXTOUT_A, EMR_EXT_TEXTOUT_W, EMR_STRETCH_DIBITS};
use crate::types::ColorRef;
use crate::{EmfMetafileRef, EmfRecordRef, EmfRecordType, Result, SdkEnumValue};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EmfContent {
  pub has_plus: bool,
  pub has_text: bool,
  pub has_stretch_dib: bool,
  pub has_palette: bool,
}

impl EmfContent {
  pub fn observe(&mut self, record: EmfRecordRef<'_>) {
    match record.record_type {
      EMR_EXT_TEXTOUT_A | EMR_EXT_TEXTOUT_W => self.has_text = true,
      EMR_STRETCH_DIBITS => self.has_stretch_dib = true,
      EMR_COMMENT => self.has_plus |= record.emf_plus_payload().is_some(),
      t if t == EmfRecordType::CreatePalette.raw() => self.has_palette = true,
      _ => {}
    }
  }

  // Office's fixed-output converter uses the default twenty GDI colors for
  // PALETTEINDEX in a picture containing EMR_CREATEPALETTE. The palette can
  // appear after the brush. Neither its entries nor SelectPalette choose the
  // colors in the exported form. PALETTERGB keeps the recorded RGB channels.
  pub fn resolve(self, color: ColorRef) -> ColorRef {
    const DEFAULT_PALETTE: [[u8; 3]; 20] = [
      [0, 0, 0],
      [128, 0, 0],
      [0, 128, 0],
      [128, 128, 0],
      [0, 0, 128],
      [128, 0, 128],
      [0, 128, 128],
      [192, 192, 192],
      [192, 220, 192],
      [166, 202, 240],
      [255, 251, 240],
      [160, 160, 164],
      [128, 128, 128],
      [255, 0, 0],
      [0, 255, 0],
      [255, 255, 0],
      [0, 0, 255],
      [255, 0, 255],
      [0, 255, 255],
      [255, 255, 255],
    ];
    if self.has_palette
      && color.reserved == 1
      && let Some(&[red, green, blue]) =
        DEFAULT_PALETTE.get(usize::from(u16::from_le_bytes([color.red, color.green])))
    {
      return ColorRef {
        red,
        green,
        blue,
        reserved: 0,
      };
    }
    color
  }
}

/// A validated, borrowed EMF and its recording-wide playback properties.
/// Reuse this view when testing alternative representations of the same picture.
#[derive(Clone, Copy, Debug)]
pub struct EmfPicture<'a> {
  pub(super) file: EmfMetafileRef<'a>,
  pub(super) content: EmfContent,
}

impl<'a> EmfPicture<'a> {
  pub fn from_bytes(data: &'a [u8]) -> Result<Self> {
    let mut content = EmfContent::default();
    let file = EmfMetafileRef::inspect(data, |record| content.observe(record))?;
    Ok(Self { file, content })
  }

  pub fn has_emf_plus(&self) -> bool {
    self.content.has_plus
  }

  pub fn has_classic_text(&self) -> bool {
    self.content.has_text && !self.content.has_plus
  }
}

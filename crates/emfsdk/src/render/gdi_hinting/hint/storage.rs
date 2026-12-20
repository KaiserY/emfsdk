// Adapted from Fontations (Skrifa). See render/gdi_hinting/{LICENSE-MIT,README.md}.
//! Storage area.

use super::HintErrorKind;

use std::borrow::Cow;

/// Font and control programs own the values. Each glyph borrows the
/// prepared table until its first write, which remains local to the glyph.
pub struct Storage<'a>(pub(super) Cow<'a, [i32]>);

impl Storage<'_> {
  pub fn get(&self, index: usize) -> Result<i32, HintErrorKind> {
    self
      .0
      .get(index)
      .copied()
      .ok_or(HintErrorKind::InvalidStorageIndex(index))
  }

  pub fn set(&mut self, index: usize, value: i32) -> Result<(), HintErrorKind> {
    *self
      .0
      .to_mut()
      .get_mut(index)
      .ok_or(HintErrorKind::InvalidStorageIndex(index))? = value;
    Ok(())
  }
}

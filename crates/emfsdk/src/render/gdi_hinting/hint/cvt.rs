// Adapted from Fontations (Skrifa). See render/gdi_hinting/{LICENSE-MIT,README.md}.
//! Control value table.

use super::{F26Dot6, HintErrorKind};

use std::borrow::Cow;

/// Font and control programs own the values. Each glyph borrows the
/// prepared table until its first write, which remains local to the glyph.
pub struct Cvt<'a>(pub(super) Cow<'a, [i32]>);

impl Cvt<'_> {
  pub fn get(&self, index: usize) -> Result<F26Dot6, HintErrorKind> {
    self
      .0
      .get(index)
      .copied()
      .map(F26Dot6::from_bits)
      .ok_or(HintErrorKind::InvalidCvtIndex(index))
  }

  pub fn set(&mut self, index: usize, value: F26Dot6) -> Result<(), HintErrorKind> {
    *self
      .0
      .to_mut()
      .get_mut(index)
      .ok_or(HintErrorKind::InvalidCvtIndex(index))? = value.to_bits();
    Ok(())
  }

  pub fn len(&self) -> usize {
    self.0.len()
  }
}

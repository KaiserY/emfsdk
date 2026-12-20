// Adapted from Fontations (Skrifa). See render/gdi_hinting/{LICENSE-MIT,README.md}.
//! GETINFO for the GDI ClearType and monochrome passes.
//! See <https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions#get-information>

use super::{Engine, OpResult};

impl Engine<'_> {
  pub(super) fn op_getinfo(&mut self) -> OpResult {
    let selector = self.value_stack.pop()?;
    self.value_stack.push(self.graphics.getinfo(selector))
  }
}

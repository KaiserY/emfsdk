//! Windows scaler behavior shared by the TrueType instruction handlers.

use super::{
  F26Dot6,
  graphics::{CoordAxis, GraphicsState},
  program::{Program, ProgramState},
};

// GDI recognizes delta helpers by these two function-entry signatures, not
// by their function number or the presence of SHPIX anywhere in the body.
// Guarded, prefixed and ordinary movement helpers retain their X shifts.
// Native controls cover both signatures, wrappers, no-op prefixes and
// execution before/after IUP in compatible and natural-width modes.
// See https://learn.microsoft.com/en-us/typography/cleartype/truetypecleartype
const RANGE_DELTA_SIGNATURE: &[u8] = &[0x4b, 0x53, 0x23, 0x4b, 0x51, 0x5a, 0x58, 0x38];
const SIZE_DELTA_SIGNATURE: &[u8] = &[0x4b, 0x54, 0x58, 0x38];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ShiftMode {
  Unfiltered,
  Filtered,
  Suppress,
}

impl GraphicsState<'_> {
  pub fn getinfo(&self, selector: i32) -> i32 {
    let target = self.target;
    // Classic GDI and DirectWrite report version 42 on static fonts.
    let mut result = if selector & 1 != 0 { 42 } else { 0 };
    if selector & (1 << 1) != 0 && target.is_rotated() {
      result |= 1 << 8;
    }
    if selector & (1 << 2) != 0 && self.is_stretched {
      result |= 1 << 9;
    }
    if target.cleartype {
      if selector & (1 << 6) != 0 {
        result |= 1 << 13;
      }
      if selector & (1 << 7) != 0 && target.compatible_widths {
        result |= 1 << 14;
      }
      // Natural symmetric grayscale advertises both fractional
      // positioning and grayscale smoothing (DirectWrite mode 7).
      if target.grayscale {
        result |= (selector & ((1 << 10) | (1 << 12))) << 7;
      }
      if selector & (1 << 11) != 0 && target.symmetric {
        result |= 1 << 18;
      }
    }
    result
  }

  pub fn gdi_compatibility(&self) -> bool {
    self.target.cleartype && self.backward_compatibility
  }

  // Unlike the generic compatibility mode, GDI ClearType keeps X moves
  // on the virtual grid. DELTAP and SHPIX apply their own filters.
  pub fn suppress_x_moves(&self) -> bool {
    self.backward_compatibility && !self.target.cleartype
  }

  pub fn shpix_mode(&self, program: &ProgramState<'_>) -> ShiftMode {
    if !self.backward_compatibility {
      return ShiftMode::Unfiltered;
    }
    if !self.target.cleartype || self.freedom_vector.x == 0 {
      return ShiftMode::Filtered;
    }
    let Some(body) = program.call_stack.peek().and_then(|record| {
      let definition = record.definition;
      if definition.program() != Program::Font {
        return None;
      }
      program.bytecode[Program::Font as usize].get(definition.code_range())
    }) else {
      return ShiftMode::Filtered;
    };
    if !body.starts_with(RANGE_DELTA_SIGNATURE) && !body.starts_with(SIZE_DELTA_SIGNATURE) {
      return ShiftMode::Unfiltered;
    }
    // A Y touch can admit an ordinary SHPIX, even after an X touch.
    // Recognized horizontal delta helpers must still be suppressed.
    if self.freedom_axis == CoordAxis::X {
      ShiftMode::Suppress
    } else {
      ShiftMode::Filtered
    }
  }

  fn virtual_x_grid(&self) -> bool {
    // GDI uses the fine grid for every projection with an X component,
    // including diagonal projections and a non-horizontal freedom vector.
    // Only a purely vertical projection retains the physical pixel grid.
    self.target.cleartype && self.glyph_program && self.proj_vector.x != 0
  }

  pub fn gdi_cutin(&self) -> F26Dot6 {
    if self.virtual_x_grid() {
      F26Dot6::from_bits(self.control_value_cutin.to_bits() / 16)
    } else {
      self.control_value_cutin
    }
  }

  pub fn gdi_minimum(&self) -> F26Dot6 {
    if self.virtual_x_grid() {
      F26Dot6::from_bits(self.min_distance.to_bits() / 2)
    } else {
      self.min_distance
    }
  }

  pub fn round(&self, distance: F26Dot6) -> F26Dot6 {
    if self.virtual_x_grid() {
      distance
        .to_bits()
        .checked_mul(16)
        .map(|value| {
          F26Dot6::from_bits(self.round_state.round(F26Dot6::from_bits(value)).to_bits() / 16)
        })
        .unwrap_or(distance)
    } else {
      self.round_state.round(distance)
    }
  }
}

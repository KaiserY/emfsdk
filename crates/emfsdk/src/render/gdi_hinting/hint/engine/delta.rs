// Adapted from Fontations (Skrifa). See render/gdi_hinting/{LICENSE-MIT,README.md}.
//! Managing delta exceptions.
//!
//! Implements 6 instructions.
//!
//! See <https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions#managing-exceptions>

use super::{super::graphics::CoordAxis, Engine, F26Dot6, HintErrorKind, OpResult};
use skrifa::raw::tables::glyf::bytecode::Opcode;

impl Engine<'_> {
  /// Delta exception P1, P2 and P3.
  ///
  /// DELTAP1[] (0x5D)
  /// DELTAP2[] (0x71)
  /// DELTAP3[] (0x72)
  ///
  /// Pops: n: number of pairs of exception specifications and points (uint32)
  ///       p1, arg1, p2, arg2, ..., pnn argn: n pairs of exception specifications
  ///             and points (pairs of uint32s)
  ///
  /// DELTAP moves the specified points at the size and by the
  /// amount specified in the paired argument. An arbitrary number of points
  /// and arguments can be specified.
  ///
  /// The only difference between the instructions is the bias added to the
  /// point adjustment.
  ///
  /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions#delta-exception-p1>
  /// and <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L6509>
  pub(super) fn op_deltap(&mut self, opcode: Opcode) -> OpResult {
    let gs = &mut self.graphics;
    let pairs = self.value_stack.pop_delta_pairs()?;
    let Some(target) = delta_target(opcode, gs.ppem, gs.delta_base) else {
      return Ok(());
    };
    let point_count = gs.zp0().points.len();
    let back_compat = gs.backward_compatibility;
    let did_iup = gs.did_iup_x && gs.did_iup_y;
    for (point_ix, arg) in pairs {
      // Some fonts contain invalid DELTAP references. Ignore just
      // that pair unless the caller requested pedantic hinting.
      if point_ix >= point_count {
        if gs.is_pedantic {
          return Err(HintErrorKind::InvalidPointIndex(point_ix));
        }
        continue;
      }
      if arg & 0xf0 == target {
        let distance = delta_distance(arg, gs.delta_shift);
        if back_compat {
          if !did_iup
            && (!gs.target.cleartype || gs.freedom_vector.x == 0)
            && ((gs.is_composite && gs.freedom_vector.y != 0)
              || gs.zp0().is_touched(point_ix, CoordAxis::Y)?)
          {
            gs.move_point(gs.zp0, point_ix, distance)?;
          }
        } else {
          gs.move_point(gs.zp0, point_ix, distance)?;
        }
      }
    }
    Ok(())
  }

  /// Delta exception C1, C2 and C3.
  ///
  /// DELTAC1[] (0x73)
  /// DELTAC2[] (0x74)
  /// DELTAC3[] (0x75)
  ///
  /// Pops: n: number of pairs of exception specifications and CVT entry numbers (uint32)
  ///       c1, arg1, c2, arg2,..., cn, argn: (pairs of uint32s)
  ///
  /// DELTAC changes the value in each CVT entry specified at the size and
  /// by the amount specified in its paired argument.
  ///
  /// The only difference between the instructions is the bias added to the
  /// adjustment.
  ///
  /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions#delta-exception-c1>
  /// and <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L6604>
  pub(super) fn op_deltac(&mut self, opcode: Opcode) -> OpResult {
    let gs = &mut self.graphics;
    let pairs = self.value_stack.pop_delta_pairs()?;
    let Some(target) = delta_target(opcode, gs.ppem, gs.delta_base) else {
      return Ok(());
    };
    for (cvt_ix, arg) in pairs {
      if cvt_ix >= self.cvt.len() {
        if gs.is_pedantic {
          return Err(HintErrorKind::InvalidCvtIndex(cvt_ix));
        }
        continue;
      }
      if arg & 0xf0 == target {
        let distance = delta_distance(arg, gs.delta_shift);
        self.cvt.set(cvt_ix, self.cvt.get(cvt_ix)? + distance)?;
      }
    }
    Ok(())
  }
}

// FreeType consumes the pairs at every size but checks indices only in
// the opcode's 16-ppem range, before matching each argument's high nibble.
// <https://github.com/freetype/freetype/blob/VER-2-14-3/src/truetype/ttinterp.c#L5931-L6078>
fn delta_target(opcode: Opcode, ppem: i32, base: u16) -> Option<i32> {
  let start = i32::from(base)
    + match opcode {
      Opcode::DELTAP2 | Opcode::DELTAC2 => 16,
      Opcode::DELTAP3 | Opcode::DELTAC3 => 32,
      _ => 0,
    };
  (start..start + 16)
    .contains(&ppem)
    .then(|| (ppem - start) << 4)
}

fn delta_distance(arg: i32, shift: u16) -> F26Dot6 {
  let mut steps = (arg & 0xf) - 8;
  if steps >= 0 {
    steps += 1;
  }
  F26Dot6::from_bits(steps << (6 - shift))
}

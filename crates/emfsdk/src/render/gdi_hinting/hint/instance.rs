// Adapted from Fontations (Skrifa). See render/gdi_hinting/{LICENSE-MIT,README.md}.
//! Instance state for TrueType hinting.

use super::{
  super::Outlines,
  HintError, HintOutline, PointFlags, Target,
  cvt::Cvt,
  definition::{Definition, DefinitionMap, DefinitionState},
  engine::{Engine, EngineInputs},
  graphics::RetainedGraphicsState,
  program::{Program, ProgramState},
  storage::Storage,
  value_stack::ValueStack,
  zone::Zone,
};
use skrifa::raw::{
  TableProvider,
  types::{F26Dot6, Point},
};
use std::borrow::Cow;

pub struct HintInstance {
  functions: Vec<Definition>,
  instructions: Vec<Definition>,
  cvt: Vec<i32>,
  storage: Vec<i32>,
  graphics: RetainedGraphicsState,
  twilight: Twilight,
}

#[derive(Clone, Default)]
struct Twilight {
  original: Vec<Point<F26Dot6>>,
  points: Vec<Point<F26Dot6>>,
  flags: Vec<PointFlags>,
  contours: [u16; 1],
}

impl Twilight {
  fn zone(&mut self) -> Zone<'_> {
    Zone::new(
      &[],
      &mut self.original,
      &mut self.points,
      &mut self.flags,
      &self.contours,
    )
  }
}

/// Reuse the glyph buffers across the two passes for compatible widths.
#[derive(Default)]
pub struct Scratch {
  stack: Vec<i32>,
  original: Vec<Point<F26Dot6>>,
  twilight: Twilight,
}

// Variable fonts go through Skrifa. Convert static CVT entries from font
// units to 26.6, rounding signed half ties toward positive infinity.
fn scaled_cvt(outlines: &Outlines, scale: i32) -> Vec<i32> {
  let scale = i64::from(scale >> 6);
  outlines
    .font
    .cvt()
    .unwrap_or_default()
    .iter()
    .map(|value| ((i64::from(value.get()) * 64 * scale + 0x8000) >> 16) as i32)
    .collect()
}

impl HintInstance {
  pub fn new(
    outlines: &Outlines,
    scale: i32,
    ppem: i32,
    target: Target,
  ) -> Result<Self, HintError> {
    let count = usize::from(outlines.max_twilight_points);
    let mut twilight = Twilight {
      original: vec![Point::default(); count],
      points: vec![Point::default(); count],
      flags: vec![PointFlags::default(); count],
      contours: [outlines.max_twilight_points],
    };
    let mut functions = vec![Definition::default(); usize::from(outlines.max_function_defs)];
    let mut instructions = vec![Definition::default(); usize::from(outlines.max_instruction_defs)];
    let mut stack = vec![0; usize::from(outlines.max_stack_elements)];
    let mut engine = Engine::new(EngineInputs {
      compatible_advance: None,
      program: ProgramState::new(outlines.fpgm, outlines.prep, &[], Program::Font),
      graphics: RetainedGraphicsState::new(scale, ppem, target),
      definitions: DefinitionState::new(
        DefinitionMap::Mut(&mut functions),
        DefinitionMap::Mut(&mut instructions),
      ),
      cvt: Cvt(Cow::Owned(scaled_cvt(outlines, scale))),
      storage: Storage(Cow::Owned(vec![0; usize::from(outlines.max_storage)])),
      value_stack: ValueStack::new(&mut stack, false),
      twilight: twilight.zone(),
      glyph: Zone::default(),
      is_composite: false,
    });
    engine.run_program(Program::Font, false)?;
    engine.run_program(Program::ControlValue, false)?;
    Ok(Self {
      graphics: *engine.retained_graphics_state(),
      cvt: engine.cvt.0.into_owned(),
      storage: engine.storage.0.into_owned(),
      functions,
      instructions,
      twilight,
    })
  }

  /// Returns true if we should actually apply hinting.
  ///
  /// Hinting can be completely disabled by the control value program.
  pub fn is_enabled(&self) -> bool {
    // If bit 0 is set, disables hinting entirely
    self.graphics.instruct_control & 1 == 0
  }

  /// Executes one glyph pass and returns the left bearing shift.
  pub fn hint(
    &self,
    outlines: &Outlines,
    outline: &mut HintOutline,
    scratch: &mut Scratch,
  ) -> Result<F26Dot6, HintError> {
    scratch
      .stack
      .resize(usize::from(outlines.max_stack_elements), 0);
    scratch.twilight.clone_from(&self.twilight);
    // Preserve unrounded originals for relative moves. Both simple and
    // composite glyphs use the fine X grid only in the ClearType pass.
    scratch.original.clear();
    scratch.original.extend_from_slice(outline.scaled);
    let start = outline.scaled.len() - super::PHANTOM_POINT_COUNT;
    let shift = outline.scaled[start].x;
    for point in &mut outline.scaled[start..] {
      point.x = if self.graphics.target.cleartype {
        F26Dot6::from_bits(point.x.to_bits().saturating_add(2) & !3)
      } else {
        point.x.round()
      };
      point.y = point.y.round();
    }
    let glyph = Zone::new(
      outline.unscaled,
      &mut scratch.original,
      outline.scaled,
      outline.flags,
      outline.contours,
    );
    let value_stack = ValueStack::new(&mut scratch.stack, true);
    let mut engine = Engine::new(EngineInputs {
      compatible_advance: outline.compatible_advance,
      program: ProgramState::new(
        outlines.fpgm,
        outlines.prep,
        outline.bytecode,
        Program::Glyph,
      ),
      graphics: self.graphics,
      definitions: DefinitionState::new(
        DefinitionMap::Ref(&self.functions),
        DefinitionMap::Ref(&self.instructions),
      ),
      cvt: Cvt(Cow::Borrowed(&self.cvt)),
      storage: Storage(Cow::Borrowed(&self.storage)),
      value_stack,
      twilight: scratch.twilight.zone(),
      glyph,
      is_composite: outline.is_composite,
    });
    engine.run_program(Program::Glyph, true).map_err(|mut e| {
      e.glyph_id = Some(outline.glyph_id);
      e
    })?;
    Ok(if engine.backward_compatibility() {
      shift
    } else {
      outline.scaled[start].x
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use skrifa::raw::types::Fixed;

  #[test]
  fn cvt_scaling_matches_native_signed_half_ties() {
    let font = skrifa::FontRef::from_index(
      include_bytes!("../../testdata/cleartype-cvt-rounding.ttf"),
      0,
    )
    .unwrap();
    let outlines = Outlines::new(&font).unwrap();
    // The owned font encodes each RCVT result into a positive advance.
    // These are actual DirectWrite GDI Natural readbacks at 67 ppem,
    // decoded back to F26.6; no font installation or Windows is needed here.
    let cvt = scaled_cvt(
      &outlines,
      (Fixed::from_bits(67 * 64) / Fixed::from_bits(4096)).to_bits(),
    );
    assert_eq!(
      cvt,
      [
        -352, -335, -318, -301, -285, -268, -251, -234, -218, -201, -184, -167, -151, -134, -117,
        -100, -84, -67, -50, -33, -17, 0, 17, 34, 50, 67, 84, 101, 117, 134, 151, 168, 184, 201,
        218, 235, 251, 268, 285, 302, 318, 335,
      ]
    );
  }
}

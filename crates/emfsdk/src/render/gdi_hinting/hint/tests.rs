//! Small TrueType programs for the interpreter changes between upstream snapshots.
use super::{
  F26Dot6, HintErrorKind, Point, PointFlags, Target,
  cvt::Cvt,
  definition::{DefinitionMap, DefinitionState},
  engine::{Engine, EngineInputs},
  graphics::RetainedGraphicsState,
  program::{Program, ProgramState},
  round::{RoundMode, RoundState},
  storage::Storage,
  value_stack::ValueStack,
  zone::Zone,
};
use std::borrow::Cow;

// Two points followed by the four phantom points. Omit contour endpoints so
// SHZ has to use the point count. Coordinates are in 1/64 pixel units.
fn glyph(code: &[u8], pedantic: bool) -> Result<[i32; 6], HintErrorKind> {
  let mut stack = [0; 16];
  let mut original = [Point::default(); 6];
  original[0].x = F26Dot6::from_bits(128);
  let mut points = original;
  let mut flags = [PointFlags::default(); 6];
  let mut twilight = [Point::default()];
  let mut twilight_original = twilight;
  let mut twilight_flags = [PointFlags::default()];
  let mut engine = Engine::new(EngineInputs {
    compatible_advance: None,
    program: ProgramState::new(&[], &[], code, Program::Glyph),
    graphics: RetainedGraphicsState::new(1 << 16, 16, Target::default()),
    definitions: DefinitionState::new(DefinitionMap::Ref(&[]), DefinitionMap::Ref(&[])),
    cvt: Cvt(Cow::Borrowed(&[64])),
    storage: Storage(Cow::Borrowed(&[])),
    value_stack: ValueStack::new(&mut stack, pedantic),
    twilight: Zone::new(
      &[],
      &mut twilight_original,
      &mut twilight,
      &mut twilight_flags,
      &[],
    ),
    glyph: Zone::new(&[], &mut original, &mut points, &mut flags, &[]),
    is_composite: false,
  });
  engine
    .run_program(Program::Glyph, pedantic)
    .map_err(|e| e.kind)?;
  Ok(points.map(|point| point.x.to_bits()))
}

#[test]
fn obsolete_aa_consumes_its_operand() {
  // SCFS should see [1, 32] after AA discards 7.
  assert_eq!(glyph(&[0xb2, 1, 32, 7, 0x7f, 0x48], true).unwrap()[1], 32);
}

#[test]
fn twilight_relative_moves_start_at_the_original_reference() {
  for (opcode, operand) in [(0x3a, 64), (0xe0, 0)] {
    let code = [
      0xb1, 0, 160, 0x48, // SCFS changes the current reference, leaving its original at 128.
      0xb0, 0, 0x14, // SZP1 selects twilight.
      0xb1, 0, operand, opcode, // MSIRP or MIRP with CVT[0] = 64.
      0xb0, 0, 0x15, 0xb1, 1, 0, 0x47, // GC[1] reads the original twilight coordinate.
      0xb0, 1, 0x15, 0x48, // Write it to glyph point 1.
    ];
    assert_eq!(glyph(&code, true).unwrap()[1], 192, "opcode {opcode:#x}");
  }
}

#[test]
fn shift_zone_moves_real_points_only() {
  let code = [0xb1, 0, 160, 0x48, 0xb0, 1, 0x37];
  assert_eq!(glyph(&code, true).unwrap(), [160, 32, 0, 0, 0, 0]);
}

#[test]
fn stack_indices_are_one_based_and_checked_before_moving() {
  // CINDEX copies 32 above point 1. MINDEX moves it to the same position.
  for opcode in [0x25, 0x26] {
    assert_eq!(glyph(&[0xb2, 32, 1, 2, opcode, 0x48], true).unwrap()[1], 32);
  }
  for (opcode, fallback) in [(0x25, 0), (0x26, 32)] {
    for k in [0, 3] {
      let code = [0xb2, 1, 32, k, opcode];
      assert_eq!(
        glyph(&code, true),
        Err(HintErrorKind::InvalidStackValue(i32::from(k)))
      );
      // CINDEX supplies zero for an invalid index. MINDEX leaves the values in place.
      let mut write = code.to_vec();
      if opcode == 0x25 {
        write.extend([0x23, 0x21]); // SWAP, POP the original 32.
      }
      write.push(0x48);
      assert_eq!(glyph(&write, false).unwrap()[1], fallback);
    }
  }
}

#[test]
fn delta_pairs_respect_count_size_band_and_pedantic_mode() {
  for (first, second, error) in [
    (0x5d, 0x71, HintErrorKind::InvalidPointIndex(9)),
    (0x73, 0x74, HintErrorKind::InvalidCvtIndex(9)),
  ] {
    // One complete pair with either too large a count or a negative count.
    for count in [2i16, -1] {
      let [hi, lo] = count.to_be_bytes();
      let short = [0xb1, 0x78, 0, 0xb8, hi, lo, first];
      assert_eq!(glyph(&short, true), Err(HintErrorKind::ValueStackUnderflow));
      assert!(glyph(&short, false).is_ok());
    }
    let invalid = [0xb2, 0x78, 9, 1, first];
    assert_eq!(glyph(&invalid, true), Err(error));
    assert!(glyph(&invalid, false).is_ok());
    // The 25..40 ppem band is inactive at 16 ppem. Both operands must still be consumed.
    let skip = [0xb4, 1, 32, 0x78, 9, 1, second, 0x48];
    assert_eq!(glyph(&skip, true).unwrap()[1], 32);
  }
  // Apply +1/8 px to CVT[0], copy it to point 1, then apply another +1/8 px there.
  let code = [
    0xb2, 0x78, 0, 1, 0x73, 0xb1, 1, 0, 0x45, 0x48, 0xb2, 0x78, 1, 1, 0x5d,
  ];
  assert_eq!(glyph(&code, true).unwrap()[1], 80);
}

#[test]
fn super_rounding_keeps_the_biased_magnitude_wide() {
  for (mode, period, expected) in [
    (RoundMode::Super, 64, 2_147_483_584),
    (RoundMode::Super45, 90, 2_147_483_610),
  ] {
    let state = RoundState {
      mode,
      period,
      phase: 0,
      threshold: period / 2,
    };
    for sign in [-1, 1] {
      let input = if period == 64 {
        i32::MAX - 32
      } else {
        i32::MAX
      };
      assert_eq!(
        state.round(F26Dot6::from_bits(sign * input)).to_bits(),
        sign * expected
      );
    }
    let state = RoundState {
      threshold: period,
      ..state
    };
    for value in [i32::MIN, i32::MAX] {
      assert_eq!(state.round(F26Dot6::from_bits(value)).to_bits(), value);
    }
  }
}

//! Convert one BGR or BGRX scan line. The destination excludes row padding.
use fearless_simd::{Level, dispatch, prelude::*, u8x16};

pub(super) fn to_rgb<const STEP: usize>(src: &[u8], dst: &mut [u8]) {
  const {
    assert!(STEP == 3 || STEP == 4);
  }
  debug_assert!(dst.len().is_multiple_of(3) && src.len() / STEP >= dst.len() / 3);
  let level = Level::new();
  if dst.len() < 12 || level.is_fallback() {
    return scalar::<STEP>(src, dst);
  }
  dispatch!(level, simd => convert::<STEP, _>(simd, src, dst));
}

#[inline(always)]
fn convert<const STEP: usize, S: Simd>(simd: S, mut src: &[u8], mut dst: &mut [u8]) {
  let order = if STEP == 3 {
    [2, 1, 0, 5, 4, 3, 8, 7, 6, 11, 10, 9, 0, 0, 0, 0]
  } else {
    [2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, 0, 0, 0, 0]
  };
  let indices = u8x16::from_slice(simd, &order);
  // Four BGR pixels use only 12 bytes. Never load the next row to fill a vector.
  while src.len() >= 16 && dst.len() >= 12 {
    let rgb = u8x16::from_slice(simd, &src[..16]).swizzle_dyn(indices);
    dst[..12].copy_from_slice(&rgb.as_slice()[..12]);
    src = &src[4 * STEP..];
    dst = &mut dst[12..];
  }
  scalar::<STEP>(src, dst);
}

fn scalar<const STEP: usize>(src: &[u8], dst: &mut [u8]) {
  for (pixel, out) in src
    .as_chunks::<STEP>()
    .0
    .iter()
    .zip(dst.as_chunks_mut::<3>().0)
  {
    *out = [pixel[2], pixel[1], pixel[0]];
  }
}

#[test]
fn scan_lines_match_scalar_with_padding_and_unaligned_starts() {
  fn check<const STEP: usize>() {
    let bytes: Vec<_> = (0..4096).map(|i| (i * 37 + i / 13) as u8).collect();
    for width in (0..65).chain([169, 360, 999]) {
      for pad in 0..4 {
        let src = &bytes[pad..width * STEP + 2 * pad];
        let mut expected = vec![0; width * 3];
        scalar::<STEP>(src, &mut expected);
        let mut actual = vec![255; width * 3 + 2];
        to_rgb::<STEP>(src, &mut actual[1..=width * 3]);
        assert_eq!(&actual[1..=width * 3], expected);
        assert_eq!((actual[0], actual[width * 3 + 1]), (255, 255));
      }
    }
  }
  check::<3>();
  check::<4>();
}

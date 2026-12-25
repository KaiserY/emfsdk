//! Typed, byte-preserving EMF, EMF+, and WMF parsing and writing.

#![forbid(unsafe_code)]

extern crate self as emfsdk;

pub mod bitmap;
pub mod common;
pub mod emf;
pub mod emfplus;
pub mod font;
#[cfg(feature = "render")]
pub mod render;
pub mod string;
pub mod types;
mod validation;
pub mod wmf;

pub use validation::{ValidationError, ValidationErrorKind, ValidationLocation};

pub use emfsdk_derive::{SdkEnum, SdkObject};

pub use crate::bitmap::{
  BITMAP_CORE_HEADER_SIZE, BITMAP_INFO_HEADER_SIZE, BITMAP_V4_HEADER_SIZE, BITMAP_V5_HEADER_SIZE,
  BitmapBitCount, BitmapCompression, BitmapCoreHeader, BitmapInfoHeader, DeviceIndependentBitmap,
  DibBitmapInfo, DibColorTable, DibColorUsage, DibHeader, EmbeddedBitmapFormat, RgbQuad,
};
pub use crate::common::{
  Error, Format, Reader, Result, SdkEnumValue, SdkRead, SdkSize, SdkWrite, UnknownRecord, Writer,
};
pub use crate::emf::{
  BitmapSourceBounds, EMR_EOF, EMR_HEADER, EmfHeader, EmfMetafile, EmfMetafileRef, EmfRecord,
  EmfRecordData, EmfRecordRef, EmfRecordType, EmfRecords, EmrBitmapBuffer, EmrComment,
  EmrCreateBrushIndirect, EmrCreateDibPatternBrushPt, EmrCreateMonoBrush, EmrCreatePen,
  EmrDeleteObject, EmrEllipse, EmrExcludeClipRect, EmrExtCreateFontIndirectW, EmrExtCreatePen,
  EmrExtTextOut, EmrIntersectClipRect, EmrLineTo, EmrModifyWorldTransform, EmrMoveToEx,
  EmrPolyPointsL, EmrPolyPointsS, EmrPolyPolygonL, EmrPolyPolygonS, EmrRectangle, EmrSelectObject,
  EmrSetBkColor, EmrSetBrushOrgEx, EmrSetDiBitsToDevice, EmrSetTextColor, EmrSetViewportExtEx,
  EmrSetViewportOrgEx, EmrSetWindowExtEx, EmrSetWindowOrgEx, EmrSetWorldTransform,
  EmrStretchDiBits, EmrText, ExtTextOutOptions, LogFontW,
};
pub use crate::emfplus::{
  EmfPlusBrushRef, EmfPlusDrawRectsData, EmfPlusFillRectsData, EmfPlusGraphicsVersion,
  EmfPlusGraphicsVersionValue, EmfPlusHeaderData, EmfPlusRecord, EmfPlusRecordData,
  EmfPlusRecordFlags, EmfPlusRecordRef, EmfPlusRecordType, EmfPlusRecords, EmfPlusRect,
  EmfPlusRectS, EmfPlusScaleWorldTransformData, EmfPlusStream, EmfPlusStreamRef,
  EmfPlusTranslateWorldTransformData,
};
pub use crate::string::{SdkEncoding, SdkString};
pub use crate::types::{
  ColorRef, EmfPlusArgb, PointF, PointL, PointS, RectF, RectL, RectS, SizeF, SizeL, SizeS,
  TriVertex, XForm,
};
pub use crate::wmf::{
  META_EOF, WmfHeader, WmfMetafile, WmfMetafileRef, WmfPlaceableHeader, WmfRecord, WmfRecordData,
  WmfRecordFunction, WmfRecordRef, WmfRecords,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetafileRef<'a> {
  Emf(EmfMetafileRef<'a>),
  Wmf(WmfMetafileRef<'a>),
}

impl<'a> MetafileRef<'a> {
  pub fn from_bytes(bytes: &'a [u8]) -> Result<Self> {
    match detect_format(bytes) {
      Some(Format::Emf) => Ok(Self::Emf(EmfMetafileRef::from_bytes(bytes)?)),
      Some(Format::Wmf) => Ok(Self::Wmf(WmfMetafileRef::from_bytes(bytes)?)),
      None => Err(Error::UnsupportedFormat),
    }
  }

  pub fn format(&self) -> Format {
    match self {
      Self::Emf(_) => Format::Emf,
      Self::Wmf(_) => Format::Wmf,
    }
  }

  pub fn into_owned(self) -> Metafile {
    match self {
      Self::Emf(value) => Metafile::Emf(value.into_owned()),
      Self::Wmf(value) => Metafile::Wmf(value.into_owned()),
    }
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Metafile {
  Emf(EmfMetafile),
  Wmf(WmfMetafile),
}

impl Metafile {
  pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
    match detect_format(bytes) {
      Some(Format::Emf) => Ok(Self::Emf(EmfMetafile::from_bytes(bytes)?)),
      Some(Format::Wmf) => Ok(Self::Wmf(WmfMetafile::from_bytes(bytes)?)),
      None => Err(Error::UnsupportedFormat),
    }
  }

  /// Explicitly refresh derived header fields after editing. Ordinary
  /// writes always preserve the original values, even if they disagree.
  pub fn refresh_header_metrics(&mut self) -> Result<()> {
    match self {
      Self::Emf(value) => value.refresh_header_metrics(),
      Self::Wmf(value) => value.refresh_header_metrics(),
    }
  }

  pub fn to_bytes(&self) -> Result<Vec<u8>> {
    match self {
      Self::Emf(value) => value.to_bytes(),
      Self::Wmf(value) => value.to_bytes(),
    }
  }

  pub fn write_to<W: std::io::Write>(&self, writer: W) -> Result<()> {
    match self {
      Self::Emf(value) => value.write_to(writer),
      Self::Wmf(value) => value.write_to(writer),
    }
  }

  pub fn format(&self) -> Format {
    match self {
      Self::Emf(_) => Format::Emf,
      Self::Wmf(_) => Format::Wmf,
    }
  }
}

impl SdkWrite for Metafile {
  fn write_to<W: std::io::Write>(&self, writer: &mut Writer<W>) -> Result<()> {
    match self {
      Self::Emf(value) => SdkWrite::write_to(value, writer),
      Self::Wmf(value) => SdkWrite::write_to(value, writer),
    }
  }
}

pub fn detect_format(bytes: &[u8]) -> Option<Format> {
  if emf::looks_like_emf(bytes) {
    Some(Format::Emf)
  } else if wmf::looks_like_wmf(bytes) {
    Some(Format::Wmf)
  } else {
    None
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn minimal_wmf() -> Vec<u8> {
    [
      1u16.to_le_bytes().as_slice(),
      9u16.to_le_bytes().as_slice(),
      0x0300u16.to_le_bytes().as_slice(),
      12u32.to_le_bytes().as_slice(),
      0u16.to_le_bytes().as_slice(),
      3u32.to_le_bytes().as_slice(),
      0u16.to_le_bytes().as_slice(),
      3u32.to_le_bytes().as_slice(),
      META_EOF.to_le_bytes().as_slice(),
    ]
    .concat()
  }

  #[test]
  fn edited_wmf_header_is_checked_before_writing() {
    let mut file = Metafile::from_bytes(&minimal_wmf()).unwrap();
    let Metafile::Wmf(wmf) = &mut file else {
      unreachable!()
    };
    wmf.header.version = u16::MAX;
    let errors = file.validate();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ValidationErrorKind::InvalidStructure);
    assert!(file.to_bytes().is_err());
  }

  #[test]
  fn edited_wmf_requires_a_unique_terminal_eof() {
    for replace in [false, true] {
      let mut file = Metafile::from_bytes(&minimal_wmf()).unwrap();
      let Metafile::Wmf(wmf) = &mut file else {
        unreachable!()
      };
      if replace {
        wmf.records.pop();
      }
      wmf.records.push(WmfRecordData::SaveDc.to_record().unwrap());
      file.refresh_header_metrics().unwrap();
      let errors = file.validate();
      assert_eq!(errors.len(), 1);
      assert_eq!(errors[0].kind, ValidationErrorKind::InvalidStructure);
    }
  }

  #[test]
  fn validation_reports_trailing_bytes_without_changing_them() {
    let mut bytes = minimal_wmf();
    bytes.extend_from_slice(&[0xAA, 0xBB]);

    let metafile = Metafile::from_bytes(&bytes).unwrap();
    assert_eq!(metafile.to_bytes().unwrap(), bytes);
    let errors = metafile.validate();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ValidationErrorKind::TrailingData);
    assert_eq!(errors[0].offset, 24);
    assert!(
      Metafile::from_bytes(&minimal_wmf())
        .unwrap()
        .validate()
        .is_empty()
    );
  }

  #[test]
  fn metafile_ref_requires_explicit_owned_materialization() {
    let bytes = minimal_wmf();
    let view = MetafileRef::from_bytes(&bytes).unwrap();
    assert_eq!(view.format(), Format::Wmf);
    let owned = view.into_owned();
    assert_eq!(owned.to_bytes().unwrap(), bytes);

    let mut output = Vec::new();
    owned.write_to(&mut output).unwrap();
    assert_eq!(output, bytes);
  }
}

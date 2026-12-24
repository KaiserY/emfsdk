//! Optional conformance checks. Reading, serialization and playback do not run these.
use std::ops::ControlFlow;

use crate::{EmfRecordData, EmrComment, Error, Metafile, Result, SdkSize};

/// Stable categories for callers that count issues or reject selected inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ValidationErrorKind {
  /// The record boundary is known but its typed fields could not be decoded.
  InvalidRecord,
  /// Decoding succeeded, but the producer used a nonconforming value.
  InvalidField,
  /// Placeable header, file metrics, object references or record ordering.
  InvalidStructure,
  TrailingData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationLocation {
  File,
  Emf {
    index: usize,
    record_type: u32,
  },
  EmfPlus {
    comment_index: usize,
    index: usize,
    record_type: u16,
  },
  Wmf {
    index: usize,
    function: u16,
  },
}

#[derive(Debug, thiserror::Error)]
#[error("{location:?} at byte {offset}: {source}")]
pub struct ValidationError {
  pub kind: ValidationErrorKind,
  pub location: ValidationLocation,
  /// Start of the affected record, header or trailing bytes in the current layout.
  pub offset: u64,
  /// The underlying decoder can also report a local offset within a field.
  #[source]
  pub source: Error,
}

impl Metafile {
  /// Collect structural and record issues. Unknown record types remain opaque.
  /// Byte-for-byte reconstruction with rebuild_typed is a separate audit.
  pub fn validate(&self) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    let _ = self.visit_validation_errors(|error| {
      errors.push(error);
      ControlFlow::Continue(())
    });
    errors
  }

  /// Visit issues without allocating a report. Return ControlFlow::Break(()) to stop early.
  pub fn visit_validation_errors(
    &self,
    mut visit: impl FnMut(ValidationError) -> ControlFlow<()>,
  ) -> ControlFlow<()> {
    validate(self, &mut visit)
  }
}

type Visitor<'a> = dyn FnMut(ValidationError) -> ControlFlow<()> + 'a;

fn record<T>(
  visit: &mut Visitor<'_>,
  location: ValidationLocation,
  offset: u64,
  parsed: Result<T>,
  check: impl FnOnce(&T) -> Result<()>,
) -> ControlFlow<(), Option<T>> {
  match parsed {
    Ok(data) => {
      if let Err(source) = check(&data) {
        visit(ValidationError {
          kind: ValidationErrorKind::InvalidField,
          location,
          offset,
          source,
        })?;
      }
      ControlFlow::Continue(Some(data))
    }
    Err(source) => {
      visit(ValidationError {
        kind: ValidationErrorKind::InvalidRecord,
        location,
        offset,
        source,
      })?;
      ControlFlow::Continue(None)
    }
  }
}

fn structure(visit: &mut Visitor<'_>, offset: u64, result: Result<()>) -> ControlFlow<()> {
  if let Err(source) = result {
    visit(ValidationError {
      kind: ValidationErrorKind::InvalidStructure,
      location: ValidationLocation::File,
      offset,
      source,
    })?;
  }
  ControlFlow::Continue(())
}

fn validate(file: &Metafile, visit: &mut Visitor<'_>) -> ControlFlow<()> {
  let mut offset = 0;
  let trailing = match file {
    Metafile::Emf(emf) => {
      for (index, item) in emf.records.iter().enumerate() {
        let location = ValidationLocation::Emf {
          index,
          record_type: item.record_type,
        };
        if let Some(EmfRecordData::Comment(EmrComment::EmfPlus { records, .. })) = record(
          visit,
          location,
          offset,
          item.parse_data(),
          EmfRecordData::validate_strict,
        )? {
          // EMR_COMMENT header, DataSize and CommentIdentifier.
          let mut nested_offset = offset + 16;
          for (nested, child) in records.iter().enumerate() {
            let location = ValidationLocation::EmfPlus {
              comment_index: index,
              index: nested,
              record_type: child.record_type,
            };
            record(visit, location, nested_offset, child.parse_data(), |data| {
              data.validate_strict()
            })?;
            nested_offset += child.sdk_size();
          }
        }
        offset += item.sdk_size();
      }
      structure(visit, 0, emf.validate_header_metrics())?;
      &emf.trailing_data
    }
    Metafile::Wmf(wmf) => {
      if let Some(placeable) = &wmf.placeable_header {
        structure(visit, 0, placeable.validate())?;
        offset += placeable.sdk_size();
      }
      let header_offset = offset;
      offset += wmf.header.sdk_size();
      for (index, item) in wmf.records.iter().enumerate() {
        let location = ValidationLocation::Wmf {
          index,
          function: item.function,
        };
        record(visit, location, offset, item.parse_data(), |data| {
          data.validate_strict()
        })?;
        offset += item.sdk_size();
      }
      structure(visit, header_offset, wmf.validate_header_metrics())?;
      &wmf.trailing_data
    }
  };
  if !trailing.is_empty() {
    visit(ValidationError {
      kind: ValidationErrorKind::TrailingData,
      location: ValidationLocation::File,
      offset,
      source: Error::invalid(
        0,
        format!("{} bytes after end-of-file record", trailing.len()),
      ),
    })?;
  }
  ControlFlow::Continue(())
}

# Changelog

## 0.4.0

- Replaced top-level `from_bytes_strict`, `validate_strict` and
  `compatibility_diagnostics` with `validate` and `visit_validation_errors`.
  Issues carry record locations and byte offsets. Check typed reconstruction
  separately with `rebuild_typed`. Static invalid-data messages are borrowed.
- Added `refresh_header_metrics` for edited EMF and WMF files. Preserved
  additional WMF escape and SETRELABS payloads through typed reconstruction.
- Checked terminal EOF records after edits and continued EMF+ objects across
  comments. Use `EmfPlusObjectAssembler::rebuild_typed` for split objects.
- Shared enum codecs, reduced EMF scan and write overhead, and accelerated
  BGR and BGRX bitmap conversion with optional SIMD in the renderer.
- Grouped `RenderOptions` into device, lifted layer, WMF and Office settings.
  Moved embedded WMF drawing extraction to
  `EmfPicture::powerpoint_embedded_wmf`. Reuse the same view for drawing,
  bitmap and fill extraction.
- Corrected Office picture pen widths, indexed brush colors and palette
  coordinates. Retained device-pixel strokes during EMF+ playback.

## 0.3.0

- Switched raster rendering to Vello CPU. Added vector scene, bitmap layer,
  and text extraction for Office metafiles.
- Improved GDI and GDI+ text positioning, ClearType hinting, stroke geometry,
  and playback of embedded JPEG and PNG bitmaps.
- Fixed TrueType stack indexing, delta handling, rounding at integer limits,
  and placement of twilight and phantom points.
- Fixed UTF-16 serialization and code page handling for encoded strings.
- Improved diagnostics for invalid `SdkEnum` representations.
- Updated to Fontique 0.14, Skrifa 0.50, and Syn 3. Both crates now require
  Rust 1.96.

## 0.2.0

### Changed

- Added borrowed EMF, EMF+, and WMF views with validated, allocation-free
  record iteration and explicit `into_owned` conversion.
- Made compatible parsing preserve producer extensions by default; use
  `validate_strict` or `from_bytes_strict` for specification-only input.
- Standardized typed reconstruction with `rebuild_typed`, `SdkWrite`, and an
  owned `EmfPlusStream`; `from_bytes_exact` rejects trailing stream data.
- Corrected EMF+ continued-object framing and record-relative
  `EMR_COMMENT_MULTIFORMATS` offsets.
- Consolidated simple fixed layouts under `SdkObject` while keeping strings,
  offsets, bitmap payloads, and conditional data hand-written.

### Performance

- Removed `Seek` from write APIs. `Writer` tracks its position and top-level
  `write_to` methods accept any `std::io::Write` sink.
- Reduced record cloning and intermediate buffers through borrowed views,
  direct `Vec` serialization, and preallocated output.

### Testing

- Exact typed and whole-file round trips cover 987,606 standalone records and
  107,584 Office-embedded records. The remaining 15 and 138 compatibility
  fallbacks are counted and never silently skipped.

## 0.1.0

- Added typed EMF, EMF+, WMF, DIB, and optional raster-rendering support.
- Added byte-preserving round trips for unknown records and opaque data.
- Added compatibility-first parsing, strict validation, and fixed-layout
  derive macros.

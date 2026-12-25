# EMF SDK for Rust

[![crates.io](https://img.shields.io/crates/v/emfsdk.svg)](https://crates.io/crates/emfsdk)
[![docs.rs](https://docs.rs/emfsdk/badge.svg)](https://docs.rs/emfsdk)

`emfsdk` is a pure-Rust library for reading, editing, writing, and rendering
EMF, EMF+, and WMF metafiles. Known records are typed. Unknown records, extensions,
padding, strings, and opaque payloads retain the bytes needed for round trips.

## Usage

```bash
cargo add emfsdk
```

```rust,no_run
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
};

use emfsdk::Metafile;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = fs::read("input.emf")?;
    let metafile = Metafile::from_bytes(&input)?;

    println!("{:?}", metafile.format());

    let mut output = BufWriter::new(File::create("output.emf")?);
    metafile.write_to(&mut output)?;
    output.flush()?;
    Ok(())
}
```

Use `EmfMetafile`, `WmfMetafile`, and record `parse_data` methods for typed
format-specific access. `rebuild_typed` reconstructs a record through its typed
writer while preserving its wire metadata.

For read-only work, `MetafileRef`, `EmfMetafileRef`, `WmfMetafileRef`, and
`EmfPlusStreamRef` validate framing and borrow record payloads from the input.
Their iterators allocate nothing. Call `into_owned` before editing or writing.

Top-level `write_to` methods accept any `std::io::Write`; output does not need
to implement `Seek`. Use `to_bytes` only when an in-memory file image is
required.

## Editing and validation

`Metafile::from_bytes` checks framing and preserves unknown records, reserved
values and bounded extensions. Call `refresh_header_metrics()` after editing
records to update derived sizes and counts and the placeable WMF checksum.
Writing leaves the header unchanged unless you request this update.
Validation checks for one terminal EOF even after the metrics are refreshed.

Call `validate()` to collect conformance issues. Each issue includes its
category, file or record location, byte offset in the current layout and
underlying error. Use `visit_validation_errors` to count issues without a
report or return `ControlFlow::Break(())` at the first error.

In 0.4 these checks replace the top-level strict reader and compatibility
diagnostics. Unknown records remain opaque. To audit typed reconstruction,
compare each `rebuild_typed()` result with its source record separately.
Validation does not reserialize the input.

For EMF+ objects split across comments, use one
`emfsdk::emfplus::EmfPlusObjectAssembler` per stream. Pass every EMF+ record
to `assembler.rebuild_typed(record.as_ref())` in order and call
`assembler.finish()` at the end. Reconstruction preserves a producer's
continuation flag on the last chunk. Validation reports that extra flag.

## Rendering

Parsing and writing work with the default features. Enable `render` for
raster previews, vector scenes, text runs, and bitmap layers.

```bash
cargo add emfsdk --features render
```

```rust,no_run
use emfsdk::render::decode_metafile_as_raster;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = std::fs::read("input.wmf")?;
    if let Some(image) = decode_metafile_as_raster(&input, None)? {
        let path = match image.content_type {
            "image/jpeg" => "preview.jpg",
            "image/png" => "preview.png",
            _ => return Ok(()),
        };
        std::fs::write(path, image.data)?;
    }
    Ok(())
}
```

Vello CPU rasterizes paths. Fontique and Skrifa handle font selection and
outlines. A metafile containing a single image may return the original PNG
or JPEG bytes. Use `extract_metafile_vector_scene` or
`extract_metafile_text_runs` to inspect supported drawing operations.

Reuse `EmfPicture::from_bytes` when trying multiple representations of one
EMF. Its borrowed view shares the framing scan and recording properties across
Office drawing, fill and bitmap extraction. A missing drawing means the host
should try another representation.

`RenderOptions` keeps output size, budget and background at the top level.
Use `device` for playback and text extents, `lifted` for layers painted by the
host, `wmf` for import settings and `office` for fixed-output conventions.

The crate uses Rust 2024 and requires Rust 1.96 or later.

## Specifications and testing

- [[MS-EMF]](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-emf/e0137630-f3ad-492c-bde9-e68866e255ba)
- [[MS-EMFPLUS]](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-emfplus/229f98d8-c19a-464e-80cc-2cb96aba1d71)
- [[MS-WMF]](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-wmf/4813e7fd-52d0-4f42-965f-228c8b7488d2)

Corpus tests in
[`ooxmlsdk-test-suite`](https://github.com/KaiserY/ooxmlsdk-test-suite)
exercise typed parse/write and exact whole-file comparison against standalone
and Office-embedded metafiles. Compatibility fallbacks and failures are
counted, not skipped.

## Status

The crate is pre-1.0 and its API may still change. Rendered previews can
differ from Windows GDI/GDI+ output, especially when fonts are missing.

See the [changelog](https://github.com/KaiserY/emfsdk/blob/main/CHANGELOG.md)
for release notes.

## License

MIT OR Apache-2.0. The adapted TrueType interpreter retains the
[Fontations MIT license](https://github.com/KaiserY/emfsdk/blob/main/crates/emfsdk/src/render/gdi_hinting/LICENSE-MIT).

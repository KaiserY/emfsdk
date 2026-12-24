# Working on emfsdk

This workspace owns the EMF, EMF+ and WMF SDK, derive macros, renderer and
private unit tests. `../ooxmlsdk` already consumes the renderer for layout and
PDF output. Check `Cargo.toml` for the current version and Rust requirement,
`README.md` for public usage and `CHANGELOG.md` for release changes.

## Find the relevant evidence

Paths below start at the workspace root. Read the row for the change.

| Change | Implementation and evidence |
| --- | --- |
| Record format | `crates/emfsdk/src/{emf,emfplus,wmf}.rs` and `common.rs`. Search `../ooxmlsdk-test-suite/references/references/` for MS-EMF, MS-EMFPLUS or MS-WMF. Check the original DOCX in `../ooxmlsdk-test-suite/references/` for field definitions, offsets and ambiguous tables. |
| Text or images | `string.rs`, `font.rs`, `bitmap.rs`. Check the source charset, byte order, DIB header and compression before changing playback. |
| Playback or extraction | `render.rs` and `render/`. Distinguish raster playback from vector, bitmap and text extraction. For GDI, read `render/gdi_hinting/README.md` and `render/testdata/README.md` before changing the interpreter or its native controls. |
| Office placement or output | Start at `../ooxmlsdk-test-suite/docs/ooxmlsdk-pdf-test/corpus_pdf_conv.md`. Trace the affected path through `ooxmlsdk-layout` and `ooxmlsdk-pdf`. Match the configured Office PDF and its export options. |
| External fixtures | `../ooxmlsdk-test-suite/crates/emfsdk-test/tests/` and `../ooxmlsdk-test-suite/docs/emfsdk-test/`. Follow that workspace's `AGENTS.md` for corpus, licenses and integration tests. |

Use the Microsoft specs for wire semantics. Compare local LibreOffice
(`../core`) and Apache POI (`../poi`) for producer quirks. When local evidence
is insufficient, consult upstream sources or isolate the behavior in a probe.

## Contracts

- Compatible reads preserve bytes. Use `validate` or `visit_validation_errors`
  for conformance. Audit typed reconstruction and byte-exact writing separately,
  including extensions, padding and unknown records. Account for fallbacks
  and scan errors.
- Type known fields. Preserve opaque data where reconstruction would lose bytes.
  Borrow read-only payloads. Use `SdkString::Raw/Text` for editable encoded text
  and the `bitflags` method `from_bits_retain` for unknown flag bits.
- Use plain structs and `SdkObject` for fixed field order, `SdkEnum` for numeric
  alternatives. Keep dispatch, offsets, strings, bitmaps and conditional layouts
  explicit. Avoid introducing a generator for individual records.
- EMF sizes count bytes. WMF sizes count WORDs. Check offset origins against
  the record header. EMF+ uses Type, Flags, Size and DataSize inside comments.
- Keep first-party Rust safe. Reuse public upstream APIs where native controls
  agree. Preserve attribution and test the Windows-specific behavior that
  requires a private adaptation. Keep imported fixtures in the suite.

## Verification

Run one Cargo command at a time from its workspace root with the default
`target/`. Wait for completion, including lock waits, before another repository
command. Use existing tests for probes. Do not create helper Cargo projects.

Start with the affected test. For SDK changes run `cargo fmt --all` and
`cargo test`. For rendering, dependency changes or release review also run

```sh
cargo test --all-features
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

From `../ooxmlsdk-test-suite`, run `cargo test -p emfsdk-test -- --nocapture`
for real-file coverage. For shared playback changes also check
`ooxmlsdk-layout-test` and `ooxmlsdk-pdf-test`. A green unit test does not
establish configured Office fidelity.

For release review check the declared minimum Rust version, both crate versions,
the derive dependency and the packaged contents. The crate license links point
to the workspace originals. Verify both archives with
`cargo package --workspace --registry crates-io --locked --all-features`.
With a registry mirror, [Cargo #17196](https://github.com/rust-lang/cargo/issues/17196)
can hide the new derive archive during a joint dry run. Check the source
replacement before changing versions. Release order is `emfsdk-derive` first,
then `emfsdk` once the index exposes the matching version.

Keep `Cargo.lock` tracked. Inspect `git status --short` and `git diff --check`,
preserve unrelated edits and report what was verified. Leave staging, commits,
history changes and publication to the user unless explicitly requested.

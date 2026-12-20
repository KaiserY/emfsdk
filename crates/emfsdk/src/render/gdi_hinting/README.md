# GDI ClearType interpreter adaptation

The private TrueType interpreter in `hint/` follows
[Fontations `6ece0a0b`](https://github.com/googlefonts/fontations/tree/6ece0a0b206bfbd9d0f790aa5ba7ab314d69f3e2/skrifa/src/outline/glyf/hint)
under the [MIT license](LICENSE-MIT). The original port used Skrifa 0.46.2.
The public dependency stays on the published Skrifa 0.50 API.

## Updating the interpreter

Use a Fontations checkout that contains the pinned commit and has the new
revision at `HEAD`. Run these commands from the emfsdk root. Keep upstream
file names and review opcode changes together with their tests. Update the
source link and diff command after verification.

```sh
git -C ../fontations diff 6ece0a0b206bfbd9d0f790aa5ba7ab314d69f3e2 HEAD -- skrifa/src/outline/glyf/hint/
cargo test -p emfsdk --all-features gdi_hinting
cargo test -p emfsdk --all-features cleartype
```

- `hint/gdi.rs` holds the Windows `GETINFO` response, grid, cut-in and
  movement policy. `hint/compatible.rs` records point links and applies the
  monochrome advance before horizontal IUP. Keep the calls to both in
  `engine/`, the IUP tie rules in `zone.rs` and the CVT scaling in `instance.rs`.
- `hint/tests.rs` exercises the stack, delta instructions, rounding limits,
  twilight coordinates and phantom points through small programs. Check
  the native fixtures below before replacing any Windows behavior.

## Public API boundary

Skrifa 0.50 provides LCD hinting with a classic ClearType option. Neither
setting exposes the Windows `GETINFO` response, fine-grid movement filters,
or the compatible-width pass needed here. At 64 ppem, compare the bounds of
the 64 glyphs in `../testdata/cleartype-instructions.ttf` using
`ScalerFont::hinted`, `HintOptions::interpreter()`, and `RasterTarget::Lcd`
against the native-tested adapter. With `with_classic_cleartype(true)`, 36
glyph bounds differ. With `false`, 40 differ. Recheck both settings when
upgrading Skrifa.

Keep bytecode decoding, program and error types, and contour decomposition
in `skrifa::raw`. The local interpreter runs static TrueType programs only.
Glyphs borrow prepared control values and storage through `Cow` until a
write. Variable fonts follow Skrifa's standard path.

## Windows behavior

- `GETINFO` reports the observed Windows interpreter version (42), integer
  origin positioning, the selected symmetric smoothing mode, and rotation for
  oblique glyphs. Horizontal baselines can request compatible widths. Vertical
  and oblique ClearType use natural widths. A transformed em component below
  1/16 device pixel is axis-aligned in the Windows readback.
- Ordinary X movements run. Delta instructions retain compatibility filtering.
- Projections with a nonzero X component use a 1/16-pixel grid during glyph
  execution, including diagonal projections and vertical freedom vectors.
  Control-value programs and pure Y projections retain the physical grid.
  Fine-grid CVT cut-in and minimum distance are divided by 16 and 2 respectively.
- Compatible unrounded MIRP and nonzero-distance MSIRP honor CVT cut-in.
- Function-entry signatures identify the two documented size/range delta
  helpers for X-axis `SHPIX` filtering. Guarded, prefixed and ordinary movement
  functions retain their shifts. A wrapper calling a recognized helper does
  not disable that helper's filtering. This includes the TypeMan-style guarded
  exception without matching a font name or a single complete function body.
  Forty owned programs cover both signatures, nested calls, no-op prefixes,
  touched/untouched points and calls before/after IUP. Eighty native coordinate
  readbacks cover compatible and natural-width modes; forty monochrome
  controls independently confirm that every requested shift executes.
- Compatible-width rendering runs the complete monochrome program first to
  obtain its F26.6 advance, including late phantom-point instructions. Before
  the first horizontal IUP, the fine-grid outline follows that advance through
  relative/interpolated point dependencies and indirect stem-center constraints.
  A separate graph retains first-parent and first-stem relationships; ordinary
  IUP still interpolates untouched points afterward. An explicit
  interpolation through a horizontal bearing retains its advance anchor
  alongside its other reference point.
- IUP multiplies and divides in one operation, retaining exact half-unit ties.
  When both anchors originally coincide, a point at that coordinate follows
  the next contour reference. Ordinary point movement remains enabled after
  IUP; delta-instruction filtering is handled separately.
- Initial CVT scaling rounds signed half-unit ties toward positive infinity.
  This differs from the symmetric fixed-point multiplication in the upstream
  scaler. The owned `cleartype-cvt-rounding.ttf` encodes 42 signed CVT values
  into glyph advances; DirectWrite GDI Natural and GDI qualities 3 and 6 agree
  on all 42 readbacks at 67 ppem. The private instance test retains those
  native values, including negative ties and their positive counterparts.

The public `render::GdiNaturalMetrics` adapter prepares and caches a separate
asymmetric, natural-width interpreter instance for integer pixel heights.
It reports whole-pixel horizontal advances without building a raster path.
Empty and uninstructed simple glyphs retain their metric phantom points;
composites with one untransformed `USE_MY_METRICS` component
inherit that component's hinted advance, even across nested references or a parent
program that writes its own advance. Instructed composites with explicitly
offset children, unit axis reflections and their own metric phantoms execute
their parent program after their children. Native parent-program readbacks
establish a 1/16-pixel left phantom origin; its original right phantom preserves
the unrounded advance from that origin. Current horizontal phantoms then use
the fine grid, while vertical phantoms use the physical grid. The final width
rounds the bearing difference, rather than each final bearing independently.
General component scaling/rotation, assembling outlines with point anchors
or rounded/scaled offsets, variations, CFF, font simulations and transformed
measurement retain explicit fallback.
Native DirectWrite controls cover 672 simple/empty advances and 120 inherited
composite advances and eight parent overrides at eight sizes. Another 16 checks retain explicit fallback
for unsupported composites. Fixtures and generators are project-owned:
`natural-advances` and `natural-composites` in `../testdata/`. A further 384
`natural-composite-programs` checks cover reflected/translated, nested and
multiple children; 32 `natural-composite-phantoms` checks distinguish current
and original parent bearings with a nonzero metric origin. These native
expectations require no installed fonts at test time.

References:

- [Microsoft ClearType instruction compatibility](https://learn.microsoft.com/en-us/typography/cleartype/truetypecleartype)
- [OpenType TrueType instructions](https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions)
- [Fontations](https://github.com/googlefonts/fontations)
- [Microsoft compatible-width topology patent US6377262B1](https://patents.google.com/patent/US6377262B1/en)

The raster wrapper uses public Skrifa scaling for static, simple `glyf` outlines,
including head.flags FORCE_INTEGER_PPEM. Unsupported outlines (composites,
variable fonts, CFF), empty programs, and interpreter errors use the existing
Skrifa path. Font/control programs are prepared once per text request and size;
per-glyph CVT/storage changes remain isolated. This is not a complete Windows
rasterizer: compatible-width dependency tracking currently covers axis-aligned
glyph-zone links; twilight/composite/variation extensions and additional legacy
function-signature heuristics require their own native controls. The patent
describes the topology and width-preservation approach, while the exact rules
implemented here are established by independent native coordinate readbacks.

Native validation uses the project-owned `cleartype-instructions.ttf` and PNG
in `../testdata/`. Its 64 glyphs cover virtual-grid rounding, minimum distance,
MIAP/MIRP/MSIRP, SHP/SHPIX/DELTAP, physical prep rounding and vertical rounding.
Every native RGBA pixel is checked without requiring Windows at test time.
The project-owned `cleartype-compatible-{widths,stems}` fonts additionally cover
279 programs in both compatible (quality 5) and natural (quality 6) modes.
Their native expectations check all eight X coordinates, including forward
references, repeated IUP, late advance changes, indirect-distance flags,
independent/overlapping stems, cyclic links, and coincident IUP anchors.
`cleartype-projection` adds 83 programs in both modes for diagonal projection,
freedom-vector independence, rounding ties, cut-in/minimum distance and
bearing-anchored stems. All 724 coordinate comparisons run on every platform.
Generators use only project-owned outlines and bytecode; no installed font
data is required to regenerate these fixtures or run their tests.

Recognized horizontal size/range delta functions also suppress SHPIX when a
point was previously touched in Y. The ordinary SHPIX Y-touch exception must
not re-enable a classified X delta. The inline-delta owned fixture now crosses
X/Y touch, before/after IUP and compatible/natural widths: 160 portable checks,
with 240 native observations including monochrome controls. The original 120
native observations remain unchanged.

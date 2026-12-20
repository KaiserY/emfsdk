# emfsdk-derive

[emfsdk](https://docs.rs/emfsdk) re-exports both derive macros.
Import them with `use emfsdk::{SdkEnum, SdkObject};`.

- `SdkObject` reads and writes named fields in declaration order.
- `SdkEnum` maps integer values to fieldless enum variants.

Requires Rust 1.96 or later. Licensed under MIT OR Apache-2.0.

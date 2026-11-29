#![cfg_attr(
    target_os = "windows",
    feature(type_alias_impl_trait, async_iterator, impl_trait_in_assoc_type)
)]
// The `windows` and `ss-oled-music` deps are target-gated to Windows in
// Cargo.toml. Without this gate the crate fails to compile on Linux whenever
// it is built as a workspace member (e.g. `cargo clippy --workspace`), because
// `mod music` then references dependencies that do not exist on this target.
#![cfg(target_os = "windows")]
mod music;
pub use music::{Metadata, Player};

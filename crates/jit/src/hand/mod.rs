//! The hand-written SH-4 JIT backend (dynasm): a run is one native call through the entry stub, and
//! guest registers stay in fixed host registers for the whole run. Code generation exists for arm64
//! and x86-64 only.

#[cfg(target_arch = "aarch64")]
pub(crate) mod a64;
pub(crate) mod arena;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) mod emit;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) mod regmap;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) mod stubs;
#[cfg(target_arch = "x86_64")]
pub(crate) mod x64;

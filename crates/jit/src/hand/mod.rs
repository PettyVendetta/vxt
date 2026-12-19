//! The hand-written SH-4 JIT backend (dynasm): a run is one native call through the entry stub, and
//! guest registers stay in fixed host registers for the whole run. Code generation exists for arm64
//! and x86-64 only.

#[cfg(target_arch = "aarch64")]
pub(crate) mod a64;
pub(crate) mod arena;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) mod emit;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod region;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) mod regmap;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) mod stubs;
#[cfg(target_arch = "x86_64")]
pub(crate) mod x64;

use arena::Arena;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) use stubs::Stubs;

/// A region's fragment, generated but not published.
pub(crate) struct HandCode {
    /// The machine code (position-independent, no relocations).
    pub bytes: Vec<u8>,
    /// The alignment the code needs in the arena.
    pub align: usize,
    /// The kind of each profile counter site (none yet).
    pub kinds: Vec<u8>,
    /// The offset of each unit's head in `bytes`; unit 0's is 0.
    pub heads: Vec<usize>,
}

/// The `Jit`'s state for the hand-written backend: the entry stub and where the synchronous path
/// publishes its fragments.
pub(crate) struct HandState {
    /// The published stubs (in `stub_arena`).
    pub stubs: Stubs,
    /// Holds the stubs. Never flushed: the stubs live as long as the `Jit`.
    pub stub_arena: Arena,
    /// Fragments compiled on the emulation thread. Replaced on flush, after every entry that points
    /// into it is gone.
    pub arena: Arena,
}

impl HandState {
    /// The stubs in a new arena, and an empty arena for fragments.
    pub(crate) fn new() -> Result<HandState, String> {
        let mut stub_arena = Arena::new()?;
        let stubs = Stubs::new(&mut stub_arena)?;
        Ok(HandState { stubs, stub_arena, arena: Arena::new()? })
    }
}

/// Generate the fragment of `region` (see `region::compile`).
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) fn compile_region(
    region: &crate::Region,
    hot: Option<u64>,
    profile: bool,
    block_timing: bool,
) -> Result<HandCode, String> {
    region::compile(region, hot, profile, block_timing)
}

/// No code generation on this architecture.
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
pub(crate) fn compile_region(
    _region: &crate::Region,
    _hot: Option<u64>,
    _profile: bool,
    _block_timing: bool,
) -> Result<HandCode, String> {
    Err("the hand-written backend does not support this architecture".to_owned())
}

/// The stubs, on an architecture without code generation: they cannot be made.
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
pub(crate) struct Stubs {
    /// The entry stub: a `BlockFn`.
    pub entry: usize,
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
impl Stubs {
    pub(crate) fn new(_arena: &mut Arena) -> Result<Stubs, String> {
        Err("the hand-written backend does not support this architecture".to_owned())
    }
}

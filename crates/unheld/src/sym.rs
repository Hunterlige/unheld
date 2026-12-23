//! Names as 64-bit hashes, so that threads agree on them without sharing an interner.

use xxhash_rust::xxh3::xxh3_64;

/// Two different names in a tree of 100,000 collide with a chance of about 3 in 10 billion.
pub(crate) type Sym = u64;

#[inline]
pub(crate) fn sym(name: &str) -> Sym {
    xxh3_64(name.as_bytes())
}

//! Names as 64-bit hashes, so that threads agree on them without sharing an interner.

use xxhash_rust::xxh3::xxh3_64;

/// Two different names in a tree of 100,000 collide with a chance of about 3 in 10 billion.
pub(crate) type Sym = u64;

/// The path of nothing, which `join` adds a first name to.
pub(crate) const EMPTY: Sym = 0;

#[inline]
pub(crate) fn sym(name: &str) -> Sym {
    xxh3_64(name.as_bytes())
}

/// The path of `name` in `parent`, the same as `path` of the two with a `.` between.
#[inline]
pub(crate) fn join(parent: Sym, name: Sym) -> Sym {
    if parent == EMPTY {
        return name;
    }
    let mixed = (parent.rotate_left(23) ^ name).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    mixed ^ (mixed >> 32)
}

/// A dotted name.
pub(crate) fn path(dotted: &str) -> Sym {
    dotted.split('.').filter(|part| !part.is_empty()).fold(EMPTY, |at, part| join(at, sym(part)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_the_same_however_it_is_built() {
        assert_eq!(path("a.b.c"), join(path("a.b"), sym("c")));
        assert_eq!(path("a"), sym("a"));
        assert_ne!(path("a.b"), path("b.a"));
    }
}

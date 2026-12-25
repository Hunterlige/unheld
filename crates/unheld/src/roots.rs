//! Tells when the files are not read from the directory they are imported from.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::facts::FileFacts;
use crate::sym::{EMPTY, Sym, path, sym};

/// The root that the imports suggest.
pub(crate) enum Suggested<'f> {
    /// A directory in the root of this file: this many first parts of the file's module.
    Below(usize, &'f str),
    /// The directory the root of this file is in.
    Above(usize),
}

/// Finds a root that more imports resolve from than from the roots given, and how many do.
///
/// `names` are the names of the roots, and `root_of` the root of each file.
pub(crate) fn suggest<'f>(
    files: &'f [FileFacts],
    names: &[Sym],
    root_of: &[usize],
) -> Option<(usize, Suggested<'f>)> {
    let modules: FxHashSet<Sym> = files.iter().map(|file| file.module).collect();
    let tops: FxHashSet<Sym> = files.iter().map(|file| file.top).collect();
    let imports = || files.iter().flat_map(|file| &file.absolute);
    let resolved = imports().filter(|import| tops.contains(&import.top)).count();
    // Imports of one name are left out: a module `app.logging` does not make `logging` ours.
    let lost: Vec<_> = imports()
        .filter(|import| import.top != import.module && !tops.contains(&import.top))
        .collect();
    if lost.len() <= resolved {
        return None;
    }

    // What each module would be called from a directory below its root.
    let mut below = FxHashMap::<Sym, (usize, &str)>::default();
    for (index, file) in files.iter().enumerate() {
        for (dot, _) in file.module_name.match_indices('.') {
            let shorter = &file.module_name[dot + 1..];
            // Nothing is imported from inside a package: its `graphql` is not the library.
            if modules.contains(&path(&file.module_name[..dot])) {
                continue;
            }
            if shorter.contains('.') {
                let known = (root_of[index], &file.module_name[..dot]);
                below.entry(path(shorter)).or_insert(known);
            }
        }
    }
    let mut counts = FxHashMap::<(usize, Option<&str>), usize>::default();
    for import in lost {
        if let Some((root, prefix)) = below.get(&import.module) {
            *counts.entry((*root, Some(*prefix))).or_default() += 1;
        } else if modules.contains(&EMPTY)
            && let Some(root) = names.iter().position(|name| *name == import.top)
            && modules.contains(&import.rest)
        {
            *counts.entry((root, None)).or_default() += 1;
        }
    }
    let ((root, prefix), count) = counts.into_iter().max_by_key(|(at, count)| (*count, *at))?;
    if count <= resolved {
        return None;
    }
    let suggested = match prefix {
        Some(prefix) => Suggested::Below(root, prefix),
        None => Suggested::Above(root),
    };
    Some((count, suggested))
}

pub(crate) fn name_of(root: &std::path::Path) -> Sym {
    root.file_name().map_or(0, |name| sym(&name.to_string_lossy()))
}

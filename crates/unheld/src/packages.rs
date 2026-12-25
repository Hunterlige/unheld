//! Reads what the checked files import from installed packages, and no more of them than that.

use std::path::PathBuf;

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::config::Config;
use crate::facts::{FileFacts, Node, Types, UNKNOWN, extract};
use crate::parse;
use crate::sym::{Sym, join, path, sym};

/// The files read of packages, and the packages that are imported but not there.
#[derive(Default)]
pub(crate) struct Loaded {
    pub files: Vec<FileFacts>,
    pub missing: Vec<String>,
}

/// More files than the names a program imports lead to, unless code is generated.
const MAX_FILES: usize = 20_000;

/// Finds what `files` import in `directories`, such as a `site-packages`.
pub(crate) fn load(files: &[FileFacts], directories: &[PathBuf], config: &Config) -> Loaded {
    if directories.is_empty() {
        return Loaded::default();
    }
    let installed = Installed::new(directories);
    let own: FxHashSet<&str> = files.iter().map(|file| top_of(&file.module_name)).collect();
    let imported: FxHashSet<&str> = files
        .iter()
        .flat_map(|file| &file.imports)
        .map(|module| top_of(module))
        .filter(|top| !own.contains(top))
        .collect();
    let (found, missing): (Vec<&str>, Vec<&str>) =
        imported.into_iter().partition(|top| installed.tops.contains_key(*top));
    let mut missing: Vec<String> = missing.into_iter().map(str::to_owned).collect();
    missing.sort_unstable();
    if found.is_empty() {
        return Loaded { files: Vec::new(), missing };
    }

    let own = own.into_iter().map(sym).collect();
    let mut search = Search::new(files, own);
    while let Some(wanted) = search.next() {
        let read: Vec<(Sym, Option<FileFacts>)> = wanted
            .into_par_iter()
            .map(|(at, module)| (at, installed.read(&module, config)))
            .collect();
        for (at, file) in read {
            search.add(at, file);
        }
    }
    Loaded { files: search.files, missing }
}

fn top_of(module: &str) -> &str {
    module.split('.').next().unwrap_or("")
}

/// The packages in some directories.
struct Installed {
    /// Where each package is, by its name, those with only its types first.
    tops: FxHashMap<String, SmallVec<[PathBuf; 1]>>,
}

impl Installed {
    fn new(directories: &[PathBuf]) -> Self {
        let mut tops = FxHashMap::<String, SmallVec<[PathBuf; 1]>>::default();
        for directory in directories {
            // One that is not there has no packages.
            for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                let (top, rest) = name.split_once('.').unwrap_or((name, ""));
                // Not `idna-3.10.dist-info`, but `yaml.cpython-314-darwin.so`.
                let is_module = rest.is_empty()
                    || [".py", ".pyi", ".so", ".pyd"].iter().any(|end| name.ends_with(end));
                if !is_module {
                    continue;
                }
                let (top, is_types) =
                    top.strip_suffix("-stubs").map_or((top, false), |top| (top, true));
                let places = tops.entry(top.to_owned()).or_default();
                let place = directory.join(name.split_once('.').map_or(name, |(name, _)| name));
                if places.contains(&place) {
                    continue;
                }
                if is_types {
                    places.insert(0, place);
                } else {
                    places.push(place);
                }
            }
        }
        Installed { tops }
    }

    /// What a module says, if it is there and not compiled.
    fn read(&self, module: &str, config: &Config) -> Option<FileFacts> {
        let mut parts = module.split('.');
        for place in self.tops.get(parts.next()?)? {
            let place = parts.clone().fold(place.clone(), |place, part| place.join(part));
            for (end, is_package) in
                [("/__init__.pyi", true), (".pyi", false), ("/__init__.py", true), (".py", false)]
            {
                let mut file = place.clone().into_os_string();
                file.push(end);
                let Ok(source) = std::fs::read_to_string(&file) else { continue };
                let parsed = parse(&source).ok()?;
                let module = module.to_owned();
                let body = parsed.suite();
                return Some(extract(config, module, is_package, true, body, source.len()));
            }
        }
        None
    }
}

/// Goes from the names the checked files import to what defines them, and from there to what that
/// is written in terms of.
struct Search {
    files: Vec<FileFacts>,
    /// The definitions of each of them.
    defined: Vec<Defined>,
    /// The file of each module that was looked for.
    modules: FxHashMap<Sym, Option<usize>>,
    /// Modules by path, with their names.
    names: FxHashMap<Sym, String>,
    /// The first names of the checked modules.
    own: FxHashSet<Sym>,
    /// Names of attributes and methods that the checked files read.
    read: FxHashSet<Sym>,
    seen: FxHashSet<(Sym, Sym)>,
    /// Names to find, by the module that is not read yet.
    waiting: FxHashMap<Sym, Vec<Sym>>,
    next: Vec<(Sym, Sym)>,
}

/// Where a file defines what, by path.
#[derive(Default)]
struct Defined {
    /// The entries of `FileFacts::classes`.
    classes: FxHashMap<Sym, usize>,
    stands: FxHashMap<Sym, usize>,
    /// The functions of the module or the methods of a class, by the path of either.
    scopes: FxHashMap<Sym, Vec<usize>>,
    globals: FxHashMap<Sym, Vec<usize>>,
    /// Entries of `FileFacts::attrs`, by class.
    attrs: FxHashMap<Sym, Vec<usize>>,
}

impl Defined {
    fn new(file: &FileFacts) -> Self {
        let mut defined = Defined::default();
        for (index, class) in file.classes.iter().enumerate() {
            defined.classes.entry(class.path).or_insert(index);
        }
        for (index, stand) in file.stands.iter().enumerate() {
            defined.stands.entry(stand.path).or_insert(index);
        }
        for (index, scope) in file.scopes.iter().enumerate() {
            if scope.enclosing.is_none() {
                let at = scope.cls.unwrap_or_else(|| join(file.module, scope.name));
                defined.scopes.entry(at).or_default().push(index);
            }
        }
        for (index, global) in file.globals.iter().enumerate() {
            defined.globals.entry(join(file.module, global.name)).or_default().push(index);
        }
        for (index, attr) in file.attrs.iter().enumerate() {
            defined.attrs.entry(attr.cls).or_default().push(index);
        }
        defined
    }
}

/// Methods that Python calls itself.
const CALLED: [&str; 12] = [
    "__aenter__",
    "__aiter__",
    "__anext__",
    "__await__",
    "__call__",
    "__enter__",
    "__getitem__",
    "__iter__",
    "__next__",
    "__aexit__",
    "__exit__",
    "__init__",
];

impl Search {
    fn new(files: &[FileFacts], own: FxHashSet<Sym>) -> Self {
        let mut search = Search {
            files: Vec::new(),
            defined: Vec::new(),
            modules: FxHashMap::default(),
            names: FxHashMap::default(),
            own,
            read: CALLED.iter().map(|name| sym(name)).collect(),
            seen: FxHashSet::default(),
            waiting: FxHashMap::default(),
            next: Vec::new(),
        };
        let wanted: Vec<_> = files
            .par_iter()
            .map(|file| {
                let mut wanted = FxHashSet::<(Sym, Sym)>::default();
                let mut read = FxHashSet::<Sym>::default();
                let known = file.paths.values().filter(|known| known.is_bound);
                wanted.extend(known.map(|known| (known.parent, known.name)));
                for binding in file.bindings.values() {
                    wanted.extend(binding.imported.map(|imported| (binding.origin, imported)));
                }
                // Nodes come after what they are of.
                let mut modules = vec![None; file.nodes.len()];
                for (index, node) in file.nodes.iter().enumerate() {
                    modules[index] = match *node {
                        Node::Name(name) => file.bindings.get(&name).map(|binding| binding.full),
                        Node::Attr(owner, name) => {
                            read.insert(name);
                            let owner = modules.get(owner as usize).copied().flatten();
                            wanted.extend(owner.map(|owner| (owner, name)));
                            owner.map(|owner| join(owner, name))
                        }
                        _ => None,
                    };
                }
                (wanted, read)
            })
            .collect();
        for file in files {
            search.name(&file.imports);
        }
        for (wanted, read) in wanted {
            search.next.extend(wanted);
            search.read.extend(read);
        }
        search
    }

    fn name(&mut self, imports: &[String]) {
        for module in imports {
            self.names.entry(path(module)).or_insert_with(|| module.clone());
        }
    }

    /// The modules to read next, with their names.
    fn next(&mut self) -> Option<Vec<(Sym, String)>> {
        while let Some((module, name)) = self.next.pop() {
            if !self.seen.insert((module, name)) {
                continue;
            }
            match self.modules.get(&module) {
                Some(Some(file)) => self.find(*file, name),
                Some(None) => {}
                None => self.waiting.entry(module).or_default().push(name),
            }
        }
        let names = &self.names;
        let mut wanted: Vec<(Sym, String)> = self
            .waiting
            .keys()
            .filter_map(|module| Some((*module, names.get(module)?.clone())))
            .filter(|(_, module)| !self.own.contains(&sym(top_of(module))))
            .collect();
        // In the same order on each run.
        wanted.sort_unstable_by(|one, other| one.1.cmp(&other.1));
        wanted.truncate(MAX_FILES.saturating_sub(self.files.len()));
        (!wanted.is_empty()).then_some(wanted)
    }

    fn add(&mut self, module: Sym, file: Option<FileFacts>) {
        let waiting = self.waiting.remove(&module).unwrap_or_default();
        let Some(file) = file else {
            self.modules.insert(module, None);
            return;
        };
        self.name(&file.imports);
        self.modules.insert(module, Some(self.files.len()));
        self.defined.push(Defined::new(&file));
        self.files.push(file);
        for name in waiting {
            self.seen.remove(&(module, name));
            self.next.push((module, name));
        }
    }

    /// Asks for what a name of a module is written in terms of.
    fn find(&mut self, index: usize, name: Sym) {
        let (file, defined) = (&self.files[index], &self.defined[index]);
        let at = join(file.module, name);
        let mut wanted = Wanted { file, next: &mut self.next };
        let mut is_defined = false;
        if let Some(class) = defined.classes.get(&at) {
            is_defined = true;
            let class = &file.classes[*class];
            wanted.types(class.bases);
            for scope in defined.scopes.get(&at).into_iter().flatten() {
                let scope = &file.scopes[*scope];
                if self.read.contains(&scope.name) {
                    wanted.returned(scope);
                }
            }
            for attr in defined.attrs.get(&at).into_iter().flatten() {
                let attr = &file.attrs[*attr];
                if self.read.contains(&attr.attr) || class.fields.contains(&attr.attr) {
                    attr.types.into_iter().for_each(|types| wanted.types(types));
                    wanted.node(attr.from.node, 0);
                }
            }
        }
        if let Some(stand) = defined.stands.get(&at) {
            is_defined = true;
            wanted.types(file.stands[*stand].types);
        }
        if !defined.classes.contains_key(&at) {
            for scope in defined.scopes.get(&at).into_iter().flatten() {
                is_defined = true;
                wanted.returned(&file.scopes[*scope]);
            }
        }
        for global in defined.globals.get(&at).into_iter().flatten() {
            is_defined = true;
            let global = &file.globals[*global];
            global.types.into_iter().for_each(|types| wanted.types(types));
            wanted.node(global.from.node, 0);
        }
        if let Some(binding) = file.bindings.get(&name) {
            wanted.next.extend(binding.imported.map(|imported| (binding.origin, imported)));
        } else if !is_defined {
            wanted.next.extend(file.stars.iter().map(|star| (*star, name)));
        }
    }
}

/// Collects the names a definition in a file mentions, each with the module it is in.
struct Wanted<'s> {
    file: &'s FileFacts,
    next: &'s mut Vec<(Sym, Sym)>,
}

impl Wanted<'_> {
    fn returned(&mut self, scope: &crate::facts::Scope) {
        scope.returns.into_iter().for_each(|types| self.types(types));
        scope.returned.iter().for_each(|node| self.node(*node, 0));
    }

    fn types(&mut self, types: Types) {
        for written in self.file.types(types) {
            self.class(written.class);
            for types in &self.file.args[written.args.0 as usize..written.args.1 as usize] {
                self.types(*types);
            }
        }
    }

    fn class(&mut self, path: Sym) {
        if let Some(known) = self.file.paths.get(&path).filter(|known| known.is_bound) {
            self.next.push((known.parent, known.name));
        }
    }

    fn node(&mut self, node: u32, depth: usize) {
        if node == UNKNOWN || depth > 32 {
            return;
        }
        match self.file.nodes[node as usize] {
            Node::Name(name) => match self.file.bindings.get(&name) {
                Some(binding) => {
                    self.next.extend(binding.imported.map(|imported| (binding.origin, imported)));
                }
                None => self.next.push((self.file.module, name)),
            },
            Node::Call(class, func) => {
                self.class(class);
                self.node(func, depth + 1);
            }
            Node::Attr(of, _)
            | Node::Await(of)
            | Node::Item(of)
            | Node::Index(of, _)
            | Node::Part(of, _)
            | Node::List(of)
            | Node::Dict(of)
            | Node::Field(of, _)
            | Node::Matched(_, of) => self.node(of, depth + 1),
            Node::Either(one, other) => {
                self.node(one, depth + 1);
                self.node(other, depth + 1);
            }
            Node::Tuple(start, end) => {
                for item in &self.file.items[start as usize..end as usize] {
                    self.node(*item, depth + 1);
                }
            }
            Node::Cast(types) => self.types(types),
            Node::Super => {}
        }
    }
}

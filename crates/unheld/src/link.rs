//! Puts files together: which functions reach a forbidden call, and which make one while holding.

use std::collections::VecDeque;

use std::sync::OnceLock;

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::config::{Class, Config, Mask, Rule, What};
use crate::facts::{ClassPath, FileFacts, Local, Node, Ref, UNKNOWN};
use crate::sym::{EMPTY, Sym, join, sym};

/// A function by what calls it: a method of a class, a module function, or a nested function.
type Key = u32;
const NO_KEY: Key = u32::MAX;

type TypeSet = SmallVec<[Sym; 2]>;
type Locals = FxHashMap<Sym, TypeSet>;

/// A function, by file and by scope in it.
#[derive(Clone, Copy, Debug)]
struct At {
    file: u32,
    scope: u32,
}

#[derive(Debug)]
pub(crate) struct RawViolation {
    pub rule: usize,
    pub file: usize,
    pub scope: usize,
    pub call: (u32, u32),
    pub held_at: u32,
    pub via: Vec<RawStep>,
}

#[derive(Clone, Debug)]
pub(crate) enum RawStep {
    Function {
        file: usize,
        scope: usize,
    },
    /// The text of a call out of the tree.
    Text {
        file: usize,
        range: (u32, u32),
    },
}

#[derive(Debug, Default)]
pub(crate) struct Linked {
    pub violations: Vec<RawViolation>,
    /// Rule, exception, and whether the function is still defined.
    pub stale: Vec<(usize, String, bool)>,
    pub unknown: Vec<(usize, String, Unknown)>,
    pub coverage: Vec<Coverage>,
}

/// Why a name a rule forbids stands for nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    NotDefined,
    /// A class of the checked files with no async method, which it would forbid.
    NoAsyncMethod,
}

/// What one rule looked at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Blocks and functions that hold the thing.
    pub held: usize,
    /// Calls made while it is held.
    pub calls: usize,
    /// Those of them on a value whose type could not be told.
    pub unresolved: usize,
    /// Names of the rule that nothing in the checked files matches.
    pub unmatched: Vec<String>,
}

struct Tree<'f> {
    files: &'f [FileFacts],
    modules: FxHashMap<Sym, u32>,
    names: ClassNames,
    bases: FxHashMap<Sym, Vec<Sym>>,
    subclasses: FxHashMap<Sym, Vec<Sym>>,
    methods: FxHashMap<(Sym, Sym), Key>,
    /// The classes that define a method of each name, and its key.
    definers: FxHashMap<Sym, Vec<(Sym, Key)>>,
    /// Every class below each one that has any, found when first asked for.
    families: FxHashMap<Sym, OnceLock<FxHashSet<Sym>>>,
    self_attrs: FxHashMap<(Sym, Sym), TypeSet>,
    attrs: FxHashMap<Sym, Attr>,
    /// The key of each scope, by file.
    keys: Vec<Vec<Key>>,
    /// Functions defined in a function, by its file, its scope and their name.
    nested: Vec<FxHashMap<(u32, Sym), Key>>,
    /// The scopes that define each key.
    defined_by: Vec<SmallVec<[At; 1]>>,
    outside: Outside,
}

/// What rules forbid that no function of the tree stands for.
#[derive(Default)]
struct Outside {
    /// Classes any call through which is forbidden.
    classes: FxHashMap<Sym, Mask>,
    /// Classes that may not be called themselves.
    built: FxHashMap<Sym, Mask>,
    /// Methods, by class and name.
    methods: FxHashMap<(Sym, Sym), Mask>,
    /// The classes of `methods`.
    owners: FxHashSet<Sym>,
    /// Functions, by module and name.
    functions: FxHashMap<(Sym, Sym), Mask>,
}

impl Outside {
    fn forbid_method(&mut self, class: Sym, name: Sym, mask: Mask) {
        *self.methods.entry((class, name)).or_default() |= mask;
        self.owners.insert(class);
    }

    fn has_classes(&self) -> bool {
        !self.classes.is_empty() || !self.methods.is_empty()
    }
}

/// An attribute by name alone, whatever class it is on.
#[derive(Debug, Default)]
struct Attr {
    types: TypeSet,
    /// The types each class gives it, if every one of them holds a class that rules name.
    /// None if one does not.
    forbidden: Option<Vec<TypeSet>>,
}

/// Classes by path, following imports.
#[derive(Default)]
struct ClassNames {
    /// The path a class is defined at, by the other paths it is named by.
    moved: FxHashMap<Sym, Sym>,
    /// Classes defined out of the tree.
    foreign: FxHashSet<Sym>,
    /// Classes a rule names alone, by the entry of `Config::forbidden` that does.
    named: FxHashMap<u32, Vec<Sym>>,
}

impl ClassNames {
    fn at(&self, path: Sym) -> Sym {
        self.moved.get(&path).copied().unwrap_or(path)
    }
}

/// Finds the class each path in the files stands for, and puts its own path in their place.
fn resolve_classes(files: &mut [FileFacts], config: &Config) -> ClassNames {
    let mut modules = FxHashMap::default();
    let mut by_name = FxHashMap::<Sym, SmallVec<[Sym; 1]>>::default();
    let mut defined = FxHashSet::default();
    for (index, file) in files.iter().enumerate() {
        modules.insert(file.module, index as u32);
        for class in &file.classes {
            if defined.insert(class.path) {
                by_name.entry(class.name).or_default().push(class.path);
            }
        }
    }
    let imports = Imports { files, modules: &modules, defined: &defined };
    let mut names = ClassNames::default();
    let mut seen = FxHashSet::default();
    for file in files.iter() {
        for (path, known) in &file.paths {
            let is_new = seen.insert((*path, known.is_bound));
            if is_new && !defined.contains(path) {
                let own = imports.class(*path, known).or_else(|| {
                    // Nothing says which class it is, unless only one has its name.
                    let is_lost = !known.is_bound || modules.contains_key(&known.parent);
                    match by_name.get(&known.name).filter(|_| is_lost)?.as_slice() {
                        [only] => Some(*only),
                        _ => None,
                    }
                });
                if let Some(own) = own
                    && own != *path
                {
                    names.moved.insert(*path, own);
                }
            }
            let own = names.at(*path);
            if known.is_class && !defined.contains(&own) {
                names.foreign.insert(own);
            }
        }
    }
    // What a rule names may be a class by a path that no file does.
    for (path, parent, name) in config.forbidden.iter().filter_map(|named| named.class) {
        let known = ClassPath { parent, name, is_bound: true, is_class: true };
        if let Some(own) = imports.class(path, &known)
            && own != path
        {
            names.moved.insert(path, own);
        }
    }
    files.par_iter_mut().for_each(|file| {
        file.types.iter_mut().for_each(|class| *class = names.at(*class));
        for node in &mut file.nodes {
            if let Node::Call(class) = node {
                *class = names.at(*class);
            }
        }
        for local in file.scopes.iter_mut().flat_map(|scope| &mut scope.locals) {
            if let Local::Built(_, class) = local {
                *class = names.at(*class);
            }
        }
    });
    for file in files.iter() {
        for (class, entry) in &file.named {
            let class = names.at(*class);
            let known = names.named.entry(*entry).or_default();
            if !known.contains(&class) {
                known.push(class);
            }
        }
    }
    names
}

/// Follows a name through the modules that import it.
struct Imports<'a> {
    files: &'a [FileFacts],
    modules: &'a FxHashMap<Sym, u32>,
    defined: &'a FxHashSet<Sym>,
}

impl Imports<'_> {
    /// The path of the class where it is defined, or where it is imported from out of the tree.
    fn class(&self, path: Sym, known: &ClassPath) -> Option<Sym> {
        if !known.is_bound {
            return None;
        }
        // The paths to try, each the same name in one more module. A module can import everything
        // from several, and they from it.
        let mut paths: SmallVec<[(Sym, Sym, Sym); 4]> =
            SmallVec::from_slice(&[(path, known.parent, known.name)]);
        let mut next = 0;
        while next < paths.len() {
            let (path, parent, name) = paths[next];
            next += 1;
            if self.defined.contains(&path) {
                return Some(path);
            }
            let Some(file) = self.modules.get(&parent) else {
                // Out of the tree, where it is only known by this path.
                if next > 1 {
                    return Some(path);
                }
                continue;
            };
            let file = &self.files[*file as usize];
            let mut add = |origin: Sym, name: Sym| {
                let path = join(origin, name);
                if !paths.iter().any(|(known, ..)| *known == path) {
                    paths.push((path, origin, name));
                }
            };
            if let Some(binding) = file.bindings.get(&name)
                && let Some(imported) = binding.imported
            {
                add(binding.origin, imported);
            } else {
                file.stars
                    .iter()
                    .filter(|star| self.modules.contains_key(star))
                    .for_each(|star| add(*star, name));
            }
        }
        None
    }
}

fn insert(types: &mut TypeSet, added: &[Sym]) {
    for name in added {
        if !types.contains(name) {
            types.push(*name);
        }
    }
}

impl<'f> Tree<'f> {
    fn new(files: &'f [FileFacts], names: ClassNames) -> Self {
        let mut tree = Tree {
            files,
            modules: FxHashMap::default(),
            names,
            bases: FxHashMap::default(),
            subclasses: FxHashMap::default(),
            methods: FxHashMap::default(),
            definers: FxHashMap::default(),
            families: FxHashMap::default(),
            self_attrs: FxHashMap::default(),
            attrs: FxHashMap::default(),
            keys: Vec::with_capacity(files.len()),
            nested: Vec::with_capacity(files.len()),
            defined_by: Vec::new(),
            outside: Outside::default(),
        };
        for (index, file) in files.iter().enumerate() {
            tree.modules.insert(file.module, index as u32);
            for class in &file.classes {
                let known = tree.bases.entry(class.path).or_default();
                for base in file.types(class.bases) {
                    if *base != class.path && !known.contains(base) {
                        known.push(*base);
                        tree.subclasses.entry(*base).or_default().push(class.path);
                    }
                }
            }
            tree.define(index as u32, file);
        }
        for file in files {
            for attr in &file.attrs {
                let types = attr.types.map_or(&[][..], |types| file.types(types));
                insert(tree.self_attrs.entry((attr.cls, attr.attr)).or_default(), types);
                insert(&mut tree.attrs.entry(attr.attr).or_default().types, types);
            }
        }
        tree.families = tree.subclasses.keys().map(|class| (*class, OnceLock::new())).collect();
        tree
    }

    /// Finds the attributes that hold a class rules name, on whichever class they are.
    fn forbid_attrs(&mut self) {
        if !self.outside.has_classes() {
            return;
        }
        let mut is_named = FxHashMap::<Sym, bool>::default();
        let mut cleared = FxHashSet::default();
        let mut forbidden = FxHashMap::<Sym, Vec<TypeSet>>::default();
        for ((_, attr), types) in &self.self_attrs {
            if types.is_empty() || cleared.contains(attr) {
                continue;
            }
            let holds_one = types.iter().any(|class| {
                *is_named.entry(*class).or_insert_with(|| {
                    self.ancestors(*class).iter().any(|class| {
                        self.outside.classes.contains_key(class)
                            || self.outside.owners.contains(class)
                    })
                })
            });
            if holds_one {
                let known = forbidden.entry(*attr).or_default();
                if !known.contains(types) {
                    known.push(types.clone());
                }
            } else {
                cleared.insert(*attr);
                forbidden.remove(attr);
            }
        }
        for (attr, types) in forbidden {
            if let Some(known) = self.attrs.get_mut(&attr) {
                known.forbidden = Some(types);
            }
        }
    }

    /// The rules that forbid calling a method of a class, if no function of the tree is it.
    fn class_mask(&self, class: Sym, method: Sym, hits: &mut Hits) -> Mask {
        if !self.outside.has_classes() {
            return 0;
        }
        let mut mask = 0;
        let mut classes: TypeSet = SmallVec::from_slice(&[class]);
        let mut next = 0;
        while next < classes.len() {
            let class = classes[next];
            next += 1;
            mask |= self.outside.classes.get(&class).copied().unwrap_or(0);
            if let Some(known) = self.outside.methods.get(&(class, method)) {
                mask |= known;
                hits.push(join(class, method));
            }
            if !self.methods.contains_key(&(class, method))
                && let Some(bases) = self.bases.get(&class)
            {
                insert(&mut classes, bases);
            }
        }
        mask
    }

    /// The definitions a method called on a class may run: its own or the nearest above it, and
    /// those that override it below.
    fn dispatched(&self, class: Sym, name: Sym) -> SmallVec<[Key; 2]> {
        let mut keys = SmallVec::<[Key; 2]>::new();
        let mut above: TypeSet = SmallVec::from_slice(&[class]);
        let mut next = 0;
        while next < above.len() {
            let class = above[next];
            next += 1;
            if let Some(key) = self.methods.get(&(class, name)) {
                keys.push(*key);
            } else if let Some(bases) = self.bases.get(&class) {
                insert(&mut above, bases);
            }
        }
        let own = keys.len();
        if let (Some(family), Some(definers)) = (self.below(class), self.definers.get(&name)) {
            for (below, key) in definers {
                if family.contains(below) && !keys[..own].contains(key) {
                    keys.push(*key);
                }
            }
        }
        keys
    }

    fn define(&mut self, index: u32, file: &FileFacts) {
        let mut keys = Vec::with_capacity(file.scopes.len());
        let mut nested = FxHashMap::default();
        let mut functions = FxHashMap::<Sym, Key>::default();
        for (scope_index, scope) in file.scopes.iter().enumerate() {
            let next = self.defined_by.len() as Key;
            let key = match (scope.enclosing, scope.cls) {
                (Some(enclosing), _) => *nested.entry((enclosing, scope.name)).or_insert(next),
                (None, Some(cls)) => *self.methods.entry((cls, scope.name)).or_insert_with(|| {
                    self.definers.entry(scope.name).or_default().push((cls, next));
                    next
                }),
                (None, None) => *functions.entry(scope.name).or_insert(next),
            };
            if key == next {
                self.defined_by.push(SmallVec::new());
            }
            self.defined_by[key as usize].push(At { file: index, scope: scope_index as u32 });
            keys.push(key);
        }
        self.keys.push(keys);
        self.nested.push(nested);
    }

    fn ancestors(&self, cls: Sym) -> TypeSet {
        let mut found: TypeSet = SmallVec::from_slice(&[cls]);
        let mut next = 0;
        while next < found.len() {
            if let Some(bases) = self.bases.get(&found[next]) {
                insert(&mut found, bases);
            }
            next += 1;
        }
        found
    }

    /// Every class below one, if there is any.
    fn below(&self, class: Sym) -> Option<&FxHashSet<Sym>> {
        let family = self.families.get(&class)?;
        Some(family.get_or_init(|| {
            let mut found = FxHashSet::default();
            let mut next = vec![class];
            while let Some(class) = next.pop() {
                for below in self.subclasses.get(&class).into_iter().flatten() {
                    if found.insert(*below) {
                        next.push(*below);
                    }
                }
            }
            found
        }))
    }

    fn is_in_family(&self, class: Sym, of: Sym) -> bool {
        class == of || self.below(of).is_some_and(|below| below.contains(&class))
    }

    /// The module-level function a name in a file refers to, following imports.
    fn function(&self, mut file: u32, mut name: Sym) -> Key {
        // Longer than any chain of re-exports, and a bound on a cycle of them.
        for _ in 0..64 {
            let facts = &self.files[file as usize];
            if let Some(scope) = facts.functions.get(&name) {
                return self.keys[file as usize][*scope as usize];
            }
            let Some(binding) = facts.bindings.get(&name) else { return NO_KEY };
            let Some(imported) = binding.imported else { return NO_KEY };
            let Some(origin) = self.modules.get(&binding.origin) else { return NO_KEY };
            file = *origin;
            name = imported;
        }
        NO_KEY
    }

    fn scope(&self, at: At) -> &'f crate::facts::Scope {
        &self.files[at.file as usize].scopes[at.scope as usize]
    }
}

/// Methods and functions out of the tree that a rule names and something calls, by path.
type Hits = SmallVec<[Sym; 2]>;

/// What one read reaches.
#[derive(Default)]
struct Reached {
    keys: SmallVec<[Key; 4]>,
    /// The rules that forbid it outright, as a call out of the tree.
    outside: Mask,
    hits: Hits,
}

/// Reads one file, remembering what classes it looks up.
struct Reader<'t, 'f> {
    tree: &'t Tree<'f>,
    index: u32,
    file: &'f FileFacts,
    ancestors: FxHashMap<Sym, TypeSet>,
    /// Keys of a method by the class it is called on.
    calls: FxHashMap<(Sym, Sym), SmallVec<[Key; 2]>>,
}

impl<'t, 'f> Reader<'t, 'f> {
    fn new(tree: &'t Tree<'f>, index: u32) -> Self {
        Reader {
            tree,
            index,
            file: &tree.files[index as usize],
            ancestors: FxHashMap::default(),
            calls: FxHashMap::default(),
        }
    }

    /// The types of the names in a function, which can read those of the one around it.
    fn locals(&self, scope: u32) -> Locals {
        let scope = &self.file.scopes[scope as usize];
        let mut locals = scope.enclosing.map_or_else(Locals::default, |outer| self.locals(outer));
        for param in &scope.params {
            locals.insert(param.name, SmallVec::from_slice(self.file.types(param.types)));
        }
        // Backwards, so that a name annotated twice has the type it was first given.
        for local in scope.locals.iter().rev() {
            match local {
                Local::Annotated(name, types) => {
                    locals.insert(*name, SmallVec::from_slice(self.file.types(*types)));
                }
                Local::Built(name, cls) => insert(locals.entry(*name).or_default(), &[*cls]),
            }
        }
        if let Some(cls) = scope.cls {
            locals.insert(sym("self"), SmallVec::from_slice(&[cls]));
        }
        locals
    }

    fn own_attr(&mut self, cls: Sym, attr: Sym, found: &mut TypeSet) {
        let tree = self.tree;
        let ancestors = self.ancestors.entry(cls).or_insert_with(|| tree.ancestors(cls));
        for ancestor in ancestors.iter() {
            if let Some(types) = tree.self_attrs.get(&(*ancestor, attr)) {
                insert(found, types);
            }
        }
    }

    /// The types of an expression, from only its own function and the classes it is typed by.
    fn known_types(&mut self, node: u32, locals: &Locals) -> TypeSet {
        if node == UNKNOWN {
            return TypeSet::new();
        }
        match self.file.nodes[node as usize] {
            Node::Name(name) => locals.get(&name).cloned().unwrap_or_default(),
            Node::Call(name) => SmallVec::from_slice(&[name]),
            Node::Attr(owner, attr) => {
                let mut found = TypeSet::new();
                if self.tree.attrs.contains_key(&attr) {
                    for cls in self.known_types(owner, locals) {
                        self.own_attr(cls, attr, &mut found);
                    }
                }
                found
            }
        }
    }

    /// The types of an expression, taking an attribute's from any class where need be.
    fn possible_types(&mut self, node: u32, cls: Option<Sym>, locals: &Locals) -> TypeSet {
        let Node::Attr(owner, attr) = self.file.nodes[node as usize] else {
            return self.known_types(node, locals);
        };
        let Some(anywhere) = self.tree.attrs.get(&attr) else { return TypeSet::new() };
        if self.is_foreign(owner, locals) {
            return self.known_types(node, locals);
        }
        if let (Some(cls), true) = (cls, self.is_self(owner)) {
            let mut found = TypeSet::new();
            self.own_attr(cls, attr, &mut found);
            if !found.is_empty() {
                return found;
            }
        }
        anywhere.types.clone()
    }

    fn is_self(&self, node: u32) -> bool {
        node != UNKNOWN
            && matches!(self.file.nodes[node as usize], Node::Name(name) if name == sym("self"))
    }

    /// Whether a value is surely of classes out of the tree, whose attributes are not known.
    fn is_foreign(&mut self, node: u32, locals: &Locals) -> bool {
        let types = self.known_types(node, locals);
        !types.is_empty() && types.iter().all(|class| self.tree.names.foreign.contains(class))
    }

    /// Whether a class the value is known to have sets the attribute, to something untyped if the
    /// attribute has no known type.
    fn sets_attr(&mut self, owner: u32, attr: Sym, locals: &Locals) -> bool {
        let tree = self.tree;
        self.known_types(owner, locals).into_iter().any(|cls| {
            let ancestors = self.ancestors.entry(cls).or_insert_with(|| tree.ancestors(cls));
            ancestors.iter().any(|ancestor| tree.self_attrs.contains_key(&(*ancestor, attr)))
        })
    }

    /// The rules that forbid calling a method of a value, or a call through what the value is an
    /// attribute of.
    fn outside(&mut self, mut node: u32, method: Sym, locals: &Locals, hits: &mut Hits) -> Mask {
        let tree = self.tree;
        let mut mask = 0;
        let mut called = method;
        while node != UNKNOWN {
            let types = self.known_types(node, locals);
            for class in &types {
                mask |= tree.class_mask(*class, called, hits);
            }
            let Node::Attr(owner, attr) = self.file.nodes[node as usize] else { break };
            if types.is_empty()
                && let Some(known) = tree.attrs.get(&attr).and_then(|attr| attr.forbidden.as_ref())
                && !self.sets_attr(owner, attr, locals)
                && !self.is_foreign(owner, locals)
            {
                let mut found = Hits::new();
                let anywhere = known.iter().fold(Mask::MAX, |mask, types| {
                    mask & types
                        .iter()
                        .fold(0, |mask, class| mask | tree.class_mask(*class, called, &mut found))
                });
                if anywhere != 0 {
                    mask |= anywhere;
                    hits.extend(found);
                }
            }
            node = owner;
            // Only what forbids every call through a class reaches past its own methods.
            called = EMPTY;
        }
        mask
    }

    /// The path of what a dotted name stands for, if an import binds its first part.
    fn imported_path(&self, node: u32, locals: &Locals) -> Option<Sym> {
        match self.file.nodes[node as usize] {
            Node::Name(name) if !locals.contains_key(&name) => {
                self.file.bindings.get(&name).map(|binding| binding.full)
            }
            Node::Attr(owner, attr) if owner != UNKNOWN => {
                Some(join(self.imported_path(owner, locals)?, attr))
            }
            _ => None,
        }
    }

    fn method(&mut self, cls: Sym, name: Sym) -> &[Key] {
        let tree = self.tree;
        self.calls.entry((cls, name)).or_insert_with(|| tree.dispatched(cls, name))
    }

    fn reached(&mut self, read: &Ref, scope: u32, locals: &Locals) -> Reached {
        let mut reached = Reached::default();
        let tree = self.tree;
        match self.file.nodes[read.node as usize] {
            Node::Attr(owner, attr) => {
                if owner == UNKNOWN {
                    return reached;
                }
                if tree.definers.contains_key(&attr) {
                    let cls = self.file.scopes[scope as usize].cls;
                    for typed in self.possible_types(owner, cls, locals) {
                        reached.keys.extend_from_slice(self.method(typed, attr));
                    }
                }
                if read.called && tree.outside.has_classes() {
                    reached.outside |= self.outside(owner, attr, locals, &mut reached.hits);
                }
                if let Some(origin) = self.imported_path(owner, locals) {
                    if read.called {
                        self.outside_function(origin, attr, &mut reached);
                    }
                    if let Some(origin) = tree.modules.get(&origin) {
                        let key = tree.function(*origin, attr);
                        if key != NO_KEY {
                            reached.keys.push(key);
                        }
                    }
                }
            }
            Node::Name(name) => {
                if let Some(key) = self.nested(scope, name) {
                    reached.keys.push(key);
                } else if !locals.contains_key(&name) {
                    let key = tree.function(self.index, name);
                    if key != NO_KEY {
                        reached.keys.push(key);
                    }
                    if read.called
                        && let Some(binding) = self.file.bindings.get(&name)
                        && let Some(imported) = binding.imported
                    {
                        self.outside_function(binding.origin, imported, &mut reached);
                    }
                }
            }
            _ => {}
        }
        if read.idle && read.spawned {
            reached.outside = 0;
        }
        if read.idle || read.value {
            reached.keys.retain(|key| {
                tree.defined_by[*key as usize].iter().any(|at| {
                    let scope = tree.scope(*at);
                    scope.is_property || (read.called && !scope.is_async)
                })
            });
        }
        reached
    }

    /// The function of this name defined in a function or in one around it.
    fn nested(&self, scope: u32, name: Sym) -> Option<Key> {
        let nested = &self.tree.nested[self.index as usize];
        let mut around = (!nested.is_empty()).then_some(scope);
        while let Some(scope) = around {
            if let Some(key) = nested.get(&(scope, name)) {
                return Some(*key);
            }
            let scope = &self.file.scopes[scope as usize];
            if scope.params.iter().any(|param| param.name == name) {
                return None;
            }
            around = scope.enclosing;
        }
        None
    }

    /// Adds the rules that forbid calling `owner.name`, a function of a module, a method of a class
    /// or a class itself.
    fn outside_function(&self, owner: Sym, name: Sym, reached: &mut Reached) {
        let outside = &self.tree.outside;
        if let Some(mask) = outside.functions.get(&(owner, name)) {
            reached.outside |= mask;
            reached.hits.push(join(owner, name));
        }
        let names = &self.tree.names;
        if !outside.built.is_empty() {
            let class = names.at(join(owner, name));
            reached.outside |= outside.built.get(&class).copied().unwrap_or(0);
        }
        if outside.has_classes() {
            reached.outside |= self.tree.class_mask(names.at(owner), name, &mut reached.hits);
        }
    }

    /// Whether nothing says what a call is made on.
    fn is_unresolved(&mut self, read: &Ref, locals: &Locals) -> bool {
        match self.file.nodes[read.node as usize] {
            Node::Attr(owner, _) => {
                owner == UNKNOWN
                    || self.imported_path(owner, locals).is_none()
                        && !self.known_types(owner, locals).iter().any(|class| {
                            self.tree.bases.contains_key(class)
                                || self.tree.names.foreign.contains(class)
                        })
            }
            Node::Name(name) => locals.contains_key(&name),
            Node::Call(_) => false,
        }
    }
}

/// What a function's body reaches.
struct Edges {
    at: At,
    keys: Vec<Key>,
    outside: Mask,
    hits: Hits,
}

pub(crate) fn link(files: &mut [FileFacts], config: &Config, rules: &[Rule]) -> Linked {
    let names = resolve_classes(files, config);
    let files = &*files;
    let mut tree = Tree::new(files, names);
    let mut linked = Linked::default();
    let mut seeds = vec![Vec::<Key>::new(); rules.len()];
    let called = forbid(&mut tree, config, &mut seeds, &mut linked);
    tree.forbid_attrs();
    let tree = tree;

    let edges: Vec<Edges> = (0..files.len() as u32)
        .into_par_iter()
        .flat_map_iter(|index| {
            let mut reader = Reader::new(&tree, index);
            (0..reader.file.scopes.len() as u32)
                .map(|scope| {
                    let locals = reader.locals(scope);
                    let mut edges = Edges {
                        at: At { file: index, scope },
                        keys: Vec::new(),
                        outside: 0,
                        hits: Hits::new(),
                    };
                    let range = reader.file.scopes[scope as usize].refs;
                    for read in reader.file.refs(scope, range) {
                        let reached = reader.reached(read, scope, &locals);
                        edges.keys.extend_from_slice(&reached.keys);
                        edges.outside |= reached.outside;
                        edges.hits.extend(reached.hits);
                    }
                    edges.keys.sort_unstable();
                    edges.keys.dedup();
                    edges
                })
                .collect::<Vec<_>>()
        })
        .collect();

    let dependents = Dependents::new(&edges, tree.defined_by.len());
    let per_rule: Vec<Linked> = rules
        .par_iter()
        .enumerate()
        .map(|(index, rule)| check(&tree, &dependents, &edges, index, rule, &seeds[index]))
        .collect();
    for mut one in per_rule {
        linked.violations.append(&mut one.violations);
        linked.stale.append(&mut one.stale);
        linked.coverage.append(&mut one.coverage);
    }
    let hits: FxHashSet<Sym> = edges.iter().flat_map(|edge| &edge.hits).copied().collect();
    for (entry, path) in called {
        if !hits.contains(&path) {
            let named = &config.forbidden[entry];
            linked.coverage[named.rule].unmatched.push(named.written.clone());
        }
    }
    linked
}

/// Finds what each name a rule forbids stands for: functions of the tree, or calls out of it.
///
/// Returns the entries of `Config::forbidden` that stand only for one function or method out of the
/// tree, with its path.
fn forbid(
    tree: &mut Tree<'_>,
    config: &Config,
    seeds: &mut [Vec<Key>],
    linked: &mut Linked,
) -> Vec<(usize, Sym)> {
    let files = tree.files;
    let tops: FxHashSet<Sym> = files.iter().map(|file| file.top).collect();
    let mut called = Vec::new();
    for (entry, named) in config.forbidden.iter().enumerate() {
        let bit = 1 << named.rule;
        let seeds = &mut seeds[named.rule];
        let before = seeds.len();
        // The classes it names, or the class at the path it names, and the method of them.
        let every: Vec<Sym> = tree.names.named.get(&(entry as u32)).cloned().unwrap_or_default();
        let (classes, what) = match named.what {
            What::Class(Class::Named) | What::EveryMethod(Class::Named) => (every, named.what),
            What::Method(Class::Named, _) => (every, named.what),
            What::Class(Class::At(path)) | What::EveryMethod(Class::At(path)) => {
                (vec![tree.names.at(path)], named.what)
            }
            What::Method(Class::At(path), _) => (vec![path], named.what),
            What::Member { owner, name } => {
                let path = tree.names.at(join(owner, name));
                let class = tree.names.at(owner);
                if tree.bases.contains_key(&path) {
                    (vec![path], What::Class(Class::At(path)))
                } else if tree.bases.contains_key(&class) {
                    (vec![class], What::Method(Class::At(class), name))
                } else if let Some(module) = tree.modules.get(&owner).copied() {
                    let key = tree.function(module, name);
                    if key != NO_KEY {
                        seeds.push(key);
                    } else if let Some(binding) = files[module as usize].bindings.get(&name)
                        && let Some(imported) = binding.imported
                        && !tree.modules.contains_key(&binding.origin)
                    {
                        let from = (binding.origin, imported);
                        *tree.outside.functions.entry(from).or_default() |= bit;
                    } else {
                        let unknown = (named.rule, named.written.clone(), Unknown::NotDefined);
                        linked.unknown.push(unknown);
                    }
                    continue;
                } else if tops.contains(&named.top) {
                    linked.unknown.push((named.rule, named.written.clone(), Unknown::NotDefined));
                    continue;
                } else {
                    *tree.outside.functions.entry((owner, name)).or_default() |= bit;
                    tree.outside.forbid_method(owner, name, bit);
                    called.push((entry, join(owner, name)));
                    continue;
                }
            }
        };
        let mut is_outside = false;
        let mut unknown = None;
        for class in classes.iter().copied() {
            let is_defined = tree.bases.contains_key(&class);
            match what {
                What::Class(at) if !is_defined || named.is_glob => {
                    is_outside = true;
                    *tree.outside.classes.entry(class).or_default() |= bit;
                    if let Class::At(_) = at {
                        *tree.outside.built.entry(class).or_default() |= bit;
                    }
                }
                What::Class(_) => {
                    let before = seeds.len();
                    leaving(tree, class, seeds);
                    if seeds.len() == before {
                        unknown = Some(Unknown::NoAsyncMethod);
                    }
                }
                What::EveryMethod(_) => {
                    is_outside = true;
                    *tree.outside.classes.entry(class).or_default() |= bit;
                    if is_defined {
                        for ((cls, _), key) in &tree.methods {
                            let at = tree.defined_by[*key as usize][0];
                            if tree.is_in_family(*cls, class) && !tree.scope(at).is_dunder {
                                seeds.push(*key);
                            }
                        }
                    }
                }
                What::Method(_, name) if tree.methods.contains_key(&(class, name)) => {
                    seeds.extend(tree.dispatched(class, name));
                }
                What::Method(_, name) => {
                    let is_inherited = tree.ancestors(class).iter().any(|above| {
                        !tree.bases.contains_key(above)
                            || tree.methods.contains_key(&(*above, name))
                    });
                    if is_inherited {
                        is_outside = true;
                        tree.outside.forbid_method(class, name, bit);
                        if let ([_], false) = (classes.as_slice(), is_defined) {
                            called.push((entry, join(class, name)));
                        }
                    } else {
                        unknown = Some(Unknown::NotDefined);
                    }
                }
                What::Member { .. } => {}
            }
        }
        let is_known =
            |class: &Sym| tree.bases.contains_key(class) || tree.names.foreign.contains(class);
        if seeds.len() > before {
            continue;
        }
        match unknown {
            // A glob names whatever there is.
            Some(_) if named.is_glob => {}
            Some(why) if !is_outside => {
                linked.unknown.push((named.rule, named.written.clone(), why));
            }
            _ if !classes.iter().any(is_known) => {
                if matches!(what, What::Class(Class::At(_)) | What::EveryMethod(Class::At(_)))
                    && tops.contains(&named.top)
                {
                    linked.unknown.push((named.rule, named.written.clone(), Unknown::NotDefined));
                } else {
                    // No file names it, so nothing can call it.
                    called.push((entry, EMPTY));
                }
            }
            _ => {}
        }
    }
    for keys in seeds {
        keys.sort_unstable();
        keys.dedup();
    }
    called
}

/// Finds the methods through which a class of the tree leaves.
///
/// An abstract class leaves through its abstract methods, since what else it does is written in
/// terms of them; any other class through its own async methods and its subclasses'.
fn leaving(tree: &Tree<'_>, class: Sym, seeds: &mut Vec<Key>) {
    let scopes = |key: Key| tree.defined_by[key as usize].iter().map(|at| tree.scope(*at));
    let is_abstract = tree
        .methods
        .iter()
        .any(|((cls, _), key)| *cls == class && scopes(*key).any(|scope| scope.is_abstract));
    for ((cls, name), key) in &tree.methods {
        let is_kin = if is_abstract { *cls == class } else { tree.is_in_family(*cls, class) };
        let leaves = is_kin
            && scopes(*key).any(|scope| scope.is_async && (scope.is_abstract || !is_abstract));
        if leaves && is_abstract {
            seeds.extend(tree.dispatched(*cls, *name));
        } else if leaves {
            seeds.push(*key);
        }
    }
}

/// The functions that read each key, packed into one list.
struct Dependents {
    starts: Vec<u32>,
    edges: Vec<u32>,
}

impl Dependents {
    fn new(edges: &[Edges], keys: usize) -> Self {
        let mut starts = vec![0u32; keys + 1];
        for key in edges.iter().flat_map(|edge| &edge.keys) {
            starts[*key as usize + 1] += 1;
        }
        for index in 0..keys {
            starts[index + 1] += starts[index];
        }
        let mut next = starts.clone();
        let mut packed = vec![0u32; starts[keys] as usize];
        for (index, edge) in edges.iter().enumerate() {
            for key in &edge.keys {
                packed[next[*key as usize] as usize] = index as u32;
                next[*key as usize] += 1;
            }
        }
        Dependents { starts, edges: packed }
    }

    fn of(&self, key: Key) -> &[u32] {
        let key = key as usize;
        &self.edges[self.starts[key] as usize..self.starts[key + 1] as usize]
    }
}

/// How a function reaches a forbidden call.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reach {
    No,
    /// The rule names it.
    Named,
    /// The body with these edges makes a call out of the tree.
    Outside(u32),
    /// The body with these edges calls another function that does.
    Through(u32, Key),
}

struct Reaches {
    how: Vec<Reach>,
    /// How many functions the call goes through.
    steps: Vec<u32>,
}

fn check(
    tree: &Tree<'_>,
    dependents: &Dependents,
    edges: &[Edges],
    rule_index: usize,
    rule: &Rule,
    seeds: &[Key],
) -> Linked {
    let bit = 1 << rule_index;
    let mut excepted = FxHashMap::<(u32, u32), usize>::default();
    let mut exceptions = vec![(false, false); rule.exceptions.len()];
    for (index, name) in rule.exceptions.iter().enumerate() {
        for (file_index, file) in tree.files.iter().enumerate() {
            let Some(qualname) =
                name.strip_prefix(&file.module_name).and_then(|rest| rest.strip_prefix('.'))
            else {
                continue;
            };
            for (scope_index, scope) in file.scopes.iter().enumerate() {
                if scope.qualname == qualname {
                    excepted.insert((file_index as u32, scope_index as u32), index);
                    exceptions[index].0 = true;
                }
            }
        }
    }
    let is_excepted = |at: At| excepted.get(&(at.file, at.scope)).copied();
    let key_of = |at: At| tree.keys[at.file as usize][at.scope as usize];

    // Exceptions that keep a call from being followed, with the function they are for.
    let mut blocked = Vec::<(usize, Key)>::new();
    let size = tree.defined_by.len();
    let mut reach = Reaches { how: vec![Reach::No; size], steps: vec![0; size] };
    let mut to_visit = VecDeque::new();
    for key in seeds {
        match tree.defined_by[*key as usize].iter().find_map(|at| is_excepted(*at)) {
            Some(exception) => blocked.push((exception, *key)),
            None => {
                reach.how[*key as usize] = Reach::Named;
                to_visit.push_back(*key);
            }
        }
    }
    for (index, edge) in edges.iter().enumerate() {
        if edge.outside & bit != 0 {
            let key = key_of(edge.at);
            if let Some(exception) = is_excepted(edge.at) {
                blocked.push((exception, key));
            } else if reach.how[key as usize] == Reach::No {
                reach.how[key as usize] = Reach::Outside(index as u32);
                to_visit.push_back(key);
            }
        }
    }
    while let Some(key) = to_visit.pop_front() {
        for index in dependents.of(key) {
            let at = edges[*index as usize].at;
            let dependent = key_of(at);
            if let Some(exception) = is_excepted(at) {
                blocked.push((exception, dependent));
            } else if reach.how[dependent as usize] == Reach::No {
                reach.how[dependent as usize] = Reach::Through(*index, key);
                reach.steps[dependent as usize] = reach.steps[key as usize] + 1;
                to_visit.push_back(dependent);
            }
        }
    }
    blocked.sort_unstable();
    blocked.dedup();
    // For each of those exceptions, the functions that would reach a forbidden call without it.
    let mut spared = FxHashMap::<Key, SmallVec<[usize; 1]>>::default();
    for (exception, key) in blocked {
        let mut to_visit = vec![key];
        while let Some(key) = to_visit.pop() {
            let known = spared.entry(key).or_default();
            if !known.contains(&exception) {
                known.push(exception);
                let callers = dependents.of(key).iter();
                to_visit.extend(callers.map(|index| key_of(edges[*index as usize].at)));
            }
        }
    }

    #[derive(Default)]
    struct Found {
        violations: Vec<(RawViolation, Option<usize>)>,
        needed: Vec<usize>,
        coverage: Coverage,
    }
    let found: Vec<Found> = edges
        .par_iter()
        .filter(|edge| tree.scope(edge.at).holds.iter().any(|hold| hold.mask & bit != 0))
        .map(|edge| {
            let at = edge.at;
            let mut found = Found::default();
            let mut holds: Vec<_> =
                tree.scope(at).holds.iter().filter(|hold| hold.mask & bit != 0).collect();
            found.coverage.held = holds.len();
            // The outermost first, since it is held the longest.
            holds.sort_by_key(|hold| (hold.refs.0, std::cmp::Reverse(hold.refs.1), hold.at));
            let mut reader = Reader::new(tree, at.file);
            let locals = reader.locals(at.scope);
            let mut seen = FxHashSet::default();
            for hold in holds {
                for read in reader.file.refs(at.scope, hold.refs) {
                    if !seen.insert((read.node, read.start, read.end)) {
                        continue;
                    }
                    let reached = reader.reached(read, at.scope, &locals);
                    for key in &reached.keys {
                        found.needed.extend(spared.get(key).into_iter().flatten());
                    }
                    if read.called {
                        found.coverage.calls += 1;
                        let is_lost = reached.keys.is_empty()
                            && reached.outside == 0
                            && reader.is_unresolved(read, &locals);
                        found.coverage.unresolved += usize::from(is_lost);
                    }
                    let nearest = reached
                        .keys
                        .iter()
                        .filter(|key| reach.how[**key as usize] != Reach::No)
                        .min_by_key(|key| reach.steps[**key as usize]);
                    let via = if reached.outside & bit != 0 {
                        Vec::new()
                    } else if let Some(key) = nearest {
                        path(tree, edges, &reach, *key, bit)
                    } else {
                        continue;
                    };
                    let violation = RawViolation {
                        rule: rule_index,
                        file: at.file as usize,
                        scope: at.scope as usize,
                        call: (read.start, read.end),
                        held_at: hold.at,
                        via,
                    };
                    found.violations.push((violation, is_excepted(at)));
                }
            }
            found
        })
        .collect();

    let mut linked = Linked::default();
    let mut coverage = Coverage::default();
    for one in found {
        coverage.held += one.coverage.held;
        coverage.calls += one.coverage.calls;
        coverage.unresolved += one.coverage.unresolved;
        for index in one.needed {
            exceptions[index].1 = true;
        }
        for (violation, exception) in one.violations {
            match exception {
                Some(index) => exceptions[index].1 = true,
                None => linked.violations.push(violation),
            }
        }
    }
    linked.coverage.push(coverage);
    for (name, (defined, is_needed)) in rule.exceptions.iter().zip(exceptions) {
        if !is_needed {
            linked.stale.push((rule_index, name.clone(), defined));
        }
    }
    linked
}

/// The functions from `key` to the forbidden call, which comes last.
fn path(
    tree: &Tree<'_>,
    edges: &[Edges],
    reach: &Reaches,
    mut key: Key,
    bit: Mask,
) -> Vec<RawStep> {
    let mut steps = Vec::new();
    let step = |at: At| RawStep::Function { file: at.file as usize, scope: at.scope as usize };
    loop {
        match reach.how[key as usize] {
            Reach::Through(edge, next) => {
                steps.push(step(edges[edge as usize].at));
                key = next;
            }
            Reach::Outside(edge) => {
                let at = edges[edge as usize].at;
                steps.push(step(at));
                let mut reader = Reader::new(tree, at.file);
                let locals = reader.locals(at.scope);
                let range = tree.scope(at).refs;
                let call = reader
                    .file
                    .refs(at.scope, range)
                    .find(|read| reader.reached(read, at.scope, &locals).outside & bit != 0);
                if let Some(call) = call {
                    let range = (call.start, call.end);
                    steps.push(RawStep::Text { file: at.file as usize, range });
                }
                return steps;
            }
            Reach::No | Reach::Named => {
                steps.push(step(tree.defined_by[key as usize][0]));
                return steps;
            }
        }
    }
}

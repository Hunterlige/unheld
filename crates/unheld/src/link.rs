//! Puts files together: which functions reach a forbidden call, and which make one while holding.

use std::collections::VecDeque;

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::config::{Config, Mask, Rule};
use crate::facts::{FileFacts, Local, Node, Ref, UNKNOWN};
use crate::sym::{Sym, sym};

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
    pub via: Vec<Step>,
}

#[derive(Clone, Debug)]
pub(crate) enum Step {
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
    /// Rule and the name it lists.
    pub unknown: Vec<(usize, String)>,
}

struct Tree<'f> {
    files: &'f [FileFacts],
    modules: FxHashMap<Sym, u32>,
    bases: FxHashMap<Sym, Vec<Sym>>,
    subclasses: FxHashMap<Sym, Vec<Sym>>,
    methods: FxHashMap<(Sym, Sym), Key>,
    method_names: FxHashSet<Sym>,
    self_attrs: FxHashMap<(Sym, Sym), TypeSet>,
    attrs: FxHashMap<Sym, Attr>,
    /// The key of each scope, by file.
    keys: Vec<Vec<Key>>,
    /// Functions defined in a function, by its file, its scope and their name.
    nested: Vec<FxHashMap<(u32, Sym), Key>>,
    /// The scopes that define each key.
    defined_by: Vec<SmallVec<[At; 1]>>,
    /// Classes outside the tree any call through which is forbidden, with the rules that say so.
    outside: FxHashMap<Sym, Mask>,
    /// Functions outside the tree, by module and name.
    outside_functions: FxHashMap<(Sym, Sym), Mask>,
}

/// An attribute by name alone, whatever class it is on.
#[derive(Debug, Default)]
struct Attr {
    types: TypeSet,
    /// The rules that forbid calls through it whichever class it is on, by every type it is given.
    outside: Option<Mask>,
}

fn insert(types: &mut TypeSet, added: &[Sym]) {
    for name in added {
        if !types.contains(name) {
            types.push(*name);
        }
    }
}

impl<'f> Tree<'f> {
    fn new(files: &'f [FileFacts], config: &Config) -> Self {
        let mut tree = Tree {
            files,
            modules: FxHashMap::default(),
            bases: FxHashMap::default(),
            subclasses: FxHashMap::default(),
            methods: FxHashMap::default(),
            method_names: FxHashSet::default(),
            self_attrs: FxHashMap::default(),
            attrs: FxHashMap::default(),
            keys: Vec::with_capacity(files.len()),
            nested: Vec::with_capacity(files.len()),
            defined_by: Vec::new(),
            outside: FxHashMap::default(),
            outside_functions: FxHashMap::default(),
        };
        for (index, file) in files.iter().enumerate() {
            tree.modules.insert(file.module, index as u32);
            for (name, bases) in &file.classes {
                let known = tree.bases.entry(*name).or_default();
                for base in file.types(*bases) {
                    if !known.contains(base) {
                        known.push(*base);
                        tree.subclasses.entry(*base).or_default().push(*name);
                    }
                }
            }
            for (name, mask) in &file.class_masks {
                *tree.outside.entry(*name).or_default() |= mask;
            }
            tree.define(index as u32, file);
        }
        for (name, mask) in &config.classes.exact {
            if !tree.bases.contains_key(name) {
                *tree.outside.entry(*name).or_default() |= mask;
            }
        }
        for file in files {
            for attr in &file.attrs {
                let types = attr.types.map_or(&[][..], |types| file.types(types));
                insert(tree.self_attrs.entry((attr.cls, attr.attr)).or_default(), types);
                insert(&mut tree.attrs.entry(attr.attr).or_default().types, types);
            }
        }
        for ((_, attr), types) in &tree.self_attrs {
            if types.is_empty() {
                continue;
            }
            let mask = outside_mask(&tree.outside, types);
            if let Some(known) = tree.attrs.get_mut(attr) {
                known.outside = Some(known.outside.map_or(mask, |outside| outside & mask));
            }
        }
        tree
    }

    fn define(&mut self, index: u32, file: &FileFacts) {
        let mut keys = Vec::with_capacity(file.scopes.len());
        let mut nested = FxHashMap::default();
        let mut functions = FxHashMap::<Sym, Key>::default();
        for (scope_index, scope) in file.scopes.iter().enumerate() {
            let next = self.defined_by.len() as Key;
            let key = match (scope.enclosing, scope.cls) {
                (Some(enclosing), _) => *nested.entry((enclosing, scope.name)).or_insert(next),
                (None, Some(cls)) => {
                    self.method_names.insert(scope.name);
                    *self.methods.entry((cls, scope.name)).or_insert(next)
                }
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

    fn descendants(&self, cls: Sym) -> TypeSet {
        let mut found: TypeSet = SmallVec::from_slice(&[cls]);
        let mut next = 0;
        while next < found.len() {
            if let Some(subclasses) = self.subclasses.get(&found[next]) {
                insert(&mut found, subclasses);
            }
            next += 1;
        }
        found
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

fn outside_mask(outside: &FxHashMap<Sym, Mask>, types: &[Sym]) -> Mask {
    types.iter().fold(0, |mask, name| mask | outside.get(name).copied().unwrap_or(0))
}

/// What one read reaches.
#[derive(Default)]
struct Reached {
    keys: SmallVec<[Key; 4]>,
    /// The rules that forbid it outright, as a call out of the tree.
    outside: Mask,
}

/// Reads one file, remembering what classes it looks up.
struct Reader<'t, 'f> {
    tree: &'t Tree<'f>,
    index: u32,
    file: &'f FileFacts,
    ancestors: FxHashMap<Sym, TypeSet>,
    families: FxHashMap<Sym, TypeSet>,
    /// Keys of a method by the class it is called on, bases and subclasses included.
    calls: FxHashMap<(Sym, Sym), SmallVec<[Key; 2]>>,
}

impl<'t, 'f> Reader<'t, 'f> {
    fn new(tree: &'t Tree<'f>, index: u32) -> Self {
        Reader {
            tree,
            index,
            file: &tree.files[index as usize],
            ancestors: FxHashMap::default(),
            families: FxHashMap::default(),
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

    /// Whether a class the value is known to have sets the attribute, to something untyped if the
    /// attribute has no known type.
    fn sets_attr(&mut self, owner: u32, attr: Sym, locals: &Locals) -> bool {
        let tree = self.tree;
        self.known_types(owner, locals).into_iter().any(|cls| {
            let ancestors = self.ancestors.entry(cls).or_insert_with(|| tree.ancestors(cls));
            ancestors.iter().any(|ancestor| tree.self_attrs.contains_key(&(*ancestor, attr)))
        })
    }

    /// The rules that forbid a call through a value, or through what it is an attribute of.
    fn outside(&mut self, mut node: u32, locals: &Locals) -> Mask {
        let mut mask = 0;
        while node != UNKNOWN {
            let types = self.known_types(node, locals);
            mask |= outside_mask(&self.tree.outside, &types);
            let Node::Attr(owner, attr) = self.file.nodes[node as usize] else { break };
            if types.is_empty()
                && let Some(anywhere) = self.tree.attrs.get(&attr).and_then(|attr| attr.outside)
                && anywhere & !mask != 0
                && !self.sets_attr(owner, attr, locals)
            {
                mask |= anywhere;
            }
            node = owner;
        }
        mask
    }

    fn method(&mut self, cls: Sym, name: Sym) -> &[Key] {
        let tree = self.tree;
        let families = &mut self.families;
        self.calls.entry((cls, name)).or_insert_with(|| {
            families
                .entry(cls)
                .or_insert_with(|| {
                    let mut family = tree.ancestors(cls);
                    insert(&mut family, &tree.descendants(cls));
                    family
                })
                .iter()
                .filter_map(|member| tree.methods.get(&(*member, name)).copied())
                .collect()
        })
    }

    fn reached(&mut self, read: &Ref, scope: u32, locals: &Locals) -> Reached {
        let mut reached = Reached::default();
        let tree = self.tree;
        match self.file.nodes[read.node as usize] {
            Node::Attr(owner, attr) => {
                if owner == UNKNOWN {
                    return reached;
                }
                if tree.method_names.contains(&attr) {
                    let cls = self.file.scopes[scope as usize].cls;
                    for typed in self.possible_types(owner, cls, locals) {
                        reached.keys.extend_from_slice(self.method(typed, attr));
                    }
                }
                if read.called && !tree.outside.is_empty() {
                    reached.outside |= self.outside(owner, locals);
                }
                if let Node::Name(module) = self.file.nodes[owner as usize]
                    && let Some(binding) = self.file.bindings.get(&module)
                    && !locals.contains_key(&module)
                {
                    if read.called {
                        reached.outside |= self.outside_function(binding.full, attr);
                    }
                    if let Some(origin) = tree.modules.get(&binding.full) {
                        let key = tree.function(*origin, attr);
                        if key != NO_KEY {
                            reached.keys.push(key);
                        }
                    }
                }
            }
            Node::Name(name) if !locals.contains_key(&name) => {
                let key = tree.function(self.index, name);
                if key != NO_KEY {
                    reached.keys.push(key);
                }
                if read.called
                    && let Some(binding) = self.file.bindings.get(&name)
                    && let Some(imported) = binding.imported
                {
                    reached.outside |= self.outside_function(binding.origin, imported);
                }
                let nested = &tree.nested[self.index as usize];
                let mut around = Some(scope);
                while let Some(enclosing) = around.filter(|_| !nested.is_empty()) {
                    reached.keys.extend(nested.get(&(enclosing, name)).copied());
                    around = self.file.scopes[enclosing as usize].enclosing;
                }
            }
            _ => {}
        }
        if read.idle {
            reached.keys.retain(|key| {
                tree.defined_by[*key as usize].iter().any(|at| {
                    let scope = tree.scope(*at);
                    scope.is_property || (read.called && !scope.is_async)
                })
            });
        }
        reached
    }

    fn outside_function(&self, module: Sym, name: Sym) -> Mask {
        self.tree.outside_functions.get(&(module, name)).copied().unwrap_or(0)
    }
}

/// What a function's body reaches.
struct Edges {
    at: At,
    keys: Vec<Key>,
    outside: Mask,
}

pub(crate) fn link(files: &[FileFacts], config: &Config, rules: &[Rule]) -> Linked {
    let mut tree = Tree::new(files, config);
    let mut linked = Linked::default();
    let mut seeds = vec![Vec::<Key>::new(); rules.len()];
    named_functions(&mut tree, config, files, &mut seeds, &mut linked);
    named_classes(&tree, config, &mut seeds);
    let tree = tree;

    let edges: Vec<Edges> = (0..files.len() as u32)
        .into_par_iter()
        .flat_map_iter(|index| {
            let mut reader = Reader::new(&tree, index);
            (0..reader.file.scopes.len() as u32)
                .map(|scope| {
                    let locals = reader.locals(scope);
                    let mut edges =
                        Edges { at: At { file: index, scope }, keys: Vec::new(), outside: 0 };
                    let range = reader.file.scopes[scope as usize].refs;
                    for read in reader.file.refs(scope, range) {
                        let reached = reader.reached(read, scope, &locals);
                        edges.keys.extend_from_slice(&reached.keys);
                        edges.outside |= reached.outside;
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
    }
    linked
}

fn named_functions(
    tree: &mut Tree<'_>,
    config: &Config,
    files: &[FileFacts],
    seeds: &mut [Vec<Key>],
    linked: &mut Linked,
) {
    if config.functions.is_empty() {
        return;
    }
    let tops: FxHashSet<Sym> = files.iter().map(|file| file.top).collect();
    for named in &config.functions {
        let key = if named.is_method {
            tree.methods.get(&(named.owner, named.name)).copied()
        } else {
            tree.modules.get(&named.owner).and_then(|file| {
                let scope = files[*file as usize].functions.get(&named.name)?;
                Some(tree.keys[*file as usize][*scope as usize])
            })
        };
        match key {
            Some(key) => seeds[named.rule].push(key),
            None if named.is_method || tops.contains(&named.top) => {
                linked.unknown.push((named.rule, named.written.clone()));
            }
            None => {
                let known = tree.outside_functions.entry((named.owner, named.name)).or_default();
                *known |= 1 << named.rule;
            }
        }
    }
}

/// Finds the methods through which each class a rule names leaves.
///
/// An abstract class leaves through its abstract methods, since what else it does is written in
/// terms of them; any other class through its own async methods and its subclasses'.
fn named_classes(tree: &Tree<'_>, config: &Config, seeds: &mut [Vec<Key>]) {
    let mut wanted = FxHashMap::<Sym, Mask>::default();
    for (name, mask) in &config.classes.exact {
        if !tree.bases.contains_key(name) {
            continue;
        }
        let is_abstract = tree.methods.iter().any(|((cls, _), key)| {
            cls == name
                && tree.defined_by[*key as usize].iter().any(|at| tree.scope(*at).is_abstract)
        });
        if is_abstract {
            for ((cls, _), key) in &tree.methods {
                let leaves = |at: &At| tree.scope(*at).is_abstract && tree.scope(*at).is_async;
                if cls == name && tree.defined_by[*key as usize].iter().any(leaves) {
                    push(seeds, *mask, *key);
                }
            }
        } else {
            for cls in tree.descendants(*name) {
                *wanted.entry(cls).or_default() |= mask;
            }
        }
    }
    if !wanted.is_empty() {
        for ((cls, _), key) in &tree.methods {
            if let Some(mask) = wanted.get(cls)
                && tree.defined_by[*key as usize].iter().any(|at| tree.scope(*at).is_async)
            {
                push(seeds, *mask, *key);
            }
        }
    }
    for keys in seeds {
        keys.sort_unstable();
        keys.dedup();
    }
}

fn push(seeds: &mut [Vec<Key>], mask: Mask, key: Key) {
    for (rule, keys) in seeds.iter_mut().enumerate() {
        if mask & (1 << rule) != 0 {
            keys.push(key);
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
    /// Its body makes a call out of the tree.
    Outside(u32),
    Through(Key),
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

    let mut reach = vec![Reach::No; tree.defined_by.len()];
    let mut to_visit = VecDeque::new();
    for key in seeds {
        reach[*key as usize] = Reach::Named;
        to_visit.push_back(*key);
    }
    for (index, edge) in edges.iter().enumerate() {
        if edge.outside & bit != 0 && is_excepted(edge.at).is_none() {
            let key = tree.keys[edge.at.file as usize][edge.at.scope as usize];
            if reach[key as usize] == Reach::No {
                reach[key as usize] = Reach::Outside(index as u32);
                to_visit.push_back(key);
            }
        }
    }
    while let Some(key) = to_visit.pop_front() {
        for dependent in dependents.of(key) {
            let at = edges[*dependent as usize].at;
            let dependent = tree.keys[at.file as usize][at.scope as usize];
            if reach[dependent as usize] == Reach::No && is_excepted(at).is_none() {
                reach[dependent as usize] = Reach::Through(key);
                to_visit.push_back(dependent);
            }
        }
    }

    let found: Vec<(RawViolation, Option<usize>)> = edges
        .par_iter()
        .filter(|edge| {
            edge.outside & bit != 0 || edge.keys.iter().any(|key| reach[*key as usize] != Reach::No)
        })
        .flat_map_iter(|edge| {
            let at = edge.at;
            let scope = tree.scope(at);
            let mut held = Vec::new();
            if scope.takes & bit != 0 {
                held.push((scope.refs, scope.at));
            } else {
                held.extend(
                    scope
                        .holds
                        .iter()
                        .filter(|hold| hold.mask & bit != 0)
                        .map(|hold| (hold.refs, hold.at)),
                );
            }
            let mut found = Vec::new();
            if held.is_empty() {
                return found;
            }
            let mut reader = Reader::new(tree, at.file);
            let locals = reader.locals(at.scope);
            for (range, held_at) in held {
                for read in reader.file.refs(at.scope, range) {
                    let reached = reader.reached(read, at.scope, &locals);
                    let through =
                        reached.keys.iter().find(|key| reach[**key as usize] != Reach::No);
                    let via = if reached.outside & bit != 0 {
                        Vec::new()
                    } else if let Some(key) = through {
                        path(tree, edges, &reach, *key, bit)
                    } else {
                        continue;
                    };
                    let violation = RawViolation {
                        rule: rule_index,
                        file: at.file as usize,
                        scope: at.scope as usize,
                        call: (read.start, read.end),
                        held_at,
                        via,
                    };
                    found.push((violation, is_excepted(at)));
                }
            }
            found
        })
        .collect();

    let mut linked = Linked::default();
    for (violation, exception) in found {
        match exception {
            Some(index) => exceptions[index].1 = true,
            None => linked.violations.push(violation),
        }
    }
    for (name, (defined, violates)) in rule.exceptions.iter().zip(exceptions) {
        if !violates {
            linked.stale.push((rule_index, name.clone(), defined));
        }
    }
    linked
}

/// The functions from `key` to the forbidden call, which comes last.
fn path(tree: &Tree<'_>, edges: &[Edges], reach: &[Reach], mut key: Key, bit: Mask) -> Vec<Step> {
    let mut steps = Vec::new();
    loop {
        let at = tree.defined_by[key as usize][0];
        steps.push(Step::Function { file: at.file as usize, scope: at.scope as usize });
        match reach[key as usize] {
            Reach::Through(next) => key = next,
            Reach::Outside(edge) => {
                let at = edges[edge as usize].at;
                let mut reader = Reader::new(tree, at.file);
                let locals = reader.locals(at.scope);
                let range = tree.scope(at).refs;
                let call = reader
                    .file
                    .refs(at.scope, range)
                    .find(|read| reader.reached(read, at.scope, &locals).outside & bit != 0);
                if let Some(call) = call {
                    let range = (call.start, call.end);
                    steps.push(Step::Text { file: at.file as usize, range });
                }
                return steps;
            }
            Reach::No | Reach::Named => return steps,
        }
    }
}

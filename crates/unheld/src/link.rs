//! Puts files together: which functions reach a forbidden call, and which make one while holding.

use std::collections::VecDeque;

use std::sync::{Arc, OnceLock};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::config::{Class, Config, Mask, Rule, What};
use crate::facts::{
    Argument, ClassPath, FileFacts, From, Local, Node, Param, Ref, Types, UNKNOWN, Written,
};
use crate::sym::{EMPTY, Sym, join, path as path_of, sym};

/// A function by what calls it: a method of a class, a module function, or a nested function.
type Key = u32;
const NO_KEY: Key = u32::MAX;

/// What a value may be.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Type {
    class: Sym,
    kind: Kind,
    /// Whether it is of the class itself, and not of one below it.
    is_exact: bool,
    /// Whether it is what the method that gives it was called on, or of its class.
    is_own: bool,
    /// Whether it is, or is given, what stands for something else.
    is_open: bool,
    /// What the class is given, as `Client` in `list[Client]`, if anything says so.
    args: Args,
}

type Args = Option<Arc<Vec<TypeSet>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// An instance of the class.
    Value,
    /// The class itself.
    Class,
    /// Something that gives an instance of it when entered.
    Context,
}

impl Type {
    /// An instance of a class, or of one below it.
    fn value(class: Sym) -> Self {
        Type {
            class,
            kind: Kind::Value,
            is_exact: false,
            is_own: false,
            is_open: false,
            args: None,
        }
    }

    /// A class by its name.
    fn class(class: Sym) -> Self {
        Type { kind: Kind::Class, is_exact: true, ..Type::value(class) }
    }

    /// The same, given other types.
    fn with(self, mut args: Vec<TypeSet>) -> Self {
        for one in args.iter_mut().flatten() {
            // `x = [x]` nests without end.
            if one.depth() >= MAX_DEPTH {
                one.args = None;
            }
        }
        args.iter_mut().for_each(|types| types.truncate(MAX_ARG_TYPES));
        let is_open = self.is_open || args.iter().flatten().any(|one| one.is_open || one.is_own);
        let args = args.iter().any(|types| !types.is_empty()).then(|| Arc::new(args));
        Type { is_open, args, ..self }
    }

    fn args(&self) -> &[TypeSet] {
        self.args.as_ref().map_or(&[], |args| args.as_slice())
    }

    fn depth(&self) -> usize {
        self.args().iter().flatten().map(|one| 1 + one.depth()).max().unwrap_or(0)
    }
}

type TypeSet = SmallVec<[Type; 1]>;
/// More than a value has, unless code is generated.
const MAX_TYPES: usize = 64;
/// More than what a container has.
const MAX_ARG_TYPES: usize = 16;
/// More than any written type nests.
const MAX_DEPTH: usize = 4;
/// More classes than one has above it, unless code is generated.
const MAX_ABOVE: usize = 1_000;

/// What the types a class is given mean, for classes of Python.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// `list[Item]`.
    Items,
    /// `dict[Key, Value]`.
    Mapping,
    /// `dict[Key, Value].items()`.
    Pairs,
    /// `tuple[One, Other]`.
    Tuple,
    /// What waiting for gives the type at this position.
    Awaited(usize),
    /// What entering gives the type.
    Entered,
    /// What calling gives the second type.
    Callable,
}

fn shapes() -> &'static FxHashMap<Sym, Shape> {
    static SHAPES: OnceLock<FxHashMap<Sym, Shape>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        let items = "list List set Set frozenset FrozenSet Sequence MutableSequence Iterable \
                     Iterator Collection Container Reversible deque Deque AsyncIterable \
                     AsyncIterator Generator AsyncGenerator AbstractSet MutableSet KeysView \
                     ValuesView Queue LifoQueue PriorityQueue SimpleQueue WeakSet ContextVar";
        let mappings = "dict Dict Mapping MutableMapping defaultdict DefaultDict OrderedDict \
                        ChainMap WeakValueDictionary WeakKeyDictionary";
        let entered = "ContextManager AsyncContextManager AbstractContextManager \
                       AbstractAsyncContextManager";
        let mut found = FxHashMap::default();
        for (names, shape) in [
            (items, Shape::Items),
            (mappings, Shape::Mapping),
            ("ItemsView", Shape::Pairs),
            ("tuple Tuple", Shape::Tuple),
            ("Awaitable Task Future", Shape::Awaited(0)),
            ("Coroutine", Shape::Awaited(2)),
            (entered, Shape::Entered),
            ("Callable", Shape::Callable),
        ] {
            for name in names.split_whitespace().map(sym) {
                if ["list", "set", "frozenset", "dict", "tuple"].map(sym).contains(&name) {
                    found.insert(name, shape);
                }
                for module in MODULES {
                    found.insert(join(path_of(module), name), shape);
                }
            }
        }
        found
    })
}

/// The modules of Python that define what `shapes` knows.
const MODULES: [&str; 9] = [
    "typing",
    "typing_extensions",
    "collections",
    "collections.abc",
    "contextlib",
    "asyncio",
    "queue",
    "weakref",
    "contextvars",
];

/// The class of a list, whatever made it.
fn list_of(types: TypeSet) -> Type {
    Type::value(join(sym("typing"), sym("Iterator"))).with(vec![types])
}

fn dict_of(keys: TypeSet, types: TypeSet) -> Type {
    Type::value(sym("dict")).with(vec![keys, types])
}

fn tuple_of(parts: Vec<TypeSet>) -> Type {
    Type::value(sym("tuple")).with(parts)
}

/// What type variables stand for where something is read.
#[derive(Clone, Debug, Default)]
struct Given {
    /// What a method is called on.
    on: Option<Type>,
    variables: SmallVec<[(Sym, TypeSet); 2]>,
    /// Whether type variables are left as they are.
    is_partial: bool,
}

type Locals = FxHashMap<Sym, TypeSet>;

/// What a method is called on: a class, and whether it is not one below it.
type On = (Sym, bool);

/// A function that a call may run, and what it is called on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Target {
    key: Key,
    /// None for the class that defines it, or one below.
    on: Option<On>,
}

impl Target {
    fn own(key: Key) -> Self {
        Target { key, on: None }
    }
}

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
    /// The files that are checked, and then those of installed packages. What a rule says of a
    /// class out of the tree goes for the classes of those, which are only read for their types.
    files: &'f [FileFacts],
    /// How many of them are checked.
    checked: usize,
    /// The first key of a function of a package.
    installed_from: Key,
    /// The classes of packages.
    installed: FxHashSet<Sym>,
    modules: FxHashMap<Sym, u32>,
    names: ClassNames,
    bases: FxHashMap<Sym, Vec<Sym>>,
    subclasses: FxHashMap<Sym, Vec<Sym>>,
    methods: FxHashMap<(Sym, Sym), Key>,
    /// The classes that define a method of each name, and its key.
    definers: FxHashMap<Sym, Vec<(Sym, Key)>>,
    /// Every class below each one that has any, found when first asked for.
    families: FxHashMap<Sym, OnceLock<FxHashSet<Sym>>>,
    /// Each class and those above it, in the order Python looks for a method.
    lines: FxHashMap<Sym, OnceLock<Vec<Sym>>>,
    self_attrs: FxHashMap<(Sym, Sym), TypeSet>,
    attrs: FxHashMap<Sym, Attr>,
    /// The key of each scope, by file.
    keys: Vec<Vec<Key>>,
    /// Functions defined in a function, by its file, its scope and their name.
    nested: Vec<FxHashMap<(u32, Sym), Key>>,
    /// The scopes that define each key.
    defined_by: Vec<SmallVec<[At; 1]>>,
    outside: Outside,
    /// The types of what each function returns, by key.
    returns: Vec<TypeSet>,
    /// The types of the variables of each module.
    globals: FxHashMap<(u32, Sym), TypeSet>,
    /// `typing.Self`, by the paths it has.
    own: [Sym; 2],
    /// What `FileFacts::types` of each file are.
    written: Vec<Vec<Type>>,
    /// What each type variable or alias stands for, by its path, and whether it is a variable.
    stands: FxHashMap<Sym, (u32, Types, bool)>,
    /// The type variables of each class.
    params: FxHashMap<Sym, Vec<Sym>>,
    /// What each class gives those above it, by both.
    given: FxHashMap<(Sym, Sym), Args>,
    /// What a pattern finds by position in each class.
    fields: FxHashMap<Sym, &'f [Sym]>,
    shapes: &'static FxHashMap<Sym, Shape>,
    /// The first class of `shapes` above each class that has one.
    shaped: FxHashMap<Sym, Sym>,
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
    /// Functions of installed packages, with the paths rules name them by.
    installed: FxHashMap<Key, SmallVec<[(Mask, Sym); 1]>>,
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

/// Whether a class is one of Python whose pattern gives the value itself.
fn is_plain(class: Sym) -> bool {
    ["bool", "bytearray", "bytes", "float", "int", "str"].iter().any(|name| sym(name) == class)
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
fn resolve_classes(files: &mut [FileFacts], checked: usize, config: &Config) -> ClassNames {
    let mut modules = FxHashMap::default();
    let mut by_name = FxHashMap::<Sym, SmallVec<[Sym; 1]>>::default();
    let mut defined = FxHashSet::default();
    for (index, file) in files.iter().enumerate() {
        modules.insert(file.module, index as u32);
        for class in &file.classes {
            if defined.insert(class.path) && !file.is_installed {
                by_name.entry(class.name).or_default().push(class.path);
            }
        }
        defined.extend(file.stands.iter().map(|stand| stand.path));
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
                    let is_checked = |module: &u32| (*module as usize) < checked;
                    let is_lost = !file.is_installed
                        && (!known.is_bound || modules.get(&known.parent).is_some_and(is_checked));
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
    // A type variable that nothing binds is of a class that is not known.
    let stands = files.iter().flat_map(|file| &file.stands);
    let unbound = stands.filter(|stand| stand.is_variable && stand.types.range().is_empty());
    names.foreign.extend(unbound.map(|stand| stand.path));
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
        file.types.iter_mut().for_each(|one| one.class = names.at(one.class));
        for class in &mut file.classes {
            class.params.iter_mut().for_each(|param| *param = names.at(*param));
        }
        for node in &mut file.nodes {
            if let Node::Call(class, _) | Node::Matched(class, _) = node {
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
                    .rev()
                    .filter(|star| self.modules.contains_key(star))
                    .for_each(|star| add(*star, name));
            }
        }
        None
    }
}

fn insert(types: &mut TypeSet, added: impl IntoIterator<Item = Type>) {
    for one in added {
        if types.len() < MAX_TYPES && !types.contains(&one) {
            types.push(one);
        }
    }
}

impl<'f> Tree<'f> {
    fn new(files: &'f [FileFacts], checked: usize, names: ClassNames) -> Self {
        let classes = files[checked..].iter().flat_map(|file| &file.classes);
        let mut tree = Tree {
            files,
            checked,
            installed_from: NO_KEY,
            installed: classes.map(|class| class.path).collect(),
            modules: FxHashMap::default(),
            names,
            bases: FxHashMap::default(),
            subclasses: FxHashMap::default(),
            methods: FxHashMap::default(),
            definers: FxHashMap::default(),
            families: FxHashMap::default(),
            lines: FxHashMap::default(),
            self_attrs: FxHashMap::default(),
            attrs: FxHashMap::default(),
            keys: Vec::with_capacity(files.len()),
            nested: Vec::with_capacity(files.len()),
            defined_by: Vec::new(),
            outside: Outside::default(),
            returns: Vec::new(),
            globals: FxHashMap::default(),
            own: ["typing", "typing_extensions"].map(|module| join(sym(module), sym("Self"))),
            written: Vec::new(),
            stands: FxHashMap::default(),
            params: FxHashMap::default(),
            given: FxHashMap::default(),
            fields: FxHashMap::default(),
            shapes: shapes(),
            shaped: FxHashMap::default(),
        };
        for (index, file) in files.iter().enumerate() {
            for stand in &file.stands {
                let known = (index as u32, stand.types, stand.is_variable);
                tree.stands.entry(stand.path).or_insert(known);
            }
        }
        tree.written = files.par_iter().map(|file| tree.read_types(file)).collect();
        for (index, file) in files.iter().enumerate() {
            tree.modules.insert(file.module, index as u32);
            for class in &file.classes {
                let known = tree.bases.entry(class.path).or_default();
                let written = &tree.written[index][class.bases.range()];
                for base in written {
                    if base.class != class.path && !known.contains(&base.class) {
                        known.push(base.class);
                        tree.subclasses.entry(base.class).or_default().push(class.path);
                        if base.args.is_some() {
                            tree.given.insert((class.path, base.class), base.args.clone());
                        }
                    }
                }
                let is_variable = |name: &&Sym| {
                    tree.stands.get(*name).is_some_and(|(.., is_variable)| *is_variable)
                };
                let params: Vec<Sym> = class.params.iter().filter(is_variable).copied().collect();
                if !params.is_empty() {
                    tree.params.entry(class.path).or_insert(params);
                }
                if !class.fields.is_empty() {
                    tree.fields.entry(class.path).or_insert(&class.fields);
                }
            }
            if index == checked {
                tree.installed_from = tree.defined_by.len() as Key;
            }
            tree.define(index as u32, file);
        }
        // Type variables stay as they are until something says what they are given.
        let partial = Given { is_partial: true, ..Given::default() };
        for (index, file) in files.iter().enumerate() {
            for attr in &file.attrs {
                let types = attr.types.map(|types| &tree.written[index][types.range()]);
                let types = tree.resolved(types.unwrap_or(&[]), &partial);
                insert(
                    tree.self_attrs.entry((attr.cls, attr.attr)).or_default(),
                    types.iter().cloned(),
                );
                let anywhere = tree.attrs.entry(attr.attr).or_default();
                if index < checked {
                    insert(&mut anywhere.types, types);
                }
            }
        }
        tree.returns = vec![TypeSet::new(); tree.defined_by.len()];
        for (index, file) in files.iter().enumerate() {
            for (scope, key) in file.scopes.iter().zip(&tree.keys[index]) {
                if let Some(returns) = scope.returns {
                    let types = tree.resolved(&tree.written[index][returns.range()], &partial);
                    insert(&mut tree.returns[*key as usize], types);
                }
            }
            for global in &file.globals {
                let types = global.types.map(|types| &tree.written[index][types.range()]);
                let types = tree.resolved(types.unwrap_or(&[]), &Given::default());
                insert(tree.globals.entry((index as u32, global.name)).or_default(), types);
            }
        }
        tree.lines = tree.bases.keys().map(|class| (*class, OnceLock::new())).collect();
        tree.families = tree.subclasses.keys().map(|class| (*class, OnceLock::new())).collect();
        let below = tree.shapes.keys().filter_map(|class| tree.below(*class)).flatten();
        let first = |class: &Sym| {
            let above = tree.line(class).iter().find(|one| tree.shapes.contains_key(one));
            above.map(|above| (*class, *above))
        };
        tree.shaped = below.filter_map(first).collect();
        tree
    }

    /// The types a file writes, with what they are given.
    fn read_types(&self, file: &FileFacts) -> Vec<Type> {
        let mut found: Vec<Type> = Vec::with_capacity(file.types.len());
        for Written { class, is_class, args } in &file.types {
            // What a type is given is written before it.
            let args = file.args[args.0 as usize..args.1 as usize]
                .iter()
                .map(|types| found.get(types.range()).unwrap_or(&[]).iter().cloned().collect());
            let is_own = self.own.contains(class);
            let is_open = is_own || self.stands.contains_key(class);
            let kind = if *is_class { Kind::Class } else { Kind::Value };
            let one = Type { is_own, is_open, kind, ..Type::value(*class) };
            found.push(if args.len() == 0 { one } else { one.with(args.collect()) });
        }
        found
    }

    /// Types with what is given in place of what stands for it.
    fn resolved(&self, types: &[Type], given: &Given) -> TypeSet {
        let mut found = TypeSet::new();
        self.resolve(types, given, 0, &mut found);
        found
    }

    fn resolve(&self, types: &[Type], given: &Given, depth: usize, found: &mut TypeSet) {
        for one in types {
            if !(one.is_open || one.is_own) || depth > 2 * MAX_DEPTH {
                insert(found, [one.clone()]);
                continue;
            }
            if one.is_own {
                let own = given.on.clone().map(|on| Type { kind: one.kind, ..on });
                insert(found, [own.unwrap_or_else(|| one.clone())]);
                continue;
            }
            let as_is = |types: TypeSet| {
                let is_class = one.kind == Kind::Class;
                types.into_iter().map(move |known| match known.kind {
                    Kind::Value if is_class => Type { kind: Kind::Class, ..known },
                    _ => known,
                })
            };
            if let Some((file, types, is_variable)) = self.stands.get(&one.class) {
                let known = given.variables.iter().find(|(name, _)| *name == one.class);
                if let Some((_, known)) = known {
                    insert(found, as_is(known.clone()));
                } else if (*is_variable && given.is_partial) || types.range().is_empty() {
                    insert(found, [one.clone()]);
                } else {
                    let mut stood = TypeSet::new();
                    let types = &self.written[*file as usize][types.range()];
                    self.resolve(types, given, depth + 1, &mut stood);
                    insert(found, as_is(stood));
                }
                continue;
            }
            let args = one.args().iter().map(|types| {
                let mut arg = TypeSet::new();
                self.resolve(types, given, depth + 1, &mut arg);
                arg
            });
            let plain = Type { is_open: false, args: None, ..one.clone() };
            insert(found, [plain.with(args.collect())]);
        }
    }

    /// What a value gives a class above its own.
    fn args_of(&self, class: Sym, args: &Args, above: Sym, depth: usize) -> Args {
        if class == above {
            return args.clone();
        }
        if depth > 64 {
            return None;
        }
        let base = self.bases.get(&class)?.iter().find(|base| self.line(base).contains(&above))?;
        let passed = self.given.get(&(class, *base)).cloned().flatten().map(|passed| {
            let given = Given { variables: self.variables(class, args), ..Given::default() };
            Arc::new(passed.iter().map(|types| self.resolved(types, &given)).collect())
        });
        self.args_of(*base, &passed, above, depth + 1)
    }

    /// What the type variables of a class are given.
    fn variables(&self, class: Sym, args: &Args) -> SmallVec<[(Sym, TypeSet); 2]> {
        let (Some(params), Some(args)) = (self.params.get(&class), args) else {
            return SmallVec::new();
        };
        let given = params.iter().copied().zip(args.iter().cloned());
        given.filter(|(_, types)| !types.is_empty()).collect()
    }

    /// What stands for something in a class, read on a value of it or of one below.
    fn given(&self, on: &Type, class: Sym) -> Given {
        let variables = if self.params.contains_key(&class) {
            self.variables(class, &self.args_of(on.class, &on.args, class, 0))
        } else {
            SmallVec::new()
        };
        Given { on: Some(on.clone()), variables, is_partial: false }
    }

    /// What a value is of the classes of Python, and what it gives that one.
    fn shape(&self, on: &Type) -> Option<(Shape, Args)> {
        if let Some(shape) = self.shapes.get(&on.class) {
            return Some((*shape, on.args.clone()));
        }
        let above = self.shaped.get(&on.class)?;
        Some((self.shapes[above], self.args_of(on.class, &on.args, *above, 0)))
    }

    /// Those of the types that say something out of the function that reads them.
    fn told(&self, types: TypeSet) -> TypeSet {
        let is_known = |one: &Type| {
            one.is_own || one.is_open || self.is_class(one.class) || self.is_named(one.class)
        };
        types
            .into_iter()
            .filter_map(|one| {
                let Some(args) = &one.args else { return is_known(&one).then_some(one) };
                let args = args.iter().map(|types| self.told(types.clone())).collect();
                let told = Type { args: None, ..one }.with(args);
                (told.args.is_some() || is_known(&told)).then_some(told)
            })
            .collect()
    }

    /// Finds the types of what is not annotated, each from others, until they tell no more.
    fn infer(&mut self) {
        /// What a node gives its types to.
        #[derive(Clone, Copy)]
        enum Slot {
            Attr(Sym, Sym),
            Global(Sym),
            Returned(Key),
        }
        let mut pending: Vec<(u32, Vec<(From, Slot)>)> = self
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let attrs = file.attrs.iter().filter(|attr| attr.types.is_none());
                let globals = file.globals.iter().filter(|global| global.types.is_none());
                let returned = file.scopes.iter().enumerate().flat_map(|(scope, known)| {
                    let slot = Slot::Returned(self.keys[index][scope]);
                    let from = move |node: &u32| (From { scope: scope as u32, node: *node }, slot);
                    known.returned.iter().map(from)
                });
                let mut slots: Vec<_> = attrs
                    .map(|attr| (attr.from, Slot::Attr(attr.cls, attr.attr)))
                    .chain(globals.map(|global| (global.from, Slot::Global(global.name))))
                    .chain(returned)
                    .filter(|(from, _)| from.node != UNKNOWN)
                    .collect();
                slots.sort_by_key(|(from, _)| from.scope);
                (index as u32, slots)
            })
            .collect();
        pending.retain(|(_, slots)| !slots.is_empty());
        // More than any chain of functions that return what others do.
        for _ in 0..32 {
            let tree = &*self;
            let found: Vec<(u32, Slot, TypeSet)> = pending
                .par_iter()
                .flat_map_iter(|(index, slots)| {
                    let mut reader = Reader::new(tree, *index);
                    let mut scope = UNKNOWN;
                    let mut locals = Locals::default();
                    let mut found = Vec::new();
                    for (from, slot) in slots {
                        if from.scope != scope {
                            scope = from.scope;
                            locals = reader.locals(scope);
                        }
                        // What an unknown function gives says nothing elsewhere.
                        let types = tree.told(reader.known_types(from.node, &locals));
                        if !types.is_empty() {
                            found.push((*index, *slot, types));
                        }
                    }
                    found
                })
                .collect();
            let mut is_done = true;
            for (index, slot, types) in found {
                let known = match slot {
                    Slot::Attr(cls, attr) => self.self_attrs.entry((cls, attr)).or_default(),
                    Slot::Global(name) => self.globals.entry((index, name)).or_default(),
                    Slot::Returned(key) => &mut self.returns[key as usize],
                };
                let before = known.len();
                // `self.items = [self.items]` would nest it once more each time.
                let nests = |one: &Type| {
                    let mut same = known
                        .iter()
                        .filter(|known| known.class == one.class && known.args.is_some())
                        .peekable();
                    one.args.is_some()
                        && same.peek().is_some()
                        && same.all(|known| known.depth() < one.depth())
                };
                let types: TypeSet = types.into_iter().filter(|one| !nests(one)).collect();
                insert(
                    known,
                    types.into_iter().map(|one| match slot {
                        Slot::Returned(_) => one,
                        // Another may be put there, by a class below or from outside.
                        Slot::Attr(..) => Type { is_exact: false, is_own: false, ..one },
                        Slot::Global(_) => Type { is_own: false, ..one },
                    }),
                );
                is_done &= known.len() == before;
            }
            if is_done {
                break;
            }
        }
    }

    /// A class and those above it, in the order Python looks for a method.
    fn line<'t>(&'t self, class: &'t Sym) -> &'t [Sym] {
        let Some(line) = self.lines.get(class) else { return std::slice::from_ref(class) };
        line.get_or_init(|| {
            let line = self.any_line(class);
            let has_several =
                |class: &Sym| self.bases.get(class).is_some_and(|bases| bases.len() > 1);
            if line.len() < 200 && line.iter().any(has_several) {
                return self.merged(*class, &mut FxHashMap::default()).unwrap_or(line);
            }
            line
        })
    }

    /// The order Python gives a class and those above it, unless it refuses them.
    fn merged(&self, class: Sym, known: &mut FxHashMap<Sym, Option<Vec<Sym>>>) -> Option<Vec<Sym>> {
        if let Some(line) = known.get(&class) {
            return line.clone();
        }
        // What a class above itself finds.
        known.insert(class, None);
        let bases = self.bases.get(&class).map_or(&[][..], Vec::as_slice);
        let mut lines = Vec::with_capacity(bases.len() + 1);
        for base in bases {
            lines.push(self.merged(*base, known)?);
        }
        lines.push(bases.to_vec());
        lines.iter_mut().for_each(|line| line.reverse());
        let mut found = vec![class];
        loop {
            lines.retain(|line| !line.is_empty());
            if lines.is_empty() {
                break;
            }
            // Each line is backwards, so its first class is the last.
            let next = lines
                .iter()
                .filter_map(|line| line.last().copied())
                .find(|first| lines.iter().all(|line| !line[..line.len() - 1].contains(first)))?;
            found.push(next);
            for line in &mut lines {
                line.pop_if(|first| *first == next);
            }
        }
        known.insert(class, Some(found.clone()));
        Some(found)
    }

    /// A class and those above it, each before what is above it.
    fn any_line(&self, class: &Sym) -> Vec<Sym> {
        let bases = |class: &Sym| self.bases.get(class).map_or(&[][..], Vec::as_slice);
        let mut seen = FxHashSet::from_iter([*class]);
        let mut next = vec![(*class, bases(class).len())];
        let mut found = Vec::new();
        // Each class after all that is above it, the last bases first, and then backwards.
        while let Some((class, left)) = next.last_mut() {
            if *left == 0 {
                found.push(*class);
                next.pop();
                continue;
            }
            *left -= 1;
            let base = bases(class)[*left];
            if seen.len() < MAX_ABOVE && seen.insert(base) {
                next.push((base, bases(&base).len()));
            }
        }
        found.reverse();
        found
    }

    /// The method a class has by a name, its own or one it inherits.
    fn nearest(&self, class: Sym, name: Sym) -> Option<Key> {
        if let Some(key) = self.methods.get(&(class, name)) {
            return Some(*key);
        }
        if !self.definers.contains_key(&name) {
            return None;
        }
        self.above(class, name)
    }

    /// The method a class inherits.
    fn above(&self, class: Sym, name: Sym) -> Option<Key> {
        let line = self.line(&class).iter().skip(1);
        line.filter_map(|above| self.methods.get(&(*above, name)).copied()).next()
    }

    /// The method a class has next after another one above it.
    fn after(&self, class: Sym, above: Sym, name: Sym) -> Option<Key> {
        let after = self.line(&class).iter().skip_while(|one| **one != above).skip(1);
        after.filter_map(|one| self.methods.get(&(*one, name)).copied()).next()
    }

    /// The methods `super()` in a class stands for when called on another: what that one has next,
    /// or what a class below it has next from another base.
    fn supers(&self, class: Sym, on: On, name: Sym) -> SmallVec<[Target; 2]> {
        let mut found = SmallVec::new();
        if !self.definers.contains_key(&name) {
            return found;
        }
        let next = self.after(on.0, class, name);
        found.extend(next.map(|key| self.target(key, on)));
        let mut others: SmallVec<[Key; 2]> = SmallVec::new();
        for below in self.below(on.0).filter(|_| !on.1).into_iter().flatten() {
            if let Some(key) = self.after(*below, class, name)
                && Some(key) != next
                && !others.contains(&key)
            {
                others.push(key);
            }
        }
        // In the same order on each run.
        others.sort_unstable();
        found.extend(others.into_iter().map(Target::own));
        found
    }

    /// A method, called on a class that has it.
    fn target(&self, key: Key, (class, is_exact): On) -> Target {
        let is_exact = is_exact && self.subclasses.contains_key(&class);
        let is_own = self.scope(self.defined_by[key as usize][0]).cls == Some(class);
        Target { key, on: (!is_own || is_exact).then_some((class, is_exact)) }
    }

    /// What calling a function gives, on a value or a class if it is a method.
    fn returned(&self, key: Key, on: Option<&Type>, found: &mut TypeSet) {
        let scope = self.scope(self.defined_by[key as usize][0]);
        let returns = &self.returns[key as usize];
        if returns.is_empty() {
            return;
        }
        let given = match (on, scope.cls) {
            (Some(on), Some(cls)) => self.given(on, cls),
            _ => Given::default(),
        };
        let types = self.resolved(returns, &given).into_iter();
        let is_context = scope.is_context;
        insert(
            found,
            types.map(|one| if is_context { Type { kind: Kind::Context, ..one } } else { one }),
        );
    }

    /// Whether a rule forbids calls through a class out of the tree.
    fn is_named(&self, class: Sym) -> bool {
        self.outside.classes.contains_key(&class) || self.outside.owners.contains(&class)
    }

    /// Whether a class is defined in a file that is checked.
    fn is_ours(&self, class: Sym) -> bool {
        self.bases.contains_key(&class) && !self.installed.contains(&class)
    }

    /// The module at a path, if it is checked.
    fn our_module(&self, path: Sym) -> Option<u32> {
        self.modules.get(&path).copied().filter(|module| (*module as usize) < self.checked)
    }

    fn is_class(&self, path: Sym) -> bool {
        self.bases.contains_key(&path) || self.names.foreign.contains(&path)
    }

    /// Looks for a name in a file, and then where the file imports it from.
    fn follow<T>(&self, file: u32, name: Sym, find: impl Fn(u32, Sym) -> Option<T>) -> Option<T> {
        let mut places: SmallVec<[(u32, Sym); 4]> = SmallVec::from_slice(&[(file, name)]);
        let mut next = 0;
        // Longer than any chain of re-exports.
        while next < places.len().min(256) {
            let (file, name) = places[next];
            next += 1;
            if let Some(found) = find(file, name) {
                return Some(found);
            }
            let facts = &self.files[file as usize];
            let mut add = |origin: &Sym, name: Sym| {
                if let Some(origin) = self.modules.get(origin)
                    && !places.contains(&(*origin, name))
                {
                    places.push((*origin, name));
                }
            };
            match facts.bindings.get(&name) {
                Some(binding) => {
                    if let Some(imported) = binding.imported {
                        add(&binding.origin, imported);
                    }
                }
                // The last one binds it.
                None => facts.stars.iter().rev().for_each(|star| add(star, name)),
            }
        }
        None
    }

    /// The types of a name of a module: a variable of it, or a class.
    fn named(&self, file: u32, name: Sym) -> TypeSet {
        let found = self.follow(file, name, |file, name| {
            let facts = &self.files[file as usize];
            let binding = facts.bindings.get(&name);
            let path = binding.map_or_else(|| join(facts.module, name), |binding| binding.full);
            let class = self.names.at(path);
            if let Some(types) = self.globals.get(&(file, name)) {
                // `Client = None` may only be for when the import of it fails.
                let is_other =
                    types.is_empty() && (binding.is_some() || self.bases.contains_key(&class));
                if !is_other {
                    return Some(types.clone());
                }
            }
            // Named as a class is, but a variable of the tree may be too.
            let is_outside = binding.is_none_or(|binding| {
                binding.imported.is_none() || !self.modules.contains_key(&binding.origin)
            });
            let is_known = self.bases.contains_key(&class)
                || is_outside && self.names.foreign.contains(&class);
            is_known.then(|| SmallVec::from_iter([Type::class(class)]))
        });
        found.or_else(|| self.made(file, name)).unwrap_or_default()
    }

    /// A class that a file imports from a package that makes it in a way that is not followed.
    fn made(&self, file: u32, name: Sym) -> Option<TypeSet> {
        let class = self.names.at(self.files[file as usize].bindings.get(&name)?.full);
        let is_made = self.names.foreign.contains(&class);
        is_made.then(|| SmallVec::from_iter([Type::class(class)]))
    }

    /// Finds the attributes that hold a class rules name, on whichever class they are.
    fn forbid_attrs(&mut self) {
        if !self.outside.has_classes() {
            return;
        }
        let mut is_named = FxHashMap::<Sym, bool>::default();
        let mut cleared = FxHashSet::default();
        let mut forbidden = FxHashMap::<Sym, Vec<TypeSet>>::default();
        for ((class, attr), types) in &self.self_attrs {
            if types.is_empty() || self.installed.contains(class) || cleared.contains(attr) {
                continue;
            }
            let holds_one = types.iter().any(|one| {
                *is_named.entry(one.class).or_insert_with(|| {
                    self.line(&one.class).iter().any(|class| self.is_named(*class))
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

    /// The rules that a class is a client to: they forbid every call through it, or its requests.
    fn client_mask(&self, class: Sym) -> Mask {
        self.line(&class).iter().fold(0, |mask, class| {
            let every = self.outside.classes.get(class).copied().unwrap_or(0);
            let request = self.outside.methods.get(&(*class, sym("request"))).copied();
            mask | every | request.unwrap_or(0)
        })
    }

    /// The rules that forbid calling a method of a class, if no function of the tree is it.
    fn class_mask(&self, class: Sym, method: Sym, hits: &mut Hits) -> Mask {
        if !self.outside.has_classes() {
            return 0;
        }
        let mut mask = 0;
        for class in self.line(&class) {
            mask |= self.outside.classes.get(class).copied().unwrap_or(0);
            if let Some(known) = self.outside.methods.get(&(*class, method)) {
                mask |= known;
                hits.push(join(*class, method));
            }
            // One a package overrides is still a call through what it is above.
            let own = self.methods.get(&(*class, method));
            if own.is_some_and(|key| *key < self.installed_from) {
                break;
            }
        }
        mask
    }

    /// The definitions a method called on a class may run: its own or the nearest above it, and
    /// those that override it below.
    fn dispatched(&self, class: Sym, name: Sym) -> SmallVec<[Key; 2]> {
        let mut keys: SmallVec<[Key; 2]> = self.nearest(class, name).into_iter().collect();
        let own = keys.len();
        if let (Some(family), Some(definers)) = (self.below(class), self.definers.get(&name)) {
            for (below, key) in definers {
                let is_below = family.contains(below)
                    // A class below may also inherit it from another base, as from a mixin.
                    || self.below(*below).is_some_and(|others| {
                        let (few, many) =
                            if others.len() < family.len() { (others, family) } else { (family, others) };
                        few.iter().any(|class| {
                            many.contains(class)
                                && self.nearest(*class, name) == Some(*key)
                        })
                    });
                if is_below && !keys[..own].contains(key) {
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
    fn function(&self, file: u32, name: Sym) -> Key {
        let found = self.follow(file, name, |file, name| {
            let scope = self.files[file as usize].functions.get(&name)?;
            Some(self.keys[file as usize][*scope as usize])
        });
        found.unwrap_or(NO_KEY)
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
    targets: SmallVec<[Target; 4]>,
    /// The rules that forbid it outright, as a call out of the tree.
    outside: Mask,
    hits: Hits,
}

/// Reads one file, remembering what classes it looks up.
struct Reader<'t, 'f> {
    tree: &'t Tree<'f>,
    index: u32,
    file: &'f FileFacts,
    /// Keys of a method by the class it is called on.
    calls: FxHashMap<(Sym, Sym), SmallVec<[Target; 2]>>,
    /// And of one called on `super()` in a class, by what that is called on.
    supers: FxHashMap<(Sym, On, Sym), SmallVec<[Target; 2]>>,
    /// What the method being read is called on, if not simply its own class.
    on: Option<On>,
    /// The function `locals` last read, and the types of its nodes.
    scope: u32,
    known: FxHashMap<u32, TypeSet>,
}

impl<'t, 'f> Reader<'t, 'f> {
    fn new(tree: &'t Tree<'f>, index: u32) -> Self {
        Reader {
            tree,
            index,
            file: &tree.files[index as usize],
            calls: FxHashMap::default(),
            supers: FxHashMap::default(),
            on: None,
            scope: UNKNOWN,
            known: FxHashMap::default(),
        }
    }

    /// The types of the names in a function, which can read those of the one around it.
    ///
    /// What is read next is read in that function.
    fn locals(&mut self, index: u32) -> Locals {
        self.known.clear();
        self.scope = index;
        if index == UNKNOWN {
            return Locals::default();
        }
        let file = self.file;
        let scope = &file.scopes[index as usize];
        let mut locals = scope.enclosing.map_or_else(Locals::default, |outer| self.locals(outer));
        self.scope = index;
        // A function's own names hide those around it.
        for local in &scope.locals {
            let (Local::Annotated(name, _)
            | Local::Given(name, _)
            | Local::Entered(name, _)
            | Local::Set(name)
            | Local::Class(name, _)) = local;
            if !scope.nonlocals.contains(name) {
                locals.remove(name);
            }
        }
        let given =
            scope.cls.map_or_else(Given::default, |cls| self.tree.given(&self.own(cls), cls));
        for param in &scope.params {
            locals.insert(param.name, self.tree.resolved(self.written(param.types), &given));
        }
        if let Some(cls) = scope.cls {
            let own = self.own(cls);
            locals.insert(sym("self"), SmallVec::from_iter([own.clone()]));
            if scope.is_method && scope.params.first().is_some_and(|first| first.name == sym("cls"))
            {
                let own = Type { kind: Kind::Class, ..own };
                locals.insert(sym("cls"), SmallVec::from_iter([own]));
            }
        }
        // Backwards, so that a name annotated twice has the type it was first given.
        for local in scope.locals.iter().rev() {
            if let Local::Annotated(name, types) = local {
                locals.insert(*name, self.tree.resolved(self.written(*types), &given));
            }
        }
        for local in &scope.locals {
            self.known.clear();
            let (name, types) = match *local {
                Local::Annotated(..) => continue,
                Local::Set(name) => (name, TypeSet::new()),
                Local::Class(name, class) => (name, SmallVec::from_iter([Type::class(class)])),
                Local::Given(name, node) => (name, self.known_types(node, &locals)),
                Local::Entered(name, node) => (name, self.entered_types(node, &locals)),
            };
            // `client = client or Client()` may keep any other.
            let is_param = |param: &Param| param.name == name;
            let is_exact =
                types.iter().any(|one| one.is_exact) && !scope.params.iter().any(is_param);
            let known = locals.entry(name).or_default();
            insert(
                known,
                types.into_iter().map(|one| Type { is_exact: one.is_exact && is_exact, ..one }),
            );
        }
        self.known.clear();
        locals
    }

    fn written(&self, types: Types) -> &'t [Type] {
        &self.tree.written[self.index as usize][types.range()]
    }

    /// What `self` is in a method of a class.
    fn own(&self, cls: Sym) -> Type {
        let (class, is_exact) = self.on.unwrap_or((cls, false));
        Type { is_exact, is_own: true, ..Type::value(class) }
    }

    /// The types of what entering a value gives, which is itself if nothing says otherwise.
    fn entered_types(&mut self, node: u32, locals: &Locals) -> TypeSet {
        let mut found = TypeSet::new();
        for one in self.known_types(node, locals) {
            if one.kind == Kind::Context {
                insert(&mut found, [Type { kind: Kind::Value, ..one }]);
                continue;
            }
            if let Some((Shape::Entered, args)) = self.tree.shape(&one) {
                insert(&mut found, args.iter().filter_map(|args| args.first()).flatten().cloned());
                continue;
            }
            let mut is_defined = false;
            for name in ["__enter__", "__aenter__"] {
                if let Some(key) = self.tree.nearest(one.class, sym(name)) {
                    is_defined = true;
                    self.tree.returned(key, Some(&one), &mut found);
                }
            }
            if !is_defined {
                insert(&mut found, [one]);
            }
        }
        found
    }

    fn own_attr(&self, on: &Type, attr: Sym, found: &mut TypeSet) {
        for above in self.tree.line(&on.class) {
            if let Some(types) = self.tree.self_attrs.get(&(*above, attr)) {
                if types.iter().any(|one| one.is_open || one.is_own) {
                    insert(found, self.tree.resolved(types, &self.tree.given(on, *above)));
                } else {
                    insert(found, types.iter().cloned());
                }
                // What a class sets hides what those above it do.
                if !types.is_empty() {
                    return;
                }
            }
        }
    }

    /// The types of an expression, from only its own function and the classes it is typed by.
    fn known_types(&mut self, node: u32, locals: &Locals) -> TypeSet {
        if node == UNKNOWN {
            return TypeSet::new();
        }
        if let Node::Name(name) = self.file.nodes[node as usize] {
            return match locals.get(&name) {
                Some(types) => types.clone(),
                None => self.tree.named(self.index, name),
            };
        }
        if let Some(known) = self.known.get(&node) {
            return known.clone();
        }
        let types = self.types_of(node, locals);
        self.known.insert(node, types.clone());
        types
    }

    fn types_of(&mut self, node: u32, locals: &Locals) -> TypeSet {
        let tree = self.tree;
        let mut found = TypeSet::new();
        match self.file.nodes[node as usize] {
            Node::Name(_) | Node::Super => {}
            Node::Await(of) => {
                for one in self.known_types(of, locals) {
                    self.awaited(one, &mut found);
                }
            }
            Node::Item(of) => {
                for one in self.known_types(of, locals) {
                    self.item(&one, &mut found);
                }
            }
            Node::Index(of, at) => {
                for one in self.known_types(of, locals) {
                    self.at_key(one, at, &mut found);
                }
            }
            Node::Part(of, at) => {
                for one in self.known_types(of, locals) {
                    match tree.shape(&one) {
                        Some((Shape::Tuple, args)) => {
                            let part = args.as_ref().and_then(|args| args.get(at as usize));
                            insert(&mut found, part.into_iter().flatten().cloned());
                        }
                        None if tree.fields.contains_key(&one.class) => {
                            self.field(&one, at, &mut found);
                        }
                        _ => self.item(&one, &mut found),
                    }
                }
            }
            Node::List(of) => {
                let types = self.kept_types(of, locals);
                found.extend((!types.is_empty()).then(|| list_of(types)));
            }
            Node::Dict(of) => {
                let types = self.kept_types(of, locals);
                found.extend((!types.is_empty()).then(|| dict_of(TypeSet::new(), types)));
            }
            Node::Tuple(start, end) => {
                let items = &self.file.items[start as usize..end as usize];
                let parts: Vec<_> =
                    items.iter().map(|item| self.kept_types(*item, locals)).collect();
                if parts.iter().any(|types| !types.is_empty()) {
                    found.push(tuple_of(parts));
                }
            }
            Node::Cast(types) => {
                let scope = self.file.scopes.get(self.scope as usize);
                let cls = scope.and_then(|scope| scope.cls);
                let given = cls.map_or_else(Given::default, |cls| tree.given(&self.own(cls), cls));
                found = tree.resolved(self.written(types), &given);
            }
            Node::Matched(class, of) => {
                for one in self.known_types(of, locals) {
                    insert(&mut found, self.narrowed(&one, class));
                }
                if found.is_empty() {
                    found.push(Type::value(class));
                }
            }
            Node::Field(of, at) => {
                for one in self.known_types(of, locals) {
                    self.field(&one, at, &mut found);
                }
            }
            Node::Call(path, func) => {
                for one in self.known_types(func, locals) {
                    if one.kind == Kind::Class {
                        insert(&mut found, [Type { kind: Kind::Value, ..one }]);
                    } else if let Some(key) = tree.nearest(one.class, sym("__call__")) {
                        tree.returned(key, Some(&one), &mut found);
                    } else if let Some((Shape::Callable, args)) = tree.shape(&one) {
                        let given = args.as_ref().and_then(|args| args.get(1));
                        insert(&mut found, given.into_iter().flatten().cloned());
                    }
                }
                for (key, on) in self.callees(func, locals) {
                    let mut returned = TypeSet::new();
                    // A class below may give another.
                    let is_sure = on.as_ref().is_none_or(|on| on.is_exact);
                    tree.returned(key, on.as_ref(), &mut returned);
                    insert(
                        &mut found,
                        returned
                            .into_iter()
                            .map(|one| Type { is_exact: one.is_exact && is_sure, ..one }),
                    );
                }
                if found.is_empty()
                    && let Some(Node::Attr(owner, name)) = self.file.nodes.get(func as usize)
                {
                    for on in self.receivers(*owner, locals) {
                        self.of_container(&on, *name, &mut found);
                    }
                }
                // `return super().__enter__()`, of a class out of the tree.
                if found.is_empty() {
                    self.entered_above(func, &mut found);
                }
                let is_local = func != UNKNOWN
                    && matches!(self.file.nodes[func as usize], Node::Name(name) if locals.contains_key(&name));
                if found.is_empty() && path != EMPTY && !is_local {
                    found.push(Type { is_exact: tree.is_class(path), ..Type::value(path) });
                }
            }
            Node::Either(one, other) => {
                let (one, other) = (self.known_types(one, locals), self.known_types(other, locals));
                let is_sure = !one.is_empty() && !other.is_empty();
                let types = one.into_iter().chain(other);
                insert(
                    &mut found,
                    types.map(|one| Type { is_exact: one.is_exact && is_sure, ..one }),
                );
            }
            Node::Attr(owner, attr) => {
                if let Some(module) = self.imported_path(owner, locals)
                    && let Some(module) = tree.modules.get(&module)
                {
                    return tree.named(*module, attr);
                }
                if tree.attrs.contains_key(&attr) {
                    for on in self.receivers(owner, locals) {
                        self.own_attr(&on, attr, &mut found);
                    }
                }
                if tree.definers.contains_key(&attr) {
                    for (key, on) in self.callees(node, locals) {
                        if tree.scope(tree.defined_by[key as usize][0]).is_property {
                            tree.returned(key, on.as_ref(), &mut found);
                        }
                    }
                }
                if found.is_empty() {
                    for on in self.receivers(owner, locals) {
                        let inner = join(on.class, attr);
                        if tree.bases.contains_key(&inner) {
                            insert(&mut found, [Type::class(inner)]);
                        }
                    }
                }
            }
        }
        found
    }

    /// The types of what a container is made with.
    fn kept_types(&mut self, node: u32, locals: &Locals) -> TypeSet {
        let types = self.known_types(node, locals).into_iter();
        types.map(|one| Type { is_exact: false, is_own: false, ..one }).collect()
    }

    /// Adds what waiting for a value gives, which is the value if nothing says otherwise: a call of
    /// an async function has the types that waiting for it gives.
    fn awaited(&self, one: Type, found: &mut TypeSet) {
        if let Some(key) = self.tree.nearest(one.class, sym("__await__")) {
            // `Generator[Any, Any, Client]`.
            let mut returned = TypeSet::new();
            self.tree.returned(key, Some(&one), &mut returned);
            insert(found, returned.iter().filter_map(|one| one.args().get(2)).flatten().cloned());
        } else if let Some((Shape::Awaited(at), args)) = self.tree.shape(&one) {
            let given = args.as_ref().and_then(|args| args.get(at));
            insert(found, given.into_iter().flatten().cloned());
        } else {
            insert(found, [one]);
        }
    }

    /// Adds what going through a value gives.
    fn item(&self, one: &Type, found: &mut TypeSet) {
        if one.kind != Kind::Value {
            return;
        }
        let tree = self.tree;
        for name in ["__iter__", "__aiter__"] {
            let Some(key) = tree.nearest(one.class, sym(name)) else { continue };
            let mut through = TypeSet::new();
            tree.returned(key, Some(one), &mut through);
            for through in through {
                for name in ["__next__", "__anext__"] {
                    if let Some(key) = tree.nearest(through.class, sym(name)) {
                        tree.returned(key, Some(&through), found);
                    }
                }
                if let Some((Shape::Items, args)) = tree.shape(&through) {
                    insert(found, args.iter().filter_map(|args| args.first()).flatten().cloned());
                }
            }
            return;
        }
        let Some((shape, Some(args))) = tree.shape(one) else { return };
        match shape {
            Shape::Items | Shape::Mapping => insert(found, args.iter().take(1).flatten().cloned()),
            Shape::Tuple => insert(found, args.iter().flatten().cloned()),
            Shape::Pairs => insert(found, [tuple_of(args.to_vec())]),
            Shape::Awaited(_) | Shape::Entered | Shape::Callable => {}
        }
    }

    /// Adds what a value has at a key.
    fn at_key(&self, one: Type, at: u32, found: &mut TypeSet) {
        if one.kind == Kind::Class {
            // `Box[int]`.
            return insert(found, [one]);
        }
        if let Some(key) = self.tree.nearest(one.class, sym("__getitem__")) {
            return self.tree.returned(key, Some(&one), found);
        }
        let Some((shape, Some(args))) = self.tree.shape(&one) else { return };
        match shape {
            Shape::Mapping => insert(found, args.iter().skip(1).take(1).flatten().cloned()),
            Shape::Tuple if (at as usize) < args.len() => {
                insert(found, args[at as usize].iter().cloned());
            }
            Shape::Items | Shape::Tuple => self.item(&one, found),
            _ => {}
        }
    }

    /// Adds what a method of a container of Python gives.
    fn of_container(&self, on: &Type, name: Sym, found: &mut TypeSet) {
        if on.kind != Kind::Value {
            return;
        }
        let Some((shape, Some(args))) = self.tree.shape(on) else { return };
        let is = |names: &[&str]| names.iter().any(|one| sym(one) == name);
        let arg = |at: usize| args.get(at).cloned().unwrap_or_default();
        match shape {
            Shape::Items if is(&["get", "get_nowait", "pop", "popleft"]) => insert(found, arg(0)),
            Shape::Items | Shape::Mapping if is(&["copy"]) => insert(found, [on.clone()]),
            Shape::Mapping if is(&["get", "pop", "setdefault"]) => insert(found, arg(1)),
            Shape::Mapping if is(&["values"]) => insert(found, [list_of(arg(1))]),
            Shape::Mapping if is(&["keys"]) => insert(found, [list_of(arg(0))]),
            Shape::Mapping if is(&["popitem"]) => insert(found, [tuple_of(args.to_vec())]),
            Shape::Mapping if is(&["items"]) => {
                let pair = SmallVec::from_iter([tuple_of(args.to_vec())]);
                insert(found, [list_of(pair)]);
            }
            Shape::Awaited(at) if is(&["result"]) => insert(found, arg(at)),
            _ => {}
        }
    }

    /// What a value is if it is also of a class.
    fn narrowed(&self, one: &Type, class: Sym) -> Option<Type> {
        let tree = self.tree;
        if one.kind != Kind::Value {
            return None;
        }
        if tree.line(&one.class).contains(&class) {
            return Some(one.clone());
        }
        let is_below = tree.line(&class).contains(&one.class);
        let (true, Some(params)) = (is_below, tree.params.get(&class)) else { return None };
        // `Ok[T]` is a `Result[T, Never]`, and so an `Ok[Room]` if a `Result[Room, Never]`.
        let passed = tree.given.get(&(class, one.class))?.as_ref()?;
        let args = params.iter().map(|param| {
            let is_param = |types: &TypeSet| matches!(&types[..], [only] if only.class == *param);
            let at = passed.iter().position(is_param);
            at.and_then(|at| one.args().get(at)).cloned().unwrap_or_default()
        });
        Some(Type::value(class).with(args.collect()))
    }

    /// Adds what a class pattern finds at a position of a value.
    fn field(&self, one: &Type, at: u32, found: &mut TypeSet) {
        let tree = self.tree;
        if tree.shapes.contains_key(&one.class) || is_plain(one.class) {
            // `case str(name)`.
            return insert(found, [one.clone()]);
        }
        let mut names: SmallVec<[Sym; 4]> = SmallVec::new();
        for class in tree.line(&one.class).iter().rev() {
            for name in tree.fields.get(class).into_iter().copied().flatten() {
                if !names.contains(name) {
                    names.push(*name);
                }
            }
        }
        if let Some(name) = names.get(at as usize) {
            self.own_attr(one, *name, found);
        } else if let (false, 0, [only]) = (tree.is_ours(one.class), at, one.args()) {
            // `case Ok(room)` of an `Ok[Room]` out of the tree.
            insert(found, only.iter().cloned());
        }
    }

    /// Adds the class of the method being read if a node is `super().__enter__`.
    fn entered_above(&self, func: u32, found: &mut TypeSet) {
        let nodes = &self.file.nodes;
        if let Some(Node::Attr(owner, name)) = nodes.get(func as usize)
            && let Some(Node::Super) = nodes.get(*owner as usize)
            && (*name == sym("__enter__") || *name == sym("__aenter__"))
            && let Some(cls) = self.file.scopes.get(self.scope as usize).and_then(|scope| scope.cls)
        {
            found.push(self.own(cls));
        }
    }

    /// The types of what methods are called on.
    fn receivers(&mut self, node: u32, locals: &Locals) -> TypeSet {
        let mut types = self.known_types(node, locals);
        types.retain(|one| one.kind != Kind::Context);
        types
    }

    /// The functions of the tree a node surely is, each with what it is called on.
    fn callees(&mut self, func: u32, locals: &Locals) -> SmallVec<[(Key, Option<Type>); 2]> {
        let tree = self.tree;
        let mut found = SmallVec::new();
        if func == UNKNOWN {
            return found;
        }
        let key = match self.file.nodes[func as usize] {
            Node::Name(name) => match self.nested(self.scope, name) {
                Some(key) => key,
                None if locals.contains_key(&name) => NO_KEY,
                None => tree.function(self.index, name),
            },
            Node::Attr(owner, name) if owner != UNKNOWN => {
                if let Some(module) = self.imported_path(owner, locals)
                    && let Some(module) = tree.modules.get(&module)
                {
                    tree.function(*module, name)
                } else if !tree.definers.contains_key(&name) {
                    NO_KEY
                } else if let Node::Super = self.file.nodes[owner as usize] {
                    let cls = self.file.scopes.get(self.scope as usize).and_then(|scope| scope.cls);
                    if let Some(cls) = cls
                        && let own = self.own(cls)
                        && let Some(key) = tree.after(own.class, cls, name)
                    {
                        found.push((key, Some(own)));
                    }
                    NO_KEY
                } else {
                    for on in self.receivers(owner, locals) {
                        if let Some(key) = tree.nearest(on.class, name) {
                            found.push((key, Some(on)));
                        }
                    }
                    NO_KEY
                }
            }
            _ => NO_KEY,
        };
        if key != NO_KEY {
            found.push((key, None));
        }
        found
    }

    /// Whether a call is handed to a function that runs it in a task it does not wait for.
    fn is_spawned(&mut self, read: &Ref, locals: &Locals) -> bool {
        let Some(handed) = self.file.handed.get(read.handed as usize) else { return false };
        let tree = self.tree;
        let callees = self.callees(handed.func, locals);
        let spawns = |key: Key, on: Option<&Type>| {
            let scope = tree.scope(tree.defined_by[key as usize][0]);
            let first = scope.params.first().map(|first| first.name);
            let is_bound =
                on.is_some() && first.is_some_and(|name| name == sym("self") || name == sym("cls"));
            scope.spawns.iter().any(|(name, position)| match handed.argument {
                Argument::Name(argument) => argument == *name,
                Argument::Position(at) => *position == Some(at + usize::from(is_bound)),
            })
        };
        !callees.is_empty()
            && callees.iter().all(|(key, on)| {
                let Some(on) = on.as_ref().filter(|on| !on.is_exact) else {
                    return spawns(*key, on.as_ref());
                };
                let name = tree.scope(tree.defined_by[*key as usize][0]).name;
                let mut every = SmallVec::new();
                self.method(on, name, &mut every);
                every.iter().all(|target: &Target| spawns(target.key, Some(on)))
            })
    }

    /// The types of an expression, taking an attribute's from any class where need be.
    fn possible_types(&mut self, node: u32, cls: Option<Sym>, locals: &Locals) -> TypeSet {
        if let Node::Await(of) = self.file.nodes[node as usize] {
            let known = self.known_types(node, locals);
            return if known.is_empty() { self.possible_types(of, cls, locals) } else { known };
        }
        let Node::Attr(owner, attr) = self.file.nodes[node as usize] else {
            return self.known_types(node, locals);
        };
        let known = self.known_types(node, locals);
        if !known.is_empty() || self.is_foreign(owner, locals) {
            return known;
        }
        let Some(anywhere) = self.tree.attrs.get(&attr) else { return known };
        if let (Some(cls), true) = (cls, self.is_self(owner)) {
            let mut found = TypeSet::new();
            self.own_attr(&self.own(cls), attr, &mut found);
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
        let (foreign, installed) = (&self.tree.names.foreign, &self.tree.installed);
        let is_foreign = |class: &Sym| foreign.contains(class) || installed.contains(class);
        !types.is_empty() && types.iter().all(|one| is_foreign(&one.class))
    }

    /// Whether a class the value is known to have sets the attribute, to something untyped if the
    /// attribute has no known type.
    fn sets_attr(&mut self, owner: u32, attr: Sym, locals: &Locals) -> bool {
        let tree = self.tree;
        self.known_types(owner, locals).into_iter().any(|one| {
            tree.line(&one.class).iter().any(|above| tree.self_attrs.contains_key(&(*above, attr)))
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
            for one in &types {
                mask |= tree.class_mask(one.class, called, hits);
            }
            if let Node::Await(of) = self.file.nodes[node as usize] {
                node = of;
                continue;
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
                        .fold(0, |mask, one| mask | tree.class_mask(one.class, called, &mut found))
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
        match *self.file.nodes.get(node as usize)? {
            Node::Name(name) if !locals.contains_key(&name) => {
                self.file.bindings.get(&name).map(|binding| binding.full)
            }
            Node::Attr(owner, attr) if owner != UNKNOWN => {
                Some(join(self.imported_path(owner, locals)?, attr))
            }
            _ => None,
        }
    }

    /// Adds the methods a call on a value may run.
    fn method(&mut self, on: &Type, name: Sym, found: &mut SmallVec<[Target; 4]>) {
        let tree = self.tree;
        let own = |key: Key| tree.target(key, (on.class, on.is_exact));
        if on.is_exact {
            found.extend(tree.nearest(on.class, name).map(own));
        } else {
            let known = self.calls.entry((on.class, name));
            found.extend_from_slice(known.or_insert_with(|| {
                let nearest = tree.nearest(on.class, name);
                let keys = tree.dispatched(on.class, name).into_iter();
                keys.map(|key| if Some(key) == nearest { own(key) } else { Target::own(key) })
                    .collect()
            }));
        }
    }

    /// What a function reaches when called on a class.
    fn edges(&mut self, scope: u32, on: Option<On>, id: Key) -> Edges {
        self.on = on;
        let locals = self.locals(scope);
        let at = At { file: self.index, scope };
        let (mut targets, mut outside, mut hits) = (Vec::new(), 0, Hits::new());
        for read in self.file.refs(scope, self.file.scopes[scope as usize].refs) {
            let reached = self.reached(read, scope, &locals);
            targets.extend_from_slice(&reached.targets);
            outside |= reached.outside;
            hits.extend(reached.hits);
        }
        targets.sort_unstable();
        targets.dedup();
        Edges { at, id, on, targets, ids: Vec::new(), outside, hits }
    }

    fn reached(&mut self, read: &Ref, scope: u32, locals: &Locals) -> Reached {
        let mut reached = Reached::default();
        let tree = self.tree;
        if read.called {
            for one in self.known_types(read.node, locals) {
                match one.kind {
                    Kind::Class => {
                        for name in ["__init__", "__post_init__", "__new__"] {
                            self.method(&one, sym(name), &mut reached.targets);
                        }
                    }
                    // `self.scorer(x)`, if it is not a method.
                    Kind::Value => self.method(&one, sym("__call__"), &mut reached.targets),
                    Kind::Context => {}
                }
            }
        }
        match self.file.nodes[read.node as usize] {
            Node::Attr(owner, attr) => {
                if owner == UNKNOWN {
                    return reached;
                }
                if let Node::Super = self.file.nodes[owner as usize] {
                    let cls = self.file.scopes[scope as usize].cls;
                    let Some(cls) = cls else { return reached };
                    let on = self.on.unwrap_or((cls, false));
                    let supers = self.supers.entry((cls, on, attr));
                    let supers = supers.or_insert_with(|| tree.supers(cls, on, attr));
                    reached.targets.extend_from_slice(supers);
                    if read.called {
                        for base in tree.bases.get(&cls).into_iter().flatten() {
                            reached.outside |= tree.class_mask(*base, attr, &mut reached.hits);
                        }
                    }
                    return reached;
                }
                if tree.definers.contains_key(&attr) {
                    let cls = self.file.scopes[scope as usize].cls;
                    for on in self.possible_types(owner, cls, locals) {
                        if on.kind != Kind::Context {
                            self.method(&on, attr, &mut reached.targets);
                        }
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
                            reached.targets.push(Target::own(key));
                        }
                    }
                }
            }
            Node::Name(name) => {
                if let Some(key) = self.nested(scope, name) {
                    reached.targets.push(Target { key, on: self.on });
                } else if !locals.contains_key(&name) {
                    let key = tree.function(self.index, name);
                    if key != NO_KEY {
                        reached.targets.push(Target::own(key));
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
        // What a package does is not followed: a rule names what is slow of it.
        reached.targets.retain(|target| {
            if target.key < tree.installed_from {
                return true;
            }
            let named = tree.outside.installed.get(&target.key).filter(|_| read.called);
            for (mask, path) in named.into_iter().flatten() {
                reached.outside |= mask;
                reached.hits.push(*path);
            }
            false
        });
        let is_spawned = self.is_spawned(read, locals);
        if read.idle && read.spawned || is_spawned {
            reached.outside = 0;
        }
        if read.idle || read.value || is_spawned {
            reached.targets.retain(|target| {
                tree.defined_by[target.key as usize].iter().any(|at| {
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
        let mut around = (!nested.is_empty() && scope != UNKNOWN).then_some(scope);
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

    /// Whether a value is, or is in, a module, and not a variable of one of the tree.
    fn is_outside(&self, node: u32, locals: &Locals) -> bool {
        let Some(path) = self.imported_path(node, locals) else { return false };
        let is_variable = match self.file.nodes[node as usize] {
            Node::Name(name) => self.file.bindings.get(&name).is_some_and(|binding| {
                binding.imported.is_some() && self.tree.our_module(binding.origin).is_some()
            }),
            Node::Attr(owner, _) => self
                .imported_path(owner, locals)
                .is_some_and(|module| self.tree.our_module(module).is_some()),
            _ => false,
        };
        !is_variable || self.tree.our_module(path).is_some()
    }

    /// Whether nothing says what a call is made on.
    fn is_unresolved(&mut self, read: &Ref, scope: u32, locals: &Locals) -> bool {
        match self.file.nodes[read.node as usize] {
            Node::Attr(owner, _) => {
                owner == UNKNOWN
                    || !matches!(self.file.nodes[owner as usize], Node::Super)
                        && !self.is_outside(owner, locals)
                        && !self
                            .known_types(owner, locals)
                            .iter()
                            .any(|one| one.args.is_some() || self.tree.is_class(one.class))
            }
            Node::Name(name) => {
                locals.contains_key(&name)
                    && self.nested(scope, name).is_none()
                    && !self
                        .known_types(read.node, locals)
                        .iter()
                        .any(|one| one.args.is_some() || self.tree.is_class(one.class))
            }
            _ => false,
        }
    }
}

/// What a function's body reaches.
struct Edges {
    at: At,
    /// What it is, in `Graph`.
    id: Key,
    on: Option<On>,
    targets: Vec<Target>,
    /// The ids of `targets`.
    ids: Vec<Key>,
    outside: Mask,
    hits: Hits,
}

/// More functions by what they are called on than there are, unless code is generated.
const MAX_TARGETS: usize = 200_000;

/// What each function reaches.
struct Graph {
    edges: Vec<Edges>,
    /// The ids of methods by what they are called on. Those of functions are their keys.
    ids: FxHashMap<Target, Key>,
    /// The key of each id.
    keys: Vec<Key>,
}

impl Graph {
    fn new(tree: &Tree<'_>, seeds: &[Vec<Key>]) -> Self {
        let mut edges: Vec<Edges> = (0..tree.checked as u32)
            .into_par_iter()
            .flat_map_iter(|index| {
                let mut reader = Reader::new(tree, index);
                (0..reader.file.scopes.len() as u32)
                    .map(|scope| {
                        let id = tree.keys[index as usize][scope as usize];
                        reader.edges(scope, None, id)
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let count = tree.defined_by.len();
        for edge in &mut edges {
            edge.ids = edge.targets.iter().map(|target| target.key).collect();
        }
        // What a method reaches on one class it also does on them all, so only what reaches a
        // forbidden call is worth telling apart.
        let mut reaches = vec![false; count];
        let calls = edges.iter().filter(|edge| edge.outside != 0).map(|edge| edge.id);
        let mut next: Vec<Key> = seeds.iter().flatten().copied().chain(calls).collect();
        let dependents = Dependents::new(&edges, count);
        while let Some(key) = next.pop() {
            if !std::mem::replace(&mut reaches[key as usize], true) {
                next.extend(dependents.of(key).iter().map(|edge| edges[*edge as usize].id));
            }
        }

        edges.par_iter_mut().for_each(|edge| {
            edge.targets.retain(|target| reaches[target.key as usize]);
        });

        let reaches = &reaches;
        let mut graph =
            Graph { edges, ids: FxHashMap::default(), keys: (0..count as Key).collect() };
        let mut start = 0;
        while start < graph.edges.len() {
            let targets = graph.edges[start..].iter().flat_map(|edge| &edge.targets);
            let is_new = |target: &&Target| target.on.is_some() && !graph.ids.contains_key(target);
            let mut found: Vec<Target> = targets.filter(is_new).copied().collect();
            // In the same order on each run, and each file's together.
            found.sort_unstable();
            found.dedup();
            found.truncate(MAX_TARGETS.saturating_sub(graph.ids.len()));
            start = graph.edges.len();
            let first = graph.keys.len() as Key;
            for (target, id) in found.iter().zip(first..) {
                graph.ids.insert(*target, id);
                graph.keys.push(target.key);
            }
            let bodies: Vec<(At, Target, Key)> = found
                .iter()
                .zip(first..)
                .flat_map(|(target, id)| {
                    let bodies = &tree.defined_by[target.key as usize];
                    bodies.iter().map(move |at| (*at, *target, id))
                })
                .collect();
            let read = bodies.par_chunk_by(|one, other| one.0.file == other.0.file);
            let read = read.flat_map_iter(|bodies| {
                let mut reader = Reader::new(tree, bodies[0].0.file);
                let read = bodies.iter().map(move |(at, target, id)| {
                    let mut edges = reader.edges(at.scope, target.on, *id);
                    edges.targets.retain(|target| reaches[target.key as usize]);
                    edges
                });
                read.collect::<Vec<_>>()
            });
            let read: Vec<Edges> = read.collect();
            graph.edges.extend(read);
        }
        let mut edges = std::mem::take(&mut graph.edges);
        edges.par_iter_mut().for_each(|edge| {
            edge.ids = edge.targets.iter().map(|target| graph.id(target)).collect();
            edge.ids.sort_unstable();
            edge.ids.dedup();
        });
        graph.edges = edges;
        graph
    }

    fn id(&self, target: &Target) -> Key {
        self.ids.get(target).copied().unwrap_or(target.key)
    }
}

/// Checks the first of the files, of which the others are only read for their types.
pub(crate) fn link(
    files: &mut [FileFacts],
    checked: usize,
    config: &Config,
    rules: &[Rule],
) -> Linked {
    let names = resolve_classes(files, checked, config);
    let files = &*files;
    let mut tree = Tree::new(files, checked, names);
    let mut linked = Linked::default();
    let mut seeds = vec![Vec::<Key>::new(); rules.len()];
    let called = forbid(&mut tree, config, &mut seeds, &mut linked);
    tree.infer();
    tree.forbid_attrs();
    let tree = tree;

    let graph = Graph::new(&tree, &seeds);
    let dependents = Dependents::new(&graph.edges, graph.keys.len());
    let per_rule: Vec<Linked> = rules
        .par_iter()
        .enumerate()
        .map(|(index, rule)| check(&tree, &dependents, &graph, index, rule, &seeds[index]))
        .collect();
    for mut one in per_rule {
        linked.violations.append(&mut one.violations);
        linked.stale.append(&mut one.stale);
        linked.coverage.append(&mut one.coverage);
    }
    let hits: FxHashSet<Sym> = graph.edges.iter().flat_map(|edge| &edge.hits).copied().collect();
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
    let files = &tree.files[..tree.checked];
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
                if tree.is_ours(path) {
                    (vec![path], What::Class(Class::At(path)))
                } else if tree.is_ours(class) {
                    (vec![class], What::Method(Class::At(class), name))
                } else if let Some(module) = tree.our_module(owner) {
                    let key = tree.function(module, name);
                    if key != NO_KEY {
                        seeds.push(key);
                    } else if let Some(binding) = files[module as usize].bindings.get(&name)
                        && let Some(imported) = binding.imported
                        && tree.our_module(binding.origin).is_none()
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
                    tree.outside.forbid_method(class, name, bit);
                    if let Some(module) = tree.modules.get(&owner) {
                        let key = tree.function(*module, name);
                        let named = tree.outside.installed.entry(key).or_default();
                        named.push((bit, join(class, name)));
                    }
                    called.push((entry, join(class, name)));
                    continue;
                }
            }
        };
        let mut is_outside = false;
        let mut unknown = None;
        for class in classes.iter().copied() {
            let is_defined = tree.is_ours(class);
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
                What::Method(_, name)
                    if is_defined && tree.methods.contains_key(&(class, name)) =>
                {
                    seeds.extend(tree.dispatched(class, name));
                }
                What::Method(_, name) => {
                    let is_inherited = tree.line(&class).iter().any(|above| {
                        !tree.is_ours(*above) || tree.methods.contains_key(&(*above, name))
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
        for key in edges.iter().flat_map(|edge| &edge.ids) {
            starts[*key as usize + 1] += 1;
        }
        for index in 0..keys {
            starts[index + 1] += starts[index];
        }
        let mut next = starts.clone();
        let mut packed = vec![0u32; starts[keys] as usize];
        for (index, edge) in edges.iter().enumerate() {
            for key in &edge.ids {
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
    graph: &Graph,
    rule_index: usize,
    rule: &Rule,
    seeds: &[Key],
) -> Linked {
    let bit = 1 << rule_index;
    let edges = &graph.edges;
    let mut excepted = FxHashMap::<(u32, u32), usize>::default();
    let mut exceptions = vec![(false, false); rule.exceptions.len()];
    for (index, name) in rule.exceptions.iter().enumerate() {
        for (file_index, file) in tree.files[..tree.checked].iter().enumerate() {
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

    // Exceptions that keep a call from being followed, with the function they are for.
    let mut blocked = Vec::<(usize, Key)>::new();
    let size = graph.keys.len();
    let mut reach = Reaches { how: vec![Reach::No; size], steps: vec![0; size] };
    let mut to_visit = VecDeque::new();
    // Each method a rule names, whatever it is called on.
    let mut named = vec![false; tree.defined_by.len()];
    seeds.iter().for_each(|key| named[*key as usize] = true);
    let ids = (0..size as Key).filter(|id| named[graph.keys[*id as usize] as usize]);
    for key in ids {
        match tree.defined_by[graph.keys[key as usize] as usize]
            .iter()
            .find_map(|at| is_excepted(*at))
        {
            Some(exception) => blocked.push((exception, key)),
            None => {
                reach.how[key as usize] = Reach::Named;
                to_visit.push_back(key);
            }
        }
    }
    for (index, edge) in edges.iter().enumerate() {
        if edge.outside & bit != 0 {
            let key = edge.id;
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
            let Edges { at, id: dependent, .. } = edges[*index as usize];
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
                to_visit.extend(callers.map(|index| edges[*index as usize].id));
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
        .filter(|edge| {
            edge.on.is_none() && tree.scope(edge.at).holds.iter().any(|hold| hold.mask & bit != 0)
        })
        .map(|edge| {
            let at = edge.at;
            let mut found = Found::default();
            let mut holds: Vec<_> =
                tree.scope(at).holds.iter().filter(|hold| hold.mask & bit != 0).collect();
            // The outermost first, since it is held the longest.
            holds.sort_by_key(|hold| (hold.refs.0, std::cmp::Reverse(hold.refs.1), hold.at));
            let mut reader = Reader::new(tree, at.file);
            let locals = reader.locals(at.scope);
            // A client is not held while it makes its own requests, though a glob matches it.
            holds.retain(|hold| {
                let opened = reader.known_types(hold.guessed, &locals);
                opened.is_empty()
                    || !opened.iter().all(|one| tree.client_mask(one.class) & bit != 0)
            });
            found.coverage.held = holds.len();
            let mut seen = FxHashSet::default();
            let mut entered = FxHashSet::default();
            for hold in holds {
                for read in reader.file.refs(at.scope, hold.refs) {
                    if !seen.insert((read.node, read.start, read.end)) {
                        continue;
                    }
                    let reached = reader.reached(read, at.scope, &locals);
                    let ids: SmallVec<[Key; 4]> =
                        reached.targets.iter().map(|target| graph.id(target)).collect();
                    for key in &ids {
                        found.needed.extend(spared.get(key).into_iter().flatten());
                    }
                    if read.called && !read.entered {
                        found.coverage.calls += 1;
                        let is_lost = ids.is_empty()
                            && reached.outside == 0
                            && reader.is_unresolved(read, at.scope, &locals);
                        found.coverage.unresolved += usize::from(is_lost);
                    }
                    let nearest = ids
                        .iter()
                        .filter(|key| reach.how[**key as usize] != Reach::No)
                        .min_by_key(|key| reach.steps[**key as usize]);
                    let via = if reached.outside & bit != 0 {
                        Vec::new()
                    } else if let Some(key) = nearest {
                        path(tree, graph, &reach, *key, bit)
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
                    // Entering and leaving are both written as the one `with`.
                    if !read.entered || entered.insert((read.start, read.end)) {
                        found.violations.push((violation, is_excepted(at)));
                    }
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
fn path(tree: &Tree<'_>, graph: &Graph, reach: &Reaches, mut key: Key, bit: Mask) -> Vec<RawStep> {
    let edges = &graph.edges;
    let mut steps = Vec::new();
    let step = |at: At| RawStep::Function { file: at.file as usize, scope: at.scope as usize };
    loop {
        match reach.how[key as usize] {
            Reach::Through(edge, next) => {
                steps.push(step(edges[edge as usize].at));
                key = next;
            }
            Reach::Outside(edge) => {
                let Edges { at, on, .. } = edges[edge as usize];
                steps.push(step(at));
                let mut reader = Reader::new(tree, at.file);
                reader.on = on;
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
                steps.push(step(tree.defined_by[graph.keys[key as usize] as usize][0]));
                return steps;
            }
        }
    }
}

//! What one file says, kept without its syntax tree.

use std::collections::VecDeque;

use ruff_python_ast::visitor::{Visitor, walk_except_handler, walk_expr, walk_pattern, walk_stmt};
use ruff_python_ast::{
    BoolOp, Comprehension, Decorator, ExceptHandler, Expr, ExprCall, ExprContext, ExprLambda,
    Parameters, Pattern, Stmt, StmtClassDef, StmtFunctionDef,
};
use ruff_python_parser::parse_expression;
use ruff_text_size::Ranged;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::config::{Config, Mask, Matches, Names, is_class_name};
use crate::sym::{EMPTY, Sym, join, path, sym};

/// A run of `FileFacts::types`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Types {
    start: u32,
    end: u32,
}

pub(crate) const UNKNOWN: u32 = u32::MAX;

/// An expression, as far as its type can be told.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Node {
    Name(Sym),
    /// An attribute of another node, or of `UNKNOWN`.
    Attr(u32, Sym),
    /// A call to a node, and the path of the class it may be.
    Call(Sym, u32),
    /// `super()`.
    Super,
    /// One node or the other.
    Either(u32, u32),
}

/// A name or attribute read in a function.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ref {
    /// The function that reads it, by scope.
    pub scope: u32,
    pub node: u32,
    pub start: u32,
    pub end: u32,
    pub called: bool,
    /// Handed to a call that nothing waits for.
    pub idle: bool,
    /// Read for its value or for an attribute, which does not run it.
    pub value: bool,
    /// Called to make what a task runs, as `client.get` in `create_task(client.get(url))`.
    pub spawned: bool,
    /// Run by a `with` that enters it, and not written as a call.
    pub entered: bool,
    /// The call that is handed what this one makes, in `FileFacts::handed`, or `UNKNOWN`.
    pub handed: u32,
}

/// An argument of a call.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Handed {
    /// The node that is called.
    pub func: u32,
    pub argument: Argument,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Argument {
    Position(usize),
    Name(Sym),
}

#[derive(Debug)]
pub(crate) struct Param {
    pub name: Sym,
    pub types: Types,
}

#[derive(Debug)]
pub(crate) enum Local {
    Annotated(Sym, Types),
    /// Assigned a node.
    Given(Sym, u32),
    /// What entering a node gives.
    Entered(Sym, u32),
    /// Assigned something.
    Set(Sym),
    /// A class defined there, by its path.
    Class(Sym, Sym),
}

/// Where a function holds something: a block, or all of it.
#[derive(Debug)]
pub(crate) struct Hold {
    pub mask: Mask,
    pub refs: (u32, u32),
    pub at: u32,
    /// What a `with` opens, if only globs say that it is held, or `UNKNOWN`.
    pub guessed: u32,
}

#[derive(Debug)]
pub(crate) struct Scope {
    pub qualname: String,
    pub name: Sym,
    pub cls: Option<Sym>,
    /// Defined directly in a class body.
    pub is_method: bool,
    pub enclosing: Option<u32>,
    pub is_async: bool,
    pub is_abstract: bool,
    pub is_property: bool,
    /// Named as `__init__` is.
    pub is_dunder: bool,
    pub at: u32,
    /// Everything read in its body, with what functions defined inside it read.
    pub refs: (u32, u32),
    pub params: Vec<Param>,
    pub locals: Vec<Local>,
    pub holds: Vec<Hold>,
    /// What it returns, if it says so, or what entering that gives.
    pub returns: Option<Types>,
    /// What it returns, if it does not say.
    pub returned: Vec<u32>,
    /// Whether that is what entering it gives.
    pub is_context: bool,
    /// Parameters it only hands to a task that it does not wait for, and their positions.
    pub spawns: Vec<(Sym, Option<usize>)>,
    /// Names it declares `nonlocal`.
    pub nonlocals: Vec<Sym>,
}

/// What an import binds a name to, by path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Binding {
    pub origin: Sym,
    pub imported: Option<Sym>,
    /// `origin.imported`, or `origin` for a plain import.
    pub full: Sym,
}

/// A class by its path, as far as one file can tell.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClassPath {
    pub parent: Sym,
    pub name: Sym,
    /// Whether the file imports or defines it, and so its path is its own.
    pub is_bound: bool,
    /// Whether it is surely a class, and not what a function returns.
    pub is_class: bool,
}

/// A module imported by its full name.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Absolute {
    pub module: Sym,
    pub top: Sym,
    /// Its path without `top`.
    pub rest: Sym,
}

/// What a file defines, by path.
#[derive(Debug)]
pub(crate) struct ClassDef {
    pub path: Sym,
    pub name: Sym,
    pub bases: Types,
}

#[derive(Debug)]
pub(crate) struct AttrType {
    pub cls: Sym,
    pub attr: Sym,
    /// None for a value whose type is not written there.
    pub types: Option<Types>,
    pub from: From,
}

/// A node, in the scope that reads it, or `UNKNOWN` for the module.
#[derive(Clone, Copy, Debug)]
pub(crate) struct From {
    pub scope: u32,
    pub node: u32,
}

impl From {
    pub const NOTHING: Self = From { scope: UNKNOWN, node: UNKNOWN };
}

/// A variable of a module.
#[derive(Debug)]
pub(crate) struct Global {
    pub name: Sym,
    pub types: Option<Types>,
    pub from: From,
}

#[derive(Debug, Default)]
pub(crate) struct FileFacts {
    pub module: Sym,
    pub module_name: String,
    pub top: Sym,
    pub types: Vec<Sym>,
    pub nodes: Vec<Node>,
    pub refs: Vec<Ref>,
    pub handed: Vec<Handed>,
    pub scopes: Vec<Scope>,
    pub classes: Vec<ClassDef>,
    pub attrs: Vec<AttrType>,
    pub globals: Vec<Global>,
    pub bindings: FxHashMap<Sym, Binding>,
    /// Module-level functions, by name, to their scope.
    pub functions: FxHashMap<Sym, u32>,
    /// Every class it names, by path.
    pub paths: FxHashMap<Sym, ClassPath>,
    /// Classes a rule names alone, each with the entry of `Config::forbidden` that does.
    pub named: Vec<(Sym, u32)>,
    /// Modules it imports everything from.
    pub stars: Vec<Sym>,
    pub absolute: Vec<Absolute>,
    /// The entries of `Config::openers`, `parameters` and `held_types` that something matches.
    pub openers: Matches,
    pub parameters: Matches,
    pub held_types: Matches,
}

impl FileFacts {
    #[inline]
    pub fn types(&self, types: Types) -> &[Sym] {
        &self.types[types.start as usize..types.end as usize]
    }

    #[inline]
    pub fn refs(&self, scope: u32, range: (u32, u32)) -> impl Iterator<Item = &Ref> {
        self.refs[range.0 as usize..range.1 as usize].iter().filter(move |read| read.scope == scope)
    }
}

pub(crate) fn extract(
    config: &Config,
    module_name: String,
    is_package: bool,
    body: &[Stmt],
    source_len: usize,
) -> FileFacts {
    let facts = FileFacts {
        module: path(&module_name),
        top: sym(module_name.split('.').next().unwrap_or("")),
        module_name,
        nodes: Vec::with_capacity(source_len / 24),
        refs: Vec::with_capacity(source_len / 24),
        ..FileFacts::default()
    };
    let mut extractor = Extractor {
        config,
        facts,
        local_classes: FxHashMap::default(),
        import_names: (config.openers.has_dotted() || config.held_types.has_dotted())
            .then(FxHashMap::default),
        current: None,
        reader: UNKNOWN,
        inside_function: false,
        fate: Fate::Used,
        spawning: false,
        waits: Waits::default(),
        declared: Vec::new(),
        comprehending: false,
        yields: false,
        renamed: Vec::new(),
        renamed_from: 0,
        package: String::new(),
        tasks: Vec::new(),
    };
    extractor.scan(is_package, body);
    extractor.body(body, None, "");
    extractor.facts
}

struct Extractor<'c> {
    config: &'c Config,
    facts: FileFacts,
    /// Classes defined anywhere in the file, by name, to their path.
    local_classes: FxHashMap<Sym, Sym>,
    /// The full name of what each import binds, kept if a rule needs more than the last part.
    import_names: Option<FxHashMap<Sym, String>>,
    /// The function whose own statements are being read.
    current: Option<u32>,
    /// The function that runs what is being read.
    reader: u32,
    inside_function: bool,
    fate: Fate,
    /// Whether the next call makes what a task runs.
    spawning: bool,
    waits: Waits,
    /// Names the function declares `global`.
    declared: Vec<Sym>,
    comprehending: bool,
    /// Whether what the function yields is what entering it gives.
    yields: bool,
    /// Names that mean something else than they do in the module, and a name for that: what a
    /// function imports, and what a comprehension goes through.
    renamed: Vec<(Sym, Sym)>,
    /// Where those of the function being read start.
    renamed_from: usize,
    /// The package relative imports start from.
    package: String,
    /// The refs handed as they are to a task.
    tasks: Vec<u32>,
}

/// What becomes of the expression being read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    Used,
    /// Awaited, entered or iterated right here.
    Waited,
    /// Nothing waits for it, so what its calls are handed runs later, if at all.
    Dropped,
    /// It is itself handed to such a call, or kept.
    Handed,
}

/// Where a result is kept: a name, or an attribute of `self`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Name(Sym),
    SelfAttr(Sym),
}

impl Place {
    fn of(expr: &Expr) -> Option<Self> {
        match expr {
            Expr::Name(name) => Some(Self::Name(sym(name.id.as_str()))),
            Expr::Attribute(attribute) if is_self(&attribute.value) => {
                Some(Self::SelfAttr(sym(attribute.attr.as_str())))
            }
            _ => None,
        }
    }
}

/// What is kept at a place, by what runs what it was handed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kept {
    /// A result, which waiting for runs.
    Result,
    /// A function by another name, or `partial` of one, which calling runs too.
    Alias,
    /// A thread, which only joining waits for.
    Thread,
    /// A task, which runs on its own, and which returning does not wait for.
    Task,
}

impl Kept {
    fn new(value: &Expr) -> Self {
        match value {
            Expr::Name(_) | Expr::Attribute(_) => Self::Alias,
            _ if makes_tasks(value) => Self::Task,
            _ => match called_name(value) {
                Some("partial") => Self::Alias,
                Some(name) if is_thread(name) => Self::Thread,
                _ => Self::Result,
            },
        }
    }
}

/// What one function waits for.
#[derive(Debug, Default)]
struct Waits {
    /// What it keeps to wait for later, if it does, and the refs that made it.
    kept: Vec<(Place, Kept, (u32, u32))>,
    on: Vec<Place>,
    returned: Vec<Place>,
    /// Those that are all it returns.
    given: Vec<Place>,
    called: Vec<Place>,
    joined: Vec<Place>,
    /// What waiting for each place also waits for.
    handed_on: Vec<(Place, Vec<Place>)>,
    /// Names an `async with` binds, which may wait for what they start, as a task group does.
    groups: Vec<Sym>,
}

impl Waits {
    /// The places, and what waiting for them also waits for.
    fn with_behind(&self, mut on: Vec<Place>) -> Vec<Place> {
        let mut next = 0;
        while next < on.len() {
            let waited = on[next];
            for (_, behind) in self.handed_on.iter().filter(|(place, _)| *place == waited) {
                for one in behind {
                    if !on.contains(one) {
                        on.push(*one);
                    }
                }
            }
            next += 1;
        }
        on
    }

    /// Whether a ref made what the function returns, and nothing else with it.
    fn gives(&self, read: u32) -> bool {
        self.kept.iter().any(|(place, _, (start, end))| {
            (*start..*end).contains(&read) && self.given.contains(place)
        })
    }

    /// The refs of what is kept and does run.
    fn run(mut self) -> impl Iterator<Item = (u32, u32)> {
        let on = std::mem::take(&mut self.on);
        let on = self.with_behind(on);
        let returned = std::mem::take(&mut self.returned);
        let returned = self.with_behind(returned);
        self.kept.into_iter().filter_map(move |(place, kept, refs)| {
            let runs = self.joined.contains(&place)
                || kept != Kept::Thread && on.contains(&place)
                || !matches!(kept, Kept::Thread | Kept::Task) && returned.contains(&place)
                || kept == Kept::Alias && self.called.contains(&place);
            runs.then_some(refs)
        })
    }
}

/// Something held from the start of a body.
struct Opening {
    mask: Mask,
    at: u32,
    /// What it is called there.
    names: SmallVec<[String; 2]>,
    /// As in `Hold`.
    guessed: u32,
}

impl Extractor<'_> {
    /// Finds what names the file binds, wherever it does: imports and classes.
    fn scan(&mut self, is_package: bool, body: &[Stmt]) {
        let module = &self.facts.module_name;
        self.package = if is_package {
            module.clone()
        } else {
            module.rsplit_once('.').map_or_else(String::new, |(package, _)| package.to_owned())
        };
        // Outer bodies first, so that a module's own names win.
        let mut bodies = VecDeque::from([(body, self.facts.module, false)]);
        while let Some((body, prefix, is_inner)) = bodies.pop_front() {
            for statement in body {
                match statement {
                    // Those of a function are bound where it is read.
                    Stmt::Import(_) | Stmt::ImportFrom(_) if !is_inner => {
                        self.imported(statement, &mut |this, bound, binding, full| {
                            this.bind(bound, binding, full);
                        });
                    }
                    Stmt::ClassDef(class) => {
                        let name = sym(class.name.as_str());
                        let class_path = join(prefix, name);
                        self.local_classes.entry(name).or_insert(class_path);
                        bodies.push_back((&class.body, class_path, is_inner));
                    }
                    Stmt::FunctionDef(function) => {
                        let name = sym(function.name.as_str());
                        bodies.push_back((&function.body, join(prefix, name), true));
                    }
                    _ => each_block(statement, &mut |block| {
                        bodies.push_front((block, prefix, is_inner))
                    }),
                }
            }
        }
    }

    /// Calls `bind` with each name an import binds, and the full name of what it does.
    fn imported(
        &mut self,
        statement: &Stmt,
        bind: &mut dyn FnMut(&mut Self, &str, Binding, String),
    ) {
        match statement {
            Stmt::Import(import) => {
                for alias in &import.names {
                    let full = alias.name.as_str();
                    let top = full.split('.').next().unwrap_or("");
                    let (bound, origin) = match &alias.asname {
                        Some(asname) => (asname.as_str(), full),
                        None => (top, top),
                    };
                    self.absolute(full);
                    let origin_path = path(origin);
                    let binding =
                        Binding { origin: origin_path, imported: None, full: origin_path };
                    bind(self, bound, binding, origin.to_owned());
                }
            }
            Stmt::ImportFrom(import) => {
                let package = self.package.clone();
                let mut base = if import.level == 0 { "" } else { package.as_str() };
                for _ in 1..import.level {
                    base = base.rsplit_once('.').map_or("", |(parent, _)| parent);
                }
                let source = import.module.as_ref().map_or("", |module| module.as_str());
                if import.level == 0 {
                    self.absolute(source);
                }
                let origin = match (base, source) {
                    ("", only) | (only, "") => only.to_owned(),
                    (base, source) => format!("{base}.{source}"),
                };
                let origin_path = path(&origin);
                for alias in &import.names {
                    let name = alias.name.as_str();
                    if name == "*" {
                        self.facts.stars.push(origin_path);
                        continue;
                    }
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name);
                    let imported = sym(name);
                    let full = join(origin_path, imported);
                    let binding = Binding { origin: origin_path, imported: Some(imported), full };
                    bind(self, bound.as_str(), binding, format!("{origin}.{name}"));
                    if is_class_name(name) {
                        self.class_path(full, origin_path, name, true, true);
                    }
                }
            }
            _ => {}
        }
    }

    fn bind(&mut self, bound: &str, binding: Binding, full: String) {
        let bound = sym(bound);
        if let std::collections::hash_map::Entry::Vacant(unbound) = self.facts.bindings.entry(bound)
        {
            unbound.insert(binding);
            if let Some(names) = &mut self.import_names {
                names.insert(bound, full);
            }
        }
    }

    /// What a name stands for where it is read.
    fn name(&self, name: &str) -> Sym {
        let name = sym(name);
        self.renamed.iter().rev().find(|(from, _)| *from == name).map_or(name, |(_, to)| *to)
    }

    /// Binds a name in the function being read alone. The first import of a name is kept.
    fn bind_here(&mut self, bound: &str, binding: Binding, full: String) {
        let name = sym(bound);
        let here = join(name, binding.full);
        if self.renamed[self.renamed_from..].iter().any(|(from, to)| *from == name && *to != name) {
            return;
        }
        self.renamed.push((name, here));
        self.facts.bindings.entry(here).or_insert(binding);
        if let Some(names) = &mut self.import_names {
            names.insert(here, full);
        }
    }

    fn absolute(&mut self, module: &str) {
        if let Some((top, rest)) = module.split_once('.') {
            let absolute = Absolute { module: path(module), top: sym(top), rest: path(rest) };
            self.facts.absolute.push(absolute);
        } else {
            let top = sym(module);
            self.facts.absolute.push(Absolute { module: top, top, rest: EMPTY });
        }
    }

    /// Records a class, by path.
    fn class_path(&mut self, at: Sym, parent: Sym, name: &str, is_bound: bool, is_class: bool) {
        let name_sym = sym(name);
        let known = self.facts.paths.entry(at);
        if let std::collections::hash_map::Entry::Occupied(mut known) = known {
            known.get_mut().is_class |= is_class;
            return;
        }
        known.or_insert(ClassPath { parent, name: name_sym, is_bound, is_class });
        self.facts.named.extend(self.config.classes_named(name, name_sym).map(|named| (at, named)));
    }

    /// The path of the class an expression names, if it names one.
    fn class_of(&mut self, expr: &Expr, is_class: bool) -> Option<Sym> {
        let mut parts = SmallVec::<[&str; 4]>::new();
        let is_whole = parts_of(expr, &mut parts);
        let name = *parts.last()?;
        let is_class = is_class || is_class_name(name);
        let first = sym(parts[0]);
        let named = self.name(parts[0]);
        let binding = self.facts.bindings.get(&named).filter(|_| is_whole).copied();
        // A class in another one, or in a function, does not hide what the module imports.
        let local = self.local_classes.get(&first).copied().filter(|at| {
            let is_hidden = binding.is_some() && *at != join(self.facts.module, first);
            is_whole && named == first && !is_hidden
        });
        let bound = local.or(binding.map(|binding| binding.full));
        if parts.len() == 1
            && let Some(at) = bound
        {
            // The class itself is recorded where it is defined or imported, by its own name.
            if let (None, Some(binding)) = (local, binding) {
                let name = binding.imported.unwrap_or(first);
                let known = ClassPath { parent: binding.origin, name, is_bound: true, is_class };
                self.facts.paths.entry(at).or_insert(known).is_class |= is_class;
            }
            return Some(at);
        }
        let start = bound.unwrap_or(first);
        let between = &parts[1..parts.len().max(2) - 1];
        let parent = if parts.len() == 1 {
            EMPTY
        } else {
            between.iter().fold(start, |at, part| join(at, sym(part)))
        };
        let at = join(parent, sym(name));
        if is_class || bound.is_some() {
            self.class_path(at, parent, name, bound.is_some(), is_class);
        }
        Some(at)
    }

    /// The entries of `names` that match an expression, by how it is written or imported.
    fn find(&self, names: &Names, expr: &Expr, found: &mut Matches) {
        let Some(last) = last_name(expr) else { return };
        if !names.has_dotted() {
            return names.find(last, found);
        }
        let mut parts = SmallVec::<[&str; 4]>::new();
        let is_whole = parts_of(expr, &mut parts);
        names.find(&parts.join("."), found);
        if is_whole
            && let Some(full) =
                self.import_names.as_ref().and_then(|full| full.get(&self.name(parts[0])))
        {
            parts[0] = full;
            names.find(&parts.join("."), found);
        }
    }

    /// The statements of a module or a class.
    fn body(&mut self, body: &[Stmt], cls: Option<Sym>, prefix: &str) {
        let current = self.current.take();
        for statement in body {
            match statement {
                Stmt::ClassDef(class) => {
                    self.class(class, prefix);
                }
                Stmt::FunctionDef(function) => self.function(function, cls, true, None, prefix),
                Stmt::AnnAssign(assign) if cls.is_some() => {
                    if let (Expr::Name(name), Some(cls)) = (&*assign.target, cls) {
                        let types = Some(self.type_names(Some(&assign.annotation)));
                        let attr = sym(name.id.as_str());
                        self.facts.attrs.push(AttrType { cls, attr, types, from: From::NOTHING });
                    }
                    if self.inside_function {
                        walk_stmt(self, statement);
                    }
                }
                Stmt::AnnAssign(assign) if !self.inside_function => {
                    if let Expr::Name(name) = &*assign.target {
                        let types = self.type_names(Some(&assign.annotation));
                        let types = (!is_bare(&assign.annotation)).then_some(types);
                        let node = assign.value.as_ref().map_or(UNKNOWN, |value| self.node(value));
                        let from = From { scope: UNKNOWN, node };
                        let name = sym(name.id.as_str());
                        self.facts.globals.push(Global { name, types, from });
                    }
                }
                Stmt::Assign(assign) if !self.inside_function => {
                    let from = From { scope: UNKNOWN, node: self.node(&assign.value) };
                    for name in assign.targets.iter().filter_map(Expr::as_name_expr) {
                        let name = sym(name.id.as_str());
                        match cls {
                            None => self.facts.globals.push(Global { name, types: None, from }),
                            Some(_) if from.node == UNKNOWN => {}
                            Some(cls) => {
                                let attr = AttrType { cls, attr: name, types: None, from };
                                self.facts.attrs.push(attr);
                            }
                        }
                    }
                }
                _ if self.inside_function => self.visit_stmt(statement),
                _ => each_block(statement, &mut |block| self.body(block, cls, prefix)),
            }
        }
        self.current = current;
    }

    /// The node of an expression that nothing in a function reads.
    fn node(&mut self, expr: &Expr) -> u32 {
        let node = match expr {
            Expr::Name(name) => Node::Name(sym(name.id.as_str())),
            Expr::Attribute(attribute) => {
                Node::Attr(self.node(&attribute.value), sym(attribute.attr.as_str()))
            }
            Expr::Call(call) => {
                let func = self.node(&call.func);
                Node::Call(self.class_of(&call.func, false).unwrap_or(EMPTY), func)
            }
            Expr::BoolOp(choice) if choice.op == BoolOp::Or => {
                let nodes = choice.values.iter().map(|value| self.node(value)).collect();
                return self.either(nodes);
            }
            Expr::If(choice) => {
                let nodes = vec![self.node(&choice.body), self.node(&choice.orelse)];
                return self.either(nodes);
            }
            _ => return UNKNOWN,
        };
        self.push(node)
    }

    fn class(&mut self, class: &StmtClassDef, prefix: &str) -> Sym {
        let name = class.name.as_str();
        let parents = prefix.split('.').filter(|part| !part.is_empty());
        let parent = parents.fold(self.facts.module, |at, part| join(at, sym(part)));
        let class_path = join(parent, sym(name));
        self.class_path(class_path, parent, name, true, true);
        let start = self.facts.types.len() as u32;
        for base in class.arguments.iter().flat_map(|arguments| &arguments.args) {
            // `Box` alone is a base in `class Parcel(Box[Mailer])`.
            let base = base.as_subscript_expr().map_or(base, |generic| &generic.value);
            if let Some(base) = self.class_of(base, true) {
                self.facts.types.push(base);
            }
        }
        let bases = Types { start, end: self.facts.types.len() as u32 };
        self.facts.classes.push(ClassDef { path: class_path, name: sym(name), bases });
        if self.inside_function {
            let current = self.current.take();
            for decorator in &class.decorator_list {
                self.visit_decorator(decorator);
            }
            if let Some(arguments) = &class.arguments {
                self.visit_arguments(arguments);
            }
            self.current = current;
        }
        self.body(&class.body, Some(class_path), &format!("{prefix}{name}."));
        class_path
    }

    fn function(
        &mut self,
        function: &StmtFunctionDef,
        cls: Option<Sym>,
        in_body: bool,
        enclosing: Option<u32>,
        prefix: &str,
    ) {
        let current = self.current.take();
        if self.inside_function {
            for decorator in &function.decorator_list {
                self.visit_decorator(decorator);
            }
            self.visit_parameters(&function.parameters);
            if let Some(returns) = &function.returns {
                self.visit_annotation(returns);
            }
        }
        let name = function.name.as_str();
        let name_sym = sym(name);
        let is_method = in_body && cls.is_some();
        let decorated = Decorated::new(&function.decorator_list);
        if let (true, true, Some(cls), Some(returns)) =
            (is_method, decorated.is_property, cls, &function.returns)
        {
            let types = Some(self.type_names(Some(returns)));
            self.facts.attrs.push(AttrType { cls, attr: name_sym, types, from: From::NOTHING });
        }
        let mut is_context = decorated.is_context;
        let first = function.parameters.iter_non_variadic_params().next();
        let first = first.and_then(|first| first.parameter.annotation.as_deref());
        let returns = function.returns.as_deref().filter(|returns| !is_bare(returns));
        let returns = returns.map(|returns| {
            // `def __enter__(self: T) -> T`.
            if let (true, Some(Expr::Name(own)), Expr::Name(returned)) = (is_method, first, returns)
                && own.id == returned.id
            {
                let start = self.facts.types.len() as u32;
                self.facts.types.push(join(sym("typing"), sym("Self")));
                return Types { start, end: start + 1 };
            }
            let mut given = returns;
            // What a generator yields, or what waiting for it or entering it gives.
            while let Expr::Subscript(generic) = given
                && let Some(
                    "Iterator"
                    | "Generator"
                    | "AsyncIterator"
                    | "AsyncGenerator"
                    | "Iterable"
                    | "AsyncIterable"
                    | "AbstractContextManager"
                    | "AbstractAsyncContextManager"
                    | "ContextManager"
                    | "AsyncContextManager"
                    | "Awaitable",
                ) = last_name(&generic.value)
                && (decorated.is_context
                    || last_name(&generic.value)
                        .is_some_and(|name| name.ends_with("Manager") || name == "Awaitable"))
            {
                is_context |=
                    last_name(&generic.value).is_some_and(|name| name.ends_with("Manager"));
                given = match &*generic.slice {
                    Expr::Tuple(tuple) if !tuple.elts.is_empty() => &tuple.elts[0],
                    one => one,
                };
            }
            self.type_names(Some(given))
        });
        let (params, taken) = self.parameters(&function.parameters);
        let at = function.name.start().to_u32();
        let mut openings: SmallVec<[Opening; 1]> = taken.into_iter().collect();
        for decorator in &function.decorator_list {
            let opened = decorator.expression.as_call_expr().map(|call| &*call.func);
            let mut found = Matches::new();
            self.find(&self.config.openers, opened.unwrap_or(&decorator.expression), &mut found);
            if !found.is_empty() {
                let at = decorator.expression.start().to_u32();
                openings.push(Opening {
                    mask: self.opened(&found),
                    at,
                    names: SmallVec::new(),
                    guessed: UNKNOWN,
                });
            }
        }
        let index = self.facts.scopes.len() as u32;
        self.facts.scopes.push(Scope {
            qualname: format!("{prefix}{name}"),
            // Not what reading the property runs.
            name: match enclosing {
                Some(_) => self.name(name),
                None if decorated.is_setter => join(name_sym, sym("setter")),
                None => name_sym,
            },
            cls,
            is_method,
            enclosing,
            is_async: function.is_async,
            is_abstract: decorated.is_abstract,
            is_property: decorated.is_property,
            is_dunder: name.starts_with("__") && name.ends_with("__"),
            at,
            refs: (0, 0),
            params,
            locals: Vec::new(),
            holds: Vec::new(),
            returns,
            returned: Vec::new(),
            is_context,
            spawns: Vec::new(),
            nonlocals: Vec::new(),
        });
        if in_body && cls.is_none() && prefix.is_empty() {
            self.facts.functions.insert(name_sym, index);
        }
        let yields = std::mem::replace(&mut self.yields, decorated.is_context);
        self.scope_body(index, |this| {
            let start = this.facts.refs.len() as u32;
            this.held_body(&function.body, start, openings);
        });
        let positional = || function.parameters.posonlyargs.iter().chain(&function.parameters.args);
        for (name, position) in &mut self.facts.scopes[index as usize].spawns {
            *position = positional().position(|known| sym(known.name().as_str()) == *name);
        }
        self.yields = yields;
        self.current = current;
    }

    /// Reads a function's body.
    fn scope_body(&mut self, index: u32, read: impl FnOnce(&mut Self)) {
        let was_inside = std::mem::replace(&mut self.inside_function, true);
        let outer_waits = std::mem::take(&mut self.waits);
        let declared = std::mem::take(&mut self.declared);
        let current = self.current.replace(index);
        let reader = std::mem::replace(&mut self.reader, index);
        let tasks = std::mem::take(&mut self.tasks);
        let renamed = self.renamed.len();
        let renamed_from = std::mem::replace(&mut self.renamed_from, renamed);
        if renamed > 0 {
            let params = &self.facts.scopes[index as usize].params;
            self.renamed.extend(params.iter().map(|param| (param.name, param.name)));
        }
        let start = self.facts.refs.len() as u32;
        self.with_fate(Fate::Used, read);
        self.facts.scopes[index as usize].refs = (start, self.facts.refs.len() as u32);
        let waits = std::mem::replace(&mut self.waits, outer_waits);
        // A task that is returned is the caller's to wait for.
        let tasks = std::mem::replace(&mut self.tasks, tasks);
        let mut tasks: Vec<u32> = tasks.into_iter().filter(|task| !waits.gives(*task)).collect();
        for (start, end) in waits.run() {
            for read in &mut self.facts.refs[start as usize..end as usize] {
                read.idle = false;
            }
        }
        tasks.retain(|task| self.facts.refs[*task as usize].idle);
        if !tasks.is_empty() {
            let read = |read: &Ref| match self.facts.nodes[read.node as usize] {
                Node::Name(name) => Some(name),
                _ => None,
            };
            let refs = &self.facts.refs[start as usize..];
            let handed: Vec<Sym> =
                tasks.iter().filter_map(|task| read(&self.facts.refs[*task as usize])).collect();
            let spawns = self.facts.scopes[index as usize].params.iter().map(|param| param.name);
            let spawns = spawns.filter(|name| {
                let handed = handed.iter().filter(|handed| *handed == name).count();
                handed > 0 && handed == refs.iter().filter(|one| read(one) == Some(*name)).count()
            });
            let spawns = spawns.map(|name| (name, None)).collect();
            self.facts.scopes[index as usize].spawns = spawns;
        }
        self.renamed.truncate(renamed);
        self.renamed_from = renamed_from;
        self.declared = declared;
        self.reader = reader;
        self.inside_function = was_inside;
        self.current = current;
    }

    /// Reads a `lambda` as a function defined where it is written.
    ///
    /// One that is assigned a name runs where that name is used, as a nested function does.
    fn lambda(&mut self, lambda: &ExprLambda, assigned: Option<&str>) {
        if let Some(parameters) = &lambda.parameters {
            self.visit_parameters(parameters);
        }
        let around = &self.facts.scopes[self.reader as usize];
        let (cls, prefix) = (around.cls, format!("{}.", around.qualname));
        let start = lambda.range().start().to_u32();
        let (params, taken) = lambda
            .parameters
            .as_ref()
            .map_or_else(Default::default, |known| self.parameters(known));
        let name = match assigned {
            Some(name) => self.name(name),
            None => sym(&format!("<lambda {start}>")),
        };
        let index = self.facts.scopes.len() as u32;
        self.facts.scopes.push(Scope {
            qualname: format!("{prefix}{}", assigned.unwrap_or("<lambda>")),
            name,
            cls,
            is_method: false,
            enclosing: Some(self.reader),
            is_async: false,
            is_abstract: false,
            is_property: false,
            is_dunder: false,
            at: start,
            refs: (0, 0),
            params,
            locals: Vec::new(),
            holds: Vec::new(),
            returns: None,
            returned: Vec::new(),
            is_context: false,
            spawns: Vec::new(),
            nonlocals: Vec::new(),
        });
        self.scope_body(index, |this| {
            let start = this.facts.refs.len() as u32;
            this.wait_for(&lambda.body);
            this.visit_expr(&lambda.body);
            if let Some(opening) = taken {
                this.hold(&opening, opening.mask, start);
            }
        });
        if assigned.is_none() {
            let node = self.push(Node::Name(name));
            let range = lambda.range();
            self.read(node, (range.start().to_u32(), range.end().to_u32()));
        }
    }

    /// Reads a body that holds things from its start, each until it is released or the body ends.
    fn held_body(
        &mut self,
        body: &[Stmt],
        start: u32,
        openings: impl IntoIterator<Item = Opening>,
    ) {
        let mut openings: SmallVec<[Opening; 1]> = openings.into_iter().collect();
        for statement in body {
            self.visit_stmt(statement);
            if openings.is_empty() || self.config.releases.is_empty() {
                continue;
            }
            let Some((released, method)) = released(statement) else { continue };
            let Some(releases) = self.config.releases.get(&method).copied() else { continue };
            for opening in &mut openings {
                let is_it = |name: &String| {
                    released
                        .strip_prefix(name.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                };
                let mask = opening.mask & releases;
                if mask != 0 && opening.names.iter().any(is_it) {
                    self.hold(opening, mask, start);
                    opening.mask &= !mask;
                }
            }
        }
        for opening in &openings {
            self.hold(opening, opening.mask, start);
        }
    }

    fn hold(&mut self, opening: &Opening, mask: Mask, start: u32) {
        if let (true, Some(current)) = (mask != 0, self.current) {
            let refs = (start, self.facts.refs.len() as u32);
            self.facts.scopes[current as usize].holds.push(Hold {
                mask,
                refs,
                at: opening.at,
                guessed: opening.guessed,
            });
        }
    }

    /// The parameters, and what is held if the function is handed it.
    fn parameters(&mut self, parameters: &Parameters) -> (Vec<Param>, Option<Opening>) {
        let mut taken = Opening { mask: 0, at: u32::MAX, names: SmallVec::new(), guessed: UNKNOWN };
        let mut params: Vec<Param> = parameters
            .posonlyargs
            .iter()
            .chain(&parameters.args)
            .chain(&parameters.kwonlyargs)
            .filter_map(|with_default| {
                let parameter = &with_default.parameter;
                let name = parameter.name.as_str();
                let mut found = Matches::new();
                let config = self.config;
                let mask = match &parameter.annotation {
                    None => {
                        config.parameters.find(name, &mut found);
                        add(&mut self.facts.parameters, &found);
                        config.parameters.mask(&found)
                    }
                    Some(annotation) if !config.held_types.is_empty() => {
                        each_type(annotation, &mut |named| {
                            self.find(&config.held_types, named, &mut found);
                        });
                        add(&mut self.facts.held_types, &found);
                        config.held_types.mask(&found)
                    }
                    Some(_) => 0,
                };
                if mask != 0 {
                    taken.mask |= mask;
                    taken.at = taken.at.min(parameter.start().to_u32());
                    taken.names.push(name.to_owned());
                }
                // `lambda job=job: ...` keeps what `job` is around it.
                let is_kept = parameter.annotation.is_none()
                    && matches!(with_default.default.as_deref(), Some(Expr::Name(kept)) if kept.id.as_str() == name);
                (!is_kept).then(|| Param {
                    name: sym(name),
                    types: self.type_names(parameter.annotation.as_deref()),
                })
            })
            .collect();
        for many in parameters.vararg.iter().chain(&parameters.kwarg) {
            params.push(Param { name: sym(many.name.as_str()), types: Types::default() });
        }
        (params, (taken.mask != 0).then_some(taken))
    }

    fn opened(&mut self, found: &Matches) -> Mask {
        add(&mut self.facts.openers, found);
        self.config.openers.mask(found)
    }

    /// Finds what a `with` item opens: `write_session` in `db.write_session()`, `lock` in
    /// `self.lock`, `locks` in `locks[key]`, and `atomic` in `outbox(atomic())`.
    fn openers(&self, expr: &Expr, found: &mut Matches) {
        match expr {
            Expr::Name(_) | Expr::Attribute(_) => self.find(&self.config.openers, expr, found),
            Expr::Call(call) => {
                self.find(&self.config.openers, &call.func, found);
                let named = call.arguments.keywords.iter().map(|keyword| &keyword.value);
                for argument in call.arguments.args.iter().chain(named) {
                    if argument.is_call_expr() {
                        self.openers(argument, found);
                    }
                }
            }
            Expr::Subscript(subscript) => self.openers(&subscript.value, found),
            Expr::Await(awaited) => self.openers(&awaited.value, found),
            Expr::Named(named) => self.openers(&named.value, found),
            Expr::If(choice) => {
                self.openers(&choice.body, found);
                self.openers(&choice.orelse, found);
            }
            _ => {}
        }
    }

    fn type_names(&mut self, annotation: Option<&Expr>) -> Types {
        let start = self.facts.types.len() as u32;
        if let Some(annotation) = annotation {
            each_type(annotation, &mut |named| {
                if !is_bare(named)
                    && let Some(class) = self.class_of(named, true)
                {
                    self.facts.types.push(class);
                }
            });
        }
        Types { start, end: self.facts.types.len() as u32 }
    }

    /// Records what an expression reads, and what is known of its own type.
    fn expr(&mut self, expr: &Expr) -> u32 {
        let (node, is_load, range) = match expr {
            Expr::Name(name) => (Node::Name(self.name(name.id.as_str())), name.ctx, name.range()),
            Expr::Attribute(attribute) => {
                let value = self.value(&attribute.value);
                if !starts(attribute.attr.as_str())
                    && attribute.ctx == ExprContext::Load
                    && attribute.value.is_name_expr()
                    && self.fate != Fate::Handed
                    && !self.is_async()
                {
                    self.waits.on.extend(Place::of(&attribute.value));
                }
                (Node::Attr(value, sym(attribute.attr.as_str())), attribute.ctx, attribute.range())
            }
            Expr::Call(call) => return self.call(call),
            Expr::Lambda(lambda) => {
                self.lambda(lambda, None);
                return UNKNOWN;
            }
            Expr::Await(awaited) => {
                self.wait_for(&awaited.value);
                let mut node = UNKNOWN;
                self.with_fate(Fate::Waited, |this| node = this.expr(&awaited.value));
                return node;
            }
            Expr::UnaryOp(unary) => {
                self.value(&unary.operand);
                return UNKNOWN;
            }
            Expr::Compare(compare) => {
                for operand in &compare.operands {
                    self.value(operand);
                }
                return UNKNOWN;
            }
            Expr::If(choice) => {
                self.value(&choice.test);
                let (body, orelse) = (self.expr(&choice.body), self.expr(&choice.orelse));
                return self.push(Node::Either(body, orelse));
            }
            Expr::BoolOp(choice) if choice.op == BoolOp::Or => {
                let first = self.expr(&choice.values[0]);
                let mut nodes = vec![first];
                nodes.extend(choice.values[1..].iter().map(|value| self.expr(value)));
                return self.either(nodes);
            }
            Expr::Named(named) => {
                let node = self.expr(&named.value);
                self.visit_expr(&named.target);
                if let (Expr::Name(name), true) = (&*named.target, node != UNKNOWN) {
                    self.local(Local::Given(self.name(name.id.as_str()), node));
                }
                return node;
            }
            Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) => {
                let (elements, generators): ([Option<&Expr>; 2], &[Comprehension]) = match expr {
                    Expr::ListComp(list) => ([Some(&list.elt), None], &list.generators),
                    Expr::SetComp(set) => ([Some(&set.elt), None], &set.generators),
                    Expr::DictComp(dict) => {
                        ([dict.key.as_deref(), Some(&dict.value)], &dict.generators)
                    }
                    Expr::Generator(made) => ([Some(&made.elt), None], &made.generators),
                    _ => return UNKNOWN,
                };
                let comprehending = std::mem::replace(&mut self.comprehending, true);
                // Only what it goes through first is read outside of it.
                if let Some(first) = generators.first() {
                    self.wait_for(&first.iter);
                    self.expr(&first.iter);
                }
                let renamed = self.renamed.len();
                for generator in generators {
                    each_name(&generator.target, &mut |name| {
                        self.renamed.push((name, join(name, sym("<comprehension>"))));
                    });
                }
                for (index, generator) in generators.iter().enumerate() {
                    if index > 0 {
                        self.wait_for(&generator.iter);
                        self.expr(&generator.iter);
                    }
                    self.expr(&generator.target);
                    for test in &generator.ifs {
                        self.expr(test);
                    }
                }
                self.comprehending = comprehending;
                for element in elements.into_iter().flatten() {
                    self.expr(element);
                }
                self.renamed.truncate(renamed);
                return UNKNOWN;
            }
            Expr::Yield(yielded) if let (true, Some(value)) = (self.yields, &yielded.value) => {
                let node = self.expr(value);
                self.returned(node);
                return UNKNOWN;
            }
            _ => {
                walk_expr(self, expr);
                return UNKNOWN;
            }
        };
        let node = self.push(node);
        if let (Expr::Name(name), ExprContext::Store, false) = (expr, is_load, self.comprehending)
            && !self.declared.contains(&sym(name.id.as_str()))
        {
            self.binds(name.id.as_str());
        }
        if is_load == ExprContext::Load {
            if let Expr::Name(_) = expr
                && self.fate != Fate::Handed
                && !self.is_async()
            {
                self.waits.on.extend(Place::of(expr));
            }
            self.read(node, (range.start().to_u32(), range.end().to_u32()));
        }
        node
    }

    fn read(&mut self, node: u32, (start, end): (u32, u32)) {
        self.facts.refs.push(Ref {
            scope: self.reader,
            node,
            start,
            end,
            called: false,
            idle: self.fate == Fate::Handed,
            value: false,
            spawned: false,
            entered: false,
            handed: UNKNOWN,
        });
    }

    fn call(&mut self, call: &ExprCall) -> u32 {
        let spawned = std::mem::take(&mut self.spawning);
        let func = self.expr(&call.func);
        let called = last_name(&call.func);
        if called.is_some()
            && let Some(read) = self.facts.refs.last_mut()
        {
            read.called = true;
            read.spawned = spawned;
        }
        self.waits.called.extend(Place::of(&call.func));
        if let Expr::Attribute(attribute) = &*call.func
            && matches!(attribute.attr.as_str(), "join" | "result" | "get" | "wait")
        {
            self.waits.joined.extend(Place::of(&attribute.value));
        }
        let fate = match self.fate {
            _ if called.is_some_and(defers) => Fate::Handed,
            _ if self.waits_itself(&call.func) => Fate::Used,
            Fate::Dropped => Fate::Handed,
            // What a class is handed it keeps, unless it is waited for right here.
            Fate::Used if called.is_some_and(is_class_name) => Fate::Handed,
            Fate::Waited => Fate::Used,
            fate => fate,
        };
        let is_task = called.is_some_and(is_task);
        self.with_fate(fate, |this| {
            for (position, argument) in call.arguments.args.iter().enumerate() {
                this.spawning = is_task && argument.is_call_expr();
                if is_task && argument.is_name_expr() {
                    this.tasks.push(this.facts.refs.len() as u32);
                }
                this.argument(func, Argument::Position(position), argument);
            }
            for keyword in &call.arguments.keywords {
                match &keyword.arg {
                    Some(name) => {
                        let name = Argument::Name(sym(name.as_str()));
                        this.argument(func, name, &keyword.value);
                    }
                    None => this.visit_expr(&keyword.value),
                }
            }
        });
        if matches!(&*call.func, Expr::Name(name) if name.id.as_str() == "super") {
            return self.push(Node::Super);
        }
        let class = self.class_of(&call.func, false).unwrap_or(EMPTY);
        self.push(Node::Call(class, func))
    }

    /// Reads an argument of a call, noting which one it is if it is itself a call.
    fn argument(&mut self, func: u32, argument: Argument, value: &Expr) {
        let start = self.facts.refs.len();
        self.expr(value);
        if let (Expr::Call(call), true) = (value, func != UNKNOWN) {
            let range = call.func.range();
            let at = (range.start().to_u32(), range.end().to_u32());
            let made =
                self.facts.refs[start..].iter_mut().find(|read| (read.start, read.end) == at);
            if let Some(made) = made {
                made.handed = self.facts.handed.len() as u32;
                self.facts.handed.push(Handed { func, argument });
            }
        }
    }

    fn is_async(&self) -> bool {
        self.current.is_some_and(|current| self.facts.scopes[current as usize].is_async)
    }

    /// Reads an expression only for its value, which does not run a function it may name.
    fn value(&mut self, expr: &Expr) -> u32 {
        let waited = self.waits.on.len();
        let node = self.expr(expr);
        if matches!(expr, Expr::Attribute(_) | Expr::Name(_))
            && let Some(read) = self.facts.refs.last_mut()
        {
            read.value = true;
            // Reading it noted the name it starts with, last, as waited for.
            let noted = match expr {
                Expr::Attribute(attribute) => Place::of(&attribute.value),
                _ => Place::of(expr),
            };
            if self.waits.on.len() > waited && self.waits.on.last().copied() == noted {
                self.waits.on.pop();
            }
        }
        node
    }

    fn with_fate(&mut self, fate: Fate, read: impl FnOnce(&mut Self)) {
        let before = std::mem::replace(&mut self.fate, fate);
        read(self);
        self.fate = before;
    }

    /// Reads an expression that runs only what is waited for at a place, if there is one.
    fn unless_waited_for(
        &mut self,
        expr: &Expr,
        fate: Fate,
        kept: Kept,
        place: Option<Place>,
    ) -> u32 {
        let start = self.facts.refs.len() as u32;
        let mut node = UNKNOWN;
        self.with_fate(fate, |this| node = this.expr(expr));
        if let Some(place) = place {
            self.waits.kept.push((place, kept, (start, self.facts.refs.len() as u32)));
            let waited = self.waits.on.len();
            self.wait_for(expr);
            let behind = self.waits.on.split_off(waited);
            self.waits.handed_on.push((place, behind));
        }
        node
    }

    /// Whether a call runs what it is handed though nothing waits for the call.
    fn waits_itself(&self, func: &Expr) -> bool {
        match func {
            Expr::Attribute(attribute) => {
                matches!(attribute.attr.as_str(), "run" | "run_sync" | "run_until_complete")
                    || matches!(&*attribute.value, Expr::Name(name) if self.waits.groups.contains(&sym(name.id.as_str())))
            }
            _ => false,
        }
    }

    /// Notes the places an expression that is waited for takes its value from.
    fn wait_for(&mut self, expr: &Expr) {
        if let Some(place) = Place::of(expr) {
            self.waits.on.push(place);
            return;
        }
        match expr {
            Expr::Call(call) => {
                self.waits.on.extend(Place::of(&call.func));
                for argument in &call.arguments.args {
                    self.wait_for(argument);
                }
            }
            Expr::Starred(starred) => self.wait_for(&starred.value),
            Expr::List(list) => list.elts.iter().for_each(|item| self.wait_for(item)),
            Expr::Set(set) => set.elts.iter().for_each(|item| self.wait_for(item)),
            Expr::Tuple(tuple) => tuple.elts.iter().for_each(|item| self.wait_for(item)),
            _ => {}
        }
    }

    /// Reads what is assigned, which runs what its calls are handed if it is waited for.
    fn assigned_value(&mut self, targets: &[Expr], value: &Expr) -> u32 {
        let kept = Kept::new(value);
        let node = match targets {
            [target @ Expr::Name(_)] => {
                let is_name = matches!(value, Expr::Name(_) | Expr::Attribute(_));
                let fate = if is_name { Fate::Handed } else { Fate::Dropped };
                self.unless_waited_for(value, fate, kept, Place::of(target))
            }
            [target @ (Expr::Attribute(_) | Expr::Subscript(_))] => {
                self.unless_waited_for(value, Fate::Handed, kept, Place::of(target))
            }
            _ => self.expr(value),
        };
        for target in targets {
            self.visit_expr(target);
        }
        node
    }

    /// One of several nodes, in a tree no deeper than it needs to be.
    fn either(&mut self, mut nodes: Vec<u32>) -> u32 {
        while nodes.len() > 1 {
            nodes = nodes
                .chunks(2)
                .map(|pair| match pair {
                    [one, other] => self.push(Node::Either(*one, *other)),
                    one => one[0],
                })
                .collect();
        }
        nodes[0]
    }

    fn push(&mut self, node: Node) -> u32 {
        self.facts.nodes.push(node);
        self.facts.nodes.len() as u32 - 1
    }

    fn assigned(&mut self, target: &Expr, value: &Expr, node: u32) {
        let Some(current) = self.current else { return };
        let Expr::Attribute(attribute) = target else { return };
        if !is_self(&attribute.value) {
            return;
        }
        let scope = &self.facts.scopes[current as usize];
        let (true, Some(cls)) = (scope.is_method, scope.cls) else { return };
        let types = match value {
            Expr::Name(name) => {
                let name = sym(name.id.as_str());
                let param = scope.params.iter().find(|param| param.name == name);
                param.map(|param| param.types).filter(|types| types.start < types.end)
            }
            Expr::Call(call) if called_name(value).is_some_and(is_class_name) => {
                self.class_of(&call.func, true).map(|built| {
                    let start = self.facts.types.len() as u32;
                    self.facts.types.push(built);
                    Types { start, end: start + 1 }
                })
            }
            _ => None,
        };
        let attr = sym(attribute.attr.as_str());
        let from = From { scope: current, node };
        self.facts.attrs.push(AttrType { cls, attr, types, from });
    }

    /// Reads `targets = value`.
    fn assign(&mut self, targets: &[Expr], value: &Expr) {
        if let ([Expr::Name(name)], Expr::Lambda(lambda)) = (targets, value) {
            self.binds(name.id.as_str());
            return self.lambda(lambda, Some(name.id.as_str()));
        }
        let node = self.assigned_value(targets, value);
        for target in targets {
            self.assigned(target, value, node);
        }
        for target in targets.iter().filter_map(Expr::as_name_expr).filter(|_| node != UNKNOWN) {
            let name = sym(target.id.as_str());
            if !self.declared.contains(&name) {
                self.local(Local::Given(self.name(target.id.as_str()), node));
            } else if let Some(scope) = self.current {
                let from = From { scope, node };
                self.facts.globals.push(Global { name, types: None, from });
            }
        }
    }

    /// Reads what a function returns, which its caller may wait for, but not if it is a task.
    fn returned_value(&mut self, value: &Expr, is_all: bool) -> u32 {
        match value {
            Expr::Tuple(tuple) => {
                for item in &tuple.elts {
                    self.returned_value(item, false);
                }
                UNKNOWN
            }
            Expr::Name(_) | Expr::Attribute(_) if Place::of(value).is_some() => {
                let waited = self.waits.on.len();
                self.wait_for(value);
                let node = self.expr(value);
                let returned = self.waits.on.split_off(waited);
                if is_all {
                    self.waits.given.extend(&returned);
                }
                self.waits.returned.extend(returned);
                node
            }
            _ if makes_tasks(value) => {
                let mut node = UNKNOWN;
                let tasks = self.tasks.len();
                self.with_fate(Fate::Dropped, |this| node = this.expr(value));
                if is_all {
                    self.tasks.truncate(tasks);
                }
                node
            }
            _ => {
                self.wait_for(value);
                self.expr(value)
            }
        }
    }

    /// Notes what a function that does not say so returns.
    fn returned(&mut self, node: u32) {
        if let (true, Some(current)) = (node != UNKNOWN, self.current) {
            let scope = &mut self.facts.scopes[current as usize];
            if scope.returns.is_none() {
                scope.returned.push(node);
            }
        }
    }

    /// Notes that a function binds a name to something, which may be only when an import fails.
    fn binds(&mut self, name: &str) {
        let here = self.name(name);
        if here == sym(name) {
            self.local(Local::Set(here));
        }
    }

    fn local(&mut self, local: Local) {
        if let Some(current) = self.current {
            self.facts.scopes[current as usize].locals.push(local);
        }
    }
}

/// Whether an annotation leaves the type to the value.
fn is_bare(annotation: &Expr) -> bool {
    matches!(last_name(annotation), Some("Any" | "ClassVar" | "Final" | "object"))
}

fn is_self(expr: &Expr) -> bool {
    matches!(expr, Expr::Name(name) if name.id.as_str() == "self")
}

fn called_name(expr: &Expr) -> Option<&str> {
    expr.as_call_expr().and_then(|call| last_name(&call.func))
}

fn last_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(name) => Some(name.id.as_str()),
        Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
        _ => None,
    }
}

/// The parts of a dotted name, or of the end of one, and whether they are all of it.
fn parts_of<'e>(expr: &'e Expr, parts: &mut SmallVec<[&'e str; 4]>) -> bool {
    match expr {
        Expr::Name(name) => {
            parts.push(name.id.as_str());
            true
        }
        Expr::Attribute(attribute) => {
            let is_whole = parts_of(&attribute.value, parts);
            parts.push(attribute.attr.as_str());
            is_whole
        }
        _ => false,
    }
}

fn add(known: &mut Matches, found: &Matches) {
    for index in found {
        if !known.contains(index) {
            known.push(*index);
        }
    }
}

/// Whether a class runs what it is handed on its own, once started.
fn is_thread(name: &str) -> bool {
    matches!(name, "Thread" | "Timer" | "Process")
}

/// Whether a call runs the coroutine it is handed on its own.
fn is_task(name: &str) -> bool {
    matches!(name, "create_task" | "ensure_future" | "run_coroutine_threadsafe")
}

/// Whether an expression is a task, or several.
fn makes_tasks(expr: &Expr) -> bool {
    match expr {
        Expr::Call(call) => last_name(&call.func).is_some_and(is_task),
        Expr::ListComp(list) => makes_tasks(&list.elt),
        Expr::SetComp(set) => makes_tasks(&set.elt),
        Expr::List(list) => list.elts.first().is_some_and(makes_tasks),
        Expr::Set(set) => set.elts.first().is_some_and(makes_tasks),
        Expr::If(choice) => makes_tasks(&choice.body) || makes_tasks(&choice.orelse),
        _ => false,
    }
}

/// Calls `found` with each name a target binds.
fn each_name(target: &Expr, found: &mut dyn FnMut(Sym)) {
    match target {
        Expr::Name(name) => found(sym(name.id.as_str())),
        Expr::Starred(starred) => each_name(&starred.value, found),
        Expr::Tuple(tuple) => tuple.elts.iter().for_each(|item| each_name(item, found)),
        Expr::List(list) => list.elts.iter().for_each(|item| each_name(item, found)),
        _ => {}
    }
}

/// Whether an attribute of what runs a function, or of what keeps it, does not wait for it.
fn starts(attr: &str) -> bool {
    matches!(
        attr,
        "add"
            | "add_done_callback"
            | "append"
            | "cancel"
            | "cancelled"
            | "daemon"
            | "discard"
            | "done"
            | "extend"
            | "get_loop"
            | "is_alive"
            | "name"
            | "set_name"
            | "start"
    )
}

/// Whether what a call is handed runs later, even if the call is waited for.
fn defers(called: &str) -> bool {
    matches!(
        called,
        "add_done_callback"
            | "add_event_handler"
            | "add_listener"
            | "add_signal_handler"
            | "call_at"
            | "call_later"
            | "call_soon"
            | "call_soon_threadsafe"
            | "enqueue"
            | "enqueue_at"
            | "enqueue_in"
            | "on_commit"
    )
}

/// The blocks directly in a statement that is not a class or a function.
fn each_block<'s>(statement: &'s Stmt, read: &mut dyn FnMut(&'s [Stmt])) {
    match statement {
        Stmt::If(branch) => {
            read(&branch.body);
            branch.elif_else_clauses.iter().for_each(|clause| read(&clause.body));
        }
        Stmt::Try(tried) => {
            read(&tried.body);
            for ExceptHandler::ExceptHandler(handler) in &tried.handlers {
                read(&handler.body);
            }
            read(&tried.orelse);
            read(&tried.finalbody);
        }
        Stmt::With(with) => read(&with.body),
        Stmt::For(each) => {
            read(&each.body);
            read(&each.orelse);
        }
        Stmt::While(repeated) => {
            read(&repeated.body);
            read(&repeated.orelse);
        }
        Stmt::Match(matched) => matched.cases.iter().for_each(|case| read(&case.body)),
        _ => {}
    }
}

/// What a statement calls a method of, and the method: `s` and `commit` for `await s.commit()`.
fn released(statement: &Stmt) -> Option<(String, Sym)> {
    let value = &*statement.as_expr_stmt()?.value;
    let call = value.as_await_expr().map_or(value, |awaited| &awaited.value).as_call_expr()?;
    let method = call.func.as_attribute_expr()?;
    Some((written(&method.value)?, sym(method.attr.as_str())))
}

fn written(expr: &Expr) -> Option<String> {
    let mut parts = SmallVec::new();
    parts_of(expr, &mut parts).then(|| parts.join("."))
}

/// Calls `found` with each class a value of an annotation may be of.
///
/// A generic is only the class it is of: `dict[str, Client]` is a `dict`.
fn each_type(annotation: &Expr, found: &mut dyn FnMut(&Expr)) {
    let is_wrapper = |expr: &Expr| {
        matches!(
            last_name(expr),
            Some(
                "Annotated"
                    | "ClassVar"
                    | "Final"
                    | "Mapped"
                    | "NotRequired"
                    | "Optional"
                    | "ReadOnly"
                    | "Required"
                    | "Union"
            )
        )
    };
    match annotation {
        Expr::Name(_) | Expr::Attribute(_) if !is_wrapper(annotation) => found(annotation),
        Expr::BinOp(either) => {
            each_type(&either.left, found);
            each_type(&either.right, found);
        }
        Expr::Subscript(generic) if !is_wrapper(&generic.value) => {
            each_type(&generic.value, found);
        }
        Expr::Subscript(wrapper) => match &*wrapper.slice {
            Expr::Tuple(tuple) if last_name(&wrapper.value) == Some("Union") => {
                tuple.elts.iter().for_each(|one| each_type(one, found));
            }
            Expr::Tuple(tuple) => {
                tuple.elts.iter().take(1).for_each(|one| each_type(one, found));
            }
            one => each_type(one, found),
        },
        Expr::StringLiteral(quoted) => {
            let quoted = quoted.value.to_str();
            // Longer than any type, and long enough to nest too deeply.
            if quoted.len() < 10_000
                && let Ok(parsed) = parse_expression(quoted)
            {
                each_type(parsed.expr(), found);
            }
        }
        _ => {}
    }
}

impl<'a> Visitor<'a> for Extractor<'_> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        self.expr(expr);
    }

    fn visit_except_handler(&mut self, handler: &'a ExceptHandler) {
        let ExceptHandler::ExceptHandler(caught) = handler;
        if let Some(name) = &caught.name {
            self.binds(name.as_str());
        }
        walk_except_handler(self, handler);
    }

    fn visit_pattern(&mut self, pattern: &'a Pattern) {
        let name = match pattern {
            Pattern::MatchAs(known) => known.name.as_ref(),
            Pattern::MatchStar(rest) => rest.name.as_ref(),
            Pattern::MatchMapping(mapping) => mapping.rest(),
            _ => None,
        };
        if let Some(name) = name {
            self.binds(name.as_str());
        }
        walk_pattern(self, pattern);
    }

    fn visit_stmt(&mut self, statement: &'a Stmt) {
        match statement {
            Stmt::FunctionDef(function) if let Some(current) = self.current => {
                let scope = &self.facts.scopes[current as usize];
                let (cls, prefix) = (scope.cls, format!("{}.", scope.qualname));
                self.binds(function.name.as_str());
                self.function(function, cls, false, Some(current), &prefix);
            }
            Stmt::ClassDef(class) if let Some(current) = self.current => {
                let prefix = format!("{}.", self.facts.scopes[current as usize].qualname);
                let at = self.class(class, &prefix);
                self.local(Local::Class(self.name(class.name.as_str()), at));
            }
            Stmt::AnnAssign(assign) if let Some(current) = self.current => {
                // `x: Final = value` says nothing of its type.
                let is_bare = is_bare(&assign.annotation);
                match &*assign.target {
                    _ if is_bare => {}
                    Expr::Name(name) => {
                        let types = self.type_names(Some(&assign.annotation));
                        self.local(Local::Annotated(self.name(name.id.as_str()), types));
                    }
                    Expr::Attribute(attribute) if is_self(&attribute.value) => {
                        let scope = &self.facts.scopes[current as usize];
                        if let (true, Some(cls)) = (scope.is_method, scope.cls) {
                            let types = Some(self.type_names(Some(&assign.annotation)));
                            let attr = sym(attribute.attr.as_str());
                            self.facts.attrs.push(AttrType {
                                cls,
                                attr,
                                types,
                                from: From::NOTHING,
                            });
                        }
                    }
                    _ => {}
                }
                self.visit_annotation(&assign.annotation);
                let targets = std::slice::from_ref(&*assign.target);
                match &assign.value {
                    Some(value) if is_bare => self.assign(targets, value),
                    Some(value) => {
                        self.assigned_value(targets, value);
                    }
                    None => self.visit_expr(&assign.target),
                }
            }
            Stmt::Assign(assign) => self.assign(&assign.targets, &assign.value),
            Stmt::Expr(statement) => {
                let place = match &*statement.value {
                    Expr::Call(call) => match &*call.func {
                        Expr::Attribute(attribute)
                            if matches!(attribute.attr.as_str(), "add" | "append" | "extend") =>
                        {
                            Place::of(&attribute.value)
                        }
                        _ => None,
                    },
                    _ => None,
                };
                self.unless_waited_for(&statement.value, Fate::Dropped, Kept::Result, place);
            }
            Stmt::Return(returned) => {
                if let Some(value) = &returned.value {
                    let node = self.returned_value(value, true);
                    self.returned(node);
                }
            }
            Stmt::Import(_) | Stmt::ImportFrom(_) if self.current.is_some() => {
                self.imported(statement, &mut |this, bound, binding, full| {
                    if this.declared.contains(&sym(bound)) {
                        this.bind(bound, binding, full);
                    } else {
                        this.bind_here(bound, binding, full);
                    }
                });
            }
            Stmt::Nonlocal(nonlocal) if let Some(current) = self.current => {
                let names = nonlocal.names.iter().map(|name| self.name(name.as_str())).collect();
                let known: Vec<Sym> = names;
                self.facts.scopes[current as usize].nonlocals.extend(known);
            }
            Stmt::Global(global) => {
                self.declared.extend(global.names.iter().map(|name| sym(name.as_str())));
            }
            Stmt::For(each) => {
                self.wait_for(&each.iter);
                self.with_fate(Fate::Waited, |this| this.visit_expr(&each.iter));
                self.visit_expr(&each.target);
                self.visit_body(&each.body);
                self.visit_body(&each.orelse);
            }
            Stmt::If(branch) => {
                self.value(&branch.test);
                self.visit_body(&branch.body);
                for clause in &branch.elif_else_clauses {
                    if let Some(test) = &clause.test {
                        self.value(test);
                    }
                    self.visit_body(&clause.body);
                }
            }
            Stmt::While(repeated) => {
                self.value(&repeated.test);
                self.visit_body(&repeated.body);
                self.visit_body(&repeated.orelse);
            }
            Stmt::With(with) => {
                let at = with.range.start().to_u32();
                let mut opening = Opening { mask: 0, at, names: SmallVec::new(), guessed: UNKNOWN };
                // What the `with` opens after it is opened while it is held.
                let mut start = None;
                let mut opened = 0;
                for item in &with.items {
                    let mut found = Matches::new();
                    self.openers(&item.context_expr, &mut found);
                    let bound = item.optional_vars.as_deref().and_then(Expr::as_name_expr);
                    if !found.is_empty() {
                        opening.mask |= self.opened(&found);
                        opening.names.extend(bound.map(|name| name.id.to_string()));
                        let opened = match &item.context_expr {
                            Expr::Call(call) => {
                                call.func.as_attribute_expr().map(|method| &*method.value)
                            }
                            other => Some(other),
                        };
                        opening.names.extend(opened.and_then(written));
                    }
                    self.wait_for(&item.context_expr);
                    if let (true, Some(name)) = (with.is_async, bound) {
                        self.waits.groups.push(sym(name.id.as_str()));
                    }
                    let mut node = UNKNOWN;
                    self.with_fate(Fate::Waited, |this| node = this.expr(&item.context_expr));
                    if let Some(target) = &item.optional_vars {
                        self.visit_expr(target);
                    }
                    if !found.is_empty() {
                        opened += 1;
                        let is_guess = opened == 1 && self.config.openers.are_globs(&found);
                        opening.guessed = if is_guess { node } else { UNKNOWN };
                    }
                    if let (Some(name), true) = (bound, node != UNKNOWN) {
                        self.local(Local::Entered(self.name(name.id.as_str()), node));
                    }
                    if node != UNKNOWN {
                        let run = if with.is_async {
                            ["__aenter__", "__aexit__"]
                        } else {
                            ["__enter__", "__exit__"]
                        };
                        let range = item.context_expr.range();
                        for name in run {
                            let node = self.push(Node::Attr(node, sym(name)));
                            self.read(node, (range.start().to_u32(), range.end().to_u32()));
                            if let Some(read) = self.facts.refs.last_mut() {
                                (read.called, read.entered) = (true, true);
                            }
                        }
                    }
                    if opening.mask != 0 && start.is_none() {
                        start = Some(self.facts.refs.len() as u32);
                    }
                }
                let start = start.unwrap_or(self.facts.refs.len() as u32);
                self.held_body(&with.body, start, [opening]);
            }
            _ => walk_stmt(self, statement),
        }
    }
}

#[derive(Default)]
struct Decorated {
    is_property: bool,
    /// Or deletes it.
    is_setter: bool,
    is_abstract: bool,
    is_context: bool,
}

impl Decorated {
    fn new(decorators: &[Decorator]) -> Self {
        let mut decorated = Self::default();
        for decorator in decorators {
            decorated.visit_expr(&decorator.expression);
        }
        decorated
    }
}

impl<'a> Visitor<'a> for Decorated {
    fn visit_expr(&mut self, expr: &'a Expr) {
        let name = match expr {
            Expr::Name(name) => name.id.as_str(),
            Expr::Attribute(attribute) => attribute.attr.as_str(),
            _ => "",
        };
        self.is_property |= matches!(name, "property" | "cached_property");
        self.is_setter |= expr.is_attribute_expr() && matches!(name, "setter" | "deleter");
        self.is_abstract |= name == "abstractmethod";
        self.is_context |= matches!(name, "contextmanager" | "asynccontextmanager");
        walk_expr(self, expr);
    }
}

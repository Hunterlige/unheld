//! What one file says, kept without its syntax tree.

use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ruff_python_ast::{
    Decorator, Expr, ExprContext, Parameters, Stmt, StmtClassDef, StmtFunctionDef,
};
use ruff_text_size::Ranged;
use rustc_hash::FxHashMap;

use crate::config::{Config, Mask, is_class_name};
use crate::sym::{Sym, sym};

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
    /// A call to something by this name.
    Call(Sym),
}

/// A name or attribute read in a function.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ref {
    pub node: u32,
    pub start: u32,
    pub end: u32,
    pub called: bool,
}

#[derive(Debug)]
pub(crate) struct Param {
    pub name: Sym,
    pub types: Types,
}

#[derive(Debug)]
pub(crate) enum Local {
    Annotated(Sym, Types),
    Built(Sym, Sym),
}

/// A `with` or `async with` that holds something.
#[derive(Debug)]
pub(crate) struct Hold {
    pub mask: Mask,
    pub refs: (u32, u32),
    pub at: u32,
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
    /// The rules whose held thing it is handed.
    pub takes: Mask,
    pub at: u32,
    /// Everything its body reads, functions defined inside it included.
    pub refs: (u32, u32),
    pub params: Vec<Param>,
    pub locals: Vec<Local>,
    pub holds: Vec<Hold>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Binding {
    pub origin: Sym,
    pub imported: Option<Sym>,
    /// `origin.imported`, or `origin` for a plain import.
    pub full: Sym,
}

#[derive(Debug)]
pub(crate) struct AttrType {
    pub cls: Sym,
    pub attr: Sym,
    /// None for a value whose type is not known.
    pub types: Option<Types>,
}

#[derive(Debug, Default)]
pub(crate) struct FileFacts {
    pub module: Sym,
    pub module_name: String,
    pub top: Sym,
    pub types: Vec<Sym>,
    pub nodes: Vec<Node>,
    pub refs: Vec<Ref>,
    pub scopes: Vec<Scope>,
    pub classes: Vec<(Sym, Types)>,
    pub attrs: Vec<AttrType>,
    pub bindings: FxHashMap<Sym, Binding>,
    /// Module-level functions, by name, to their scope.
    pub functions: FxHashMap<Sym, u32>,
    /// Class names here that a rule's glob matches.
    pub class_masks: Vec<(Sym, Mask)>,
}

impl FileFacts {
    #[inline]
    pub fn types(&self, types: Types) -> &[Sym] {
        &self.types[types.start as usize..types.end as usize]
    }

    #[inline]
    pub fn refs(&self, range: (u32, u32)) -> &[Ref] {
        &self.refs[range.0 as usize..range.1 as usize]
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
        module: sym(&module_name),
        top: sym(module_name.split('.').next().unwrap_or("")),
        module_name,
        nodes: Vec::with_capacity(source_len / 24),
        refs: Vec::with_capacity(source_len / 24),
        ..FileFacts::default()
    };
    let mut extractor = Extractor { config, facts, current: None, inside_function: false };
    extractor.imports(is_package, body);
    extractor.body(body, None, "");
    extractor.facts
}

struct Extractor<'c> {
    config: &'c Config,
    facts: FileFacts,
    /// The function whose own statements are being read.
    current: Option<u32>,
    inside_function: bool,
}

impl Extractor<'_> {
    fn imports(&mut self, is_package: bool, body: &[Stmt]) {
        let module = self.facts.module_name.clone();
        let package = if is_package {
            module.as_str()
        } else {
            module.rsplit_once('.').map_or("", |(package, _)| package)
        };
        for statement in body {
            match statement {
                Stmt::Import(import) => {
                    for alias in &import.names {
                        let (bound, origin) = match &alias.asname {
                            Some(asname) => (asname.as_str(), alias.name.as_str()),
                            None => {
                                let top = alias.name.split('.').next().unwrap_or("");
                                (top, top)
                            }
                        };
                        let origin = sym(origin);
                        self.facts
                            .bindings
                            .insert(sym(bound), Binding { origin, imported: None, full: origin });
                    }
                }
                Stmt::ImportFrom(import) => {
                    let mut base = if import.level == 0 { "" } else { package };
                    for _ in 1..import.level {
                        base = base.rsplit_once('.').map_or("", |(parent, _)| parent);
                    }
                    let source = import.module.as_ref().map_or("", |module| module.as_str());
                    let origin = match (base, source) {
                        ("", only) | (only, "") => only.to_owned(),
                        (base, source) => format!("{base}.{source}"),
                    };
                    let origin_sym = sym(&origin);
                    for alias in &import.names {
                        let bound = alias.asname.as_ref().unwrap_or(&alias.name);
                        let binding = Binding {
                            origin: origin_sym,
                            imported: Some(sym(alias.name.as_str())),
                            full: sym(&format!("{origin}.{}", alias.name.as_str())),
                        };
                        self.facts.bindings.insert(sym(bound.as_str()), binding);
                    }
                }
                _ => {}
            }
        }
    }

    /// The statements of a module or a class.
    fn body(&mut self, body: &[Stmt], cls: Option<Sym>, prefix: &str) {
        let current = self.current.take();
        for statement in body {
            match statement {
                Stmt::ClassDef(class) => self.class(class, prefix),
                Stmt::FunctionDef(function) => self.function(function, cls, true, None, prefix),
                Stmt::AnnAssign(assign) if cls.is_some() => {
                    if let (Expr::Name(name), Some(cls)) = (&*assign.target, cls) {
                        let types = Some(self.type_names(Some(&assign.annotation)));
                        let attr = sym(name.id.as_str());
                        self.facts.attrs.push(AttrType { cls, attr, types });
                    }
                    if self.inside_function {
                        walk_stmt(self, statement);
                    }
                }
                _ if self.inside_function => self.visit_stmt(statement),
                _ => {}
            }
        }
        self.current = current;
    }

    fn class(&mut self, class: &StmtClassDef, prefix: &str) {
        let name = class.name.as_str();
        let name_sym = sym(name);
        let start = self.facts.types.len() as u32;
        let mut names = TypeNames { config: self.config, facts: &mut self.facts };
        for base in class.arguments.iter().flat_map(|arguments| &arguments.args) {
            // `Box` alone is a base in `class Parcel(Box[Mailer])`.
            names.visit_expr(base.as_subscript_expr().map_or(base, |generic| &generic.value));
        }
        let bases = Types { start, end: self.facts.types.len() as u32 };
        self.facts.classes.push((name_sym, bases));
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
        self.body(&class.body, Some(name_sym), &format!("{prefix}{name}."));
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
            self.facts.attrs.push(AttrType { cls, attr: name_sym, types });
        }
        let (params, takes) = self.parameters(&function.parameters);
        let index = self.facts.scopes.len() as u32;
        self.facts.scopes.push(Scope {
            qualname: format!("{prefix}{name}"),
            name: name_sym,
            cls,
            is_method,
            enclosing,
            is_async: function.is_async,
            is_abstract: decorated.is_abstract,
            takes,
            at: function.name.start().to_u32(),
            refs: (0, 0),
            params,
            locals: Vec::new(),
            holds: Vec::new(),
        });
        if in_body && cls.is_none() && prefix.is_empty() {
            self.facts.functions.insert(name_sym, index);
        }
        let was_inside = std::mem::replace(&mut self.inside_function, true);
        self.current = Some(index);
        let start = self.facts.refs.len() as u32;
        for statement in &function.body {
            self.visit_stmt(statement);
        }
        self.facts.scopes[index as usize].refs = (start, self.facts.refs.len() as u32);
        self.inside_function = was_inside;
        self.current = current;
    }

    fn parameters(&mut self, parameters: &Parameters) -> (Vec<Param>, Mask) {
        let mut takes = 0;
        let params = parameters
            .posonlyargs
            .iter()
            .chain(&parameters.args)
            .chain(&parameters.kwonlyargs)
            .map(|with_default| {
                let parameter = &with_default.parameter;
                let name = sym(parameter.name.as_str());
                match &parameter.annotation {
                    None => {
                        takes |= self.config.parameters.get(&name).copied().unwrap_or(0);
                    }
                    Some(annotation) if !self.config.held_types.is_empty() => {
                        let mut held = HeldTypes { config: self.config, mask: 0 };
                        held.visit_expr(annotation);
                        takes |= held.mask;
                    }
                    Some(_) => {}
                }
                Param { name, types: self.type_names(parameter.annotation.as_deref()) }
            })
            .collect();
        (params, takes)
    }

    fn type_names(&mut self, annotation: Option<&Expr>) -> Types {
        let start = self.facts.types.len() as u32;
        if let Some(annotation) = annotation {
            TypeNames { config: self.config, facts: &mut self.facts }.visit_expr(annotation);
        }
        Types { start, end: self.facts.types.len() as u32 }
    }

    /// Records what an expression reads, and what is known of its own type.
    fn expr(&mut self, expr: &Expr) -> u32 {
        let (node, is_load, range) = match expr {
            Expr::Name(name) => (Node::Name(sym(name.id.as_str())), name.ctx, name.range()),
            Expr::Attribute(attribute) => {
                let value = self.expr(&attribute.value);
                (Node::Attr(value, sym(attribute.attr.as_str())), attribute.ctx, attribute.range())
            }
            Expr::Call(call) => {
                self.expr(&call.func);
                let called = match &*call.func {
                    Expr::Name(name) => Some(name.id.as_str()),
                    Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
                    _ => None,
                };
                if called.is_some()
                    && let Some(read) = self.facts.refs.last_mut()
                {
                    read.called = true;
                }
                self.visit_arguments(&call.arguments);
                return match called {
                    Some(name) => {
                        let name_sym = self.class_name(name);
                        self.push(Node::Call(name_sym))
                    }
                    None => UNKNOWN,
                };
            }
            _ => {
                walk_expr(self, expr);
                return UNKNOWN;
            }
        };
        let node = self.push(node);
        if is_load == ExprContext::Load {
            self.facts.refs.push(Ref {
                node,
                start: range.start().to_u32(),
                end: range.end().to_u32(),
                called: false,
            });
        }
        node
    }

    fn push(&mut self, node: Node) -> u32 {
        self.facts.nodes.push(node);
        self.facts.nodes.len() as u32 - 1
    }

    fn class_name(&mut self, name: &str) -> Sym {
        class_name(self.config, &mut self.facts, name)
    }

    fn assigned(&mut self, target: &Expr, value: &Expr) {
        let Some(current) = self.current else { return };
        let Expr::Attribute(attribute) = target else { return };
        if !matches!(&*attribute.value, Expr::Name(name) if name.id.as_str() == "self") {
            return;
        }
        let scope = &self.facts.scopes[current as usize];
        let (true, Some(cls)) = (scope.is_method, scope.cls) else { return };
        let types = match value {
            Expr::Name(name) => {
                let name = sym(name.id.as_str());
                scope.params.iter().find(|param| param.name == name).map(|param| param.types)
            }
            _ => called_name(value).filter(|name| is_class_name(name)).map(|name| {
                let built = self.class_name(name);
                let start = self.facts.types.len() as u32;
                self.facts.types.push(built);
                Types { start, end: start + 1 }
            }),
        };
        let attr = sym(attribute.attr.as_str());
        self.facts.attrs.push(AttrType { cls, attr, types });
    }

    fn local(&mut self, local: Local) {
        if let Some(current) = self.current {
            self.facts.scopes[current as usize].locals.push(local);
        }
    }
}

fn called_name(expr: &Expr) -> Option<&str> {
    expr.as_call_expr().and_then(|call| last_name(&call.func))
}

/// What a `with` item opens: `write_session` in `db.write_session()`, `lock` in `self.lock`.
fn opened_name(expr: &Expr) -> Option<&str> {
    called_name(expr).or_else(|| last_name(expr))
}

fn last_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(name) => Some(name.id.as_str()),
        Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
        _ => None,
    }
}

fn class_name(config: &Config, facts: &mut FileFacts, name: &str) -> Sym {
    let name_sym = sym(name);
    let mask = config.classes.glob_mask(name);
    if mask != 0 {
        facts.class_masks.push((name_sym, mask));
    }
    name_sym
}

impl<'a> Visitor<'a> for Extractor<'_> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        self.expr(expr);
    }

    fn visit_stmt(&mut self, statement: &'a Stmt) {
        match statement {
            Stmt::FunctionDef(function) if let Some(current) = self.current => {
                let scope = &self.facts.scopes[current as usize];
                let (cls, prefix) = (scope.cls, format!("{}.", scope.qualname));
                self.function(function, cls, false, Some(current), &prefix);
            }
            Stmt::ClassDef(class) if let Some(current) = self.current => {
                let prefix = format!("{}.", self.facts.scopes[current as usize].qualname);
                self.class(class, &prefix);
            }
            Stmt::AnnAssign(assign) if let Some(current) = self.current => {
                match &*assign.target {
                    Expr::Name(name) => {
                        let types = self.type_names(Some(&assign.annotation));
                        self.local(Local::Annotated(sym(name.id.as_str()), types));
                    }
                    Expr::Attribute(attribute) if matches!(&*attribute.value, Expr::Name(name) if name.id.as_str() == "self") =>
                    {
                        let scope = &self.facts.scopes[current as usize];
                        if let (true, Some(cls)) = (scope.is_method, scope.cls) {
                            let types = Some(self.type_names(Some(&assign.annotation)));
                            let attr = sym(attribute.attr.as_str());
                            self.facts.attrs.push(AttrType { cls, attr, types });
                        }
                    }
                    _ => {}
                }
                walk_stmt(self, statement);
            }
            Stmt::Assign(assign) => {
                for target in &assign.targets {
                    self.assigned(target, &assign.value);
                }
                if let ([Expr::Name(name)], Some(built)) =
                    (assign.targets.as_slice(), called_name(&assign.value))
                {
                    let built = self.class_name(built);
                    self.local(Local::Built(sym(name.id.as_str()), built));
                }
                walk_stmt(self, statement);
            }
            Stmt::With(with) => {
                let mut mask = 0;
                for item in &with.items {
                    if let Some(opened) = opened_name(&item.context_expr) {
                        mask |= self.config.openers.mask(opened, sym(opened));
                    }
                    if let (Some(called), Some(Expr::Name(name))) =
                        (called_name(&item.context_expr), item.optional_vars.as_deref())
                    {
                        let built = self.class_name(called);
                        self.local(Local::Built(sym(name.id.as_str()), built));
                    }
                    self.visit_with_item(item);
                }
                let start = self.facts.refs.len() as u32;
                self.visit_body(&with.body);
                if let (true, Some(current)) = (mask != 0, self.current) {
                    let refs = (start, self.facts.refs.len() as u32);
                    let at = with.range.start().to_u32();
                    self.facts.scopes[current as usize].holds.push(Hold { mask, refs, at });
                }
            }
            _ => walk_stmt(self, statement),
        }
    }
}

/// Collects the classes an annotation names, by the last part of each dotted name.
struct TypeNames<'c, 'f> {
    config: &'c Config,
    facts: &'f mut FileFacts,
}

impl TypeNames<'_, '_> {
    fn add(&mut self, name: &str) {
        let name = name.rsplit('.').next().unwrap_or(name);
        let name_sym = class_name(self.config, self.facts, name);
        self.facts.types.push(name_sym);
    }
}

impl<'a> Visitor<'a> for TypeNames<'_, '_> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(name) => self.add(name.id.as_str()),
            Expr::Attribute(attribute) => {
                self.add(attribute.attr.as_str());
                // The module a class is qualified by names no class.
                if !attribute.value.is_name_expr() {
                    self.visit_expr(&attribute.value);
                }
            }
            Expr::StringLiteral(string) => {
                for part in string.value.to_str().split(|c: char| c == '|' || c.is_whitespace()) {
                    if !part.is_empty() {
                        self.add(part);
                    }
                }
            }
            _ => walk_expr(self, expr),
        }
    }
}

/// Finds the held things an annotation names, other than in a callable's signature.
struct HeldTypes<'c> {
    config: &'c Config,
    mask: Mask,
}

impl<'a> Visitor<'a> for HeldTypes<'_> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Subscript(subscript) => {
                let is_callable = match &*subscript.value {
                    Expr::Name(name) => name.id.as_str() == "Callable",
                    Expr::Attribute(attribute) => attribute.attr.as_str() == "Callable",
                    _ => false,
                };
                if !is_callable {
                    walk_expr(self, expr);
                }
            }
            Expr::Name(name) => self.check(name.id.as_str()),
            Expr::Attribute(attribute) => {
                let mut written = String::new();
                if dotted(expr, &mut written) {
                    self.check(&written);
                }
                self.visit_expr(&attribute.value);
            }
            _ => walk_expr(self, expr),
        }
    }
}

impl HeldTypes<'_> {
    fn check(&mut self, written: &str) {
        self.mask |= self.config.held_types.get(&sym(written)).copied().unwrap_or(0);
    }
}

fn dotted(expr: &Expr, written: &mut String) -> bool {
    match expr {
        Expr::Name(name) => written.push_str(name.id.as_str()),
        Expr::Attribute(attribute) => {
            if !dotted(&attribute.value, written) {
                return false;
            }
            written.push('.');
            written.push_str(attribute.attr.as_str());
        }
        _ => return false,
    }
    true
}

#[derive(Default)]
struct Decorated {
    is_property: bool,
    is_abstract: bool,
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
        self.is_abstract |= name == "abstractmethod";
        walk_expr(self, expr);
    }
}

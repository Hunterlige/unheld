//! What a rule names, and what each name means.

use rustc_hash::FxHashMap;

use crate::sym::{Sym, sym};

/// Something a block or a function holds until it ends.
#[derive(Clone, Debug, Default)]
pub struct Held {
    /// Names of what a `with` or `async with` opens to hold it: `*_session` for
    /// `db.write_session()`, `*lock` for `self.lock`.
    pub opened_by: Vec<String>,
    /// How a function is handed it: the name of an unannotated parameter (`session`), or an
    /// annotation as written (`AsyncSession`).
    pub passed_as: Vec<String>,
}

/// Calls that must not be made while something is held.
#[derive(Clone, Debug, Default)]
pub struct Rule {
    pub held: Held,
    /// Classes (`Mailer`, `*Client`), methods (`Cache.refresh`) and functions
    /// (`asyncio.sleep`, `app.images.resize`).
    pub forbids: Vec<String>,
    /// Functions, as `package.module.qualname`, that are let break the rule.
    pub exceptions: Vec<String>,
}

#[derive(Debug)]
pub enum Error {
    /// A rule that cannot mean anything.
    Config(String),
    Io(std::path::PathBuf, std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Config(message) => f.write_str(message),
            Error::Io(path, error) => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for Error {}

/// One bit per rule.
pub(crate) type Mask = u64;

/// A name with at most one `*`, at its start or its end.
#[derive(Clone, Debug)]
enum Glob {
    Suffix(String),
    Prefix(String),
}

impl Glob {
    fn matches(&self, name: &str) -> bool {
        match self {
            Glob::Suffix(suffix) => name.ends_with(suffix.as_str()),
            Glob::Prefix(prefix) => name.starts_with(prefix.as_str()),
        }
    }
}

/// Names, some of them globs, each with the rules that list it.
#[derive(Debug, Default)]
pub(crate) struct Names {
    pub exact: FxHashMap<Sym, Mask>,
    globs: Vec<(Glob, Mask)>,
}

impl Names {
    fn add(&mut self, name: &str, mask: Mask) -> Result<(), Error> {
        let glob = match (name.strip_prefix('*'), name.strip_suffix('*')) {
            (Some(rest), _) if !rest.is_empty() && !rest.contains('*') => {
                Glob::Suffix(rest.to_owned())
            }
            (_, Some(rest)) if !rest.is_empty() && !rest.contains('*') => {
                Glob::Prefix(rest.to_owned())
            }
            _ if name.contains('*') || name.is_empty() => {
                return Err(Error::Config(format!(
                    "{name:?}: use one `*`, at the start or the end of a name"
                )));
            }
            _ => {
                *self.exact.entry(sym(name)).or_default() |= mask;
                return Ok(());
            }
        };
        self.globs.push((glob, mask));
        Ok(())
    }

    #[inline]
    pub fn glob_mask(&self, name: &str) -> Mask {
        let mut mask = 0;
        for (glob, rules) in &self.globs {
            if glob.matches(name) {
                mask |= rules;
            }
        }
        mask
    }

    #[inline]
    pub fn mask(&self, name: &str, name_sym: Sym) -> Mask {
        self.glob_mask(name) | self.exact.get(&name_sym).copied().unwrap_or(0)
    }
}

#[derive(Debug)]
pub(crate) struct NamedFunction {
    pub rule: usize,
    pub written: String,
    /// The module or class, and the function or method.
    pub owner: Sym,
    pub top: Sym,
    pub name: Sym,
    pub is_method: bool,
}

/// Every rule, compiled into lookups shared by all of them.
#[derive(Debug, Default)]
pub(crate) struct Config {
    pub openers: Names,
    pub parameters: FxHashMap<Sym, Mask>,
    pub held_types: FxHashMap<Sym, Mask>,
    pub classes: Names,
    pub functions: Vec<NamedFunction>,
}

pub(crate) fn is_class_name(name: &str) -> bool {
    name.trim_start_matches(['*', '_']).starts_with(|c: char| c.is_ascii_uppercase())
}

impl Config {
    pub fn new(rules: &[Rule]) -> Result<Self, Error> {
        if rules.len() > Mask::BITS as usize {
            return Err(Error::Config(format!("at most {} rules in one check", Mask::BITS)));
        }
        let mut config = Config::default();
        for (index, rule) in rules.iter().enumerate() {
            let bit = 1 << index;
            for name in &rule.held.opened_by {
                config.openers.add(name, bit)?;
            }
            for name in &rule.held.passed_as {
                let table = if name.contains('.') || is_class_name(name) {
                    &mut config.held_types
                } else {
                    &mut config.parameters
                };
                *table.entry(sym(name)).or_default() |= bit;
            }
            for name in &rule.forbids {
                config.add_call(index, name)?;
            }
        }
        Ok(config)
    }

    fn add_call(&mut self, rule: usize, written: &str) -> Result<(), Error> {
        let Some((owner, name)) = written.rsplit_once('.') else {
            if !is_class_name(written) {
                return Err(Error::Config(format!(
                    "{written:?}: name a class (`Client`), a method (`Client.send`) or a \
                     function with its module (`httpx.get`)"
                )));
            }
            return self.classes.add(written, 1 << rule);
        };
        if owner.is_empty() || name.is_empty() || written.contains('*') {
            return Err(Error::Config(format!("{written:?}: only a class name can hold a `*`")));
        }
        if is_class_name(name) {
            return Err(Error::Config(format!(
                "{written:?}: name a class without its module, as {name:?}"
            )));
        }
        let is_method = is_class_name(owner.rsplit('.').next().unwrap_or(owner));
        if is_method && owner.contains('.') {
            return Err(Error::Config(format!(
                "{written:?}: name a method without its module, as `Class.method`"
            )));
        }
        self.functions.push(NamedFunction {
            rule,
            written: written.to_owned(),
            owner: sym(owner),
            top: sym(owner.split('.').next().unwrap_or(owner)),
            name: sym(name),
            is_method,
        });
        Ok(())
    }
}

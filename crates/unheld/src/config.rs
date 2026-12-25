//! What a rule names, and what each name means.

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::sym::{Sym, path, sym};

/// Something a block or a function holds until it ends.
#[derive(Clone, Debug, Default)]
pub struct Held {
    /// Names of what a `with`, an `async with` or a decorator opens to hold it: `*_session` for
    /// `db.write_session()`, `*lock` for `self.lock`, `transaction.atomic`.
    pub opened_by: Vec<String>,
    /// How a function is handed it: the name of an unannotated parameter (`session`), or an
    /// annotation (`AsyncSession`, `orm.Session`).
    pub passed_as: Vec<String>,
    /// Methods of the held thing that let go of it (`commit`).
    pub released_by: Vec<String>,
}

/// Calls that must not be made while something is held.
#[derive(Clone, Debug, Default)]
pub struct Rule {
    /// Names the rule in errors.
    pub id: String,
    pub held: Held,
    /// Classes (`Mailer`, `*Client`, `redis.Redis`), every method of one (`Storage.*`), methods
    /// (`Cache.refresh`) and functions (`asyncio.sleep`, `app.images.resize`).
    pub forbids: Vec<String>,
    /// Functions, as `package.module.qualname`, that are let break the rule.
    pub exceptions: Vec<String>,
}

#[derive(Debug)]
pub enum Error {
    /// A check that cannot mean anything.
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

/// Positions in a list of what the rules name.
pub(crate) type Matches = SmallVec<[u32; 4]>;

/// A name with at most one `*`, at its start or its end.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Pattern {
    Exact(String),
    Suffix(String),
    Prefix(String),
}

impl Pattern {
    fn new(name: &str) -> Result<Self, String> {
        let pattern = match (name.strip_prefix('*'), name.strip_suffix('*')) {
            (Some(rest), _) => Self::Suffix(rest.to_owned()),
            (_, Some(rest)) => Self::Prefix(rest.to_owned()),
            _ => Self::Exact(name.to_owned()),
        };
        let (Self::Exact(rest) | Self::Suffix(rest) | Self::Prefix(rest)) = &pattern;
        let is_name = rest.split('.').enumerate().all(|(index, part)| {
            let is_open = index == 0 && matches!(pattern, Self::Suffix(_));
            (is_open || !part.is_empty()) && part.chars().all(|c| c == '_' || c.is_alphanumeric())
        });
        if rest.trim_matches('.').is_empty() || rest.contains('*') {
            return Err(format!("{name:?}: use one `*`, at the start or the end of a name"));
        }
        if !is_name {
            return Err(format!("{name:?}: write a dotted name, with no call or argument"));
        }
        Ok(pattern)
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Exact(exact) => name == exact,
            Self::Suffix(suffix) => name.ends_with(suffix.as_str()),
            Self::Prefix(prefix) => name.starts_with(prefix.as_str()),
        }
    }
}

/// Names a `Held` lists, matched against the last parts of what the code writes.
#[derive(Debug, Default)]
pub(crate) struct Names {
    /// The rule and the name as it lists it.
    pub listed: Vec<(usize, String)>,
    exact: FxHashMap<Sym, Matches>,
    globs: Vec<(Pattern, u32)>,
    /// Names of more than one part, with how many.
    dotted: Vec<(Pattern, usize, u32)>,
}

impl Names {
    /// Whether every name found has a `*`.
    pub fn are_globs(&self, found: &[u32]) -> bool {
        found.iter().all(|index| self.listed[*index as usize].1.contains('*'))
    }

    fn add(&mut self, rule: usize, name: &str) -> Result<(), String> {
        let pattern = Pattern::new(name)?;
        let index = self.listed.len() as u32;
        self.listed.push((rule, name.to_owned()));
        let parts = name.split('.').count();
        match pattern {
            _ if parts > 1 => self.dotted.push((pattern, parts, index)),
            Pattern::Exact(exact) => self.exact.entry(sym(&exact)).or_default().push(index),
            glob => self.globs.push((glob, index)),
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.listed.is_empty()
    }

    /// Whether a match can depend on more than the last part of a name.
    pub fn has_dotted(&self) -> bool {
        !self.dotted.is_empty()
    }

    pub fn find(&self, written: &str, found: &mut Matches) {
        let last = written.rsplit('.').next().unwrap_or(written);
        let mut add = |index: u32| {
            if !found.contains(&index) {
                found.push(index);
            }
        };
        if let Some(exact) = self.exact.get(&sym(last)) {
            exact.iter().copied().for_each(&mut add);
        }
        for (glob, index) in &self.globs {
            if glob.matches(last) {
                add(*index);
            }
        }
        for (pattern, parts, index) in &self.dotted {
            let start = written.rmatch_indices('.').nth(parts - 1).map(|(dot, _)| dot + 1);
            let is_long_enough = start.is_some() || written.split('.').count() == *parts;
            if is_long_enough && pattern.matches(&written[start.unwrap_or(0)..]) {
                add(*index);
            }
        }
    }

    pub fn mask(&self, found: &[u32]) -> Mask {
        found.iter().fold(0, |mask, index| mask | 1 << self.listed[*index as usize].0)
    }
}

/// How a rule says which class it means.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Class {
    /// Any class of a name, or matching a glob.
    Named,
    /// The class at a path.
    At(Sym),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum What {
    Class(Class),
    /// `Class.*`.
    EveryMethod(Class),
    Method(Class, Sym),
    /// A function of a module or a method of a class, by the path of either.
    Member {
        owner: Sym,
        name: Sym,
    },
}

#[derive(Debug)]
pub(crate) struct Forbidden {
    pub rule: usize,
    pub written: String,
    pub what: What,
    /// The first part of a dotted name.
    pub top: Sym,
    /// The class a dotted name may stand for: its path, the path it is in, and its name.
    pub class: Option<(Sym, Sym, Sym)>,
    pub is_glob: bool,
}

/// Every rule, compiled into lookups shared by all of them.
#[derive(Debug, Default)]
pub(crate) struct Config {
    pub openers: Names,
    pub parameters: Names,
    pub held_types: Names,
    /// Method names, by the rules they release.
    pub releases: FxHashMap<Sym, Mask>,
    pub forbidden: Vec<Forbidden>,
    /// Class names, to the entries of `forbidden` that name them alone.
    class_names: FxHashMap<Sym, Vec<u32>>,
    class_globs: Vec<(Pattern, Vec<u32>)>,
    /// Whether what files import is looked for in installed packages.
    pub reads_packages: bool,
}

pub(crate) fn is_class_name(name: &str) -> bool {
    name.trim_start_matches(['*', '_']).starts_with(char::is_uppercase)
}

impl Config {
    pub fn new(rules: &[Rule]) -> Result<Self, Error> {
        if rules.is_empty() {
            return Err(Error::Config("no rules to check".to_owned()));
        }
        if rules.len() > Mask::BITS as usize {
            return Err(Error::Config(format!("at most {} rules in one check", Mask::BITS)));
        }
        let mut config = Config::default();
        for (index, rule) in rules.iter().enumerate() {
            config
                .add(index, rule)
                .map_err(|message| Error::Config(format!("{}: {message}", rule.id)))?;
        }
        Ok(config)
    }

    fn add(&mut self, index: usize, rule: &Rule) -> Result<(), String> {
        let held = &rule.held;
        if held.opened_by.is_empty() && held.passed_as.is_empty() {
            return Err("say what is held, with `opened_by` or `passed_as`".to_owned());
        }
        if rule.forbids.is_empty() {
            return Err("say what it forbids".to_owned());
        }
        for name in &held.opened_by {
            self.openers.add(index, name).map_err(|error| format!("opened_by {error}"))?;
        }
        for name in &held.passed_as {
            let names = if name.contains('.') || is_class_name(name) {
                &mut self.held_types
            } else {
                &mut self.parameters
            };
            names.add(index, name).map_err(|error| format!("passed_as {error}"))?;
        }
        for name in &held.released_by {
            if !matches!(Pattern::new(name), Ok(Pattern::Exact(_))) || name.contains('.') {
                return Err(format!("released_by {name:?}: name a method alone, as `commit`"));
            }
            *self.releases.entry(sym(name)).or_default() |= 1 << index;
        }
        for name in &rule.forbids {
            self.forbid(index, name).map_err(|error| format!("forbids {error}"))?;
        }
        Ok(())
    }

    fn forbid(&mut self, rule: usize, written: &str) -> Result<(), String> {
        let (named, every) = match written.strip_suffix(".*") {
            Some(class) => (class, true),
            None => (written, false),
        };
        let pattern = Pattern::new(named)?;
        let is_glob = !matches!(pattern, Pattern::Exact(_));
        let (owner, last) = named.rsplit_once('.').unwrap_or(("", named));
        // The name of a class alone, with what follows it.
        let (alone, what) = if every {
            if !is_class_name(last) {
                return Err(format!("{written:?}: only a class can be followed by `.*`"));
            }
            let at = if owner.is_empty() { Class::Named } else { Class::At(path(named)) };
            (named, What::EveryMethod(at))
        } else if owner.is_empty() {
            if !is_class_name(last) {
                return Err(format!(
                    "{written:?}: name a class (`Client`), a method (`Client.send`) or a \
                     function with its module (`httpx.get`)"
                ));
            }
            (named, What::Class(Class::Named))
        } else if is_class_name(last) {
            (named, What::Class(Class::At(path(named))))
        } else if !owner.contains('.') && is_class_name(owner) {
            (owner, What::Method(Class::Named, sym(last)))
        } else {
            (named, What::Member { owner: path(owner), name: sym(last) })
        };
        if is_glob && (alone.contains('.') || !alone.contains('*')) {
            return Err(format!("{written:?}: only a class named alone can hold a `*`"));
        }
        let index = self.forbidden.len() as u32;
        let class = match what {
            What::Member { owner: at, .. } => {
                Some((at, path(owner.rsplit_once('.').map_or("", |(parent, _)| parent)), owner))
            }
            What::Class(Class::At(at)) | What::EveryMethod(Class::At(at)) => {
                Some((at, path(owner), last))
            }
            _ => None,
        };
        let class = class
            .map(|(at, parent, name)| (at, parent, sym(name.rsplit('.').next().unwrap_or(name))));
        let top = sym(named.split('.').next().unwrap_or(named));
        let written = written.to_owned();
        self.forbidden.push(Forbidden { rule, written, what, top, class, is_glob });
        if !alone.contains('.') {
            match Pattern::new(alone)? {
                Pattern::Exact(name) => {
                    self.class_names.entry(sym(&name)).or_default().push(index);
                }
                glob => match self.class_globs.iter_mut().find(|(known, _)| *known == glob) {
                    Some((_, known)) => known.push(index),
                    None => self.class_globs.push((glob, vec![index])),
                },
            }
        }
        Ok(())
    }

    /// The entries of `forbidden` that name a class alone, by the last part of its name.
    #[inline]
    pub fn classes_named(&self, name: &str, name_sym: Sym) -> impl Iterator<Item = u32> {
        let globs = self.class_globs.iter().filter(|(glob, _)| glob.matches(name));
        let exact = self.class_names.get(&name_sym).into_iter().flatten();
        exact.chain(globs.flat_map(|(_, known)| known)).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(listed: &str, written: &str) -> bool {
        let mut names = Names::default();
        names.add(0, listed).unwrap();
        let mut found = Matches::new();
        names.find(written, &mut found);
        !found.is_empty()
    }

    #[test]
    fn a_name_matches_the_last_parts_of_what_is_written() {
        assert!(found("atomic", "transaction.atomic"));
        assert!(found("transaction.atomic", "transaction.atomic"));
        assert!(found("transaction.atomic", "django.db.transaction.atomic"));
        assert!(!found("transaction.atomic", "atomic"));
        assert!(!found("transaction.atomic", "other.atomic"));
        assert!(!found("transaction.atomic", "my_transaction.atomic"));
        assert!(found("*_lock.get", "self.my_lock.get"));
        assert!(!found("*_lock.get", "self.my_lock"));
        assert!(found("session_*", "db.session_scope"));
        assert!(!found("*lock", "lock.reader"));
    }

    #[test]
    fn a_name_that_cannot_match_is_refused() {
        for name in ["", "*", "a*b", "**a", "f()", "a..b", ".a", "a.", "a b"] {
            assert!(Pattern::new(name).is_err(), "{name}");
        }
    }
}

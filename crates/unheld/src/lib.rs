//! Finds slow calls made while something meant to be held briefly is held.
//!
//! ```no_run
//! use unheld::{Held, Rule, check};
//!
//! let rule = Rule {
//!     held: Held {
//!         opened_by: vec!["*_session".into()],
//!         passed_as: vec!["session".into(), "orm.Session".into()],
//!     },
//!     forbids: vec!["StripeClient".into(), "httpx.get".into()],
//!     exceptions: vec![],
//! };
//! let report = check("src".as_ref(), &["src/app.py".into()], &[rule])?;
//! # Ok::<(), unheld::Error>(())
//! ```

mod config;
mod facts;
mod link;
mod sym;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rayon::prelude::*;
use ruff_python_parser::parse_module;
use rustc_hash::FxHashMap;

use config::Config;
pub use config::{Error, Held, Rule};
use facts::{FileFacts, extract};
use link::Step;

/// A forbidden call made while something is held.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Violation {
    /// The index of the rule it breaks.
    pub rule: usize,
    pub path: PathBuf,
    pub line: usize,
    /// The function that makes it, as `Class.method`.
    pub function: String,
    /// The call as written, such as `self._sync`.
    pub call: String,
    /// The line where the thing was opened, or of the function that was handed it.
    pub held_from: usize,
    /// The functions the call goes through to reach a forbidden one, which comes last. Empty
    /// when the call is itself forbidden.
    pub via: Vec<String>,
}

/// An exception with nothing left to except.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleException {
    pub rule: usize,
    pub function: String,
    /// Whether the function exists, and so no longer breaks the rule.
    pub is_defined: bool,
}

/// A function or method a rule names that its package or class does not define.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownName {
    pub rule: usize,
    pub name: String,
}

/// A file left out because it does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub violations: Vec<Violation>,
    pub stale_exceptions: Vec<StaleException>,
    pub unknown_names: Vec<UnknownName>,
    pub skipped: Vec<SkippedFile>,
}

/// Checks `paths`, Python files imported from the directory `root`, against every rule.
pub fn check(root: &Path, paths: &[PathBuf], rules: &[Rule]) -> Result<Report, Error> {
    let config = Config::new(rules)?;
    pool().install(|| run(root, paths, rules, &config))
}

/// Threads with room for the deepest expression the parser accepts.
fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .thread_name(|index| format!("unheld-{index}"))
            .stack_size(16 << 20)
            .build()
            .expect("the system can start threads")
    })
}

enum Read {
    Facts(Box<FileFacts>, usize),
    Skipped(SkippedFile),
}

fn run(root: &Path, paths: &[PathBuf], rules: &[Rule], config: &Config) -> Result<Report, Error> {
    let real_root = root.canonicalize().map_err(|error| Error::Io(root.to_owned(), error))?;
    let read = paths
        .par_iter()
        .enumerate()
        .map(|(index, path)| read_file(index, path, root, &real_root, config))
        .collect::<Result<Vec<_>, _>>()?;
    let mut report = Report::default();
    let mut files = Vec::with_capacity(read.len());
    let mut file_paths = Vec::with_capacity(read.len());
    for one in read {
        match one {
            Read::Facts(facts, index) => {
                files.push(*facts);
                file_paths.push(&paths[index]);
            }
            Read::Skipped(skipped) => report.skipped.push(skipped),
        }
    }

    let linked = link::link(&files, config, rules);
    let mut sources = Sources { paths: &file_paths, read: FxHashMap::default() };
    for found in linked.violations {
        let scope = &files[found.file].scopes[found.scope];
        let (line, call) = sources.at(found.file, found.call)?;
        let (held_from, _) = sources.at(found.file, (found.held_at, found.held_at))?;
        let via = found
            .via
            .into_iter()
            .map(|step| match step {
                Step::Function { file, scope } => Ok(files[file].scopes[scope].qualname.clone()),
                Step::Text { file, range } => Ok(sources.at(file, range)?.1),
            })
            .collect::<Result<_, Error>>()?;
        report.violations.push(Violation {
            rule: found.rule,
            path: file_paths[found.file].clone(),
            line,
            function: scope.qualname.clone(),
            call,
            held_from,
            via,
        });
    }
    report.violations.sort();
    report.violations.dedup();
    report.stale_exceptions = linked
        .stale
        .into_iter()
        .map(|(rule, function, is_defined)| StaleException { rule, function, is_defined })
        .collect();
    report.unknown_names =
        linked.unknown.into_iter().map(|(rule, name)| UnknownName { rule, name }).collect();
    Ok(report)
}

fn read_file(
    index: usize,
    path: &Path,
    root: &Path,
    real_root: &Path,
    config: &Config,
) -> Result<Read, Error> {
    let io = |error| Error::Io(path.to_owned(), error);
    let skipped = |reason: String| Read::Skipped(SkippedFile { path: path.to_owned(), reason });
    let bytes = std::fs::read(path).map_err(io)?;
    let Ok(source) = String::from_utf8(bytes) else {
        return Ok(skipped("not UTF-8".to_owned()));
    };
    let relative = match path.strip_prefix(root).or_else(|_| path.strip_prefix(real_root)) {
        Ok(relative) => relative.to_owned(),
        Err(_) => {
            let real = path.canonicalize().map_err(io)?;
            let relative = real.strip_prefix(real_root).map_err(|_| {
                Error::Config(format!("{} is not under {}", path.display(), root.display()))
            })?;
            relative.to_owned()
        }
    };
    let (module, is_package) = module_name(&relative);
    Ok(match parse_module(&source) {
        Ok(parsed) => {
            let facts = extract(config, module, is_package, parsed.suite(), source.len());
            Read::Facts(Box::new(facts), index)
        }
        Err(error) => skipped(error.to_string()),
    })
}

/// The dotted name a file is imported by, and whether it is a package's own file.
fn module_name(relative: &Path) -> (String, bool) {
    let mut parts: Vec<_> = relative
        .with_extension("")
        .iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    let is_package = parts.last().is_some_and(|last| last == "__init__");
    if is_package {
        parts.pop();
    }
    (parts.join("."), is_package)
}

/// Sources read again, only for the files with something to report.
struct Sources<'p> {
    paths: &'p [&'p PathBuf],
    read: FxHashMap<usize, String>,
}

impl Sources<'_> {
    /// The line a range starts on, and its text on one line.
    fn at(&mut self, file: usize, range: (u32, u32)) -> Result<(usize, String), Error> {
        let source = match self.read.entry(file) {
            std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
            std::collections::hash_map::Entry::Vacant(unread) => {
                let path = self.paths[file];
                let source = std::fs::read_to_string(path)
                    .map_err(|error| Error::Io(path.clone(), error))?;
                unread.insert(source)
            }
        };
        let (start, end) = (range.0 as usize, range.1 as usize);
        let before = source.get(..start).unwrap_or(source);
        let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let text = source.get(start..end).unwrap_or("");
        Ok((line, text.split_whitespace().collect::<Vec<_>>().join(" ")))
    }
}

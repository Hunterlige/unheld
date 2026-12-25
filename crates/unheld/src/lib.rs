//! Finds slow calls made while something meant to be held briefly is held.
//!
//! ```no_run
//! use unheld::{Held, Rule, check};
//!
//! let rule = Rule {
//!     id: "no-slow-call".into(),
//!     held: Held {
//!         opened_by: vec!["*_session".into()],
//!         passed_as: vec!["session".into(), "AsyncSession".into()],
//!         released_by: vec!["commit".into()],
//!     },
//!     forbids: vec!["Mailer".into(), "httpx.get".into()],
//!     exceptions: vec![],
//! };
//! let packages = [".venv/lib/python3.14/site-packages".into()];
//! let report = check(&["src".into()], &["src/app.py".into()], &packages, &[rule])?;
//! # Ok::<(), unheld::Error>(())
//! ```

mod config;
mod depth;
mod facts;
mod link;
mod packages;
mod roots;
mod sym;

use std::path::{Path, PathBuf};

use rayon::prelude::*;
use ruff_python_ast::ModModule;
use ruff_python_parser::{ParseError, Parsed, parse_module};
use rustc_hash::FxHashMap;

use config::Config;
pub use config::{Error, Held, Rule};
use facts::{FileFacts, extract};
use link::RawStep;
pub use link::{Coverage, Unknown};
use roots::Suggested;

/// A forbidden call made while something is held.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Violation {
    /// The index of the rule it breaks.
    pub rule: usize,
    pub path: PathBuf,
    pub line: usize,
    /// The module of the function that makes it.
    pub module: String,
    /// The function that makes it, as `Class.method`.
    pub function: String,
    /// The call as written, such as `self._sync`.
    pub call: String,
    /// The line where the thing was opened, or of the function that was handed it.
    pub held_from: usize,
    /// The functions the call goes through to reach a forbidden one, which comes last. Empty
    /// when the call is itself forbidden.
    pub via: Vec<Step>,
}

/// A function on the way to a forbidden call, or the call itself.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Step {
    pub name: String,
    pub path: PathBuf,
    /// Where the function is defined, or where a call out of the checked files is made.
    pub line: usize,
}

/// An exception with nothing left to except.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleException {
    pub rule: usize,
    pub function: String,
    /// Whether the function exists, and so no longer breaks the rule.
    pub is_defined: bool,
}

/// A name a rule forbids that stands for nothing in the package or class it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownName {
    pub rule: usize,
    pub name: String,
    pub why: Unknown,
}

/// A root most imports do not resolve from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrongRoot {
    pub suggested: PathBuf,
    /// How many imports would resolve from it.
    pub imports: usize,
}

/// A file left out because it does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: PathBuf,
    /// The line that does not parse.
    pub line: Option<usize>,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub violations: Vec<Violation>,
    pub stale_exceptions: Vec<StaleException>,
    pub unknown_names: Vec<UnknownName>,
    pub wrong_root: Option<WrongRoot>,
    pub skipped: Vec<SkippedFile>,
    /// What each rule looked at.
    pub coverage: Vec<Coverage>,
    /// Packages the files import that are not in the directories given, Python's own among them.
    pub missing: Vec<String>,
}

/// Checks `paths`, Python files imported from the directories `roots`, against every rule.
///
/// What they import from elsewhere is looked for in the directories `packages`, for its types alone.
pub fn check(
    roots: &[PathBuf],
    paths: &[PathBuf],
    packages: &[PathBuf],
    rules: &[Rule],
) -> Result<Report, Error> {
    let mut config = Config::new(rules)?;
    config.reads_packages = !packages.is_empty();
    if roots.is_empty() {
        return Err(Error::Config("no root to import from".to_owned()));
    }
    if paths.is_empty() {
        return Err(Error::Config("no files to check".to_owned()));
    }
    // What is reported must not depend on the order the files are given in.
    let mut paths = paths.to_vec();
    paths.sort_unstable();
    paths.dedup();
    pool()?.install(|| run(roots, &paths, packages, rules, &config))
}

/// Threads for one check. Kept ones would be missing in a process forked later, which would wait for
/// them forever.
fn pool() -> Result<rayon::ThreadPool, Error> {
    rayon::ThreadPoolBuilder::new()
        .thread_name(|index| format!("unheld-{index}"))
        .stack_size(depth::STACK_SIZE)
        .build()
        .map_err(|error| Error::Config(format!("cannot start threads: {error}")))
}

enum Read {
    /// What a file says, with its place in the paths and the root it is in.
    Facts(Box<FileFacts>, usize, usize),
    Skipped(SkippedFile),
}

/// A directory modules are imported from, as given and with no symlink in it.
struct Root {
    given: PathBuf,
    real: PathBuf,
}

fn run(
    roots: &[PathBuf],
    paths: &[PathBuf],
    packages: &[PathBuf],
    rules: &[Rule],
    config: &Config,
) -> Result<Report, Error> {
    let roots = roots
        .iter()
        .map(|given| match given.canonicalize() {
            Ok(real) => Ok(Root { given: given.clone(), real }),
            Err(error) => Err(Error::Io(given.clone(), error)),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let read = paths
        .par_iter()
        .enumerate()
        .map(|(index, path)| read_file(index, path, &roots, config))
        .collect::<Result<Vec<_>, _>>()?;
    let mut report = Report::default();
    let mut files = Vec::with_capacity(read.len());
    let mut file_paths = Vec::with_capacity(read.len());
    let mut root_of = Vec::with_capacity(read.len());
    for one in read {
        match one {
            Read::Facts(facts, index, root) => {
                files.push(*facts);
                file_paths.push(&paths[index]);
                root_of.push(root);
            }
            Read::Skipped(skipped) => report.skipped.push(skipped),
        }
    }

    let names: Vec<_> = roots.iter().map(|root| roots::name_of(&root.real)).collect();
    report.wrong_root = roots::suggest(&files, &names, &root_of).map(|(imports, suggested)| {
        let suggested = match suggested {
            Suggested::Below(root, prefix) => {
                roots[root].given.join(prefix.replace('.', std::path::MAIN_SEPARATOR_STR))
            }
            Suggested::Above(root) => {
                roots[root].real.parent().unwrap_or(&roots[root].real).to_owned()
            }
        };
        WrongRoot { suggested, imports }
    });

    let checked = files.len();
    let loaded = packages::load(&files, packages, config);
    report.missing = loaded.missing;
    files.extend(loaded.files);
    let linked = link::link(&mut files, checked, config, rules);
    // Nothing is reported in a package.
    files.truncate(checked);
    let mut sources = Sources { paths: &file_paths, read: FxHashMap::default() };
    for found in linked.violations {
        let scope = &files[found.file].scopes[found.scope];
        let (line, call) = sources.at(found.file, found.call)?;
        let (held_from, _) = sources.at(found.file, (found.held_at, found.held_at))?;
        let via = found
            .via
            .into_iter()
            .map(|step| {
                let (file, name, line) = match step {
                    RawStep::Function { file, scope } => {
                        let scope = &files[file].scopes[scope];
                        let (line, _) = sources.at(file, (scope.at, scope.at))?;
                        (file, scope.qualname.clone(), line)
                    }
                    RawStep::Text { file, range } => {
                        let (line, text) = sources.at(file, range)?;
                        (file, text, line)
                    }
                };
                Ok(Step { name, path: file_paths[file].clone(), line })
            })
            .collect::<Result<_, Error>>()?;
        report.violations.push(Violation {
            rule: found.rule,
            path: file_paths[found.file].clone(),
            line,
            module: files[found.file].module_name.clone(),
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
    report.unknown_names = linked
        .unknown
        .into_iter()
        .map(|(rule, name, why)| UnknownName { rule, name, why })
        .collect();
    report.coverage = linked.coverage;
    for (names, found) in [
        (&config.openers, files.iter().map(|file| &file.openers).collect::<Vec<_>>()),
        (&config.parameters, files.iter().map(|file| &file.parameters).collect()),
        (&config.held_types, files.iter().map(|file| &file.held_types).collect()),
    ] {
        for (index, (rule, name)) in names.listed.iter().enumerate() {
            if !found.iter().any(|found| found.contains(&(index as u32))) {
                report.coverage[*rule].unmatched.push(name.clone());
            }
        }
    }
    Ok(report)
}

fn read_file(index: usize, path: &Path, roots: &[Root], config: &Config) -> Result<Read, Error> {
    let io = |error| Error::Io(path.to_owned(), error);
    let bytes = std::fs::read(path).map_err(io)?;
    let Ok(source) = String::from_utf8(bytes) else {
        let reason = "not UTF-8".to_owned();
        return Ok(Read::Skipped(SkippedFile { path: path.to_owned(), line: None, reason }));
    };
    // The innermost root it is in.
    let within = |path: &Path| {
        roots
            .iter()
            .enumerate()
            .filter_map(|(index, root)| {
                let relative =
                    path.strip_prefix(&root.given).or_else(|_| path.strip_prefix(&root.real));
                Some((relative.ok()?.to_owned(), index))
            })
            .min_by_key(|(relative, _)| relative.components().count())
    };
    let (relative, root) = match within(path) {
        Some(found) => found,
        None => within(&path.canonicalize().map_err(io)?).ok_or_else(|| {
            let given: Vec<_> = roots.iter().map(|root| root.given.display().to_string()).collect();
            Error::Config(format!("{} is not under {}", path.display(), given.join(" or ")))
        })?,
    };
    let (module, is_package) = module_name(&relative);
    Ok(match parse(&source) {
        Ok(parsed) => {
            let facts = extract(config, module, is_package, false, parsed.suite(), source.len());
            Read::Facts(Box::new(facts), index, root)
        }
        Err(None) => {
            let reason = "nested too deeply".to_owned();
            Read::Skipped(SkippedFile { path: path.to_owned(), line: None, reason })
        }
        Err(Some(error)) => Read::Skipped(SkippedFile {
            path: path.to_owned(),
            line: Some(Source::new(source).line(error.location.start().to_usize())),
            reason: error.error.to_string(),
        }),
    })
}

/// Parses a file, unless it is nested too deeply.
fn parse(source: &str) -> Result<Parsed<ModModule>, Option<ParseError>> {
    if depth::is_too_deep(source) {
        return Err(None);
    }
    parse_module(source).map_err(Some)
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

/// A file's text, and where its lines start.
struct Source {
    text: String,
    lines: Vec<usize>,
}

impl Source {
    fn new(text: String) -> Self {
        let ends = text.bytes().enumerate().filter(|(_, byte)| *byte == b'\n');
        let lines = std::iter::once(0).chain(ends.map(|(end, _)| end + 1)).collect();
        Source { text, lines }
    }

    /// The line a position is on, from 1.
    fn line(&self, at: usize) -> usize {
        self.lines.partition_point(|start| *start <= at)
    }
}

/// Sources read again, only for the files with something to report.
struct Sources<'p> {
    paths: &'p [&'p PathBuf],
    read: FxHashMap<usize, Source>,
}

impl Sources<'_> {
    /// The line a range starts on, and its text on one line.
    fn at(&mut self, file: usize, range: (u32, u32)) -> Result<(usize, String), Error> {
        let source = match self.read.entry(file) {
            std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
            std::collections::hash_map::Entry::Vacant(unread) => {
                let path = self.paths[file];
                let text = std::fs::read_to_string(path)
                    .map_err(|error| Error::Io(path.clone(), error))?;
                unread.insert(Source::new(text))
            }
        };
        let (start, end) = (range.0 as usize, range.1 as usize);
        let text = source.text.get(start..end).unwrap_or("");
        Ok((source.line(start), text.split_whitespace().collect::<Vec<_>>().join(" ")))
    }
}

use std::path::PathBuf;

use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// `id`, `opened_by`, `passed_as`, `released_by`, `forbids` and `exceptions`.
type RuleArgs = (String, Vec<String>, Vec<String>, Vec<String>, Vec<String>, Vec<String>);
/// Name, path and line.
type Step = (String, PathBuf, usize);
type Violation = (usize, PathBuf, usize, String, String, String, usize, Vec<Step>);
/// `held`, `calls`, `unresolved` and `unmatched`.
type Coverage = (usize, usize, usize, Vec<String>);
type Report = (
    Vec<Violation>,
    Vec<(usize, String, bool)>,
    Vec<(usize, String, bool)>,
    Option<(PathBuf, usize)>,
    Vec<(PathBuf, Option<usize>, String)>,
    Vec<Coverage>,
    Vec<String>,
);

#[pyfunction]
fn check(
    py: Python<'_>,
    roots: Vec<PathBuf>,
    paths: Vec<PathBuf>,
    packages: Vec<PathBuf>,
    rules: Vec<RuleArgs>,
) -> PyResult<Report> {
    let rules: Vec<_> = rules
        .into_iter()
        .map(|(id, opened_by, passed_as, released_by, forbids, exceptions)| unheld::Rule {
            id,
            held: unheld::Held { opened_by, passed_as, released_by },
            forbids,
            exceptions,
        })
        .collect();
    let report = py.detach(|| unheld::check(&roots, &paths, &packages, &rules)).map_err(
        |error| match error {
            unheld::Error::Config(message) => PyValueError::new_err(message),
            unheld::Error::Io(..) => PyOSError::new_err(error.to_string()),
        },
    )?;
    Ok((
        report
            .violations
            .into_iter()
            .map(|v| {
                let via = v.via.into_iter().map(|step| (step.name, step.path, step.line)).collect();
                (v.rule, v.path, v.line, v.module, v.function, v.call, v.held_from, via)
            })
            .collect(),
        report.stale_exceptions.into_iter().map(|s| (s.rule, s.function, s.is_defined)).collect(),
        report
            .unknown_names
            .into_iter()
            .map(|u| (u.rule, u.name, u.why == unheld::Unknown::NotDefined))
            .collect(),
        report.wrong_root.map(|wrong| (wrong.suggested, wrong.imports)),
        report.skipped.into_iter().map(|s| (s.path, s.line, s.reason)).collect(),
        report.coverage.into_iter().map(|c| (c.held, c.calls, c.unresolved, c.unmatched)).collect(),
        report.missing,
    ))
}

#[pymodule]
fn _unheld(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(check, module)?)
}

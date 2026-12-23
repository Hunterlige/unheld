use std::path::PathBuf;

use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// `opened_by`, `passed_as`, `forbids` and `exceptions`.
type RuleArgs = (Vec<String>, Vec<String>, Vec<String>, Vec<String>);
type Violation = (usize, PathBuf, usize, String, String, usize, Vec<String>);
type Report =
    (Vec<Violation>, Vec<(usize, String, bool)>, Vec<(usize, String)>, Vec<(PathBuf, String)>);

#[pyfunction]
fn check(
    py: Python<'_>,
    root: PathBuf,
    paths: Vec<PathBuf>,
    rules: Vec<RuleArgs>,
) -> PyResult<Report> {
    let rules: Vec<_> = rules
        .into_iter()
        .map(|(opened_by, passed_as, forbids, exceptions)| unheld::Rule {
            held: unheld::Held { opened_by, passed_as },
            forbids,
            exceptions,
        })
        .collect();
    let report =
        py.detach(|| unheld::check(&root, &paths, &rules)).map_err(|error| match error {
            unheld::Error::Config(message) => PyValueError::new_err(message),
            unheld::Error::Io(..) => PyOSError::new_err(error.to_string()),
        })?;
    Ok((
        report
            .violations
            .into_iter()
            .map(|v| (v.rule, v.path, v.line, v.function, v.call, v.held_from, v.via))
            .collect(),
        report.stale_exceptions.into_iter().map(|s| (s.rule, s.function, s.is_defined)).collect(),
        report.unknown_names.into_iter().map(|u| (u.rule, u.name)).collect(),
        report.skipped.into_iter().map(|s| (s.path, s.reason)).collect(),
    ))
}

#[pymodule]
fn _unheld(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(check, module)?)
}

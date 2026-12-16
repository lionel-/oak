//! Compare completed runs without consulting the fixture or the checkout.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::Context;
use anyhow::anyhow;

use crate::Outcome;
use crate::Project;
use crate::ReadStatus;
use crate::Report;
use crate::Site;
use crate::inputs::changed_keys;

pub fn compare(before: &Path, after: &Path) -> anyhow::Result<bool> {
    let before = read(before)?;
    let after = read(after)?;
    if before.observed_sha256 != after.observed_sha256 {
        let differences = before.observed.differences(&after.observed);
        return Err(anyhow!(
            "Observed inputs differ: {}",
            differences.join(", ")
        ));
    }

    if before.execution != after.execution {
        let old = &before.execution;
        let new = &after.execution;
        println!(
            "Execution: jobs {} -> {}, timeout {}s -> {}s",
            old.jobs, new.jobs, old.timeout_seconds, new.timeout_seconds
        );
    }
    let mut outcomes = Vec::new();
    let mut changed_outcome = false;
    let mut files = Vec::new();
    let mut counts = BTreeMap::<&str, [usize; 2]>::new();
    let mut sites = BTreeMap::<&Site, [Vec<&str>; 2]>::new();
    for (path, left) in &before.projects {
        let Some(right) = after.projects.get(path) else {
            return Err(anyhow!("Missing project: {path}"));
        };
        // Missing coverage cannot fix a diagnostic. Count only projects
        // that finished on both sides with the same analyzed files.
        let (Outcome::Finished(old), Outcome::Finished(new)) = (&left.outcome, &right.outcome)
        else {
            let changed = left.outcome != right.outcome;
            changed_outcome |= changed;
            let timed_out = matches!(left.outcome, Outcome::TimedOut) ||
                matches!(right.outcome, Outcome::TimedOut);
            if changed || timed_out {
                outcomes.push(format!(
                    "{path}: {} -> {}",
                    describe(left, timed_out),
                    describe(right, timed_out)
                ));
            }
            continue;
        };
        if old.files != new.files {
            for file in changed_keys(&old.files, &new.files) {
                let from = read_status(old.files.get(file));
                let to = read_status(new.files.get(file));
                files.push(format!("{path}: {file}: {from} -> {to}"));
            }
            continue;
        }
        for (side, analysis) in [old, new].into_iter().enumerate() {
            for diagnostic in &analysis.diagnostics {
                counts.entry(&diagnostic.site.code).or_default()[side] += 1;
                sites.entry(&diagnostic.site).or_default()[side].push(&diagnostic.message);
            }
        }
    }
    sites.retain(|_, [left, right]| {
        // Several diagnostics can share a site. Cancel identical messages
        // first so a surviving duplicate isn't reported as a rewording.
        left.retain(|message| {
            if let Some(index) = right.iter().position(|other| other == message) {
                right.remove(index);
                false
            } else {
                true
            }
        });
        left.sort_unstable();
        right.sort_unstable();
        !left.is_empty() || !right.is_empty()
    });
    if !outcomes.is_empty() {
        println!("Outcomes:\n{}", outcomes.join("\n"));
    }
    if !files.is_empty() {
        println!("Analyzed files:\n{}", files.join("\n"));
    }
    if !changed_outcome && files.is_empty() && sites.is_empty() {
        return Ok(false);
    }
    for (code, [left, right]) in counts {
        println!("{code}: {left} -> {right}");
    }
    for (site, [left, right]) in sites {
        let Site {
            file,
            start,
            end,
            code,
        } = site;
        let location = format!("{file}:{start}..{end} {code}");
        for (old, new) in left.iter().zip(&right) {
            println!("~ {location}: {old:?} -> {new:?}");
        }
        for old in left.iter().skip(right.len()) {
            println!("- {location}: {old:?}");
        }
        for new in right.iter().skip(left.len()) {
            println!("+ {location}: {new:?}");
        }
    }
    Ok(true)
}

fn describe(project: &Project, show_time: bool) -> String {
    let mut label = match &project.outcome {
        Outcome::Killed { signal } => format!("killed (signal {signal})"),
        Outcome::Failed { exit_code } => format!("failed (exit {exit_code})"),
        other => other.label().to_owned(),
    };
    if show_time {
        label.push_str(&format!(" ({} ms)", project.elapsed_ms));
    }
    label
}

fn read_status(status: Option<&ReadStatus>) -> &'static str {
    match status {
        Some(ReadStatus::Read) => "read",
        Some(ReadStatus::InvalidUtf8) => "invalid UTF-8",
        None => "not analyzed",
    }
}

fn read(path: &Path) -> anyhow::Result<Report> {
    let bytes = fs::read(path).with_context(|| format!("Reading {}", path.display()))?;
    let report: Report =
        serde_json::from_slice(&bytes).with_context(|| format!("Parsing {}", path.display()))?;
    if report.observed.digest()? != report.observed_sha256 {
        return Err(anyhow!(
            "Invalid observed input digest in {}",
            path.display()
        ));
    }
    if !report.projects.keys().eq(report.observed.projects.iter()) {
        return Err(anyhow!(
            "Project outcomes do not match the manifest in {}",
            path.display()
        ));
    }
    Ok(report)
}

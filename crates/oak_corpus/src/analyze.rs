//! One database for one project. The only package facts beyond installed
//! metadata come from the supplied TSVs, never from a namespace load.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use anyhow::Context;
use anyhow::anyhow;
use oak_db::DbInputs;
use oak_db::File;
use oak_db::OakDatabase;
use oak_db::workspace_root_files;
use oak_diagnostics::CheckSettings;
use oak_diagnostics::check_file;
use oak_scan::DbScan;
use oak_scan::LibraryListing;
use oak_scan::ScanScheduler;
use oak_scan::list_libraries;

use crate::Analysis;
use crate::Diagnostic;
use crate::Fixture;
use crate::ReadStatus;
use crate::Site;
use crate::inputs::relative_path;

pub fn worker(fixture: &Fixture, project: &Path) -> anyhow::Result<()> {
    let mut db = database(fixture, list_libraries(fixture.libraries.clone()))?;

    let mut scheduler = ScanScheduler::new();
    for request in scheduler.set_workspace_paths(&mut db, &[fixture.corpus.join(project)]) {
        scheduler.apply_scan_completed(&mut db, request.run());
    }
    let mut files = BTreeMap::new();
    let mut diagnostics = Vec::new();
    // Corpus runs compare every report, whatever editors publish by default.
    let settings = CheckSettings {
        experimental: true,
        console_input: false,
    };
    for &file in workspace_root_files(&db) {
        let path = file
            .path(&db)
            .as_path()
            .context("Expected a workspace path")?;
        let relative = relative_path(&fixture.corpus, path.as_std_path())?;
        for diagnostic in check_file(&db, file, &settings) {
            diagnostics.push(Diagnostic {
                site: Site {
                    file: relative.clone(),
                    start: diagnostic.range().start().into(),
                    end: diagnostic.range().end().into(),
                    code: diagnostic.kind().as_str().into(),
                },
                message: diagnostic.message().into(),
            });
        }
        files.insert(relative, read_status(&db, file)?);
    }
    diagnostics.sort();
    serde_json::to_writer(io::stdout().lock(), &Analysis { files, diagnostics })?;
    Ok(())
}

// Oak substitutes empty text on a read error. Only retry empty reads to
// distinguish the UTF-8 fallback from a genuinely empty script.
fn read_status(db: &OakDatabase, file: File) -> anyhow::Result<ReadStatus> {
    if !file.source_text(db).is_empty() {
        return Ok(ReadStatus::Read);
    }
    let path = file
        .path(db)
        .as_path()
        .context("Expected a workspace path")?;
    match db.read_to_string(path) {
        Ok(text) if text.is_empty() => Ok(ReadStatus::Read),
        Ok(_) => Err(anyhow!("Source changed during analysis: {path}")),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => Ok(ReadStatus::InvalidUtf8),
        Err(err) => Err(err).with_context(|| format!("Reading {path}")),
    }
}

// Build the same environment during preflight and in each isolated worker.
pub fn database(fixture: &Fixture, libraries: Vec<LibraryListing>) -> anyhow::Result<OakDatabase> {
    let mut db = OakDatabase::new();
    let environment = db.default_environment();
    db.resolve_environment(environment, libraries, None);
    for (paths, exports) in [(&fixture.exports, true), (&fixture.lazy_data, false)] {
        for path in paths {
            for (name, names) in facts(path)? {
                let package = environment.package_by_name(&db, &name).ok_or_else(|| {
                    anyhow!("No installed package for {name} in {}", path.display())
                })?;
                if exports {
                    package.set_export_names(&mut db, Some(names));
                } else {
                    package.set_lazy_data(&mut db, Some(names));
                }
            }
        }
    }

    Ok(db)
}

fn facts(path: &Path) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    let mut facts = BTreeMap::<String, Vec<String>>::new();
    for (index, line) in fs::read_to_string(path)?.lines().enumerate() {
        let Some((package, name)) = line
            .split_once('\t')
            .filter(|(package, name)| !package.is_empty() && !name.contains('\t'))
        else {
            return Err(anyhow!(
                "Expected package and name in {}:{}",
                path.display(),
                index + 1
            ));
        };
        let names = facts.entry(package.into()).or_default();
        if !name.is_empty() {
            names.push(name.into());
        }
    }
    Ok(facts)
}

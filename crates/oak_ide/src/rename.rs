use anyhow::anyhow;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::identifier::RName;
use oak_db::navigation_targets;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Name;
use oak_db::NameSpelling;
use oak_db::NoSite;
use oak_db::Resolution;
use oak_db::RootKind;
use oak_semantic::semantic_index::DefinitionKind;
use oak_types::ResolvedCursor;
use oak_types::Resolver;

use crate::find_references::is_library_file;
use crate::find_references::rename_sites;
use crate::RenameEdit;

/// Identify the renamable identifier at `offset`, returning its range and
/// current (unquoted) name.
///
/// Returns `Ok(None)` when the cursor isn't on something we can rename (a
/// non-identifier, a `pkg::sym` namespace access, or a `$`/`@` member name),
/// so the client simply offers no rename. Returns `Err` when the cursor is on
/// a symbol we can't safely edit. Check the cursor's alternatives here;
/// execution checks the uses linked to them as well.
pub fn prepare_rename(
    db: &dyn Db,
    file: File,
    offset: TextSize,
) -> anyhow::Result<Option<(TextRange, String)>> {
    Ok(renamable_at(db, file, offset)?
        .map(|variable| (variable.range, variable.name.text(db).to_string())))
}

/// Rename the symbol at `offset` to `new_name`, returning one edit per site
/// with the replacement text already rendered in that site's spelling.
///
/// Each site is rendered here rather than by the caller because how a name
/// appears is R-language semantics: even a quoted call head becomes an
/// identifier, but a string-form binding such as `assign("x", ..)` must
/// remain a quoted string.
///
/// Returns `Err` when the cursor isn't on a renamable identifier, when the
/// symbol resolves to a definition in an installed package (which we can't
/// edit) or shares a workspace use with one, when `new_name` isn't a valid R
/// name, when nothing in the database binds the cursor's symbol, or when a
/// site isn't a name we can rewrite in place (a computed name, a raw
/// string, or a replacement call head such as `p` in `p(x) <- v`).
/// Also refuse if a linked use can read a supplier without a site or
/// skip a write that can hide one of the functions being renamed.
///
/// If typed lookup would stop at a binding but the scan saw a bare call
/// skip it, rename covers both that binding and any outer candidates.
///
/// Rename can't update argument names such as `p` in `h(p = 0)`. It refuses
/// if a parameter is linked to a binding in another scope. Within one scope
/// it renames the parameter, which can break calls that pass it by name.
pub fn rename(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    new_name: &str,
) -> anyhow::Result<Vec<RenameEdit>> {
    let Some(variable) = renamable_at(db, file, offset)? else {
        return Err(anyhow!("Can't rename identifier at cursor."));
    };

    let new_name = RName::parse(new_name)?;

    let name = variable.name;
    let sites = rename_sites(db, file, variable)?;
    if sites.is_empty() {
        return Err(anyhow!(
            "Can't rename: symbol has no binding in the workspace."
        ));
    }

    // Check every linked site, not just the cursor. Renaming a binding
    // outside a captured argument can still change the code R captures.
    if let Some(site) = sites
        .iter()
        .find(|site| site.file.overlaps_also_captured(db, site.range))
    {
        let location = site_location(db, site.file, Some(site.range));
        return Err(anyhow!(
            "Can't rename: `{name}` at {location} may be captured as code rather than evaluated, so renaming it would change the captured expression.",
            name = name.text(db)
        ));
    }

    // Refuse the whole rename if any site can't be rewritten in place, as with
    // the computed name in `assign(c("x"), 1)`. Skipping that binding would
    // leave it under the old name while renaming its uses.
    sites
        .into_iter()
        .map(|site| {
            let delimiter = editable_delimiter(db, name, site.file, site.range)?;
            Ok(RenameEdit {
                file: site.file,
                range: site.range,
                new_text: render(delimiter, &new_name),
            })
        })
        .collect()
}

/// Preserve quoted bindings because removing their quotes changes a binding name
/// into a variable reference.
fn render(delimiter: Option<char>, new_name: &RName) -> String {
    match delimiter {
        Some(delimiter) => new_name.quoted(delimiter),
        None => new_name.identifier().to_string(),
    }
}

/// The quote to keep for a string site, or `None` for an identifier.
/// Errors when the site isn't a name that `render()` can rewrite in place.
fn editable_delimiter(
    db: &dyn Db,
    name: Name,
    file: File,
    range: TextRange,
) -> anyhow::Result<Option<char>> {
    let source = file.source_text(db);
    let text = &source[usize::from(range.start())..usize::from(range.end())];
    match file.name_spelling_at(db, range) {
        Some(NameSpelling::ReplacementCall) => {
            let name = name.text(db);
            let location = site_location(db, file, Some(range));
            Err(anyhow!(
                "Can't rename: `{name}` at {location} is the function of a replacement call, which R evaluates by calling `{name}<-` rather than `{name}`."
            ))
        },
        Some(NameSpelling::Identifier) => Ok(None),
        Some(NameSpelling::Quoted(delimiter)) => Ok(Some(delimiter)),
        // A new name could need different dashes or brackets to delimit it,
        // so raw strings are not rewritten, whether they bind the name or
        // name it in a lookup.
        Some(NameSpelling::RawString) => Err(anyhow!(
            "Can't rename: symbol is written as a raw string (`{text}`)."
        )),
        None => Err(anyhow!(
            "Can't rename: symbol is bound by a computed name (`{text}`)."
        )),
    }
}

/// The checked cursor and the bindings behind any replacement writes.
pub(crate) struct Renamable<'db> {
    pub(crate) name: Name<'db>,
    pub(crate) range: TextRange,
    pub(crate) cursor: ResolvedCursor<'db>,
    pub(crate) definitions: Vec<Definition<'db>>,
}

fn renamable_at<'db>(
    db: &'db dyn Db,
    file: File,
    offset: TextSize,
) -> anyhow::Result<Option<Renamable<'db>>> {
    let Some(variable) = Resolver::new(db).resolve_variable_at(file, offset) else {
        return Ok(None);
    };
    // Every lookup that applies at the cursor takes part, as in the
    // argument of `t <- 5; lapply(xs, t)`, which reads `t <- 5` and looks
    // up base `t()`.
    let resolution = variable.cursor.linked();
    ensure_editable_use(db, variable.name, resolution)?;
    let trace = navigation_targets(db, resolution.definitions.iter().copied());
    ensure_editable_definitions(db, &trace.origins)?;
    ensure_editable_definitions(db, &trace.replacements)?;

    // Refuse at prepare time when a definition reaching the cursor can't be
    // rewritten, so the client doesn't ask for a new name in vain. `rename()`
    // still checks every site, including definitions this lookup doesn't
    // reach.
    for def in &trace.origins {
        let Some(name_range) = def.name_range(db) else {
            continue;
        };
        editable_delimiter(db, variable.name, def.file(db), name_range)?;
    }

    let mut definitions = trace.replacements;
    definitions.extend(trace.origins);
    Ok(Some(Renamable {
        name: variable.name,
        range: variable.range,
        cursor: variable.cursor,
        definitions,
    }))
}

/// Check only the cursor or a use that has joined the rename closure.
pub(crate) fn ensure_editable_use(
    db: &dyn Db,
    name: Name,
    resolution: &Resolution,
) -> anyhow::Result<()> {
    let name = name.text(db);
    if let Some(reason) = resolution.without_site {
        let package = match reason {
            NoSite::MissingBase => "base",
            NoSite::Missing(name) => name.text(db).as_str(),
            NoSite::Export(package) |
            NoSite::Required(package) |
            NoSite::NamespaceFallback(package) |
            NoSite::LazyData(package) => package.name(db).as_str(),
        };
        return Err(anyhow!(
            "Can't rename: `{name}` may also be `{package}::{name}`, which can't be edited."
        ));
    }
    if resolution.function_without_site {
        return Err(anyhow!("Can't rename: `{name}` is also looked up as a function with no definition Oak can edit, so a new name could select a different function."));
    }
    if let Some(write) = resolution.masking_write {
        let location = write_location(db, write);
        return Err(anyhow!("Can't rename: `{name}` is reassigned to a non-function at {location}, so renaming would change which function `{name}()` calls."));
    }
    Ok(())
}

/// Check all linked definitions together. A use can link two scopes and
/// a different use can link one of those bindings to a parameter. Neither
/// use alone would reveal that the rename crosses the parameter's scope.
pub(crate) fn ensure_parameters_stay_local(
    db: &dyn Db,
    name: Name,
    defs: &[Definition],
) -> anyhow::Result<()> {
    let Some(&parameter) = defs
        .iter()
        .find(|def| matches!(def.kind(db), DefinitionKind::Parameter(_)))
    else {
        return Ok(());
    };
    let owner = (parameter.file(db), parameter.scope(db));
    let Some(&other) = defs
        .iter()
        .find(|def| (def.file(db), def.scope(db)) != owner)
    else {
        return Ok(());
    };
    let name = name.text(db);
    let location = write_location(db, parameter);
    let other_location = write_location(db, other);
    Err(anyhow!("Can't rename: the parameter `{name}` at {location} is linked to a definition of `{name}` in another scope at {other_location}, and a call can name the parameter as an argument, which rename doesn't edit."))
}

fn write_location(db: &dyn Db, write: Definition) -> String {
    site_location(db, write.file(db), write.name_range(db))
}

/// One-based line and column. The column counts UTF-16 code units, as
/// in editor positions, rather than bytes in the file.
fn site_location(db: &dyn Db, file: File, range: Option<TextRange>) -> String {
    let path = file.path(db);
    let relative = file
        .root(db)
        .filter(|root| root.kind(db) == RootKind::Workspace)
        .and_then(|root| path.as_path()?.strip_prefix(root.path(db).as_path()?).ok());
    let path = relative
        .map(|path| path.as_str().replace('\\', "/"))
        .or_else(|| path.file_name().map(|name| name.to_string()))
        .unwrap_or_else(|| path.to_string());
    let Some(range) = range else {
        return path;
    };
    let Some(position) = file.line_index(db).line_col(range.start()) else {
        return path;
    };
    let end = usize::from(range.start());
    let start = end - position.col as usize;
    let column = file.source_text(db)[start..end].encode_utf16().count() + 1;
    let line = position.line + 1;
    format!("{path}:{line}:{column}")
}

/// Errors when one of `defs` lies in an installed package, whose sources a
/// rename can't edit.
pub(crate) fn ensure_editable_definitions(db: &dyn Db, defs: &[Definition]) -> anyhow::Result<()> {
    if defs.iter().any(|&def| is_library_file(db, def.file(db))) {
        return Err(anyhow!(
            "Can't rename: symbol is defined in an installed package."
        ));
    }
    Ok(())
}

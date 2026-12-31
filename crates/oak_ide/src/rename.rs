use std::collections::HashSet;

use anyhow::anyhow;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::identifier::is_valid_identifier;
use oak_core::identifier::RName;
use oak_db::connected_deferred_reload;
use oak_db::workspace_analysis_limit;
use oak_db::AnalysisLimitReason;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Name;
use oak_db::NameSpelling;
use oak_db::NoSite;
use oak_db::RootKind;
use oak_semantic::ConflictReason;
use oak_semantic::RenameConflict;
use oak_semantic::RenameCursor;
use oak_semantic::RenameGroup;
use oak_semantic::SemanticModel;

use crate::find_references::file_range_key;
use crate::FileRange;
use crate::RenameEdit;

mod capture;
mod parameter_callers;

use capture::check_value_capture;
pub(crate) use parameter_callers::may_forward_caller_arguments;
use parameter_callers::ParameterRename;

/// Identify the renamable identifier at `offset`, returning its range and
/// current (unquoted) name.
///
/// Returns `Ok(None)` when the cursor isn't on something we can rename (a
/// non-identifier, a `pkg::sym` namespace access, or a `$`/`@` member name),
/// so the client simply offers no rename. Returns `Err` when the cursor is on
/// a symbol whose possible bindings we can't all edit, when any workspace
/// file has an analysis limit (see [`workspace_analysis_limit()`]), or
/// when a skipped reload blocks edits in the cursor's file (see
/// [`connected_deferred_reload()`]). [`rename()`] also checks linked uses
/// and every file it would edit.
pub fn prepare_rename(
    db: &dyn Db,
    file: File,
    offset: TextSize,
) -> anyhow::Result<Option<(TextRange, String)>> {
    Ok(renamable_at(db, file, offset)?
        .map(|cursor| (cursor.range(), cursor.name().text(db).to_string())))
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
/// string, a replacement call head such as `p` in `p(x) <- v`, or an infix
/// operator such as `%>%` in `x %>% f()`).
/// Also refuse if a linked use can read a supplier without a site or
/// skip a write that can hide one of the functions being renamed.
///
/// If typed lookup would stop at a binding but the scan saw a bare call
/// skip it, rename covers both that binding and any outer candidates.
///
/// Renaming a parameter can also change argument names in direct calls.
/// For example, renaming `width` to `size` changes both `h(width = 10)` and
/// `h(w = 10)` to `h(size = 10)` when `w` abbreviates `width`. An argument
/// name isn't a variable reference, so it can't start a rename and doesn't
/// appear in the references to the parameter.
///
/// Oak edits an argument name in a direct call only if the head's type is
/// exactly the function that declares the parameter. Even then, Oak leaves the
/// call as written if it forwards `...`, if R rejects its arguments, or if the
/// function may forward its caller's arguments through `UseMethod()` or
/// `NextMethod()`. For example, `UseMethod()` passes `width = 10` to the
/// method, which matches `width` against its own parameters. Renaming the
/// generic's parameter doesn't rename the method's.
///
/// Oak checks each workspace call whose head type includes the function, or a
/// declaration that can stand for it, even if it can't edit the call. A head
/// whose type is only `Unknown`, as in `function(h) h(width = 10)`, says
/// nothing about the function, so Oak neither checks nor edits the call. It
/// also misses a `UseMethod()` call through such a head.
///
/// Apart from expanding the renamed parameter's abbreviation,
/// every argument must match as before. Otherwise Oak refuses the whole
/// rename. For example, renaming `p` to `q` can make `h(q = 0)` supply the
/// parameter instead of `...`. Oak also refuses if it can't check a relevant
/// call, as in `x %>% h(p = 0)`.
///
/// Oak also follows arguments through the `...` of one wrapper. Given
/// `relay <- function(...) h(...)`, renaming `width` to `size` changes
/// `relay(width = 10)` to `relay(size = 10)`. Oak edits the name only when it
/// can show that the arguments go to a single call of `h()` and the edit
/// preserves the matches in both `relay()` and `h()`. Otherwise it checks the
/// call as written.
///
/// Oak refuses if a known match would change, or if it knows that a relevant
/// name may reach `h()` but can't check it. For example, Oak may be unable to
/// read the wrapper's parameters, or the calls may have too many arguments and
/// parameters to match. An unknown destination alone doesn't prevent the
/// rename.
///
/// `relay(x, width = 10)[1] <- v` calls `relay()` to get the value to modify,
/// so Oak checks this call. It never edits it, because R also passes `width` to
/// `relay<-`. In `` `<-`(relay(x, width = 10), v) ``, Oak refuses. It can't tell
/// whether the operator is R's own or a function that evaluates its arguments.
/// It misses other names for the operator, as in `` set <- `<-` ``.
///
/// Oak follows arguments through a native pipe when it can place the input,
/// as in `0 |> relay(width = 10)` or `... |> h()`. It doesn't follow them
/// through a pipe whose input it can't place, such as `0 %>% relay(width = 10)`,
/// through a second wrapper, or through a replacement function such as the
/// `relay<-` that `relay(x, width = 10) <- v` calls. It can miss a change in
/// how those arguments match.
///
/// Oak never edits a name written alongside `...`. It refuses the rename if the
/// written arguments show that the name could match differently.
///
/// For example, suppose `h()` has parameters `width` and `...`. In
/// `relay(w = 10, ...)`, `w` abbreviates `width` if `...` is empty. If
/// `...` supplies `width = 5`, `w` goes to the `...` of `h()` instead.
/// Oak refuses to rename `width` to `size` because the match changes
/// when `...` is empty.
///
/// Oak doesn't consider every name that `...` could supply. It allows renaming
/// `width` to `wide`, which `w` abbreviates too, although a `width = 5` in
/// `...` then no longer matches the parameter and `w` does instead.
///
/// Oak searches only workspace files for calls. If an installed wrapper calls
/// `h(w = 3, ...)`, Oak can miss a change in what `w` matches. For example, it
/// skips `relay(20)` because the call has no argument name that could match the
/// old or new parameter name.
///
/// In `h(1, ...)`, the check can miss a change in which parameter gets a
/// forwarded `p = 0`. Since R matches names before positions, that can also
/// change which parameter gets `1`. Oak checks `h(1, ...)` as if `...` were
/// empty. It checks a forwarded `p = 0` separately at calls to the wrapper that
/// it can follow.
///
/// Oak doesn't check or edit indirect calls such as `do.call(h, args)`,
/// `lapply(xs, h, p = 0)` or `Recall(p = 0)`. It can also miss calls after an
/// in-place change to the function, such as `environment(h) <- env`.
///
/// Oak can miss a change in behavior when `h()` captures its call, replaces
/// the head with another function and evaluates the call. With `sys.call()`,
/// the other function gets the new argument name only if Oak edits the call.
/// With `match.call()`, even `h(10)` supplies the new name because R names
/// the positional argument.
///
/// Oak refuses to rename a parameter linked to a binding in another scope.
///
/// Even without callers, rename refuses to change a parameter name if Oak
/// can't read the whole parameter list or if the function literal is assigned
/// directly to a replacement name such as `h<-`.
///
/// Oak refuses a rename that it can show would change which variable a
/// value read refers to. Renaming `width` to `size` can do this in either
/// direction. In `function(width) width + size`, the unchanged `size` would
/// read the parameter. In `function(width) { size <- 8; width }`, the renamed
/// `width` would read the assignment.
///
/// For this check to refuse the rename, every path must reach a write that
/// originally had a different name from the read. Oak can miss a change
/// when only one branch assigns `size`, when a bare call `size()` would
/// select another function, or when lookup reaches the top level of a
/// sourced file or a file that shares its environment with others.
///
/// Oak checks each file without the edits to other files. Suppose `b.R`
/// assigns `width <- 5`. In `source("b.R"); size <- 1; width`, Oak allows
/// renaming `width` to `size` even though the final read changes from 5 to 1.
///
/// If the proposed text has a parse error anywhere in the file, Oak skips
/// the capture check for that file. See [`File::value_capture_after_edits()`].
///
/// Oak can miss a capture in a parameter default because it doesn't know
/// when R forces the parameter. In
/// `function(width, n = size) { force(n); size <- 3; n }`, `force()` makes
/// the default read `size` before the assignment. Renaming `width` to
/// `size` makes it read the parameter instead of the outer variable.
/// Oak allows the rename because it also considers the later assignment.
///
/// Oak can also refuse a rename that leaves the result unchanged. In
/// `function(width, df) subset(df, size > 2)`, if `df` has a `size` column,
/// `subset()` reads that column even after `width` is renamed to `size`.
/// Oak has no declaration for `subset()`, so it treats `size` as an ordinary
/// variable read and refuses the rename.
///
/// An analysis limit in any workspace file blocks rename. Check
/// [`workspace_analysis_limit()`] again because an edit after
/// [`prepare_rename()`] can introduce a limit.
///
/// Refuse the whole rename if a skipped reload blocks edits in the cursor's
/// file or any file the rename would edit (see [`connected_deferred_reload()`]).
pub fn rename(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    new_name: &str,
) -> anyhow::Result<Vec<RenameEdit>> {
    let Some(cursor) = renamable_at(db, file, offset)? else {
        return Err(anyhow!("Can't rename identifier at cursor."));
    };
    let new_name = RName::parse(new_name)?;
    let group = cursor
        .expand()
        .map_err(|conflict| conflict_error(db, conflict))?;
    group_edits(db, file, &group, &new_name)
}

/// The edits for a complete group, starting with those in `file`. Every edit
/// of a rename comes from here, so none is made from navigation targets or
/// references, which can leave out a linked site.
fn group_edits(
    db: &dyn Db,
    file: File,
    group: &RenameGroup,
    new_name: &RName,
) -> anyhow::Result<Vec<RenameEdit>> {
    let mut sites: Vec<_> = group
        .uses()
        .iter()
        .copied()
        .map(EditSite::from_use)
        .collect();
    sites.extend(
        group
            .definitions()
            .iter()
            .filter_map(|&definition| EditSite::from_definition(db, definition)),
    );
    // Skip the capture check in files where only argument names change.
    let variable_files: HashSet<File> = sites.iter().map(|edit| edit.site.file).collect();
    if let Some(parameter) = group.parameter() {
        let names = caller_argument_names(db, parameter, new_name)?;
        sites.extend(names.into_iter().map(EditSite::from_use));
    }
    merge_edit_sites(&mut sites, db, file);

    // A package namespace can link a definition in the cursor's file to a
    // use in a file that reloads itself, even without a `source()` edge.
    for EditSite { site, .. } in &sites {
        check_deferred_reload(db, site.file)?;
    }

    // Check every linked site, not just the cursor. Renaming a binding
    // outside a captured argument can still change the code R captures.
    if let Some(site) = sites
        .iter()
        .map(|edit| &edit.site)
        .find(|site| site.file.overlaps_also_captured(db, site.range))
    {
        let location = site_location(db, site.file, Some(site.range));
        // An argument name can abbreviate the parameter.
        let written = &site.file.source_text(db)[site.range];
        return Err(anyhow!(
            "Can't rename: `{written}` at {location} may be captured as code rather than evaluated, so renaming it would change the captured expression."
        ));
    }

    // Refuse the whole rename if any site can't be rewritten in place, as with
    // the computed name in `assign(c("x"), 1)`. Skipping that binding would
    // leave it under the old name while renaming its uses.
    let edits = sites
        .iter()
        .map(|edit| {
            let delimiter = editable_delimiter(db, group.name(), edit)?;
            Ok(RenameEdit {
                file: edit.site.file,
                range: edit.site.range,
                new_text: render(db, &edit.site, delimiter, new_name),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    check_value_capture(db, group.name(), new_name, &edits, &variable_files)?;
    Ok(edits)
}

struct EditSite {
    site: FileRange,
    /// Whether a linked definition computes its name here, as in
    /// `assign(nm, 1)`. The text at the site can't show this: the same `nm`
    /// is an ordinary use when the rename starts from the variable `nm`.
    has_computed_name: bool,
}

impl EditSite {
    fn from_use(site: impl Into<FileRange>) -> Self {
        Self {
            site: site.into(),
            has_computed_name: false,
        }
    }

    /// `None` for an import, which has no name at its binding site.
    fn from_definition(db: &dyn Db, definition: Definition) -> Option<Self> {
        Some(Self {
            site: FileRange {
                file: definition.file(db),
                range: definition.name_range(db)?,
            },
            has_computed_name: definition.has_computed_name(db),
        })
    }
}

/// A range can be both a use and a computed definition. In
/// `nm <- "nm"; if (flag) assign(nm, 1); nm`, the final read links both
/// bindings. The use of `nm` in `assign()` must not hide the computed
/// definition at the same range, which prevents the rename.
fn merge_edit_sites(sites: &mut Vec<EditSite>, db: &dyn Db, primary: File) {
    sites.sort_by_cached_key(|edit| file_range_key(db, primary, &edit.site));
    sites.dedup_by(|next, kept| {
        let is_same = next.site == kept.site;
        if is_same {
            kept.has_computed_name |= next.has_computed_name;
        }
        is_same
    });
}

fn caller_argument_names(
    db: &dyn Db,
    parameter: Definition,
    new_name: &RName,
) -> anyhow::Result<Vec<FileRange>> {
    let Some(renaming) = ParameterRename::new(db, parameter, new_name)? else {
        return Ok(Vec::new());
    };
    let names = renaming
        .affected_calls(&|call| renaming.may_affect(call))
        .collect::<Result<Vec<_>, _>>();
    names.map_err(|reason| {
        let old = parameter.name(db).text(db);
        let new = new_name.semantic();
        anyhow!("Can't rename `{old}` to `{new}`: {reason}")
    })
}

/// Lists the argument names to edit and all calls that prevent renaming the
/// parameter at `offset`. [`rename()`] stops at the first such call.
///
/// With `filter` set to `false`, the search looks up every analyzed call's
/// head. When the wrappers are in the workspace, the filtered and full searches
/// must give the same edits and agree on whether to refuse. The full search can
/// give more reasons. For example, with `relay <- function(...) h(w = 3, ...)`,
/// it can report a change to the match of `w` both inside `relay()` and at
/// calls to `relay()`.
///
/// If the wrapper is installed, only its workspace callers can reveal the
/// change. The filter used by [`rename()`] can skip all of them and miss the
/// refusal.
#[cfg(feature = "testing")]
pub fn parameter_rename_calls(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    new_name: &str,
    filter: bool,
) -> anyhow::Result<Vec<Result<FileRange, String>>> {
    let new_name = RName::parse(new_name)?;
    let Some(cursor) = renamable_at(db, file, offset)? else {
        return Ok(Vec::new());
    };
    let group = match cursor.expand() {
        Ok(group) => group,
        Err(conflict) if conflict.reason == ConflictReason::NoBinding => return Ok(Vec::new()),
        Err(conflict) => return Err(conflict_error(db, conflict)),
    };
    let Some(parameter) = group.parameter() else {
        return Ok(Vec::new());
    };
    let Some(renaming) = ParameterRename::new(db, parameter, &new_name)? else {
        return Ok(Vec::new());
    };
    let calls = renaming
        .affected_calls(&|call| !filter || renaming.may_affect(call))
        .collect();
    Ok(calls)
}

/// Preserve quoted bindings because removing their quotes changes a binding name
/// into a variable reference.
///
/// Quotes and backticks can touch a keyword, as in ``if (a) `f`else"f"()``. A
/// bare name needs a space there, or it would join the keyword.
pub(crate) fn render(
    db: &dyn Db,
    site: &FileRange,
    delimiter: Option<char>,
    new_name: &RName,
) -> String {
    let new_name = match delimiter {
        Some(delimiter) => return new_name.quoted(delimiter),
        None => new_name.identifier(),
    };
    let source = site.file.source_text(db);
    let before = source[..site.range.start().into()].chars().next_back();
    let after = source[site.range.end().into()..].chars().next();

    // A backticked name is never part of a longer valid identifier.
    let joins_before =
        before.is_some_and(|neighbor| is_valid_identifier(&format!("{neighbor}{new_name}")));
    let joins_after =
        after.is_some_and(|neighbor| is_valid_identifier(&format!("{new_name}{neighbor}")));
    let space = |joins: bool| if joins { " " } else { "" };
    format!("{}{new_name}{}", space(joins_before), space(joins_after))
}

/// The quote to keep for a string site, or `None` for an identifier.
/// Errors when the site isn't a name that `render()` can rewrite in place.
fn editable_delimiter(db: &dyn Db, name: Name, edit: &EditSite) -> anyhow::Result<Option<char>> {
    let FileRange { file, range } = edit.site;
    let text = &file.source_text(db)[range];
    let location = || site_location(db, file, Some(range));
    let spelling = if edit.has_computed_name {
        None
    } else {
        file.name_spelling_at(db, range)
    };
    match spelling {
        Some(NameSpelling::ReplacementCall) => {
            let name = name.text(db);
            let location = location();
            Err(anyhow!(
                "Can't rename: `{name}` at {location} is the function of a replacement call, which R evaluates by calling `{name}<-` rather than `{name}`."
            ))
        },
        Some(NameSpelling::InfixOperator) => Err(anyhow!(
            "Can't rename: `{text}` at {} is used as an infix operator, which Oak can't rewrite.",
            location()
        )),
        Some(NameSpelling::Identifier) => Ok(None),
        Some(NameSpelling::Quoted(delimiter)) => Ok(Some(delimiter)),
        // A new name could need different dashes or brackets to delimit it,
        // so raw strings are not rewritten, whether they bind the name or
        // name it in a lookup.
        Some(NameSpelling::RawString) => Err(anyhow!(
            "Can't rename: the symbol at {} is written as a raw string (`{text}`).",
            location()
        )),
        None => Err(anyhow!(
            "Can't rename: the symbol is bound by a computed name (`{text}`) at {}.",
            location()
        )),
    }
}

/// Checks the cursor's bindings and the analysis limits and reloads that
/// can block the rename before the search for linked uses.
fn renamable_at<'db>(
    db: &'db dyn Db,
    file: File,
    offset: TextSize,
) -> anyhow::Result<Option<RenameCursor<'db>>> {
    let Some(cursor) = SemanticModel::new(db, file)
        .rename_cursor_at(offset)
        .map_err(|conflict| conflict_error(db, conflict))?
    else {
        return Ok(None);
    };

    // Refuse at prepare time when a definition reaching the cursor can't be
    // rewritten, so the client doesn't ask for a new name in vain. `rename()`
    // still checks every site, including definitions this lookup doesn't
    // reach.
    for &definition in cursor.definitions() {
        let Some(edit) = EditSite::from_definition(db, definition) else {
            continue;
        };
        editable_delimiter(db, cursor.name(), &edit)?;
    }
    check_analysis_limit(db)?;
    check_deferred_reload(db, file)?;
    Ok(Some(cursor))
}

/// A missed import can hide the link between a binding in one file and
/// a use in another. Checking only files already linked to the cursor
/// could leave that use unchanged or rename it with the wrong binding.
fn check_analysis_limit(db: &dyn Db) -> anyhow::Result<()> {
    let Some(limit) = workspace_analysis_limit(db) else {
        return Ok(());
    };
    match limit.reason {
        AnalysisLimitReason::Denied(denial) => {
            let location = site_location(db, limit.file, Some(denial.call));
            Err(anyhow!(
                "Can't rename: Oak reached a helper evaluation limit at {location} and may have missed definitions."
            ))
        },
        AnalysisLimitReason::RebuiltWithoutImports => {
            let location = site_location(db, limit.file, None);
            Err(anyhow!(
                "Can't rename: Oak found a loading cycle and analyzed {location} without imports. It may have missed definitions."
            ))
        },
    }
}

/// A reload can restore a binding that another file overwrote or read a
/// binding created since the first load. If Oak skips the reload, rename
/// can miss the link between a binding and its uses.
fn check_deferred_reload(db: &dyn Db, file: File) -> anyhow::Result<()> {
    let Some(reload) = connected_deferred_reload(db, file) else {
        return Ok(());
    };
    let file = site_location(db, file, None);
    let location = site_location(db, reload.file, Some(reload.call));
    Err(anyhow!(
        "Can't rename: the edit touches {file}, which can be affected by a reload at {location} that Oak skipped. Oak may have missed what the reload changes and which definitions the reloaded code reads."
    ))
}

fn conflict_error(db: &dyn Db, conflict: RenameConflict) -> anyhow::Error {
    let name = conflict.name.text(db);
    match conflict.reason {
        ConflictReason::SupplierWithoutSite(reason) => {
            let package = match reason {
                NoSite::MissingBase => "base",
                NoSite::Missing(name) => name.text(db).as_str(),
                NoSite::Export(package) |
                NoSite::Required(package) |
                NoSite::NamespaceFallback(package) |
                NoSite::LazyData(package) => package.name(db).as_str(),
            };
            anyhow!(
                "Can't rename: `{name}` may also be `{package}::{name}`, which can't be edited."
            )
        },
        ConflictReason::FunctionWithoutSite => anyhow!("Can't rename: `{name}` is also looked up as a function with no definition Oak can edit, so a new name could select a different function."),
        ConflictReason::SkippedWrite(write) => {
            let location = write_location(db, write);
            anyhow!("Can't rename: `{name}` is reassigned to a non-function at {location}, so renaming would change which function `{name}()` calls.")
        },
        ConflictReason::InstalledDefinition(_) => {
            anyhow!("Can't rename: symbol is defined in an installed package.")
        },
        ConflictReason::ParameterInAnotherScope { parameter, other } => {
            let location = write_location(db, parameter);
            let other_location = write_location(db, other);
            anyhow!("Can't rename: the parameter `{name}` at {location} is linked to a definition of `{name}` in another scope at {other_location}, and Oak doesn't rename them together.")
        },
        ConflictReason::NoBinding => {
            anyhow!("Can't rename: symbol has no binding in the workspace.")
        },
    }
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

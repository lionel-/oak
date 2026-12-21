use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use oak_semantic::effects::DeclarationTable;
use oak_semantic::effects::DirWalk;
use oak_semantic::resolver::AttachBinder;
use oak_semantic::resolver::AttachLookup;
use oak_semantic::resolver::BinderDeclaration;
use oak_semantic::resolver::ImportedEffects;
use oak_semantic::semantic_index::PathCoverage;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::stubs::bundled_declarations;
use oak_semantic::value::Value;
use oak_semantic::ExportFact;
use oak_semantic::ExportWrites;
use oak_semantic::ImportsResolver;
use oak_semantic::SourceContext;
use oak_semantic::SourceMiss;
use oak_semantic::SourceResolution;
use url::Url;

/// Test resolver: an explicit search path resolved against the stubs.
///
/// Resolves a bare callee by walking `attached` (LIFO) then its own
/// always-attached packages, returning the first package's stub declaration
/// for the name. Base is a normal entry in the always-attached list, not a
/// special case. Flat: no re-export chase, that's the salsa resolver's job.
pub struct TestImportsResolver {
    /// Packages always on the search path, base last. These stand in for the
    /// non-flow layers (base, default search path) the salsa resolver derives.
    always_attached: Vec<String>,
    /// Number of calls to [`ImportsResolver::resolve_effects()`] for bare names.
    consultations: Rc<Cell<usize>>,
    /// Number of calls to [`ImportsResolver::attach_lookup()`].
    attach_lookups: Rc<Cell<usize>>,
    /// `source()` paths this resolver knows, mapped to the names they export.
    sources: HashMap<String, SourceResolution>,
    /// Directory listings keyed by path and walk mode, so a declaration that
    /// asks for the wrong `DirWalk` gets no files rather than a silent match.
    source_dirs: HashMap<(String, DirWalk), Vec<SourceResolution>>,
    /// Explicit exports keep locked-binding checks independent of the stubs,
    /// which describe call semantics rather than binding existence.
    exports: HashMap<String, Vec<String>>,
    file_frame_is_global: bool,
}

impl TestImportsResolver {
    /// Resolver with base always attached: the minimum for the bare base NSE
    /// functions (`local`, `with`, `within`, `evalq`) to resolve.
    pub fn with_base() -> Self {
        Self::with_attached(&[])
    }

    /// Resolver with `packages` always attached, plus base last. For effects
    /// contributed by a package that would otherwise need a `library()` call to
    /// enter the flow-precise attach set, e.g. magrittr's `%<>%` operator.
    pub fn with_attached(packages: &[&str]) -> Self {
        let mut always_attached: Vec<String> = packages.iter().map(|pkg| pkg.to_string()).collect();
        always_attached.push(String::from("base"));
        Self {
            always_attached,
            consultations: Rc::new(Cell::new(0)),
            attach_lookups: Rc::new(Cell::new(0)),
            sources: HashMap::new(),
            source_dirs: HashMap::new(),
            exports: HashMap::new(),
            file_frame_is_global: false,
        }
    }

    /// Treat the file frame as the global environment, as for a script.
    /// Oak can then track a helper's global `source()` imports at the call site.
    pub fn with_global_file_frame(mut self) -> Self {
        self.file_frame_is_global = true;
        self
    }

    /// Declare that `package` exports `names`, making them locked `<<-`
    /// targets when `package` is on the search path.
    pub fn with_exports(mut self, package: &str, names: &[&str]) -> Self {
        self.exports.insert(
            package.to_string(),
            names.iter().map(|name| name.to_string()).collect(),
        );
        self
    }

    /// Register a sourced file at `path` exporting `names`, so `resolve_source`
    /// returns a resolution for it. The URL is synthesized from the path.
    pub fn with_source(mut self, path: &str, names: &[&str]) -> Self {
        self.sources
            .insert(path.to_string(), source_resolution(path, names));
        self
    }

    /// Register a sourced file like [`Self::with_source()`] that exports
    /// nothing and attaches `packages` in order.
    pub fn with_attaching_source(mut self, path: &str, packages: &[&str]) -> Self {
        let mut resolution = source_resolution(path, &[]);
        resolution.packages = packages.iter().map(|package| package.to_string()).collect();
        self.sources.insert(path.to_string(), resolution);
        self
    }

    /// Register a sourced file like [`Self::with_source()`] that also reports
    /// what it writes besides `names` and the constants they hold.
    pub fn with_source_report(
        mut self,
        path: &str,
        names: &[&str],
        writes: ExportWrites,
        constants: &[(&str, Value)],
    ) -> Self {
        self.sources.insert(
            path.to_string(),
            source_report(path, names, writes, constants),
        );
        self
    }

    /// Register a directory like [`Self::with_source_dir()`], listing files
    /// built by [`source_report()`].
    pub fn with_source_dir_reports(
        mut self,
        path: &str,
        walk: DirWalk,
        files: Vec<SourceResolution>,
    ) -> Self {
        self.source_dirs.insert((path.to_string(), walk), files);
        self
    }

    /// Register a directory at `path` listed with `walk`, so
    /// `resolve_source_dir` returns one resolution per `(file_path,
    /// exported_names)` entry, in order. URLs are synthesized from the paths.
    pub fn with_source_dir(mut self, path: &str, walk: DirWalk, files: &[(&str, &[&str])]) -> Self {
        let resolutions = files
            .iter()
            .map(|(file, names)| source_resolution(file, names))
            .collect();
        self.source_dirs
            .insert((path.to_string(), walk), resolutions);
        self
    }

    /// A handle to the consultation counter. Clone it before moving the
    /// resolver into `build_index`, then read it after the build.
    pub fn consultations(&self) -> Rc<Cell<usize>> {
        Rc::clone(&self.consultations)
    }

    /// A handle to the attach lookup counter, read like
    /// [`Self::consultations()`].
    pub fn attach_lookups(&self) -> Rc<Cell<usize>> {
        Rc::clone(&self.attach_lookups)
    }
}

impl ImportsResolver for TestImportsResolver {
    fn resolve_source(
        &mut self,
        path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        self.sources.get(path).cloned().ok_or(SourceMiss::NotFound)
    }

    fn resolve_source_dir(&mut self, path: &str, walk: DirWalk) -> Vec<SourceResolution> {
        self.source_dirs
            .get(&(path.to_string(), walk))
            .cloned()
            .unwrap_or_default()
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, attached: &[String]) -> ImportedEffects {
        self.consultations.set(self.consultations.get() + 1);
        ImportedEffects::Settled(
            attached
                .iter()
                .rev()
                .chain(self.always_attached.iter())
                .find_map(|pkg| bundled_declarations().lookup(pkg, name)),
        )
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }

    fn file_frame_is_global(&self) -> bool {
        self.file_frame_is_global
    }

    fn attach_lookup(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
        changed: Range<usize>,
    ) -> AttachLookup {
        self.attach_lookups.set(self.attach_lookups.get() + 1);
        let first = attached.iter().enumerate().rev().find(|(site, package)| {
            !self.always_attached.contains(package) &&
                !attached[..*site].contains(package) &&
                self.attach_may_bind(package, name, kind)
        });
        match first {
            Some((site, package)) if changed.contains(&site) => AttachLookup::Supplier {
                site,
                declaration: bundled_declarations().lookup(package, name),
            },
            _ => AttachLookup::NotSupplier,
        }
    }

    fn attach_binders(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> Option<Vec<AttachBinder>> {
        let mut binders = Vec::new();
        for (site, package) in attached.iter().enumerate().rev() {
            if self.always_attached.contains(package) ||
                attached[..site].contains(package) ||
                !self.attach_may_bind(package, name, kind)
            {
                continue;
            }
            binders.push(AttachBinder {
                package: package.clone(),
                declaration: match bundled_declarations().lookup(package, name) {
                    Some(declaration) => BinderDeclaration::Declared(declaration),
                    None => BinderDeclaration::Ordinary,
                },
            });
        }
        Some(binders)
    }

    fn attach_may_bind(&mut self, package: &str, name: &str, _: UseKind) -> bool {
        self.exports
            .get(package)
            .is_some_and(|names| names.iter().any(|export| export == name)) ||
            bundled_declarations().lookup(package, name).is_some()
    }

    fn binding_package(&mut self, name: &str, attached: &[String]) -> Option<String> {
        attached
            .iter()
            .rev()
            .chain(self.always_attached.iter())
            .find(|pkg| {
                self.exports
                    .get(*pkg)
                    .is_some_and(|names| names.iter().any(|export| export == name))
            })
            .cloned()
    }
}

fn source_resolution(path: &str, names: &[&str]) -> SourceResolution {
    source_report(path, names, ExportWrites::default(), &[])
}

/// Build a sourced file's report with exported `names`, other possible
/// `writes`, and the `constants` held by its exports.
pub fn source_report(
    path: &str,
    names: &[&str],
    writes: ExportWrites,
    constants: &[(&str, Value)],
) -> SourceResolution {
    SourceResolution {
        url: Url::parse(&format!("file:///{path}")).unwrap(),
        exports: names
            .iter()
            .map(|name| (name.to_string(), Some(PathCoverage::Full)))
            .collect(),
        packages: vec![],
        writes,
        callees: Default::default(),
        constants: constants
            .iter()
            .map(|(name, value)| (name.to_string(), ExportFact::new(value.clone(), false)))
            .collect(),
    }
}

/// Resolves base effects (so `library()` itself is recognized as an attach
/// call) but reports every package as not installed. For asserting the
/// builder's `UninstalledPackage` diagnostic at an attach site.
pub struct MissingPackageResolver;

impl ImportsResolver for MissingPackageResolver {
    fn resolve_source(
        &mut self,
        _path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        Err(SourceMiss::NotFound)
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, _: &[String]) -> ImportedEffects {
        ImportedEffects::Settled(bundled_declarations().lookup("base", name))
    }

    fn package_exists(&mut self, _package: &str) -> bool {
        false
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }
}

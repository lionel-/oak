use salsa::Setter;

use crate::file_reader::EmptyFileReader;
use crate::package::Validity;
use crate::test_path::file_path;
use crate::FactChange;
use crate::File;
use crate::FileRevision;
use crate::OakDatabase;
use crate::Package;
use crate::PackageFiles;
use crate::SidecarFact;

const CHANGES: [FactChange; 4] = [
    FactChange::Install,
    FactChange::InstallContents,
    FactChange::ExportMetadata,
    FactChange::LibraryContext,
];

fn cleared(change: FactChange) -> Vec<SidecarFact> {
    SidecarFact::ALL
        .into_iter()
        .filter(|fact| fact.cleared_by(change))
        .collect()
}

#[test]
fn test_cleared_by_each_change() {
    assert_eq!(cleared(FactChange::Install), [
        SidecarFact::PrimitiveStubs,
        SidecarFact::LazyData,
        SidecarFact::ExportNames,
    ]);
    assert_eq!(cleared(FactChange::InstallContents), [
        SidecarFact::LazyData,
        SidecarFact::ExportNames,
    ]);
    assert_eq!(cleared(FactChange::ExportMetadata), [
        SidecarFact::ExportNames
    ]);
    assert_eq!(cleared(FactChange::LibraryContext), [
        SidecarFact::ExportNames
    ]);
}

#[test]
fn test_changes_are_ordered_strongest_first() {
    // The scanner applies only the strongest observed change, which is sound
    // only if each change clears every fact a weaker one clears.
    for pair in CHANGES.windows(2) {
        for fact in SidecarFact::ALL {
            assert!(!fact.cleared_by(pair[1]) || fact.cleared_by(pair[0]));
        }
    }
}

#[test]
fn test_only_install_facts_survive_a_context_change() {
    for fact in SidecarFact::ALL {
        let survives = !fact.cleared_by(FactChange::LibraryContext);
        assert_eq!(survives, fact.validity() == Validity::Install);
    }
}

#[test]
fn test_is_stored_reads_each_fact() {
    let mut db = OakDatabase::with_file_reader(EmptyFileReader);
    let pkg = Package::new(
        &db,
        file_path("libs/base/DESCRIPTION"),
        String::from("base"),
        FileRevision::zero(),
        FileRevision::zero(),
        Some(FileRevision::zero()),
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    let source = File::new(&db, file_path("a.R"), FileRevision::zero(), None, None);
    let stub = File::new(&db, file_path("stubs.R"), FileRevision::zero(), None, None);
    let stored = |db: &OakDatabase| SidecarFact::ALL.map(|fact| fact.is_stored(db, pkg));

    assert_eq!(stored(&db), [false, false, false]);

    // Fetched sources are not stubs.
    pkg.set_source_files(&mut db, vec![source]);
    assert_eq!(stored(&db), [false, false, false]);

    pkg.set_generated_files(&mut db, vec![stub]);
    assert_eq!(stored(&db), [true, false, false]);

    // A successful empty read is stored, unlike an unknown list.
    pkg.set_lazy_data(&mut db, Some(Vec::new()));
    pkg.set_export_names(&mut db, Some(Vec::new()));
    assert_eq!(stored(&db), [true, true, true]);
}

#[test]
fn test_needs_request_skips_only_stored_install_facts() {
    let mut db = OakDatabase::with_file_reader(EmptyFileReader);
    let pkg = Package::new(
        &db,
        file_path("libs/base/DESCRIPTION"),
        String::from("base"),
        FileRevision::zero(),
        FileRevision::zero(),
        Some(FileRevision::zero()),
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    let stub = File::new(&db, file_path("stubs.R"), FileRevision::zero(), None, None);
    let needed = |db: &OakDatabase| SidecarFact::ALL.map(|fact| fact.needs_request(db, pkg));

    assert_eq!(needed(&db), [true, true, true]);

    pkg.set_generated_files(&mut db, vec![stub]);
    pkg.set_lazy_data(&mut db, Some(Vec::new()));
    pkg.set_export_names(&mut db, Some(Vec::new()));
    assert_eq!(needed(&db), [false, false, true]);
}

#[test]
fn test_complete_lazy_data_follows_stored_names() {
    let unknown = None;
    let known_empty = Some(Vec::new());
    let known = Some(vec![String::from("iris")]);

    for names in [unknown, known_empty, known] {
        let mut db = OakDatabase::with_file_reader(EmptyFileReader);
        let pkg = Package::new(
            &db,
            file_path("libs/pkg/DESCRIPTION"),
            String::from("pkg"),
            FileRevision::zero(),
            FileRevision::zero(),
            Some(FileRevision::zero()),
            None,
            PackageFiles::default(),
            Vec::new(),
        );
        let complete = |db: &OakDatabase| pkg.complete_lazy_data(db).map(<[String]>::to_vec);
        pkg.set_lazy_data(&mut db, names.clone());

        // Without an index, best-effort names are complete.
        assert_eq!(complete(&db), Some(names.clone().unwrap_or_default()));

        // With an index, unknown names stay unknown and known names, even an
        // empty list, stay known, whatever coverage and exports record.
        pkg.set_has_lazy_data_index(&mut db).to(true);
        let revision = pkg.description_revision(&db);
        for facts_revision in [None, Some(revision)] {
            for facts_failed_revision in [None, Some(revision)] {
                for export_names in [None, Some(Vec::new()), Some(vec![String::from("x")])] {
                    pkg.set_facts_revision(&mut db).to(facts_revision);
                    pkg.set_facts_failed_revision(&mut db)
                        .to(facts_failed_revision);
                    pkg.set_export_names(&mut db, export_names);
                    assert_eq!(complete(&db), names);
                }
            }
        }
    }
}

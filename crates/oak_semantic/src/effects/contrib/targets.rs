use crate::effects::contrib::source;
use crate::effects::contrib::Entry;
use crate::effects::DirWalk;
use crate::effects::SourceFrameFormal;
use crate::effects::SourceTarget;

pub(super) static ENTRIES: &[Entry] = &[
    // `tar_source()` loads scripts from `files`, defaulting to `R`. A path may
    // name a script or directory. The scripts run in `envir`, which defaults
    // to the caller's frame.
    //
    // Directory paths recurse because `file_list_files()` calls
    // `list.files(recursive = TRUE)`.
    source!(
        "tar_source",
        ["files", "envir", "change_directory"],
        "files",
        SourceTarget::FileOrDir(DirWalk::Recursive),
        Some("R"),
        SourceFrameFormal::Envir("envir")
    ),
];

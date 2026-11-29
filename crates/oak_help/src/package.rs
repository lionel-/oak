use std::path::Path;
use std::path::PathBuf;

use oak_db::Package;
use oak_db::SourceDb;
use oak_package_metadata::description::Description;

/// The identity of one installed package build.
///
/// The name and version become part of a cache entry's directory name, and
/// `oak_cache::Cache::insert()` removes files in that directory before the
/// installed `DESCRIPTION` is checked. [`InstalledPackage::new()`] therefore
/// accepts only names and versions that are valid for R packages, which can't
/// contain path separators or `..`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InstalledPackage {
    library: PathBuf,
    name: String,
    version: String,
    built: String,
}

impl InstalledPackage {
    /// `library` is the library containing the package and `built` the `Built`
    /// field of its installed `DESCRIPTION`.
    ///
    /// Fails unless `library` is absolute, `name` follows R's package name
    /// rules (ASCII letters, digits and `.`, starting with a letter and not
    /// ending with `.`) and `version` has at least two numeric components
    /// separated by `.` or `-`.
    pub fn new(
        library: PathBuf,
        name: String,
        version: String,
        built: String,
    ) -> anyhow::Result<Self> {
        // R runs in a staging directory and Oak in its own working directory,
        // so a relative library would name a different directory in each.
        if !library.is_absolute() {
            return Err(anyhow::anyhow!(
                "Library '{library}' of package '{name}' isn't an absolute path",
                library = library.display()
            ));
        }
        if !is_valid_name(&name) {
            return Err(anyhow::anyhow!("Invalid package name {name:?}"));
        }
        if !is_valid_version(&version) {
            return Err(anyhow::anyhow!(
                "Invalid version {version:?} for package '{name}'"
            ));
        }

        Ok(Self {
            library,
            name,
            version,
            built,
        })
    }

    /// The installed build identity from the database's current metadata,
    /// using `package`'s library directory, name, version and `Built` field.
    ///
    /// Fails when `package` has no library directory, version or `Built`
    /// field, as for a workspace package, or when [`InstalledPackage::new()`]
    /// rejects them.
    pub fn from_package(db: &dyn SourceDb, package: Package) -> anyhow::Result<Self> {
        let name = package.name(db);
        let Some(library) = package.library_path(db) else {
            return Err(anyhow::anyhow!("Package '{name}' has no library directory"));
        };
        let Some(version) = package.version(db) else {
            return Err(anyhow::anyhow!("Package '{name}' has no version"));
        };
        let Some(built) = package.built(db) else {
            return Err(anyhow::anyhow!("Package '{name}' has no `Built` field"));
        };

        Self::new(
            library.as_std_path().to_path_buf(),
            name.clone(),
            version.clone(),
            built,
        )
    }

    pub fn library(&self) -> &Path {
        &self.library
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn built(&self) -> &str {
        &self.built
    }

    /// The package's installed directory, `<library>/<name>`.
    pub fn dir(&self) -> PathBuf {
        self.library.join(&self.name)
    }

    /// How the `DESCRIPTION` installed at [`Self::dir()`] differs from this
    /// identity, or `None` when its name, version and `Built` match.
    ///
    /// The identity comes from `DESCRIPTION`, so fields compare verbatim.
    /// Decodes leniently: a `DESCRIPTION` in another encoding, such as Latin-1
    /// with an accent in `Title`, still has ASCII `Package`, `Version` and
    /// `Built` fields, which are all this compares.
    pub(crate) fn installed_mismatch(&self) -> anyhow::Result<Option<String>> {
        let path = self.dir().join("DESCRIPTION");
        let bytes = std::fs::read(&path)
            .map_err(|err| anyhow::anyhow!("Can't read '{path}': {err}", path = path.display()))?;
        let description = Description::parse(&String::from_utf8_lossy(&bytes))?;

        let matches = description.name == self.name &&
            description.version == self.version &&
            description.built.as_deref() == Some(self.built.as_str());
        if matches {
            return Ok(None);
        }

        Ok(Some(format!(
            "Installed package at '{dir}' is '{installed_name}' {installed_version} built {installed_built:?}, \
             not the requested '{name}' {version} built {built:?}",
            dir = self.dir().display(),
            installed_name = description.name,
            installed_version = description.version,
            installed_built = description.built,
            name = self.name,
            version = self.version,
            built = self.built,
        )))
    }
}

/// R's `.standard_regexps()$valid_package_name`: `[[:alpha:]][[:alnum:].]*[[:alnum:]]`
pub(crate) fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return false;
    };

    bytes.len() >= 2 &&
        first.is_ascii_alphabetic() &&
        last.is_ascii_alphanumeric() &&
        bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'.')
}

/// R's `.standard_regexps()$valid_package_version`: `([[:digit:]]+[.-]){1,}[[:digit:]]+`
fn is_valid_version(version: &str) -> bool {
    let components: Vec<&str> = version.split(['.', '-']).collect();

    components.len() >= 2 &&
        components.iter().all(|component| {
            !component.is_empty() && component.bytes().all(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::InstalledPackage;

    /// An absolute path on every platform, unlike `/lib` on Windows
    fn lib() -> PathBuf {
        std::env::temp_dir().join("lib")
    }

    fn new(name: &str, version: &str) -> anyhow::Result<InstalledPackage> {
        InstalledPackage::new(
            lib(),
            String::from(name),
            String::from(version),
            String::from("built"),
        )
    }

    fn error(result: anyhow::Result<InstalledPackage>) -> String {
        match result {
            Ok(package) => panic!("Expected an error, got {package:?}"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn test_new_accepts_r_package_names_and_versions() {
        assert!(new("data.table", "1.17.8").is_ok());
        assert!(new("sf", "1.1-1").is_ok());
        assert!(new("R6", "2.6").is_ok());
        assert_eq!(new("dplyr", "1.1.4").unwrap().dir(), lib().join("dplyr"));
    }

    #[test]
    fn test_new_rejects_relative_library() {
        let package = InstalledPackage::new(
            PathBuf::from("lib"),
            String::from("pkg"),
            String::from("1.0"),
            String::from("built"),
        );
        assert!(error(package).contains("isn't an absolute path"));
    }

    #[test]
    fn test_new_rejects_names_unsafe_in_paths() {
        for name in ["..", "a/b", "pkg.", "1pkg", "p", ""] {
            assert!(error(new(name, "1.0")).starts_with("Invalid package name"));
        }
    }

    #[test]
    fn test_new_rejects_versions_unsafe_in_paths() {
        for version in ["1", "1..0", "1.0/..", "../1.0", "1.0.", ""] {
            assert!(error(new("pkg", version)).starts_with("Invalid version"));
        }
    }
}

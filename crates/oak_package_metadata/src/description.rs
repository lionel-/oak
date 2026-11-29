use crate::dcf::Dcf;

/// Parsed DESCRIPTION file
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Description {
    pub name: String,
    pub version: String,

    /// `Depends` field. Currently doesn't contain versions.
    pub depends: Vec<String>,

    /// `Imports` field. Currently doesn't contain versions.
    pub imports: Vec<String>,

    pub repository: Option<Repository>,

    pub priority: Option<Priority>,

    /// Only present for installed packages
    pub built: Option<String>,

    /// Raw DCF fields
    pub fields: Dcf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repository {
    CRAN,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Priority {
    Base,
    Recommended,
}

impl Description {
    /// Parse a DESCRIPTION file in DCF format
    pub fn parse(contents: &str) -> anyhow::Result<Self> {
        let fields = Dcf::parse(contents);

        let name = fields
            .get("Package")
            .ok_or_else(|| anyhow::anyhow!("Missing Package field in DESCRIPTION"))?
            .to_string();

        let version = fields
            .get("Version")
            .ok_or_else(|| anyhow::anyhow!("Missing Version field in DESCRIPTION"))?
            .to_string();

        let depends = fields
            .get("Depends")
            .map(|deps| {
                let mut pkgs = parse_comma_separated(deps);

                // Remove dependency on R. In the future we will record it to a field with
                // the minimum version the package depends on.
                pkgs.retain(|pkg| pkg != "R");

                pkgs
            })
            .unwrap_or_default();

        let imports = fields
            .get("Imports")
            .map(parse_comma_separated)
            .unwrap_or_default();

        let repository = fields.get("Repository").and_then(|repository| {
            if repository == "CRAN" {
                return Some(Repository::CRAN);
            }
            None
        });

        let priority = fields.get("Priority").and_then(|priority| {
            if priority == "base" {
                return Some(Priority::Base);
            }
            if priority == "recommended" {
                return Some(Priority::Recommended);
            }
            None
        });

        let built = fields.get("Built").map(str::to_string);

        Ok(Description {
            name,
            version,
            depends,
            imports,
            repository,
            priority,
            built,
            fields,
        })
    }

    /// Parse the `Collate` field, if present, returning the whitespace-separated
    /// file names in the order specified. R's DCF format quotes each filename
    /// (`Collate: 'foo.R' 'bar.R'`) so surrounding quotes are stripped.
    pub fn collate(&self) -> Option<Vec<String>> {
        let collate = self.fields.get("Collate")?;
        Some(
            collate
                .split_whitespace()
                .map(|s| s.trim_matches(['\'', '"']).to_string())
                .collect(),
        )
    }

    /// Package names in the `RdMacros` field, without version constraints, in
    /// the listed order. `None` when the field is absent.
    pub fn rd_macros(&self) -> Option<Vec<String>> {
        self.fields.get("RdMacros").map(parse_comma_separated)
    }
}

/// The `DESCRIPTION` fields of an installed package that help for another
/// package depends on when it names the installed package in `RdMacros:`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroDependencyFields {
    pub version: String,
    /// `None` when the field is absent.
    pub built: Option<String>,
    /// Same as [`Description::rd_macros()`], but empty when the field is
    /// absent.
    pub rd_macros: Vec<String>,
}

impl MacroDependencyFields {
    /// Parse the fields from the raw bytes of `DESCRIPTION`, with the field
    /// structure and value trimming of [`Description::parse()`].
    ///
    /// Installed packages can keep other fields, such as `Title:` or
    /// `Author:`, in their declared `Encoding:`, so the bytes don't have to be
    /// UTF-8. Invalid UTF-8 is replaced before parsing. The DCF structure is
    /// ASCII and survives the replacement, and the returned values must be
    /// ASCII, so they can't contain a replacement. Fails when `Package:` or
    /// `Version:` is missing, or when a returned value isn't ASCII.
    pub fn parse(bytes: &[u8]) -> anyhow::Result<Self> {
        let description = Description::parse(&String::from_utf8_lossy(bytes))?;
        let fields = MacroDependencyFields {
            rd_macros: description.rd_macros().unwrap_or_default(),
            version: description.version,
            built: description.built,
        };

        let ascii = fields.version.is_ascii() &&
            fields.built.as_deref().is_none_or(str::is_ascii) &&
            fields.rd_macros.iter().all(|name| name.is_ascii());
        if !ascii {
            return Err(anyhow::anyhow!(
                "Non-ASCII `Version`, `Built` or `RdMacros` field in DESCRIPTION"
            ));
        }
        Ok(fields)
    }
}

/// Parse a comma-separated list of package dependencies
fn parse_comma_separated(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            // Remove version constraints like "R (>= 3.5.0)"
            if let Some(idx) = s.find('(') {
                s[..idx].trim().to_string()
            } else {
                s.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rd_macros() {
        let desc = "Package: pkg\nVersion: 1.0.0\nRdMacros: mathjaxr,\n  Rdpack (>= 0.7)\n";
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(
            parsed.rd_macros(),
            Some(vec![String::from("mathjaxr"), String::from("Rdpack")])
        );

        let parsed = Description::parse("Package: pkg\nVersion: 1.0.0\n").unwrap();
        assert_eq!(parsed.rd_macros(), None);
    }

    #[test]
    fn parses_macro_dependency_fields_around_latin1_bytes() {
        let mut bytes = b"Package: pkg\nTitle: Caf\xe9\nVersion: 1.0.0\n".to_vec();
        bytes.extend_from_slice(b"Author: Jos\xe9,\n  Fran\xe7ois\n");
        bytes.extend_from_slice(b"RdMacros: mathjaxr,\r\n  Rdpack (>= 0.7) ,\n\tpkg2\n");
        bytes.extend_from_slice(b"Built: R 4.5.0; ; 2025-01-15 12:34:56 UTC; unix  \n");
        assert!(std::str::from_utf8(&bytes).is_err());

        let fields = MacroDependencyFields::parse(&bytes).unwrap();
        assert_eq!(fields, MacroDependencyFields {
            version: String::from("1.0.0"),
            built: Some(String::from("R 4.5.0; ; 2025-01-15 12:34:56 UTC; unix")),
            rd_macros: vec![
                String::from("mathjaxr"),
                String::from("Rdpack"),
                String::from("pkg2")
            ],
        });
    }

    #[test]
    fn parses_macro_dependency_fields_with_absent_optional_fields() {
        let fields = MacroDependencyFields::parse(b"Package: pkg\nVersion: 1.0\n").unwrap();
        assert_eq!(fields, MacroDependencyFields {
            version: String::from("1.0"),
            built: None,
            rd_macros: Vec::new(),
        });
    }

    #[test]
    fn rejects_invalid_macro_dependency_fields() {
        assert!(MacroDependencyFields::parse(b"Package: pkg\nBuilt: R 4.5.0\n").is_err());
        assert!(MacroDependencyFields::parse(b"Package: pkg\nVersion: 1.\xe9\n").is_err());
        assert!(MacroDependencyFields::parse(
            b"Package: pkg\nVersion: 1.0\nBuilt: R 4.5.0;\n  \xe9\n"
        )
        .is_err());
        assert!(
            MacroDependencyFields::parse(b"Package: pkg\nVersion: 1.0\nRdMacros: caf\xe9\n")
                .is_err()
        );
        assert!(MacroDependencyFields::parse(
            "Package: pkg\nVersion: 1.0\nRdMacros: caf\u{e9}\n".as_bytes()
        )
        .is_err());
    }

    #[test]
    fn parses_description_basic() {
        let desc = r#"Package: mypackage
Version: 1.0.0
Title: My Package
Description: A simple package for testing."#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.name, "mypackage");
        assert_eq!(parsed.version, "1.0.0");
        assert!(parsed.depends.is_empty());
    }

    #[test]
    fn parses_description_with_depends() {
        let desc = r#"Package: mypackage
Version: 1.0.0
Depends: R (>= 3.5.0), utils, stats
Title: My Package"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.name, "mypackage");
        assert_eq!(parsed.version, "1.0.0");
        assert_eq!(parsed.depends, vec!["utils", "stats"]);
    }

    #[test]
    fn parses_description_with_imports() {
        let desc = r#"Package: mypackage
Version: 1.0.0
Imports: rlang (>= 1.0.0), dplyr, tidyr
Title: My Package"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.imports, vec!["rlang", "dplyr", "tidyr"]);
        assert!(parsed.depends.is_empty());
    }

    #[test]
    fn parses_description_with_multiline_field() {
        let desc = r#"Package: mypackage
Version: 1.0.0
Description: This is a long description
 that spans multiple lines
 and should be preserved correctly."#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.name, "mypackage");
        assert_eq!(parsed.version, "1.0.0");
    }

    #[test]
    fn parses_description_with_known_repository() {
        let desc = r#"Package: mypackage
Version: 1.0.0
Title: My Package
Repository: CRAN"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.repository, Some(Repository::CRAN));
    }

    #[test]
    fn parses_description_with_priority() {
        let desc = r#"Package: utils
Version: 4.5.0
Priority: base"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.priority, Some(Priority::Base));

        let desc = r#"Package: MASS
Version: 7.3-65
Priority: recommended"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.priority, Some(Priority::Recommended));

        let desc = r#"Package: mypkg
Version: 1.0.0"#;
        let parsed = Description::parse(desc).unwrap();
        assert!(parsed.priority.is_none());
    }

    #[test]
    fn parses_collate_strips_surrounding_quotes() {
        // Real R DESCRIPTION files quote each filename in the `Collate` field.
        let desc = r#"Package: mypackage
Version: 1.0.0
Collate:
    'utils.R'
    'core.R'
    'zzz.R'"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(
            parsed.collate(),
            Some(vec![
                "utils.R".to_string(),
                "core.R".to_string(),
                "zzz.R".to_string(),
            ])
        );
    }

    #[test]
    fn parses_collate_returns_none_when_field_absent() {
        let desc = r#"Package: mypackage
Version: 1.0.0"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.collate(), None);
    }

    #[test]
    fn parses_description_with_built() {
        let desc = r#"Package: mypackage
Version: 1.0.0
Built: R 4.5.0; ; 2025-01-15 12:34:56 UTC; unix"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(
            parsed.built.as_deref(),
            Some("R 4.5.0; ; 2025-01-15 12:34:56 UTC; unix")
        );

        let desc = r#"Package: mypackage
Version: 1.0.0"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.built, None);
    }

    #[test]
    fn parses_description_with_unknown_repository() {
        let desc = r#"Package: mypackage
Version: 1.0.0
Title: My Package
Repository: notCRAN"#;
        let parsed = Description::parse(desc).unwrap();
        assert_eq!(parsed.repository, None);
    }
}

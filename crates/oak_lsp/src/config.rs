use std::collections::HashMap;
use std::iter::once;

use aether_lsp_utils::proto::PositionEncoding;
use biome_line_index::WideEncoding;
use legacy_ide::diagnostics::DiagnosticsConfig;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use stdext::env_flag_opt;

pub struct Setting<T> {
    pub key: &'static str,
    pub set: fn(&mut T, Value),
}

/// Declare global settings with their [`LspSettings`] and [`LspConfig`] fields.
/// Keeping the mapping here synchronizes the layering and resolution code, and
/// [`decode_settings()`] builds `LspSettings` with a struct literal, so a new
/// field doesn't compile until it's decoded. All global settings are booleans.
macro_rules! global_settings {
    ($($field:ident : $($config:ident).+),+ $(,)?) => {
        /// A partial settings layer. `None` lets a lower-priority layer or a
        /// default supply the setting.
        #[derive(Clone, Debug, Default, Eq, PartialEq)]
        pub(crate) struct LspSettings {
            $(pub(crate) $field: Option<bool>,)+
        }

        impl LspSettings {
            /// Overlay `self` on `base`, preferring every value set in `self`.
            #[must_use]
            pub(crate) fn or(self, base: Self) -> Self {
                Self {
                    $($field: self.$field.or(base.$field),)+
                }
            }

            /// Apply this layer to `config`. Missing settings use defaults, and
            /// unrelated fields such as the position encoding remain unchanged.
            pub(crate) fn resolve_into(&self, config: &mut LspConfig) {
                $(
                    config.$($config).+ = self
                        .$field
                        .unwrap_or_else(|| LspConfig::default().$($config).+);
                )+
            }
        }
    };
}

// Each row is `field: config.path`. It maps an [`LspSettings`] field to the
// corresponding field of [`LspConfig`].
global_settings! {
    diagnostics_experimental: diagnostics.experimental,
    source_fetching_enabled: oak.source_fetching_enabled,
    diagnostics_enable: diagnostics.enable,
    include_assignments_in_blocks: symbols.include_assignments_in_blocks,
    include_comment_sections: workspace_symbols.include_comment_sections,
}

/// The section holding the core's own settings. It's pulled as one item and
/// the client answers with the nested object, so `oak.sourceFetching.enabled`
/// is read from `{ "sourceFetching": { "enabled": ... } }`.
pub(crate) const OAK_SECTION: &str = "oak";

pub(crate) const OAK_DIAGNOSTICS_EXPERIMENTAL_ENABLED_SETTING: &str =
    "oak.diagnostics.experimental.enabled";
pub const OAK_SOURCE_FETCHING_ENABLED_SETTING: &str = "oak.sourceFetching.enabled";
pub(crate) const R_DIAGNOSTICS_ENABLED_SETTING: &str = "positron.r.diagnostics.enabled";
pub(crate) const LEGACY_R_DIAGNOSTICS_ENABLE_SETTING: &str = "positron.r.diagnostics.enable";
pub(crate) const R_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING: &str =
    "positron.r.symbols.includeAssignmentsInBlocks";
pub(crate) const R_WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_SETTING: &str =
    "positron.r.workspaceSymbols.includeCommentSections";

/// Keys outside [`OAK_SECTION`] that [`decode_settings()`] reads. They're
/// requested and registered one by one rather than as the `positron.r`
/// section, because that section also holds keys the core doesn't read, such
/// as `positron.r.kernel.env`, a map of environment variables that can hold
/// credentials. Whatever the core requests or registers for appears in LSP
/// traces.
pub(crate) const POSITRON_SETTINGS: &[&str] = &[
    R_DIAGNOSTICS_ENABLED_SETTING,
    LEGACY_R_DIAGNOSTICS_ENABLE_SETTING,
    R_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING,
    R_WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_SETTING,
];

/// The global sections, requested without a scope through
/// `workspace/configuration` and registered for `didChangeConfiguration`.
pub(crate) fn global_sections() -> impl Iterator<Item = &'static str> {
    once(OAK_SECTION).chain(POSITRON_SETTINGS.iter().copied())
}

/// Read global settings from the client's `initializationOptions`.
///
/// Dotted keys follow nested objects. For example, `oak.sourceFetching.enabled`
/// reads `{oak: {sourceFetching: {enabled: ...}}}`.
pub(crate) fn initialization_options(options: &Value) -> LspSettings {
    decode_settings(|key| nested_setting(options, key))
}

/// Read global settings from a `workspace/configuration` response, given as
/// the value answered for each of [`global_sections()`]. Keys under
/// [`OAK_SECTION`] are read from the nested `oak` object, other keys from
/// their own answer.
pub(crate) fn pulled_settings(answers: &HashMap<&str, Value>) -> LspSettings {
    decode_settings(|key| {
        let oak_path = key
            .strip_prefix(OAK_SECTION)
            .and_then(|rest| rest.strip_prefix('.'));
        match oak_path {
            Some(path) => answers
                .get(OAK_SECTION)
                .and_then(|oak| nested_setting(oak, path)),
            None => answers.get(key),
        }
    })
}

/// Decode global settings through `lookup`, which maps a dotted key such as
/// `oak.sourceFetching.enabled` to its value.
///
/// Each key is read on its own with `Value::as_bool()`. A missing key, `null`
/// and a value of the wrong type all leave their setting unset without
/// affecting the others, so a lower-priority layer or the default supplies it.
/// A strict decode of the whole object would let one malformed value discard
/// its valid siblings.
pub(crate) fn decode_settings<'value>(
    lookup: impl Fn(&str) -> Option<&'value Value>,
) -> LspSettings {
    let flag = |key: &str| lookup(key).and_then(Value::as_bool);

    LspSettings {
        diagnostics_experimental: flag(OAK_DIAGNOSTICS_EXPERIMENTAL_ENABLED_SETTING),
        source_fetching_enabled: flag(OAK_SOURCE_FETCHING_ENABLED_SETTING),
        diagnostics_enable: all_enabled(
            flag(R_DIAGNOSTICS_ENABLED_SETTING),
            flag(LEGACY_R_DIAGNOSTICS_ENABLE_SETTING),
        ),
        include_assignments_in_blocks: flag(R_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING),
        include_comment_sections: flag(R_WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_SETTING),
    }
}

/// When both keys are set, both must allow the setting, so either can disable
/// it. When only one is set, it decides.
fn all_enabled(enabled: Option<bool>, legacy_enabled: Option<bool>) -> Option<bool> {
    match (enabled, legacy_enabled) {
        (Some(enabled), Some(legacy_enabled)) => Some(enabled && legacy_enabled),
        (enabled, None) => enabled,
        (None, legacy_enabled) => legacy_enabled,
    }
}

fn nested_setting<'options>(options: &'options Value, key: &str) -> Option<&'options Value> {
    let mut value = options;
    for segment in key.split('.') {
        value = value.get(segment)?;
    }
    Some(value)
}

/// Overrides [`OAK_SOURCE_FETCHING_ENABLED_SETTING`] when set to `1`, `true`,
/// `0`, or `false`. Set to `1` or `true` to enable source fetching on CI.
pub(crate) const OAK_SOURCE_FETCHING_ENABLED_ENV_VAR: &str = "OAK_SOURCE_FETCHING_ENABLED";

pub struct EnvOverride<T> {
    pub name: &'static str,
    pub set: fn(&mut T, bool),
}

/// Environment overrides for LSP settings.
pub(crate) static ENV_OVERRIDES: &[EnvOverride<LspSettings>] = &[EnvOverride {
    name: OAK_SOURCE_FETCHING_ENABLED_ENV_VAR,
    set: |settings, on| settings.source_fetching_enabled = Some(on),
}];

/// Read recognized environment values into a settings layer. Unset or invalid
/// values leave their setting available to lower-priority layers.
pub(crate) fn env_settings() -> LspSettings {
    let mut layer = LspSettings::default();
    for env_override in ENV_OVERRIDES {
        if let Some(on) = env_flag_opt(env_override.name) {
            (env_override.set)(&mut layer, on);
        }
    }
    layer
}

/// These document settings are updated on a URI basis. Each document has its
/// own value of the setting.
pub static DOCUMENT_SETTINGS: &[Setting<DocumentConfig>] = &[
    Setting {
        key: "editor.insertSpaces",
        set: |cfg, v| {
            cfg.indent.indent_style = match v.as_bool() {
                Some(insert_spaces) => IndentStyle::from_insert_spaces(insert_spaces),
                None => Indentation::default().indent_style,
            }
        },
    },
    Setting {
        key: "editor.indentSize",
        set: |cfg, v| {
            cfg.indent.indent_size = v
                .as_u64()
                .map(|n| n as usize)
                .unwrap_or_else(|| Indentation::default().indent_size)
        },
    },
    Setting {
        key: "editor.tabSize",
        set: |cfg, v| {
            cfg.indent.tab_width = v
                .as_u64()
                .map(|n| n as usize)
                .unwrap_or_else(|| Indentation::default().tab_width)
        },
    },
];

/// Configuration of the LSP
#[derive(Clone, Debug)]
pub struct LspConfig {
    pub(crate) diagnostics: DiagnosticsConfig,
    pub(crate) oak: OakConfig,
    pub(crate) symbols: SymbolsConfig,
    pub workspace_symbols: WorkspaceSymbolsConfig,

    /// Session-wide position encoding for offset <-> LSP-position conversion.
    /// One value for the whole session, not per document. Hard-coded to UTF-16,
    /// the encoding we advertise at `initialize`.
    pub position_encoding: PositionEncoding,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            diagnostics: DiagnosticsConfig::default(),
            oak: OakConfig::default(),
            symbols: SymbolsConfig::default(),
            workspace_symbols: WorkspaceSymbolsConfig::default(),
            position_encoding: PositionEncoding::Wide(WideEncoding::Utf16),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct OakConfig {
    /// Recover package sources so Oak can analyze dependencies.
    pub source_fetching_enabled: bool,
}

impl Default for OakConfig {
    fn default() -> Self {
        Self {
            source_fetching_enabled: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SymbolsConfig {
    /// Whether to emit assignments in `{` bloks as document symbols.
    pub include_assignments_in_blocks: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct WorkspaceSymbolsConfig {
    /// Whether to include sections like `# My section ---` in workspace symbols.
    pub include_comment_sections: bool,
}

/// Configuration of a document.
///
/// The naming follows <https://editorconfig.org/> where possible.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DocumentConfig {
    pub indent: Indentation,
}

/// A document's indentation, from the editor's `editor.*` settings and from
/// the formatting options of on-type formatting requests.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Indentation {
    pub indent_style: IndentStyle,

    /// The number of columns of one level of indentation.
    pub indent_size: usize,

    /// The width of a tab, which can differ from `indent_size`: R's own
    /// sources indent by 4 with 8-column tabs.
    pub tab_width: usize,
}

impl Default for Indentation {
    fn default() -> Self {
        Self {
            indent_style: IndentStyle::Space,
            indent_size: 2,
            tab_width: 2,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndentStyle {
    Tab,
    Space,
}

impl IndentStyle {
    /// Maps LSP's `insertSpaces` formatting option and setting.
    pub(crate) fn from_insert_spaces(insert_spaces: bool) -> Self {
        if insert_spaces {
            IndentStyle::Space
        } else {
            IndentStyle::Tab
        }
    }
}

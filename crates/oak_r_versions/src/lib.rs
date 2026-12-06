//! Choose the R installation for a project that pins an R version.
//!
//! - [`find_default_r()`] finds the machine's default R when the host has
//!   no explicit R executable.
//! - [`Installations::discover()`] lists the R installations on the machine,
//!   always including the server's R.
//! - [`find_pin()`] finds the rig, rv or renv pin that applies to an
//!   environment directory.
//! - [`Installations::choose()`] matches the pin against the installations
//!   and returns the warnings to report.
//!
//! Only discovery can start R. If inspecting the server's executable fails
//! to identify its installation, discovery asks that R for its home.

mod default_r;
mod installations;
mod pins;
mod selection;
mod spec;
mod version;
#[cfg(windows)]
mod windows_registry;

pub use default_r::find_default_r;
pub use default_r::DefaultR;
pub use default_r::DefaultRSource;
pub use installations::Installation;
pub use installations::Installations;
pub use pins::find_pin;
pub use pins::Pin;
pub use pins::PinTool;
pub use pins::ProjectPin;
pub use pins::PIN_FILES;
pub use selection::Choice;
pub use selection::PinWarning;
pub use spec::PinSpec;
pub use spec::RRange;
pub use spec::VersionPin;
pub use version::RMinor;
pub use version::RVersion;

#[cfg(test)]
mod tests;

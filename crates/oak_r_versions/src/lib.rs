//! Choose the R installation for a project that pins an R version.
//!
//! - [`Installations::discover()`] lists the R installations on the machine,
//!   always including the server's R.
//! - [`find_pin()`] finds the rig, rv or renv pin that applies to an
//!   environment directory.
//! - [`Installations::choose()`] matches the pin against the installations
//!   and returns the warnings to report.
//!
//! Nothing here starts R, except to ask the server's R for its home when it
//! can't be derived from the executable.

mod installations;
mod pins;
mod selection;
mod spec;
mod version;
#[cfg(windows)]
mod windows_registry;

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

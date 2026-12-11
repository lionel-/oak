//! Checks incremental name resolution against a fresh database over generated
//! histories.
//!
//! Unlike [`crate::fuzz::run`], which detects panics and hangs, this campaign
//! detects stale answers at scheduled resolution checkpoints. It skips a
//! checkpoint while the edited database may still answer from a memoized cycle
//! fallback, and when the fresh database recovers from a cycle, because either
//! answer can then differ from the current one without a fault. It resumes
//! comparing once no fallback that the edited database still holds is read in
//! the current revision. The cold entry is compared even under recovery,
//! since both databases do identical work there. Panics and hangs are detected
//! throughout.
//!
//! Agreement does not prove correctness, because both databases can return the
//! same wrong answer. Named fixtures validate expected values directly.

#[cfg(test)]
pub(crate) mod campaign;
pub(crate) mod compare;
mod cycles;
#[cfg(test)]
mod handlers;
pub(crate) mod observe;
#[cfg(test)]
mod reduce;

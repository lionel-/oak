//
// stack_size.rs
//
// Copyright (C) 2023 Posit Software, PBC. All rights reserved.
//
//

//! Stack sizes for threads started with [`crate::panic::spawn_thread()`], and
//! [`ensure_stack()`] for recursion that can outgrow them.
//!
//! Budget for more than the thread call tree: a panic hook that captures a
//! backtrace runs on the panicking thread's stack. We don't go below 256kb to
//! remain on the safe side.

/// Rust's own default. For a thread whose call tree reaches into dependencies
/// too deep to bound by inspection.
pub const DEFAULT_STACK_SIZE: usize = 2 * 1024 * 1024;

/// For a thread that walks data structures and does I/O, with no recursion over
/// user input.
pub const SMALL_STACK_SIZE: usize = 512 * 1024;

/// For a poll or dispatch loop whose deepest frame is a fixed-size buffer.
pub const TINY_STACK_SIZE: usize = 256 * 1024;

/// The stack that [`ensure_stack()`] leaves to the code it runs.
pub const STACK_RED_ZONE: usize = 1024 * 1024;

const STACK_GROW_BY: usize = 8 * 1024 * 1024;

/// Run `f` with at least [`STACK_RED_ZONE`] bytes of stack, on a new segment if
/// less is left. Use it at one point of each cycle of a recursion whose depth
/// has no bound.
pub fn ensure_stack<T>(f: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(STACK_RED_ZONE, STACK_GROW_BY, f)
}

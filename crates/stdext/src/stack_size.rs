//
// stack_size.rs
//
// Copyright (C) 2023 Posit Software, PBC. All rights reserved.
//
//

//! Stack sizes for threads started with [`crate::panic::spawn_thread()`].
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

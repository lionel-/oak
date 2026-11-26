use std::backtrace::Backtrace;

use env_logger::Env;
use stdext::panic::recovers_panic;
use stdext::panic_message;

/// Logs to stderr, filtered by `OAK_LOG` (an `env_logger` filter such as
/// `oak=trace`). Stdout carries the protocol, so nothing else may write to it.
pub(crate) fn init() {
    // Editors show stderr in a plain-text log view, where ANSI escapes are noise.
    let env = Env::new()
        .filter_or("OAK_LOG", "info")
        .write_style_or("OAK_LOG_STYLE", "never");
    env_logger::Builder::from_env(env).init();

    // The default hook writes to stderr outside the logger, without a level or
    // timestamp, and omits the backtrace unless `RUST_BACKTRACE` is set, which
    // editors starting the server don't do.
    std::panic::set_hook(Box::new(|info| {
        let message = panic_message(info.payload());
        let location = info
            .location()
            .map(|location| location.to_string())
            .unwrap_or_default();
        let backtrace = Backtrace::force_capture();
        log::error!("Panic at {location}: {message}\n{backtrace}");
        if !recovers_panic() {
            std::process::abort();
        }
    }));
}

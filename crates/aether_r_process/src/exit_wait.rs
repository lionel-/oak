#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::ExitWait;
#[cfg(windows)]
pub(crate) use windows::ExitWait;

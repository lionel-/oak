use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::process::ExitStatus;
use std::ptr::null;
use std::ptr::null_mut;

use stdext::panic::catch_unwind_payload;
use stdext::panic::panic_message;
use stdext::panic::Recovery;
use tokio::sync::oneshot;
use windows_sys::Win32::System::Threading::CloseThreadpoolWait;
use windows_sys::Win32::System::Threading::CreateThreadpoolWait;
use windows_sys::Win32::System::Threading::SetThreadpoolWait;
use windows_sys::Win32::System::Threading::WaitForThreadpoolWaitCallbacks;
use windows_sys::Win32::System::Threading::PTP_CALLBACK_INSTANCE;
use windows_sys::Win32::System::Threading::PTP_WAIT;

use crate::ExitDeadline;

pub(crate) struct ExitWait(Registration, oneshot::Receiver<()>);

impl ExitWait {
    pub(crate) fn new() -> io::Result<Self> {
        let (send, receive) = oneshot::channel();
        let context = Box::into_raw(Box::new(Some(send)));
        // SAFETY: The registration owns the callback context until all
        // callbacks have finished. Creation does not arm the wait.
        let wait = unsafe { CreateThreadpoolWait(Some(notify_exit), context.cast(), null()) };
        if wait == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: On creation failure, the OS cannot call the callback.
            drop(unsafe { Box::from_raw(context) });
            return Err(error);
        }
        Ok(Self(Registration { wait, context }, receive))
    }

    pub(crate) async fn wait(
        self,
        child: &mut Child,
        deadline: ExitDeadline,
    ) -> anyhow::Result<ExitStatus> {
        deadline.check()?;
        let Self(registration, receive) = self;
        // SAFETY: `child` keeps the process handle open until the registration
        // is dropped, including when this future is cancelled.
        unsafe { SetThreadpoolWait(registration.wait, child.as_raw_handle(), null()) };
        let result = receive.await;
        drop(registration);
        result.map_err(io::Error::other)?;
        deadline.check()?;
        Ok(child.wait()?)
    }
}

struct Registration {
    wait: PTP_WAIT,
    context: *mut Option<oneshot::Sender<()>>,
}

// SAFETY: The OS owns access to the wait and callback context until Drop
// disarms the wait and joins its callback. Neither is bound to a thread.
unsafe impl Send for Registration {}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: Disarm without waiting for process exit, then wait only for
        // any in-flight callback before freeing the registration and context.
        unsafe {
            SetThreadpoolWait(self.wait, null_mut(), null());
            WaitForThreadpoolWaitCallbacks(self.wait, 1);
            CloseThreadpoolWait(self.wait);
            drop(Box::from_raw(self.context));
        }
    }
}

unsafe extern "system" fn notify_exit(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _wait: PTP_WAIT,
    _result: u32,
) {
    // SAFETY: This is a one-shot wait. Only this callback accesses the sender
    // until the registration is disarmed and its callbacks have finished.
    let Some(send) = unsafe { &mut *context.cast::<Option<oneshot::Sender<()>>>() }.take() else {
        return;
    };
    // Sending can wake the receiving task on this thread-pool thread, and a
    // panic must not unwind into Windows, which aborts the process. The
    // boundary also keeps a host's aborting panic hook from firing first.
    // Logging calls the host's logger, so it runs inside a catch too.
    let notified = catch_unwind_payload(Recovery::Always, move || {
        if send.send(()).is_err() {
            // The waiting side was dropped, so nobody needs the notification.
            log::trace!("R subprocess exit noticed after its waiter was dropped");
        }
    });
    let Err(payload) = notified else {
        return;
    };
    let message = panic_message(payload.as_ref());
    // Dropping a payload can panic again, outside any catch, so payloads leak.
    std::mem::forget(payload);
    let logged = catch_unwind_payload(Recovery::Always, move || {
        log::error!("Panic while notifying an R subprocess exit: {message}");
    });
    if let Err(payload) = logged {
        std::mem::forget(payload);
    }
}

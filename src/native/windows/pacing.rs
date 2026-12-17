use crate::{frame_pacing, FramePacing};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use winapi::{
    shared::ntdef::LARGE_INTEGER,
    um::{
        synchapi::{CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject},
        winbase::{INFINITE, WAIT_OBJECT_0},
        winnt::{SYNCHRONIZE, TIMER_MODIFY_STATE},
    },
};

pub(super) struct FramePacer {
    mode: Option<FramePacing>,
    next: Option<Instant>,
    timer: Option<OwnedHandle>,
}

impl FramePacer {
    pub(super) fn new() -> Self {
        // Older Windows versions may reject the high-resolution flag.
        const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 2;
        let timer = unsafe {
            let handle = CreateWaitableTimerExW(
                null_mut(),
                null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_MODIFY_STATE | SYNCHRONIZE,
            );
            (!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle.cast()))
        };
        Self {
            mode: None,
            next: None,
            timer,
        }
    }

    pub(super) fn wait(&mut self) {
        let mode = frame_pacing::requested();
        if self.mode != Some(mode) {
            self.mode = Some(mode);
            self.next = None;
            eprintln!("[frame-pacing] Windows software {mode:?}");
        }
        let FramePacing::Target(fps) = mode else {
            return;
        };
        let period = Duration::from_secs_f64(1.0 / f64::from(fps));
        let deadline = self.next.unwrap_or_else(Instant::now);
        const SPIN: Duration = Duration::from_micros(250);
        let sleep = deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(SPIN);
        if !sleep.is_zero() && !self.sleep_precise(sleep) {
            std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_sub(SPIN),
            );
        }
        while Instant::now() < deadline {
            std::hint::spin_loop();
        }
        // Keep the absolute cadence through small wake-up errors, but never
        // issue a burst of catch-up frames after a stall or window suspension.
        let now = Instant::now();
        self.next = Some(if now.duration_since(deadline) >= period / 2 {
            now + period
        } else {
            deadline + period
        });
    }

    fn sleep_precise(&self, duration: Duration) -> bool {
        let Some(timer) = &self.timer else {
            return false;
        };
        let handle = timer.as_raw_handle().cast();
        unsafe {
            let mut due: LARGE_INTEGER = std::mem::zeroed();
            // Negative values are relative, in units of 100 ns.
            *due.QuadPart_mut() = -((duration.as_nanos() / 100).max(1) as i64);
            SetWaitableTimer(handle, &due, 0, None, null_mut(), 0) != 0
                && WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0
        }
    }
}

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{io, thread, time::Duration};

use windows::Win32::System::{
    Power::{
        ES_CONTINUOUS, ES_SYSTEM_REQUIRED, GetSystemPowerStatus, SYSTEM_POWER_STATUS,
        SetThreadExecutionState,
    },
    Shutdown::LockWorkStation,
};

use super::session_lock::SessionLock;
use koko_host_windows::Event;

/// What this computer does around remote sessions: stay awake while shared, and lock when a
/// remote session ends. Locking keeps the user signed in, so the host and its daemon stay online.
pub(super) struct Away {
    lock: SessionLock,
    lock_after_session: bool,
    in_session: Option<Arc<AtomicBool>>,
}

impl Away {
    pub(super) fn new(
        lock_after_session: bool,
        keep_awake: bool,
        on_battery: bool,
    ) -> io::Result<Self> {
        Ok(Self {
            lock: SessionLock::default(),
            lock_after_session,
            in_session: if keep_awake {
                Some(keep_awake_while_shared(on_battery)?)
            } else {
                None
            },
        })
    }

    pub(super) fn observe(&mut self, event: &Event) {
        let lock = self.lock.observe(event);
        if let Some(in_session) = &self.in_session {
            in_session.store(self.lock.in_session(), Ordering::Relaxed);
        }
        // LockWorkStation only asks Winlogon to switch to the secure desktop and returns at once.
        if lock
            && self.lock_after_session
            && let Err(error) = unsafe { LockWorkStation() }
        {
            eprintln!("Cannot lock Windows: {error}");
        }
    }

    pub(super) fn end_here(&mut self) {
        self.lock.end_here();
    }
}

/// Keeps Windows from idle sleep while this host runs. The execution state belongs to the thread
/// that set it and ends with the process, so a dedicated thread holds it. On battery, Windows may
/// sleep between sessions unless `on_battery` allows otherwise; a running session keeps it awake.
/// This does not keep the display on, and closing the lid or pressing the power button still
/// sleeps the computer as its power settings say.
fn keep_awake_while_shared(on_battery: bool) -> io::Result<Arc<AtomicBool>> {
    let in_session = Arc::new(AtomicBool::new(false));
    let session = in_session.clone();
    thread::Builder::new()
        .name("koko-keep-awake".into())
        .spawn(move || {
            let mut holding = None;
            loop {
                let wanted = on_battery || session.load(Ordering::Relaxed) || !runs_on_battery();
                if holding != Some(wanted) {
                    let state = if wanted {
                        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
                    } else {
                        ES_CONTINUOUS
                    };
                    unsafe { SetThreadExecutionState(state) };
                    holding = Some(wanted);
                }
                thread::sleep(Duration::from_secs(5));
            }
        })?;
    Ok(in_session)
}

fn runs_on_battery() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) }.is_ok() && status.ACLineStatus == 0
}

//! Tide's "trim memory usage": every few seconds, asks Windows to take this process's
//! idle pages out of its working set. They come back when touched; it only lowers what's
//! counted as in use. Off by default.

use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};

/// Seconds between trims; 0: off.
static EVERY: AtomicU32 = AtomicU32::new(0);

pub const DEFAULT_SECS: u32 = 15;
pub const MAX_SECS: u32 = 600;

fn trim() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
        use windows::Win32::System::Threading::GetCurrentProcess;
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

pub fn set(on: bool, secs: u32) {
    let every = if on { secs.clamp(1, MAX_SECS) } else { 0 };
    if EVERY.swap(every, Ordering::Relaxed) == every || every == 0 {
        return;
    }
    trim();
    // Its own thread, so a trim never wakes the window to draw.
    static THREAD: Once = Once::new();
    THREAD.call_once(|| {
        std::thread::spawn(|| {
            let mut waited = 0;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                waited += 1;
                let every = EVERY.load(Ordering::Relaxed);
                if every == 0 || waited >= every {
                    if every != 0 {
                        trim();
                    }
                    waited = 0;
                }
            }
        });
    });
}

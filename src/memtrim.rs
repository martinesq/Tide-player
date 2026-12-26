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

/// What Tide takes altogether, its web views and other helpers included (Task Manager
/// lists those apart): private memory in bytes, as Task Manager counts it, and processes.
#[cfg(windows)]
pub fn total() -> (u64, usize) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};

    let mut parents = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return (0, 0) };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            parents.push((entry.th32ProcessID, entry.th32ParentProcessID));
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    let (mut bytes, mut count) = (0, 0);
    for id in tree(std::process::id(), &parents) {
        unsafe {
            let Ok(process) = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, id) else { continue };
            if let Some(private) = private_working_set(process) {
                bytes += private;
                count += 1;
            }
            let _ = CloseHandle(process);
        }
    }
    (bytes, count)
}

/// The pages of `process` in memory that nothing else shares, in bytes.
#[cfg(windows)]
unsafe fn private_working_set(process: windows::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows::Win32::System::ProcessStatus::K32QueryWorkingSet;
    // A count, then an entry per page. Too small a buffer fails but says the count.
    let mut pages = vec![0usize; 1 << 16];
    for _ in 0..3 {
        let size = (pages.len() * size_of::<usize>()) as u32;
        if unsafe { K32QueryWorkingSet(process, pages.as_mut_ptr().cast(), size) }.as_bool() {
            let count = pages[0].min(pages.len() - 1);
            // Bit 8 of an entry: shared.
            return Some(pages[1..=count].iter().filter(|p| *p & (1 << 8) == 0).count() as u64 * 4096);
        }
        let wanted = pages[0] + pages[0] / 4 + 1024;
        pages.resize(wanted.max(pages.len() * 2), 0);
    }
    None
}

/// `root` and everything it started, from `(process, parent)` pairs.
#[cfg(windows)]
fn tree(root: u32, parents: &[(u32, u32)]) -> Vec<u32> {
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let of = found[next];
        let children: Vec<u32> = parents.iter().filter(|(id, parent)| *parent == of && !found.contains(id)).map(|(id, _)| *id).collect();
        found.extend(children);
        next += 1;
    }
    found
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn a_tree_takes_every_descendant_once() {
        // 4 lists itself as its parent's parent: ids get reused.
        assert_eq!(super::tree(1, &[(2, 1), (3, 2), (4, 3), (1, 4), (9, 8)]), [1, 2, 3, 4]);
        let (bytes, count) = super::total();
        assert!(count >= 1 && bytes > 1 << 20, "{bytes} bytes in {count} processes");
    }
}

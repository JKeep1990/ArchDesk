//! Start a child process that inherits exactly the listed handles (audit #13).
//!
//! `bInheritHandles = TRUE` alone hands the child every inheritable handle of
//! the parent, including another child's pipe ends when two launches overlap.
//! [`HandleList`] builds a `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` so the child gets
//! only the handles it is meant to have. Usage: make the handles inheritable
//! ([`set_inheritable`]) right before the launch, build the list, pass
//! [`HandleList::startup_info`] with [`FLAGS`] and `bInheritHandles = TRUE`,
//! and close the child's ends right after.

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{
    GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::System::Threading::{
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTUPINFOEXW, STARTUPINFOW,
    UpdateProcThreadAttribute,
};

/// Creation flag that tells CreateProcess* the startup info is a `STARTUPINFOEXW`.
pub const FLAGS: u32 = EXTENDED_STARTUPINFO_PRESENT;

fn os_err(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

/// Turns inheritance of `h` on or off; fails loud.
pub fn set_inheritable(h: HANDLE, on: bool) -> Result<(), String> {
    let flags = if on { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: plain flag change on a handle the caller owns.
    if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, flags) } == 0 {
        return Err(os_err("SetHandleInformation"));
    }
    Ok(())
}

/// An initialized attribute list with one `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
/// Deleted on drop, so every path frees it.
#[derive(Debug)]
pub struct HandleList {
    /// Attribute list storage (`usize` for pointer alignment). Heap memory:
    /// its address does not change when `HandleList` moves.
    buf: Vec<usize>,
    /// The listed handles. The attribute list points into this heap slice,
    /// so it must live (unchanged) as long as the list.
    handles: Box<[HANDLE]>,
}

impl HandleList {
    /// Builds the list. Every handle must be valid, inheritable and listed once.
    pub fn new(handles: &[HANDLE]) -> Result<Self, String> {
        if handles.is_empty() {
            return Err("handle list: empty (start the child with bInheritHandles = FALSE)".into());
        }
        for (i, &h) in handles.iter().enumerate() {
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return Err(format!("handle list: invalid handle at {i}"));
            }
            if handles[..i].contains(&h) {
                return Err(format!("handle list: duplicate handle {:#x}", h as usize));
            }
            let mut flags = 0u32;
            // SAFETY: plain query with a valid out-param.
            if unsafe { GetHandleInformation(h, &mut flags) } == 0 {
                return Err(os_err(&format!(
                    "handle list: GetHandleInformation({:#x})",
                    h as usize
                )));
            }
            if flags & HANDLE_FLAG_INHERIT == 0 {
                return Err(format!(
                    "handle list: handle {:#x} is not inheritable",
                    h as usize
                ));
            }
        }
        let mut size = 0usize;
        // SAFETY: size query with a null list; it is documented to fail with
        // ERROR_INSUFFICIENT_BUFFER and report the size, so the result is not used.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(os_err("InitializeProcThreadAttributeList (size)"));
        }
        let mut buf = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: `buf` holds at least `size` bytes, pointer-aligned.
        if unsafe { InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), 1, 0, &mut size) }
            == 0
        {
            return Err(os_err("InitializeProcThreadAttributeList"));
        }
        // From here on Drop deletes the list on every path.
        let mut list = HandleList {
            buf,
            handles: handles.into(),
        };
        let attr = list.attr();
        // SAFETY: an initialized list; the value points to `list.handles`,
        // heap memory that lives as long as the list.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                attr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                list.handles.as_ptr().cast::<c_void>(),
                size_of_val(&*list.handles),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(os_err("UpdateProcThreadAttribute(HANDLE_LIST)"));
        }
        Ok(list)
    }

    fn attr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast()
    }

    /// `si` extended with this list (its `cb` is set here). Pass a pointer to
    /// the result as the startup info with [`FLAGS`] and `bInheritHandles =
    /// TRUE`. The result points into `self` and must not outlive it.
    pub fn startup_info(&mut self, si: STARTUPINFOW) -> STARTUPINFOEXW {
        let mut ex = STARTUPINFOEXW {
            StartupInfo: si,
            lpAttributeList: self.attr(),
        };
        ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        ex
    }
}

impl Drop for HandleList {
    fn drop(&mut self) {
        let attr = self.attr();
        // SAFETY: the list was initialized in `new` (a HandleList exists only
        // after a successful InitializeProcThreadAttributeList).
        unsafe { DeleteProcThreadAttributeList(attr) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{
        CloseHandle, CompareObjectHandles, DUPLICATE_SAME_ACCESS, DuplicateHandle,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateEventW, CreateProcessW, GetCurrentProcess,
        INFINITE, PROCESS_INFORMATION, TerminateProcess, WaitForSingleObject,
    };

    /// An event; inheritable when `inherit`.
    fn event(inherit: bool) -> HANDLE {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: i32::from(inherit),
        };
        // SAFETY: unnamed event with valid attributes.
        let h = unsafe { CreateEventW(&sa, 1, 0, std::ptr::null()) };
        assert!(!h.is_null(), "{}", os_err("CreateEventW"));
        h
    }

    fn close(h: HANDLE) {
        // SAFETY: a handle owned by the test.
        unsafe { CloseHandle(h) };
    }

    /// Starts this test binary suspended (it never runs), with `bInheritHandles
    /// = TRUE` and, when given, a handle list.
    fn spawn(list: Option<&mut HandleList>) -> PROCESS_INFORMATION {
        let exe = std::env::current_exe().unwrap();
        let mut cmd: Vec<u16> = format!("\"{}\" --list", exe.display())
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: zeroed POD structs.
        let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
        si.cb = size_of::<STARTUPINFOW>() as u32;
        // SAFETY: zeroed POD out-param.
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let mut flags = CREATE_SUSPENDED | CREATE_NO_WINDOW;
        let ex = list.map(|l| {
            flags |= FLAGS;
            l.startup_info(si)
        });
        let sip: *const STARTUPINFOW = match &ex {
            Some(ex) => (ex as *const STARTUPINFOEXW).cast(),
            None => &si,
        };
        // SAFETY: mutable command line, startup info (plain or extended, as the
        // flags say) and out-param that all outlive the call.
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmd.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                flags,
                std::ptr::null(),
                std::ptr::null(),
                sip,
                &mut pi,
            )
        };
        assert_ne!(ok, 0, "{}", os_err("CreateProcessW"));
        pi
    }

    /// The child's handle table holds `h` at the same value, pointing to the
    /// same kernel object (pulled out with DuplicateHandle and compared).
    fn child_has(pi: &PROCESS_INFORMATION, h: HANDLE) -> bool {
        let mut out: HANDLE = std::ptr::null_mut();
        // SAFETY: our child's process handle (PROCESS_ALL_ACCESS from
        // CreateProcess); a missing value just fails.
        let ok = unsafe {
            DuplicateHandle(
                pi.hProcess,
                h,
                GetCurrentProcess(),
                &mut out,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return false;
        }
        // SAFETY: two valid handles in this process.
        let same = unsafe { CompareObjectHandles(out, h) } != 0;
        close(out);
        same
    }

    fn kill(pi: PROCESS_INFORMATION) {
        // SAFETY: our suspended child.
        unsafe {
            TerminateProcess(pi.hProcess, 0);
            WaitForSingleObject(pi.hProcess, INFINITE);
        }
        close(pi.hThread);
        close(pi.hProcess);
    }

    #[test]
    fn child_inherits_only_the_listed_handle() {
        let listed = event(true);
        let other = event(true);
        // Control: without a list the child gets both inheritable handles,
        // so `child_has` does detect inheritance.
        let pi = spawn(None);
        let (a, b) = (child_has(&pi, listed), child_has(&pi, other));
        kill(pi);
        assert!(a && b, "control spawn must inherit both: {a} {b}");
        // With the list: only `listed`.
        let mut list = HandleList::new(&[listed]).unwrap();
        let pi = spawn(Some(&mut list));
        let (a, b) = (child_has(&pi, listed), child_has(&pi, other));
        kill(pi);
        drop(list);
        close(listed);
        close(other);
        assert!(a, "the listed handle must be inherited");
        assert!(!b, "an unlisted inheritable handle must not be inherited");
    }

    #[test]
    fn list_rejects_bad_handles() {
        let inh = event(true);
        let plain = event(false);
        assert!(HandleList::new(&[]).is_err());
        assert!(HandleList::new(&[std::ptr::null_mut()]).is_err());
        assert!(
            HandleList::new(&[inh, inh])
                .unwrap_err()
                .contains("duplicate")
        );
        assert!(
            HandleList::new(&[plain])
                .unwrap_err()
                .contains("not inheritable")
        );
        set_inheritable(plain, true).unwrap();
        assert!(HandleList::new(&[inh, plain]).is_ok());
        set_inheritable(plain, false).unwrap();
        assert!(HandleList::new(&[plain]).is_err());
        close(inh);
        close(plain);
    }
}

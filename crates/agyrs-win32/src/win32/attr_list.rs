//! Scoped RAII wrapper over Win32 `PROC_THREAD_ATTRIBUTE_LIST` supporting both
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` and atomic `PROC_THREAD_ATTRIBUTE_JOB_LIST`.

use std::io;
use std::marker::PhantomData;
use std::mem::{size_of, size_of_val};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE};
use windows_sys::Win32::System::Threading::{
    DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, UpdateProcThreadAttribute,
};

use super::handle::{last_error_code, last_os_error};

/// Scoped RAII guard over a Win32 `PROC_THREAD_ATTRIBUTE_LIST` whose lifetime `'a` borrows the
/// attribute storage buffer, the whitelisted handle slice, and the optional Job handle slice,
/// statically preventing moves or mutation until `DeleteProcThreadAttributeList` completes.
struct ScopedAttrList<'a> {
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    _borrow: PhantomData<(&'a mut [u64], &'a [HANDLE], &'a [HANDLE])>,
}

impl<'a> ScopedAttrList<'a> {
    fn init(
        buf: &'a mut [u64],
        handles: &'a [HANDLE],
        jobs: &'a [HANDLE],
        mut size: usize,
    ) -> io::Result<Self> {
        let attr_count: u32 = if jobs.is_empty() { 1 } else { 2 };
        let list_ptr: LPPROC_THREAD_ATTRIBUTE_LIST = buf.as_mut_ptr().cast();
        // SAFETY: `buf` is 8-byte aligned, at least `size` bytes long, and remains exclusively
        // borrowed for `'a` until `Drop` finishes calling `DeleteProcThreadAttributeList`.
        if unsafe { InitializeProcThreadAttributeList(list_ptr, attr_count, 0, &mut size) } == 0 {
            return Err(last_os_error());
        }
        let guard = Self {
            ptr: list_ptr,
            _borrow: PhantomData,
        };
        // SAFETY: `guard.ptr` is initialized and `handles` remains immutably borrowed for `'a`
        // until after `guard` drops and deletes the attribute list.
        let updated_handles = unsafe {
            UpdateProcThreadAttribute(
                guard.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if updated_handles == 0 {
            return Err(last_os_error());
        }
        if !jobs.is_empty() {
            // SAFETY: `guard.ptr` was initialized with capacity 2 and `jobs` remains immutably
            // borrowed for `'a` until after `guard` drops.
            let updated_jobs = unsafe {
                UpdateProcThreadAttribute(
                    guard.ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                    jobs.as_ptr().cast(),
                    size_of_val(jobs),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            if updated_jobs == 0 {
                return Err(last_os_error());
            }
        }
        Ok(guard)
    }

    fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.ptr
    }
}

impl Drop for ScopedAttrList<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was initialized by `InitializeProcThreadAttributeList` inside the
        // backing slice borrowed for `'a`, which outlives this guard.
        unsafe { DeleteProcThreadAttributeList(self.ptr) };
    }
}

/// Initializes a `PROC_THREAD_ATTRIBUTE_LIST` with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` and an
/// optional `PROC_THREAD_ATTRIBUTE_JOB_LIST`, then invokes `f` with the initialized list pointer.
/// Deterministic teardown is guaranteed before any backing storage or handle slice is dropped.
pub(super) fn with_proc_thread_attrs<T>(
    raw_handles: &[HANDLE],
    job_handle: Option<HANDLE>,
    f: impl FnOnce(LPPROC_THREAD_ATTRIBUTE_LIST) -> T,
) -> io::Result<T> {
    let mut handles: Vec<HANDLE> = Vec::with_capacity(raw_handles.len());
    for &h in raw_handles {
        if !h.is_null() && !handles.contains(&h) {
            handles.push(h);
        }
    }
    let job_slot: [HANDLE; 1] = [job_handle.unwrap_or(ptr::null_mut())];
    let jobs: &[HANDLE] = if job_handle.is_some_and(|h| !h.is_null()) {
        &job_slot
    } else {
        &[]
    };
    let attr_count: u32 = if jobs.is_empty() { 1 } else { 2 };

    let mut size: usize = 0;
    // SAFETY: First call queries required byte size for `attr_count` attributes.
    let ok =
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), attr_count, 0, &mut size) };
    if ok == 0 && last_error_code() != ERROR_INSUFFICIENT_BUFFER {
        return Err(last_os_error());
    }
    let words = size.div_ceil(size_of::<u64>()).max(1);
    let mut buf = vec![0u64; words];
    let guard = ScopedAttrList::init(&mut buf, &handles, jobs, size)?;
    let result = f(guard.as_ptr());
    drop(guard);
    Ok(result)
}

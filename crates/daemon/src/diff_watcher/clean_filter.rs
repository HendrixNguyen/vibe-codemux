use std::{
    ffi::{c_char, c_int, c_uint, c_void},
    path::Path,
    ptr, slice,
};

use git2::{Binding, IntoCString, Repository};
use libgit2_sys::{git_blob, git_buf, git_buf_dispose, git_repository};

const GIT_FILTER_TO_ODB: c_int = 1;
const GIT_FILTER_ALLOW_UNSAFE: c_uint = 1;

// git2-rs does not expose libgit2's filter-list API for in-memory buffers.
unsafe extern "C" {
    fn git_filter_list_load(
        filters: *mut *mut c_void,
        repo: *mut git_repository,
        blob: *mut git_blob,
        path: *const c_char,
        mode: c_int,
        flags: c_uint,
    ) -> c_int;
    fn git_filter_list_apply_to_buffer(
        output: *mut git_buf,
        filters: *mut c_void,
        input: *const c_char,
        len: usize,
    ) -> c_int;
    fn git_filter_list_free(filters: *mut c_void);
}

/// Apply the same path-specific conversion as a libgit2 worktree diff.
pub(super) fn apply(
    repo: &Repository,
    path: &Path,
    bytes: Vec<u8>,
) -> Result<Vec<u8>, git2::Error> {
    let path = path.into_c_string()?;
    let mut filters = ptr::null_mut();
    // SAFETY: The repository and path stay live through filtering. No source blob is needed.
    let status = unsafe {
        git_filter_list_load(
            &mut filters,
            repo.raw(),
            ptr::null_mut(),
            path.as_ptr(),
            GIT_FILTER_TO_ODB,
            GIT_FILTER_ALLOW_UNSAFE,
        )
    };
    if status < 0 {
        return Err(git2::Error::last_error(status));
    }
    if filters.is_null() {
        return Ok(bytes);
    }
    let mut output = git_buf {
        ptr: ptr::null_mut(),
        reserved: 0,
        size: 0,
    };
    // SAFETY: The owned filter list and input buffer are live for this call.
    let status = unsafe {
        git_filter_list_apply_to_buffer(&mut output, filters, bytes.as_ptr().cast(), bytes.len())
    };
    let result = if status < 0 {
        Err(git2::Error::last_error(status))
    } else if output.size == 0 {
        Ok(Vec::new())
    } else {
        // SAFETY: A successful call initialized these bytes in the output buffer.
        Ok(unsafe { slice::from_raw_parts(output.ptr.cast(), output.size) }.to_vec())
    };
    // SAFETY: These C allocations belong to this call and have no remaining borrowers.
    unsafe {
        git_buf_dispose(&mut output);
        git_filter_list_free(filters);
    }
    result
}

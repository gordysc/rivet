//! Verify a Windows pipe before the bridge sends its first byte.
#![cfg(windows)]

use std::io::{self, ErrorKind};
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::*;

/// A token with query rights only.
fn token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut handle = null_mut();
    // SAFETY: The caller keeps the process alive. Windows fills the slot with a new owned handle on success.
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut handle) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

/// Read a token's user or integrity SID into aligned storage that outlives the comparison.
fn sid(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS, storage: &mut [usize; 64]) -> io::Result<PSID> {
    let mut len = 0;
    // SAFETY: Both token structures start with SID_AND_ATTRIBUTES. The fixed buffer is pointer-aligned.
    // Windows rejects a short buffer. The returned SID points inside storage and callers keep it in place.
    unsafe {
        if GetTokenInformation(token.as_raw_handle(), class, storage.as_mut_ptr().cast(), std::mem::size_of_val(storage) as u32, &mut len)
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok((*storage.as_ptr().cast::<SID_AND_ATTRIBUTES>()).Sid)
    }
}

/// The final subauthority of the mandatory label is the process integrity level.
fn integrity(token: &OwnedHandle) -> io::Result<u32> {
    let mut storage = [0; 64];
    let label = sid(token, TokenIntegrityLevel, &mut storage)?;
    // SAFETY: Windows returned a valid label in live storage. Check the index before reading it.
    unsafe {
        let last = (*GetSidSubAuthorityCount(label)).checked_sub(1).ok_or(ErrorKind::InvalidData)?;
        Ok(*GetSidSubAuthority(label, last.into()))
    }
}

/// Require the same account on the object and the server, and at least the bridge's integrity.
///
/// # Errors
/// Fails closed when Windows cannot establish ownership or trust.
pub fn verify(pipe: BorrowedHandle<'_>) -> io::Result<()> {
    let mut pid = 0;
    let mut owner = null_mut();
    let mut descriptor = null_mut();
    let mut local = [0; 64];
    let mut remote = [0; 64];
    // SAFETY: The borrowed pipe stays open. Each output points to a writable slot. OpenProcess
    // transfers the successful handle to OwnedHandle. Token SIDs stay in the two live buffers.
    unsafe {
        if GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) == 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = OwnedHandle::from_raw_handle(raw);
        let server = token(process.as_raw_handle())?;
        let current = token(GetCurrentProcess())?;
        let user = sid(&current, TokenUser, &mut local)?;
        if IsTokenRestricted(server.as_raw_handle()) != 0
            || EqualSid(user, sid(&server, TokenUser, &mut remote)?) == 0
            || integrity(&server)? < integrity(&current)?
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let status = GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // The owner belongs to this descriptor. Compare it before releasing the allocation exactly once.
        let matches = !owner.is_null() && EqualSid(user, owner) != 0;
        LocalFree(descriptor);
        if !matches {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

/// The account that owns this process, in the format a pipe access list requires.
///
/// # Errors
/// Returns the Windows error if the process token or its user SID is unavailable.
pub fn user_sid() -> io::Result<String> {
    let mut storage = [0; 64];
    let mut text = null_mut();
    // SAFETY: The process pseudo-handle is valid for the call. Windows returns a terminated
    // ASCII SID on success. Copy it before freeing the allocation, while the token storage lives.
    unsafe {
        let current = token(GetCurrentProcess())?;
        if Authorization::ConvertSidToStringSidA(sid(&current, TokenUser, &mut storage)?, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let value = std::ffi::CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
        LocalFree(text.cast());
        Ok(value)
    }
}

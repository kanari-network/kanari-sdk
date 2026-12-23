// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

#![allow(unsafe_code)]

use super::KeystoreError;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACE_HEADER, ACL, ACL_REVISION, ACL_SIZE_INFORMATION, AclSizeInformation, AddAccessAllowedAceEx,
    DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetLengthSid, GetTokenInformation,
    INHERITED_ACE, InitializeAcl, LookupAccountSidW, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    READ_CONTROL, WRITE_DAC,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

// Win32 layout constants used by the fail-closed bounds checks below.
/// ACCESS_ALLOWED_ACE: ACE_HEADER(4) + ACCESS_MASK(4) + SID.
const ACE_HEADER_LEN: usize = 4;
const ACE_MASK_LEN: usize = 4;
const ACE_SID_OFFSET: usize = ACE_HEADER_LEN + ACE_MASK_LEN;
/// SID: revision(1) + subauthority count(1) + identifier authority(6) + subauths(4 each).
const SID_HEADER_LEN: usize = 8;
const SID_SUBAUTH_LEN: usize = 4;
/// Maximum subauthorities a valid SID may carry.
const MAX_SID_SUBAUTH_COUNT: usize = 15;
const ACCESS_ALLOWED_ACE_MIN_LEN: usize = ACE_SID_OFFSET + SID_HEADER_LEN;

/// RAII guard that closes a Win32 handle on drop unless ownership is
/// transferred by nulling the inner handle.
struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub(super) fn harden_permissions(path: &Path) -> Result<(), KeystoreError> {
    let owner = current_user_sid()?;
    let system = well_known_sid_system()?;

    unsafe {
        // Build protected DACL: owner + SYSTEM full control only.
        // Size exactly: ACL header + one ACCESS_ALLOWED ACE per SID
        // (ACE header+mask = 8 bytes, then the SID bytes).
        let owner_len = GetLengthSid(owner.as_ptr() as PSID) as usize;
        let system_len = GetLengthSid(system.as_ptr() as PSID) as usize;
        let acl_size: u32 = (std::mem::size_of::<ACL>() + (8 + owner_len) + (8 + system_len))
            .try_into()
            .map_err(|_| perm_err(path, "ACL size overflow".to_string()))?;
        let mut acl_buf = vec![0u8; acl_size as usize];
        let acl = acl_buf.as_mut_ptr() as *mut ACL;
        if InitializeAcl(acl, acl_size, ACL_REVISION) == 0 {
            return Err(perm_err(path, "InitializeAcl failed".to_string()));
        }
        if AddAccessAllowedAceEx(acl, ACL_REVISION, 0, FILE_ALL_ACCESS, owner.as_ptr() as PSID) == 0
        {
            return Err(perm_err(path, "AddAccessAllowedAceEx(owner) failed".to_string()));
        }
        if AddAccessAllowedAceEx(acl, ACL_REVISION, 0, FILE_ALL_ACCESS, system.as_ptr() as PSID)
            == 0
        {
            return Err(perm_err(path, "AddAccessAllowedAceEx(SYSTEM) failed".to_string()));
        }

        let handle = open_handle_for_dacl(path)?;
        let status = SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null_mut(),
        );
        CloseHandle(handle);
        if status != ERROR_SUCCESS {
            return Err(perm_err(path, format!("SetSecurityInfo failed: {status}")));
        }
    }

    verify_owner_only_acl(path)
}

pub(super) fn verify_owner_only_acl(path: &Path) -> Result<(), KeystoreError> {
    let owner = current_user_sid()?;
    // Elevated processes (CI runners) create files owned by the token's
    // default owner (e.g. BUILTIN\Administrators), not the user SID.
    let token_owner = current_token_owner_sid()?;
    let system = well_known_sid_system()?;

    unsafe {
        let mut p_sd: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut p_dacl: *mut ACL = std::ptr::null_mut();
        let mut p_owner: PSID = std::ptr::null_mut();
        let name = wide(path);
        let status = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION,
            &mut p_owner,
            std::ptr::null_mut(),
            &mut p_dacl,
            std::ptr::null_mut(),
            &mut p_sd,
        );
        if status != ERROR_SUCCESS {
            if !p_sd.is_null() {
                LocalFree(p_sd as HLOCAL);
            }
            return Err(perm_err(path, format!("GetNamedSecurityInfoW failed: {status}")));
        }
        let result = (|| {
            if p_sd.is_null() {
                return Err(perm_err(path, "missing security descriptor".to_string()));
            }
            if p_dacl.is_null() {
                return Err(perm_err(path, "missing DACL".to_string()));
            }
            if p_owner.is_null()
                || (!equal_sid(p_owner, owner.as_ptr() as PSID)
                    && !equal_sid(p_owner, token_owner.as_ptr() as PSID))
            {
                return Err(perm_err(
                    path,
                    "keystore owner SID is neither the current user nor the token default owner"
                        .to_string(),
                ));
            }

            let mut info: ACL_SIZE_INFORMATION = std::mem::zeroed();
            if GetAclInformation(
                p_dacl as *const ACL,
                &mut info as *mut _ as *mut _,
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            ) == 0
            {
                return Err(perm_err(path, "GetAclInformation failed".to_string()));
            }

            let mut saw_owner = false;
            for i in 0..info.AceCount {
                let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
                if GetAce(p_dacl as *const ACL, i, &mut ace_ptr) == 0 {
                    return Err(perm_err(path, "GetAce failed".to_string()));
                }
                let header = &*(ace_ptr as *const ACE_HEADER);
                let ace_size = header.AceSize as usize;
                if ace_size < ACCESS_ALLOWED_ACE_MIN_LEN {
                    return Err(perm_err(path, "ACE too small (fail-closed)".to_string()));
                }
                let acl_start = p_dacl as usize;
                let acl_end = acl_start + info.AclBytesInUse as usize;
                let ace_start = ace_ptr as usize;
                let ace_end = ace_start.saturating_add(ace_size);
                if ace_start < acl_start || ace_end > acl_end {
                    return Err(perm_err(path, "ACE outside ACL bounds".to_string()));
                }
                if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
                    return Err(perm_err(path, "non-allow ACE present (fail-closed)".to_string()));
                }
                if (header.AceFlags & (INHERITED_ACE as u8)) != 0 {
                    return Err(perm_err(path, "inherited ACE present".to_string()));
                }
                // ACCESS_ALLOWED_ACE layout: header(4) + mask(4) + sid...
                let base = ace_ptr as *const u8;
                let mask = *(base.add(ACE_HEADER_LEN) as *const u32);
                let sid = base.add(ACE_SID_OFFSET) as PSID;
                if !is_valid_sid_in_bounds(sid, base, ace_size) {
                    return Err(perm_err(path, "ACE contains invalid SID".to_string()));
                }

                let is_owner = equal_sid(sid, owner.as_ptr() as PSID);
                let is_system = equal_sid(sid, system.as_ptr() as PSID);
                if is_owner {
                    saw_owner = mask == FILE_ALL_ACCESS;
                    if !saw_owner {
                        return Err(perm_err(path, "owner ACE is not full-control".to_string()));
                    }
                    continue;
                }
                if is_system {
                    if mask != FILE_ALL_ACCESS {
                        return Err(perm_err(path, "SYSTEM ACE is not full-control".to_string()));
                    }
                    continue;
                }
                // Allow logon-session SID (S-1-5-5-X-Y) only if read/execute limited.
                // OWNER RIGHTS (S-1-3-4): Windows materializes the owner's
                // implicit rights as an ACE in protected DACLs. The owner is
                // already trusted, but only read-control/write-DAC bits are
                // acceptable here (never data access).
                if is_owner_rights_sid(sid) {
                    const OWNER_IMPLICIT_RIGHTS: u32 = READ_CONTROL | WRITE_DAC;
                    if (mask & !OWNER_IMPLICIT_RIGHTS) != 0 {
                        return Err(perm_err(
                            path,
                            "OWNER RIGHTS ACE grants more than owner implicit rights".to_string(),
                        ));
                    }
                    continue;
                }
                if is_logon_session_sid(sid) {
                    let write_like = FILE_ALL_ACCESS
                        & !(FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | READ_CONTROL);
                    if (mask & write_like) != 0 {
                        return Err(perm_err(
                            path,
                            "logon-session ACE grants write access".to_string(),
                        ));
                    }
                    continue;
                }
                return Err(perm_err(
                    path,
                    format!("unexpected principal in DACL: {}", sid_to_string(sid)),
                ));
            }

            if !saw_owner {
                return Err(perm_err(path, "owner ACE missing".to_string()));
            }
            Ok(())
        })();
        if !p_sd.is_null() {
            LocalFree(p_sd as HLOCAL);
        }
        result
    }
}

unsafe fn open_handle_for_dacl(path: &Path) -> Result<HANDLE, KeystoreError> {
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        GetFileInformationByHandle, OPEN_EXISTING,
    };

    let name = wide(path);

    // Open the handle used for SetSecurityInfo first (no OPEN_REPARSE_POINT:
    // that flag deterministically breaks DACL application in this environment).
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(perm_err(path, "CreateFileW for DACL failed".to_string()));
    }

    // TOCTOU closure: validate the *current* path object with a separate
    // OPEN_REPARSE_POINT probe, then require it to be the same object the
    // DACL handle refers to (volume serial + file index). Any path swap
    // between the two opens makes the identities differ and is rejected.
    // Subsequent swaps are irrelevant because SetSecurityInfo uses the
    // already-open handle, not the path.
    let probe = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if probe == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        unsafe { CloseHandle(handle) };
        return Err(KeystoreError::IoError(err));
    }
    let mut probe_info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let probe_ok = unsafe { GetFileInformationByHandle(probe, &mut probe_info) };
    unsafe { CloseHandle(probe) };
    if probe_ok == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { CloseHandle(handle) };
        return Err(KeystoreError::IoError(err));
    }
    if (probe_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        unsafe { CloseHandle(handle) };
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: "keystore must not be a reparse point/symlink".to_string(),
        });
    }

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { CloseHandle(handle) };
        return Err(KeystoreError::IoError(err));
    }
    if info.dwVolumeSerialNumber != probe_info.dwVolumeSerialNumber
        || info.nFileIndexHigh != probe_info.nFileIndexHigh
        || info.nFileIndexLow != probe_info.nFileIndexLow
    {
        unsafe { CloseHandle(handle) };
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: "keystore path changed between validation and use (possible TOCTOU)"
                .to_string(),
        });
    }
    Ok(handle)
}

fn wide(path: &Path) -> Vec<u16> {
    OsStr::new(path.as_os_str()).encode_wide().chain(std::iter::once(0)).collect()
}

fn perm_err(path: &Path, reason: String) -> KeystoreError {
    KeystoreError::InsecurePermissions { path: path.display().to_string(), reason }
}

/// `DOMAIN\user` for the account backing this process token.
///
/// Derived from the token SID, never from environment variables, so a caller
/// cannot redirect ACL grants by spoofing `USERNAME`/`USERDOMAIN`.
#[cfg(windows)]
pub fn current_account_name() -> Result<String, String> {
    let sid_bytes = current_user_sid().map_err(|error| error.to_string())?;
    let sid = sid_bytes.as_ptr() as PSID;
    unsafe {
        let mut name_len: u32 = 0;
        let mut domain_len: u32 = 0;
        let mut sid_type = 0;
        // First call discovers the required buffer lengths.
        let _ = LookupAccountSidW(
            std::ptr::null(),
            sid,
            std::ptr::null_mut(),
            &mut name_len,
            std::ptr::null_mut(),
            &mut domain_len,
            &mut sid_type,
        );
        if name_len == 0 {
            return Err("LookupAccountSidW returned an empty account name".to_string());
        }
        let mut name = vec![0u16; name_len as usize];
        let mut domain = vec![0u16; domain_len.max(1) as usize];
        if LookupAccountSidW(
            std::ptr::null(),
            sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut sid_type,
        ) == 0
        {
            return Err(format!("LookupAccountSidW failed: {}", std::io::Error::last_os_error()));
        }
        let name = String::from_utf16_lossy(&name[..name_len as usize]);
        let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
        Ok(if domain.is_empty() { name } else { format!("{domain}\\{name}") })
    }
}

fn current_user_sid() -> Result<Vec<u8>, KeystoreError> {
    token_sid(TokenUser, std::mem::size_of::<TOKEN_USER>(), "TokenUser", |buf| unsafe {
        (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid
    })
}

/// Default owner SID of this process token.
///
/// New objects are owned by this SID, which differs from the user SID when
/// the process runs elevated (e.g. CI runners): the token's default owner is
/// `BUILTIN\\Administrators`. Ownership checks must accept it.
fn current_token_owner_sid() -> Result<Vec<u8>, KeystoreError> {
    token_sid(TokenOwner, std::mem::size_of::<TOKEN_OWNER>(), "TokenOwner", |buf| unsafe {
        (*(buf.as_ptr() as *const TOKEN_OWNER)).Owner
    })
}

fn token_sid(
    class: i32,
    min_size: usize,
    label: &'static str,
    extract: impl Fn(&[u8]) -> PSID,
) -> Result<Vec<u8>, KeystoreError> {
    let err = |reason: String| KeystoreError::InsecurePermissions { path: "-".to_string(), reason };
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(err("OpenProcessToken failed".to_string()));
        }
        let mut len: u32 = 0;
        // Expected to fail with insufficient buffer and set len.
        let _ = GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            CloseHandle(token);
            return Err(err(format!("GetTokenInformation({label}) returned invalid length")));
        }
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, class, buf.as_mut_ptr() as *mut _, len, &mut len);
        CloseHandle(token);
        if ok == 0 {
            return Err(err(format!("GetTokenInformation({label}) failed")));
        }
        if buf.len() < min_size {
            return Err(err(format!("GetTokenInformation({label}) returned insufficient data")));
        }
        copy_sid(extract(&buf))
    }
}

fn well_known_sid_system() -> Result<Vec<u8>, KeystoreError> {
    // S-1-5-18 (LocalSystem) - manual SID bytes; no Win32 allocation.
    // SID layout: revision(1) + subauth_count(1) + authority(6) + subauth(4)
    let mut sid = vec![0u8; 12];
    sid[0] = 1; // revision
    sid[1] = 1; // subauthority count
    sid[2..8].copy_from_slice(&[0, 0, 0, 0, 0, 5]); // NT authority
    sid[8..12].copy_from_slice(&18u32.to_le_bytes());
    Ok(sid)
}

unsafe fn copy_sid(sid: PSID) -> Result<Vec<u8>, KeystoreError> {
    if sid.is_null() {
        return Err(KeystoreError::InsecurePermissions {
            path: "-".to_string(),
            reason: "null SID".to_string(),
        });
    }
    let len = unsafe { windows_sys::Win32::Security::GetLengthSid(sid) } as usize;
    let mut out = vec![0u8; len];
    unsafe { std::ptr::copy_nonoverlapping(sid as *const u8, out.as_mut_ptr(), len) };
    Ok(out)
}

/// Human-readable SID for diagnostics; falls back to hex bytes.
fn sid_to_string(sid: PSID) -> String {
    unsafe {
        let mut raw: *mut u16 = std::ptr::null_mut();
        if windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW(sid, &mut raw) != 0 {
            let mut len = 0usize;
            while *raw.add(len) != 0 {
                len += 1;
            }
            let out = String::from_utf16_lossy(std::slice::from_raw_parts(raw, len));
            LocalFree(raw as HLOCAL);
            return out;
        }
        let len = windows_sys::Win32::Security::GetLengthSid(sid) as usize;
        let bytes = std::slice::from_raw_parts(sid as *const u8, len);
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}

unsafe fn equal_sid(a: PSID, b: PSID) -> bool {
    unsafe { windows_sys::Win32::Security::EqualSid(a, b) != 0 }
}

pub(super) fn open_readonly_no_reparse(path: &Path) -> Result<std::fs::File, KeystoreError> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
    };

    let name = wide(path);
    unsafe {
        let handle = CreateFileW(
            name.as_ptr(),
            FILE_READ_ATTRIBUTES | FILE_GENERIC_READ,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(KeystoreError::IoError(std::io::Error::last_os_error()));
        }
        let mut guard = HandleGuard(handle);

        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return Err(KeystoreError::IoError(std::io::Error::last_os_error()));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: "keystore must not be a reparse point/symlink".to_string(),
            });
        }
        // Reject directories.
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: "keystore path must be a regular file".to_string(),
            });
        }

        guard.0 = std::ptr::null_mut(); // transfer ownership
        Ok(std::fs::File::from_raw_handle(handle as *mut _))
    }
}

pub(super) fn sync_directory(dir: &Path) -> Result<(), KeystoreError> {
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, GetFileInformationByHandle,
    };

    let meta = std::fs::symlink_metadata(dir).map_err(KeystoreError::IoError)?;
    if meta.file_type().is_symlink() {
        return Err(KeystoreError::InsecurePermissions {
            path: dir.display().to_string(),
            reason: "cannot sync symlinked directory".to_string(),
        });
    }
    if !meta.is_dir() {
        return Err(KeystoreError::InsecurePermissions {
            path: dir.display().to_string(),
            reason: "cannot sync non-directory path".to_string(),
        });
    }

    let name = wide(dir);
    unsafe {
        let handle = CreateFileW(
            name.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(KeystoreError::IoError(std::io::Error::last_os_error()));
        }
        let _guard = HandleGuard(handle);

        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return Err(KeystoreError::IoError(std::io::Error::last_os_error()));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: dir.display().to_string(),
                reason: "cannot sync reparse-point directory".to_string(),
            });
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: dir.display().to_string(),
                reason: "cannot sync non-directory path".to_string(),
            });
        }

        let ok = windows_sys::Win32::Storage::FileSystem::FlushFileBuffers(handle);
        if ok == 0 {
            return Err(KeystoreError::IoError(std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

unsafe fn is_valid_sid_in_bounds(sid: PSID, ace_base: *const u8, ace_size: usize) -> bool {
    if sid.is_null() {
        return false;
    }
    let sid_addr = sid as usize;
    let base_addr = ace_base as usize;
    let Some(sid_offset) = sid_addr.checked_sub(base_addr) else {
        return false;
    };
    if sid_offset + SID_HEADER_LEN > ace_size {
        return false;
    }
    // Read SID subauthority count from bytes to bound length before calling Win32.
    let subauth_count = unsafe { *ace_base.add(sid_offset + 1) } as usize;
    if subauth_count > MAX_SID_SUBAUTH_COUNT {
        return false;
    }
    let sid_len = SID_HEADER_LEN + subauth_count * SID_SUBAUTH_LEN;
    if sid_offset + sid_len > ace_size {
        return false;
    }
    unsafe { windows_sys::Win32::Security::IsValidSid(sid) != 0 }
}

unsafe fn is_owner_rights_sid(sid: PSID) -> bool {
    // S-1-3-4
    unsafe {
        let auth = &*windows_sys::Win32::Security::GetSidIdentifierAuthority(sid);
        if auth.Value != [0, 0, 0, 0, 0, 3] {
            return false;
        }
        let count = *windows_sys::Win32::Security::GetSidSubAuthorityCount(sid);
        if count != 1 {
            return false;
        }
        *windows_sys::Win32::Security::GetSidSubAuthority(sid, 0) == 4
    }
}

unsafe fn is_logon_session_sid(sid: PSID) -> bool {
    // S-1-5-5-X-Y
    unsafe {
        let auth = &*windows_sys::Win32::Security::GetSidIdentifierAuthority(sid);
        if auth.Value != [0, 0, 0, 0, 0, 5] {
            return false;
        }
        let count = *windows_sys::Win32::Security::GetSidSubAuthorityCount(sid);
        if count != 3 {
            return false;
        }
        let sa0 = *windows_sys::Win32::Security::GetSidSubAuthority(sid, 0);
        sa0 == 5
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn open_readonly_no_reparse_rejects_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = open_readonly_no_reparse(dir.path()).unwrap_err();
        match err {
            KeystoreError::InsecurePermissions { reason, .. } => {
                assert!(reason.contains("regular file"), "unexpected reason: {reason}");
            }
            KeystoreError::IoError(_) => {}
            other => panic!("expected fail-closed error, got: {other:?}"),
        }
    }

    #[test]
    fn open_readonly_no_reparse_reads_regular_file() {
        use std::io::Read;
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("k.keystore");
        fs::write(&p, b"{}").expect("write");
        let mut f = open_readonly_no_reparse(&p).expect("open");
        let mut s = String::new();
        f.read_to_string(&mut s).expect("read");
        assert_eq!(s, "{}");
    }

    #[test]
    fn sync_directory_rejects_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("notadir");
        fs::write(&p, b"x").expect("write");
        let err = sync_directory(&p).unwrap_err();
        match err {
            KeystoreError::InsecurePermissions { reason, .. } => {
                assert!(
                    reason.contains("non-directory") || reason.contains("directory"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected InsecurePermissions, got: {other:?}"),
        }
    }

    #[test]
    fn sid_to_string_formats_well_known_system_sid() {
        // S-1-5-18 (LocalSystem) manual SID bytes.
        let sid = vec![1u8, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
        assert_eq!(sid_to_string(sid.as_ptr() as PSID), "S-1-5-18");
    }

    #[test]
    fn open_handle_for_dacl_rejects_missing_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nope.keystore");
        let res = unsafe { open_handle_for_dacl(&missing) };
        assert!(res.is_err(), "missing path must fail closed");
    }

    #[test]
    fn open_handle_for_dacl_rejects_symlink_when_supported() {
        use std::os::windows::fs as winfs;
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.keystore");
        fs::write(&target, b"{}").expect("write target");
        let link = dir.path().join("link.keystore");
        match winfs::symlink_file(&target, &link) {
            Ok(()) => {
                let res = unsafe { open_handle_for_dacl(&link) };
                assert!(res.is_err(), "symlink must be rejected for DACL mutation");
            }
            Err(e) => eprintln!("skipping symlink test (not permitted): {e}"),
        }
    }

    #[test]
    fn open_readonly_no_reparse_rejects_symlink_file_when_symlink_supported() {
        use std::os::windows::fs as winfs;
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.txt");
        fs::write(&target, b"secret").expect("write target");
        let link = dir.path().join("link.keystore");
        match winfs::symlink_file(&target, &link) {
            Ok(()) => {
                let err = open_readonly_no_reparse(&link).unwrap_err();
                match err {
                    KeystoreError::InsecurePermissions { reason, .. } => {
                        assert!(
                            reason.contains("reparse") || reason.contains("symlink"),
                            "unexpected reason: {reason}"
                        );
                    }
                    other => panic!("expected reparse/symlink rejection, got: {other:?}"),
                }
            }
            Err(e) => {
                eprintln!("skipping symlink test (symlink creation not permitted): {e}");
            }
        }
    }

    #[test]
    fn sync_directory_rejects_symlink_dir_when_symlink_supported() {
        use std::os::windows::fs as winfs;
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("real");
        fs::create_dir(&target).expect("mkdir");
        let link = dir.path().join("linkdir");
        match winfs::symlink_dir(&target, &link) {
            Ok(()) => {
                let err = sync_directory(&link).unwrap_err();
                match err {
                    KeystoreError::InsecurePermissions { reason, .. } => {
                        assert!(
                            reason.contains("symlink")
                                || reason.contains("reparse")
                                || reason.contains("directory"),
                            "unexpected reason: {reason}"
                        );
                    }
                    other => panic!("expected fail-closed symlink rejection, got: {other:?}"),
                }
            }
            Err(e) => {
                eprintln!("skipping symlink-dir test (symlink creation not permitted): {e}");
            }
        }
    }
}

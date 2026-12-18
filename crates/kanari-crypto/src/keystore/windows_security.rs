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
    ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AddAccessAllowedAceEx, DACL_SECURITY_INFORMATION,
    GetAce, GetAclInformation, GetTokenInformation, InitializeAcl, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const ACL_REVISION: u32 = 2;
const ACL_SIZE_INFORMATION_CLASS: i32 = 2; // AclSizeInformation
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const INHERITED_ACE: u8 = 0x10;

pub(super) fn harden_permissions(path: &Path) -> Result<(), KeystoreError> {
    let owner = current_user_sid()?;
    let system = well_known_sid_system()?;

    unsafe {
        // Build protected DACL: owner + SYSTEM full control only.
        // ACL header + 2 ACCESS_ALLOWED ACEs (header+mask+SID) with margin.
        let acl_size: u32 = 256;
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
            if p_owner.is_null() || !equal_sid(p_owner, owner.as_ptr() as PSID) {
                return Err(perm_err(path, "keystore owner SID is not current user".to_string()));
            }

            let mut info: ACL_SIZE_INFORMATION = std::mem::zeroed();
            if GetAclInformation(
                p_dacl as *const ACL,
                &mut info as *mut _ as *mut _,
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                ACL_SIZE_INFORMATION_CLASS,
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
                // ACCESS_ALLOWED_ACE minimum: header(4) + mask(4) + SID(8)
                if ace_size < 16 {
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
                if (header.AceFlags & INHERITED_ACE) != 0 {
                    return Err(perm_err(path, "inherited ACE present".to_string()));
                }
                // ACCESS_ALLOWED_ACE layout: header(4) + mask(4) + sid...
                let base = ace_ptr as *const u8;
                let mask = *(base.add(4) as *const u32);
                let sid = base.add(8) as PSID;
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
                return Err(perm_err(path, "unexpected principal in DACL".to_string()));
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
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let name = wide(path);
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
    Ok(handle)
}

fn wide(path: &Path) -> Vec<u16> {
    OsStr::new(path.as_os_str()).encode_wide().chain(std::iter::once(0)).collect()
}

fn perm_err(path: &Path, reason: String) -> KeystoreError {
    KeystoreError::InsecurePermissions { path: path.display().to_string(), reason }
}

fn current_user_sid() -> Result<Vec<u8>, KeystoreError> {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: "-".to_string(),
                reason: "OpenProcessToken failed".to_string(),
            });
        }
        let mut len: u32 = 0;
        // Expected to fail with insufficient buffer and set len.
        let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            CloseHandle(token);
            return Err(KeystoreError::InsecurePermissions {
                path: "-".to_string(),
                reason: "GetTokenInformation(TokenUser) returned invalid length".to_string(),
            });
        }
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as *mut _, len, &mut len);
        CloseHandle(token);
        if ok == 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: "-".to_string(),
                reason: "GetTokenInformation(TokenUser) failed".to_string(),
            });
        }
        if buf.len() < std::mem::size_of::<TOKEN_USER>() {
            return Err(KeystoreError::InsecurePermissions {
                path: "-".to_string(),
                reason: "GetTokenInformation(TokenUser) returned insufficient data".to_string(),
            });
        }
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        let sid = tu.User.Sid;
        copy_sid(sid)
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

unsafe fn equal_sid(a: PSID, b: PSID) -> bool {
    unsafe { windows_sys::Win32::Security::EqualSid(a, b) != 0 }
}

pub(super) fn open_readonly_no_reparse(path: &Path) -> Result<std::fs::File, KeystoreError> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        GetFileInformationByHandle,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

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
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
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
            FILE_FLAG_BACKUP_SEMANTICS | FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(KeystoreError::IoError(std::io::Error::last_os_error()));
        }
        let ok = windows_sys::Win32::Storage::FileSystem::FlushFileBuffers(handle);
        CloseHandle(handle);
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
    if sid_offset + 8 > ace_size {
        return false;
    }
    // Read SID subauthority count from bytes to bound length before calling Win32.
    let subauth_count = unsafe { *ace_base.add(sid_offset + 1) } as usize;
    if subauth_count > 15 {
        return false;
    }
    let sid_len = 8 + subauth_count * 4;
    if sid_offset + sid_len > ace_size {
        return false;
    }
    unsafe { windows_sys::Win32::Security::IsValidSid(sid) != 0 }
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

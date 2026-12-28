//! Owner-only Windows DACL hardening for private directories and files.
//!
//! On Windows, newly created files and directories inherit the parent folder's
//! discretionary access control list (DACL). When users place `--db`, backups,
//! exports, or a redirected `%TEMP%` outside `%LOCALAPPDATA%` (for example on a
//! secondary or shared drive), inherited ACLs often grant `BUILTIN\Users` or
//! `Everyone` read/write access.
//!
//! This module constructs a protected owner-only DACL (`SE_DACL_PROTECTED` /
//! `PROTECTED_DACL_SECURITY_INFORMATION`) granting `FILE_ALL_ACCESS` solely to:
//!
//! 1. The current process user's SID (`TokenUser`, not `TokenOwner`, so elevated
//!    administrators still bind the ACE to the user account rather than the
//!    `BUILTIN\Administrators` group).
//! 2. `NT AUTHORITY\SYSTEM` (`S-1-5-18`).
//!
//! Directories receive `OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE` so files
//! created inside them (such as SQLite `-wal`/`-shm` sidecars or `VACUUM INTO`
//! staging outputs) inherit only the owner-only DACL from creation.
//!
//! Non-ACL filesystems such as FAT32 and exFAT are detected via
//! `GetVolumeInformationByHandleW` (`FILE_PERSISTENT_ACLS`) and unsupported
//! Win32 error codes, emitting a warning instead of failing the operation.

/// Win32 `ERROR_INVALID_FUNCTION`: returned by non-ACL filesystems (e.g. FAT/exFAT)
/// when an ACL operation is unsupported.
#[cfg(any(windows, test))]
const ERROR_INVALID_FUNCTION: u32 = 1;
/// Win32 `ERROR_NOT_SUPPORTED`: returned by filesystems or redirectors that do not
/// support security descriptors.
#[cfg(any(windows, test))]
const ERROR_NOT_SUPPORTED: u32 = 50;
/// Win32 `ERROR_CALL_NOT_IMPLEMENTED`: returned when an underlying provider does not
/// implement ACL updates.
#[cfg(any(windows, test))]
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;

/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT`.
#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
/// High bit marking a name-surrogate reparse tag (`IsReparseTagNameSurrogate`),
/// covering `IO_REPARSE_TAG_SYMLINK` (`0xA000_000C`), `IO_REPARSE_TAG_MOUNT_POINT`
/// (`0xA000_0003`), and Linux/WSL symlinks while allowing cloud placeholders such
/// as OneDrive (`0x8000_0021`, `0x9000_001A`).
#[cfg(any(windows, test))]
const REPARSE_TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;

/// Size in bytes of the fixed Win32 `ACL` header (`struct ACL`).
#[cfg(any(windows, test))]
const ACL_HEADER_BYTES: usize = 8;
/// Fixed header bytes of `ACCESS_ALLOWED_ACE` preceding the embedded SID
/// (`ACE_HEADER` (4) + `Mask` (4), excluding `SidStart` which overlaps the SID).
#[cfg(any(windows, test))]
const ACCESS_ALLOWED_ACE_PREFIX_BYTES: usize = 8;
/// Maximum byte length representable in `ACL.AclSize` (`u16`).
#[cfg(any(windows, test))]
const MAX_ACL_BYTES: usize = u16::MAX as usize;

/// Threshold (UTF-16 code units including NUL) at or above which paths are
/// normalized to extended-length verbatim form (`\\?\...`) before calling
/// `CreateDirectoryW` / `CreateFileW`. Windows reserves 12 characters of
/// `MAX_PATH` (260) for 8.3 directory entries, making 248 the safe ceiling.
#[cfg(any(windows, test))]
const WINDOWS_EXTENDED_PATH_THRESHOLD: usize = 248;

/// Returns `true` when a Win32 error code indicates that the target filesystem
/// does not support persistent ACLs (for example FAT32 or exFAT).
#[cfg(any(windows, test))]
#[must_use]
pub(crate) const fn is_non_acl_filesystem_error(win32_error: u32) -> bool {
    matches!(
        win32_error,
        ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_CALL_NOT_IMPLEMENTED
    )
}

/// Returns `true` when `file_attributes` and `reparse_tag` describe a
/// name-surrogate reparse point (symbolic link or directory junction/mount point),
/// while returning `false` for non-link reparse points such as OneDrive cloud files.
#[cfg(any(windows, test))]
#[must_use]
pub(crate) const fn is_name_surrogate_reparse_point(
    file_attributes: u32,
    reparse_tag: u32,
) -> bool {
    (file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        && (reparse_tag & REPARSE_TAG_NAME_SURROGATE_BIT) != 0
}

/// Computes the exact 4-byte-aligned byte length required for a Win32 `ACL`
/// holding one `ACCESS_ALLOWED_ACE` for each SID byte length in `sid_lengths`.
///
/// Returns `None` if any SID length is zero, if arithmetic overflows, or if the
/// resulting ACL exceeds `u16::MAX` bytes.
#[cfg(any(windows, test))]
#[must_use]
pub(crate) fn owner_only_acl_byte_len(sid_lengths: &[usize]) -> Option<usize> {
    let mut total = ACL_HEADER_BYTES;
    for &sid_len in sid_lengths {
        if sid_len == 0 {
            return None;
        }
        let ace_bytes = ACCESS_ALLOWED_ACE_PREFIX_BYTES.checked_add(sid_len)?;
        // Align each ACE size up to a 4-byte DWORD boundary.
        let aligned_ace = ace_bytes.checked_add(3)? & !3;
        total = total.checked_add(aligned_ace)?;
    }
    (total <= MAX_ACL_BYTES).then_some(total)
}

/// Returns `true` when a UTF-16 path already begins with a Win32 verbatim (`\\?\`)
/// or device (`\\.\`) prefix.
#[cfg(any(windows, test))]
fn has_windows_verbatim_or_device_prefix(wide: &[u16]) -> bool {
    const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const DEVICE_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
    wide.starts_with(&VERBATIM_PREFIX) || wide.starts_with(&DEVICE_PREFIX)
}

/// Formats an already-absolute Windows UTF-16 path into extended-length verbatim
/// syntax (`\\?\...` or `\\?\UNC\...`) if it is not already verbatim.
#[cfg(any(windows, test))]
pub(crate) fn to_extended_length_windows_path_utf16(absolute_wide: &[u16]) -> Vec<u16> {
    const SLASH: u16 = b'/' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC_VERBATIM_PREFIX: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];

    if has_windows_verbatim_or_device_prefix(absolute_wide) {
        return absolute_wide.to_vec();
    }

    let normalized: Vec<u16> = absolute_wide
        .iter()
        .map(|&unit| if unit == SLASH { BACKSLASH } else { unit })
        .collect();

    if let Some(unc_tail) = normalized.strip_prefix(&[BACKSLASH, BACKSLASH]) {
        let mut out = Vec::with_capacity(UNC_VERBATIM_PREFIX.len() + unc_tail.len());
        out.extend_from_slice(&UNC_VERBATIM_PREFIX);
        out.extend_from_slice(unc_tail);
        out
    } else {
        let mut out = Vec::with_capacity(VERBATIM_PREFIX.len() + normalized.len());
        out.extend_from_slice(&VERBATIM_PREFIX);
        out.extend_from_slice(&normalized);
        out
    }
}

/// Selects the UTF-16 path (without trailing NUL) to pass to Win32 APIs, upgrading
/// to extended-length verbatim syntax whenever the input path or its resolved
/// absolute path reaches [`WINDOWS_EXTENDED_PATH_THRESHOLD`] UTF-16 code units.
#[cfg(any(windows, test))]
pub(crate) fn select_windows_path_utf16(
    raw_wide: Vec<u16>,
    is_absolute: bool,
    resolve_absolute: impl FnOnce() -> std::io::Result<Vec<u16>>,
) -> std::io::Result<Vec<u16>> {
    if has_windows_verbatim_or_device_prefix(&raw_wide) {
        return Ok(raw_wide);
    }
    if raw_wide.len() + 1 >= WINDOWS_EXTENDED_PATH_THRESHOLD {
        let abs_wide = resolve_absolute()?;
        return Ok(to_extended_length_windows_path_utf16(&abs_wide));
    }
    if !is_absolute {
        let abs_wide = resolve_absolute()?;
        if abs_wide.len() + 1 >= WINDOWS_EXTENDED_PATH_THRESHOLD {
            return Ok(to_extended_length_windows_path_utf16(&abs_wide));
        }
    }
    Ok(raw_wide)
}

/// Formats an already-absolute Windows path string into extended-length verbatim
/// syntax (`\\?\...` or `\\?\UNC\...`) if it is not already verbatim.
#[cfg(test)]
pub(crate) fn to_extended_length_windows_path(absolute_path: &str) -> String {
    let wide: Vec<u16> = absolute_path.encode_utf16().collect();
    String::from_utf16_lossy(&to_extended_length_windows_path_utf16(&wide))
}

/// Summary of a path's Windows DACL, used to verify owner-only ACL enforcement.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDaclSnapshot {
    /// Whether `SE_DACL_PROTECTED` is set (blocking parent inheritance).
    pub is_protected: bool,
    /// Whether any ACE carries the `INHERITED_ACE` flag.
    pub has_inherited_aces: bool,
    /// Whether the current process user's SID has an allow ACE granting `FILE_ALL_ACCESS`.
    pub has_current_user_full_control: bool,
    /// Whether `NT AUTHORITY\SYSTEM` has an allow ACE granting `FILE_ALL_ACCESS`.
    pub has_system_full_control: bool,
    /// Whether any ACE grants or denies access to a trustee other than the current user or `SYSTEM`,
    /// or uses an unexpected ACE type.
    pub has_unexpected_trustees: bool,
    /// Whether `BUILTIN\Users` (`S-1-5-32-545`) appears in an allow ACE.
    pub has_builtin_users_ace: bool,
    /// Whether `Everyone` (`S-1-1-0`) appears in an allow ACE (or the DACL is NULL).
    pub has_everyone_ace: bool,
    /// Whether `Authenticated Users` (`S-1-5-11`) appears in an allow ACE.
    pub has_authenticated_users_ace: bool,
    /// Whether every ACE carries both `OBJECT_INHERIT_ACE` and `CONTAINER_INHERIT_ACE`.
    pub all_aces_inheritable: bool,
    /// Total number of ACEs present in the DACL.
    pub ace_count: u32,
}

#[cfg(windows)]
pub(crate) use imp::open_existing_private_file;
#[cfg(windows)]
pub use imp::{
    create_new_private_file, create_private_dir, create_private_dir_all, harden_private_dir,
    harden_private_file, inspect_path_dacl, open_or_create_private_file,
    open_or_create_private_file_append,
};

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Windows owner-only DACL creation and enforcement require Win32 advapi32/kernel32 FFI"
)]
mod imp {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::mem::{offset_of, size_of};
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
    use std::path::Path;
    use std::ptr;
    use std::sync::OnceLock;

    use super::{
        WindowsDaclSnapshot, is_name_surrogate_reparse_point, is_non_acl_filesystem_error,
        owner_only_acl_byte_len, select_windows_path_utf16,
    };

    const ERROR_SUCCESS: u32 = 0;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_APPEND_DATA: u32 = 0x0000_0004;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const READ_CONTROL: u32 = 0x0002_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const APPEND_FILE_ACCESS: u32 = FILE_APPEND_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const FILE_SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    const CREATE_NEW: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const ACL_OPEN_FLAGS: u32 = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS;
    const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;

    const FILE_ATTRIBUTE_TAG_INFO_CLASS: i32 = 9;
    /// Fixed header byte size of a Win32 `SID` (`Revision` + `SubAuthorityCount` +
    /// 6-byte `IdentifierAuthority`).
    const MIN_SID_BYTES: usize = 8;

    fn is_invalid_handle(handle: *mut c_void) -> bool {
        // Win32 failure is either NULL or INVALID_HANDLE_VALUE (-1 / usize::MAX).
        handle.is_null() || handle.addr() == usize::MAX
    }

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: i32 = 1;

    const WIN_WORLD_SID: i32 = 1;
    const WIN_AUTHENTICATED_USER_SID: i32 = 17;
    const WIN_LOCAL_SYSTEM_SID: i32 = 22;
    const WIN_BUILTIN_USERS_SID: i32 = 27;
    const SECURITY_MAX_SID_SIZE: u32 = 68;

    const ACL_REVISION: u32 = 2;
    const ACL_SIZE_INFORMATION_CLASS: i32 = 2;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const OBJECT_INHERIT_ACE: u32 = 0x01;
    const CONTAINER_INHERIT_ACE: u32 = 0x02;
    const INHERITED_ACE: u8 = 0x10;

    const SE_FILE_OBJECT: i32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

    #[repr(C)]
    #[allow(dead_code, reason = "Win32 ABI layout passed by pointer to kernel32")]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[repr(C)]
    #[allow(
        dead_code,
        reason = "Win32 ABI layout initialized and read by advapi32"
    )]
    struct SecurityDescriptor {
        revision: u8,
        sbz1: u8,
        control: u16,
        owner: *mut c_void,
        group: *mut c_void,
        sacl: *mut c_void,
        dacl: *mut c_void,
    }

    impl Default for SecurityDescriptor {
        fn default() -> Self {
            Self {
                revision: 0,
                sbz1: 0,
                control: 0,
                owner: ptr::null_mut(),
                group: ptr::null_mut(),
                sacl: ptr::null_mut(),
                dacl: ptr::null_mut(),
            }
        }
    }

    #[repr(C)]
    #[allow(
        dead_code,
        reason = "Win32 ABI layout populated by GetTokenInformation"
    )]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[repr(C)]
    #[derive(Default)]
    struct FileAttributeTagInfo {
        file_attributes: u32,
        reparse_tag: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code, reason = "Win32 ABI layout populated by GetAclInformation")]
    struct AclSizeInformation {
        ace_count: u32,
        acl_bytes_in_use: u32,
        acl_bytes_free: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AceHeader {
        ace_type: u8,
        ace_flags: u8,
        ace_size: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(dead_code, reason = "Win32 ABI layout read from GetAce")]
    struct AccessAllowedAce {
        header: AceHeader,
        mask: u32,
        sid_start: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
        fn CreateDirectoryW(
            lp_path_name: *const u16,
            lp_security_attributes: *const SecurityAttributes,
        ) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const SecurityAttributes,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetFileInformationByHandleEx(
            h_file: *mut c_void,
            file_information_class: i32,
            lp_file_information: *mut c_void,
            dw_buffer_size: u32,
        ) -> i32;
        fn GetVolumeInformationByHandleW(
            h_file: *mut c_void,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: i32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn IsValidSid(p_sid: *const c_void) -> i32;
        fn GetLengthSid(p_sid: *const c_void) -> u32;
        fn EqualSid(p_sid1: *const c_void, p_sid2: *const c_void) -> i32;
        fn CreateWellKnownSid(
            well_known_sid_type: i32,
            domain_sid: *mut c_void,
            p_sid: *mut c_void,
            cb_sid: *mut u32,
        ) -> i32;
        fn InitializeAcl(p_acl: *mut c_void, n_acl_length: u32, dw_acl_revision: u32) -> i32;
        fn AddAccessAllowedAceEx(
            p_acl: *mut c_void,
            dw_ace_revision: u32,
            ace_flags: u32,
            access_mask: u32,
            p_sid: *const c_void,
        ) -> i32;
        fn InitializeSecurityDescriptor(
            p_security_descriptor: *mut c_void,
            dw_revision: u32,
        ) -> i32;
        fn SetSecurityDescriptorDacl(
            p_security_descriptor: *mut c_void,
            b_dacl_present: i32,
            p_dacl: *const c_void,
            b_dacl_defaulted: i32,
        ) -> i32;
        fn SetSecurityDescriptorControl(
            p_security_descriptor: *mut c_void,
            control_bits_of_interest: u16,
            control_bits_to_set: u16,
        ) -> i32;
        fn SetSecurityInfo(
            handle: *mut c_void,
            object_type: i32,
            security_info: u32,
            psid_owner: *mut c_void,
            psid_group: *mut c_void,
            p_dacl: *const c_void,
            p_sacl: *const c_void,
        ) -> u32;
        fn GetSecurityInfo(
            handle: *mut c_void,
            object_type: i32,
            security_info: u32,
            ppsid_owner: *mut *mut c_void,
            ppsid_group: *mut *mut c_void,
            pp_dacl: *mut *mut c_void,
            pp_sacl: *mut *mut c_void,
            pp_security_descriptor: *mut *mut c_void,
        ) -> u32;
        fn GetSecurityDescriptorControl(
            p_security_descriptor: *const c_void,
            p_control: *mut u16,
            lpdw_revision: *mut u32,
        ) -> i32;
        fn GetAclInformation(
            p_acl: *const c_void,
            p_acl_information: *mut c_void,
            n_acl_information_length: u32,
            dw_acl_information_class: i32,
        ) -> i32;
        fn GetAce(p_acl: *const c_void, dw_ace_index: u32, p_ace: *mut *mut c_void) -> i32;
    }

    /// RAII wrapper for a Win32 kernel handle closed via `CloseHandle`.
    struct OwnedHandle(*mut c_void);

    impl OwnedHandle {
        fn as_raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !is_invalid_handle(self.0) {
                // SAFETY: `self.0` is a valid owned Win32 kernel handle obtained from
                // `OpenProcessToken` and is closed exactly once on drop.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII wrapper for a buffer allocated by Windows security APIs and freed via `LocalFree`.
    struct LocalMemGuard(*mut c_void);

    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `GetSecurityInfo` via LocalAlloc and is
                // freed exactly once on drop after all pointers borrowed from it are dead.
                unsafe {
                    let _ = LocalFree(self.0);
                }
            }
        }
    }

    /// 4-byte-aligned binary copy of a validated Windows SID.
    struct AlignedSid {
        words: Vec<u32>,
        byte_len: usize,
    }

    impl AlignedSid {
        fn as_ptr(&self) -> *const c_void {
            self.words.as_ptr().cast()
        }

        fn byte_len(&self) -> usize {
            self.byte_len
        }
    }

    #[derive(Clone, Copy)]
    enum AclTargetKind {
        File,
        Directory,
    }

    /// 4-byte-aligned binary Windows `ACL` containing only owner + `SYSTEM` allow ACEs.
    struct OwnerOnlyAcl {
        words: Vec<u32>,
    }

    impl OwnerOnlyAcl {
        fn new(kind: AclTargetKind) -> io::Result<Self> {
            let user_sid = current_user_sid()?;
            let system_sid = local_system_sid()?;

            // SAFETY: Both pointers come from validated `AlignedSid` buffers that outlive the call.
            let same_sid = unsafe { EqualSid(user_sid.as_ptr(), system_sid.as_ptr()) } != 0;
            let acl_bytes = if same_sid {
                owner_only_acl_byte_len(&[user_sid.byte_len()])
            } else {
                owner_only_acl_byte_len(&[user_sid.byte_len(), system_sid.byte_len()])
            }
            .ok_or_else(|| io::Error::other("owner-only Windows ACL size overflow"))?;

            let acl_len_u32 = u32::try_from(acl_bytes)
                .map_err(|_| io::Error::other("owner-only Windows ACL exceeds u32 length"))?;
            let mut words = vec![0_u32; acl_bytes.div_ceil(size_of::<u32>())];
            let acl_ptr: *mut c_void = words.as_mut_ptr().cast();

            // SAFETY: `words` is 4-byte aligned and has at least `acl_len_u32` writable bytes.
            if unsafe { InitializeAcl(acl_ptr, acl_len_u32, ACL_REVISION) } == 0 {
                return Err(io::Error::last_os_error());
            }

            let ace_flags = match kind {
                AclTargetKind::File => 0,
                AclTargetKind::Directory => OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
            };

            // SAFETY: `acl_ptr` was initialized by `InitializeAcl` with exact capacity for
            // the ACEs being added, and `user_sid.as_ptr()` is a valid 4-byte-aligned SID.
            if unsafe {
                AddAccessAllowedAceEx(
                    acl_ptr,
                    ACL_REVISION,
                    ace_flags,
                    FILE_ALL_ACCESS,
                    user_sid.as_ptr(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }

            if !same_sid {
                // SAFETY: `acl_ptr` has remaining capacity for `system_sid` and
                // `system_sid.as_ptr()` is a valid 4-byte-aligned SID.
                if unsafe {
                    AddAccessAllowedAceEx(
                        acl_ptr,
                        ACL_REVISION,
                        ace_flags,
                        FILE_ALL_ACCESS,
                        system_sid.as_ptr(),
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }

            Ok(Self { words })
        }

        fn as_ptr(&self) -> *const c_void {
            self.words.as_ptr().cast()
        }

        /// Builds a stack-local protected `SECURITY_DESCRIPTOR` referencing `self`
        /// and passes a `SECURITY_ATTRIBUTES` pointing to it into `f`.
        fn with_security_attributes<R>(
            &self,
            f: impl FnOnce(&SecurityAttributes) -> R,
        ) -> io::Result<R> {
            let mut sd = SecurityDescriptor::default();
            let sd_ptr: *mut c_void = (&raw mut sd).cast();

            // SAFETY: `sd` is a properly aligned `SecurityDescriptor` on the stack,
            // `self.as_ptr()` points to a valid initialized `ACL` that outlives `f`,
            // and `sa` is only borrowed for the duration of `f`.
            unsafe {
                if InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) == 0 {
                    return Err(io::Error::last_os_error());
                }
                if SetSecurityDescriptorDacl(sd_ptr, 1, self.as_ptr(), 0) == 0 {
                    return Err(io::Error::last_os_error());
                }
                if SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }

            let sa = SecurityAttributes {
                n_length: size_of::<SecurityAttributes>() as u32,
                lp_security_descriptor: sd_ptr,
                b_inherit_handle: 0,
            };
            Ok(f(&sa))
        }
    }

    fn current_user_sid() -> io::Result<&'static AlignedSid> {
        static CACHE: OnceLock<AlignedSid> = OnceLock::new();
        if let Some(sid) = CACHE.get() {
            return Ok(sid);
        }
        let queried = query_current_user_sid()?;
        let _ = CACHE.set(queried);
        CACHE
            .get()
            .ok_or_else(|| io::Error::other("failed to cache current Windows user SID"))
    }

    fn local_system_sid() -> io::Result<&'static AlignedSid> {
        static CACHE: OnceLock<AlignedSid> = OnceLock::new();
        if let Some(sid) = CACHE.get() {
            return Ok(sid);
        }
        let queried = build_well_known_sid(WIN_LOCAL_SYSTEM_SID)?;
        let _ = CACHE.set(queried);
        CACHE
            .get()
            .ok_or_else(|| io::Error::other("failed to cache Windows SYSTEM SID"))
    }

    fn query_current_user_sid() -> io::Result<AlignedSid> {
        let mut raw_token: *mut c_void = ptr::null_mut();
        // SAFETY: `GetCurrentProcess` returns an immutable pseudo-handle valid for the
        // lifetime of the process; `raw_token` is a valid writable out-pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut raw_token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if is_invalid_handle(raw_token) {
            return Err(io::Error::other(
                "OpenProcessToken returned an invalid handle",
            ));
        }
        let token = OwnedHandle(raw_token);

        let mut needed: u32 = 0;
        // SAFETY: Querying required buffer length with a null buffer and zero length is
        // the documented Win32 pattern for `GetTokenInformation`; `needed` is a valid out-pointer.
        let probe_ok = unsafe {
            GetTokenInformation(
                token.as_raw(),
                TOKEN_USER_CLASS,
                ptr::null_mut(),
                0,
                &raw mut needed,
            )
        };
        if probe_ok != 0 {
            return Err(io::Error::other(
                "GetTokenInformation unexpectedly succeeded with zero-length buffer",
            ));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || needed == 0 {
            return Err(err);
        }

        let buf_len = usize::try_from(needed)
            .map_err(|_| io::Error::other("TokenUser buffer size overflow"))?;
        if buf_len < size_of::<TokenUser>() {
            return Err(io::Error::other("TokenUser buffer shorter than header"));
        }
        let mut buf = vec![0_u64; buf_len.div_ceil(size_of::<u64>())];
        let mut returned: u32 = 0;

        // SAFETY: `buf` is 8-byte aligned (meeting `TokenUser` alignment on 32- and 64-bit
        // Windows) and has at least `needed` writable bytes; `token` is an open query handle.
        if unsafe {
            GetTokenInformation(
                token.as_raw(),
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                needed,
                &raw mut returned,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let returned_len = usize::try_from(returned)
            .map_err(|_| io::Error::other("TokenUser returned size overflow"))?;
        if returned_len < size_of::<TokenUser>() {
            return Err(io::Error::other("TokenUser response truncated"));
        }

        // SAFETY: `buf` was initialized by `GetTokenInformation` with at least `size_of::<TokenUser>()`
        // bytes and is 8-byte aligned.
        let sid_ptr = unsafe { (*buf.as_ptr().cast::<TokenUser>()).user.sid };
        if sid_ptr.is_null() {
            return Err(io::Error::other("TokenUser returned null SID"));
        }
        // SAFETY: `sid_ptr` points inside `buf` (still alive) and is non-null.
        if unsafe { IsValidSid(sid_ptr) } == 0 {
            return Err(io::Error::other("TokenUser returned invalid SID"));
        }
        // SAFETY: `sid_ptr` was validated by `IsValidSid` and points inside `buf`.
        let sid_len = usize::try_from(unsafe { GetLengthSid(sid_ptr) })
            .map_err(|_| io::Error::other("Windows SID length overflow"))?;
        if sid_len == 0 || sid_len > returned_len {
            return Err(io::Error::other("Windows SID length out of bounds"));
        }

        let mut words = vec![0_u32; sid_len.div_ceil(size_of::<u32>())];
        // SAFETY: `sid_ptr` holds `sid_len` readable bytes inside `buf`, `words` holds at
        // least `sid_len` writable bytes, and the buffers do not overlap.
        unsafe {
            ptr::copy_nonoverlapping(
                sid_ptr.cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                sid_len,
            );
        }
        // SAFETY: `words` is a 4-byte-aligned exact copy of the validated SID.
        if unsafe { IsValidSid(words.as_ptr().cast()) } == 0 {
            return Err(io::Error::other(
                "copied Windows user SID failed validation",
            ));
        }

        Ok(AlignedSid {
            words,
            byte_len: sid_len,
        })
    }

    fn build_well_known_sid(kind: i32) -> io::Result<AlignedSid> {
        let mut sid_size = SECURITY_MAX_SID_SIZE;
        let mut words = vec![0_u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<u32>())];

        // SAFETY: `words` is 4-byte aligned with `SECURITY_MAX_SID_SIZE` writable bytes,
        // `domain_sid` is null for non-domain well-known SIDs, and `sid_size` is valid.
        if unsafe {
            CreateWellKnownSid(
                kind,
                ptr::null_mut(),
                words.as_mut_ptr().cast(),
                &raw mut sid_size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let byte_len = usize::try_from(sid_size)
            .map_err(|_| io::Error::other("well-known SID size overflow"))?;
        if byte_len == 0 || byte_len > words.len() * size_of::<u32>() {
            return Err(io::Error::other("well-known SID size out of bounds"));
        }
        words.truncate(byte_len.div_ceil(size_of::<u32>()));

        // SAFETY: `words` is 4-byte aligned and initialized by `CreateWellKnownSid`.
        if unsafe { IsValidSid(words.as_ptr().cast()) } == 0 {
            return Err(io::Error::other("well-known SID failed validation"));
        }
        Ok(AlignedSid { words, byte_len })
    }

    fn encode_windows_path(path: &Path) -> io::Result<Vec<u16>> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains interior NUL byte",
            ));
        }
        let mut wide = select_windows_path_utf16(wide, path.is_absolute(), || {
            let abs = std::path::absolute(path)?;
            let abs_wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
            if abs_wide.contains(&0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "resolved path contains interior NUL byte",
                ));
            }
            Ok(abs_wide)
        })?;
        wide.push(0);
        Ok(wide)
    }

    fn open_existing_raw(wide: &[u16], desired_access: u32, flags: u32) -> io::Result<File> {
        // SAFETY: `wide` is NUL-terminated UTF-16 valid for this call, security attributes and
        // template handle are null for `OPEN_EXISTING`, and the returned handle is validated
        // before transferring unique ownership to `File`.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                desired_access,
                FILE_SHARE_ALL,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        if is_invalid_handle(handle) {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a newly opened valid Win32 handle returned by `CreateFileW`,
        // transferred uniquely to `File` which closes it on drop.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    fn volume_supports_acls(handle: *mut c_void) -> Option<bool> {
        let mut fs_flags: u32 = 0;
        // SAFETY: `handle` is an open file or directory handle valid for this call;
        // all unused output string/number pointers are null and `fs_flags` is writable.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut fs_flags,
                ptr::null_mut(),
                0,
            )
        };
        if ok != 0 {
            Some((fs_flags & FILE_PERSISTENT_ACLS) != 0)
        } else {
            None
        }
    }

    fn warn_non_acl_filesystem(os_error: Option<u32>) {
        match os_error {
            Some(code) => tracing::warn!(
                win32_error = code,
                "filesystem does not support persistent Windows ACLs; skipping owner-only DACL"
            ),
            None => tracing::warn!(
                "filesystem does not support persistent Windows ACLs; skipping owner-only DACL"
            ),
        }
    }

    fn warn_if_handle_volume_lacks_acls(handle: *mut c_void) {
        if volume_supports_acls(handle) == Some(false) {
            warn_non_acl_filesystem(None);
        }
    }

    fn verify_handle_target(handle: *mut c_void, path: &Path, expect_dir: bool) -> io::Result<()> {
        let mut info = FileAttributeTagInfo::default();
        // SAFETY: `handle` is an open handle valid for this call and `info` is a properly
        // aligned writable `FileAttributeTagInfo` matching `FILE_ATTRIBUTE_TAG_INFO_CLASS`.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FILE_ATTRIBUTE_TAG_INFO_CLASS,
                (&raw mut info).cast(),
                size_of::<FileAttributeTagInfo>() as u32,
            )
        };
        if ok != 0 {
            if is_name_surrogate_reparse_point(info.file_attributes, info.reparse_tag) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to harden symlink or reparse point: {}",
                        path.display()
                    ),
                ));
            }
            let is_dir = (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
            if is_dir != expect_dir {
                let kind = if expect_dir {
                    "directory"
                } else {
                    "regular file"
                };
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to harden non-{kind}: {}", path.display()),
                ));
            }
            return Ok(());
        }

        let err = io::Error::last_os_error();
        let raw_code = err.raw_os_error().and_then(|c| u32::try_from(c).ok());
        if raw_code.is_some_and(is_non_acl_filesystem_error) {
            let meta = std::fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || meta.is_dir() != expect_dir {
                let kind = if expect_dir {
                    "directory"
                } else {
                    "regular file"
                };
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to harden non-{kind}: {}", path.display()),
                ));
            }
            return Ok(());
        }
        Err(err)
    }

    /// Probes an existing path with attribute-only access (without following reparse points)
    /// to detect non-regular targets when a write-mode `CreateFileW` returned `PermissionDenied`.
    fn classify_non_regular_target_error(
        wide: &[u16],
        path: &Path,
        expect_dir: bool,
    ) -> Option<io::Error> {
        let probe = open_existing_raw(wide, FILE_READ_ATTRIBUTES, ACL_OPEN_FLAGS).ok()?;
        match verify_handle_target(probe.as_raw_handle(), path, expect_dir) {
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => Some(err),
            _ => None,
        }
    }

    fn harden_handle(handle: *mut c_void, kind: AclTargetKind) -> io::Result<()> {
        if volume_supports_acls(handle) == Some(false) {
            warn_non_acl_filesystem(None);
            return Ok(());
        }

        let acl = OwnerOnlyAcl::new(kind)?;
        // SAFETY: `handle` is an open non-reparse-point handle with `WRITE_DAC` valid for
        // the duration of this call; `acl.as_ptr()` points to a valid initialized `ACL`;
        // owner/group/SACL pointers are null as required when only
        // `DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION` is specified.
        let status = unsafe {
            SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                acl.as_ptr(),
                ptr::null_mut(),
            )
        };
        if status == ERROR_SUCCESS {
            return Ok(());
        }
        if is_non_acl_filesystem_error(status) {
            warn_non_acl_filesystem(Some(status));
            return Ok(());
        }
        Err(io::Error::from_raw_os_error(status as i32))
    }

    fn open_for_acl_update(path: &Path, expect_dir: bool) -> io::Result<Option<File>> {
        let wide = encode_windows_path(path)?;
        // Always pass FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS so directories,
        // directory symlinks, and NTFS junctions open without following and are cleanly rejected
        // by verify_handle_target with InvalidInput instead of failing with ERROR_ACCESS_DENIED.
        match open_existing_raw(
            &wide,
            WRITE_DAC | READ_CONTROL | FILE_READ_ATTRIBUTES,
            ACL_OPEN_FLAGS,
        ) {
            Ok(file) => Ok(Some(file)),
            Err(err) => {
                // On some non-ACL filesystems or redirectors, requesting WRITE_DAC can fail
                // before SetSecurityInfo is reached. Probe without WRITE_DAC so we only
                // downgrade to a warning when the volume explicitly lacks FILE_PERSISTENT_ACLS.
                let probe = open_existing_raw(&wide, FILE_READ_ATTRIBUTES, ACL_OPEN_FLAGS)
                    .or_else(|_| open_existing_raw(&wide, 0, ACL_OPEN_FLAGS));
                if let Ok(probe) = probe {
                    if let Err(invalid) =
                        verify_handle_target(probe.as_raw_handle(), path, expect_dir)
                        && invalid.kind() == io::ErrorKind::InvalidInput
                    {
                        return Err(invalid);
                    }
                    if volume_supports_acls(probe.as_raw_handle()) == Some(false) {
                        let code = err.raw_os_error().and_then(|c| u32::try_from(c).ok());
                        warn_non_acl_filesystem(code);
                        return Ok(None);
                    }
                }
                Err(err)
            }
        }
    }

    fn harden_existing_target(path: &Path, kind: AclTargetKind) -> io::Result<()> {
        let is_dir = matches!(kind, AclTargetKind::Directory);
        let Some(handle_file) = open_for_acl_update(path, is_dir)? else {
            return Ok(());
        };
        let handle = handle_file.as_raw_handle();
        verify_handle_target(handle, path, is_dir)?;
        harden_handle(handle, kind)
    }

    /// Creates a single new directory with a protected owner-only DACL (`current user + SYSTEM`,
    /// `(OI)(CI)`). Fails if the directory already exists or its parent is missing.
    pub fn create_private_dir(path: &Path) -> io::Result<()> {
        let wide = encode_windows_path(path)?;
        let acl = OwnerOnlyAcl::new(AclTargetKind::Directory)?;
        let created = acl.with_security_attributes(|sa| {
            // SAFETY: `wide` is NUL-terminated UTF-16 valid for this call, and `sa` points
            // to a stack-local protected `SECURITY_DESCRIPTOR` referencing `acl`.
            unsafe { CreateDirectoryW(wide.as_ptr(), sa) }
        })?;
        if created == 0 {
            let err = io::Error::last_os_error();
            let raw_code = err.raw_os_error().and_then(|c| u32::try_from(c).ok());
            if let Some(code) = raw_code
                && is_non_acl_filesystem_error(code)
            {
                // Some non-ACL network/virtual filesystems reject a non-null SECURITY_DESCRIPTOR
                // at creation time; retry once with default security attributes and warn.
                // SAFETY: `wide` is NUL-terminated UTF-16 valid for this call; security attributes
                // pointer is null.
                if unsafe { CreateDirectoryW(wide.as_ptr(), ptr::null()) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                warn_non_acl_filesystem(Some(code));
                return Ok(());
            }
            return Err(err);
        }
        if let Ok(dir_handle) = open_existing_raw(&wide, 0, ACL_OPEN_FLAGS) {
            warn_if_handle_volume_lacks_acls(dir_handle.as_raw_handle());
        }
        Ok(())
    }

    /// Recursively creates missing directories along `path` with protected owner-only DACLs,
    /// leaving any already-existing ancestor directory's DACL unchanged.
    pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
        if path.as_os_str().is_empty() || path.is_dir() {
            return Ok(());
        }
        match create_private_dir(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = path.parent() else {
                    return Err(err);
                };
                if parent == path || parent.as_os_str().is_empty() {
                    return Err(err);
                }
                create_private_dir_all(parent)?;
                match create_private_dir(path) {
                    Ok(()) => Ok(()),
                    Err(e2) if e2.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
                    Err(e2) => Err(e2),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Applies a protected owner-only DACL (`current user + SYSTEM`, `(OI)(CI)`) to an
    /// existing non-symlink directory, warning gracefully on non-ACL filesystems.
    pub fn harden_private_dir(path: &Path) -> io::Result<()> {
        harden_existing_target(path, AclTargetKind::Directory)
    }

    /// Applies a protected owner-only DACL (`current user + SYSTEM`) to an existing
    /// non-symlink regular file, warning gracefully on non-ACL filesystems.
    pub fn harden_private_file(path: &Path) -> io::Result<()> {
        harden_existing_target(path, AclTargetKind::File)
    }

    fn create_new_private_file_with_access(wide: &[u16], desired_access: u32) -> io::Result<File> {
        let acl = OwnerOnlyAcl::new(AclTargetKind::File)?;
        let handle = acl.with_security_attributes(|sa| {
            // SAFETY: `wide` is NUL-terminated UTF-16 valid for this call, `sa` points to a
            // stack-local protected `SECURITY_DESCRIPTOR` referencing `acl`, and `hTemplateFile`
            // is null.
            unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    desired_access,
                    FILE_SHARE_ALL,
                    sa,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                    ptr::null_mut(),
                )
            }
        })?;
        if is_invalid_handle(handle) {
            let err = io::Error::last_os_error();
            let raw_code = err.raw_os_error().and_then(|c| u32::try_from(c).ok());
            if let Some(code) = raw_code
                && is_non_acl_filesystem_error(code)
            {
                // Some non-ACL network/virtual filesystems reject a non-null SECURITY_DESCRIPTOR
                // at creation time; retry once with default security attributes and warn.
                // SAFETY: `wide` is NUL-terminated UTF-16 valid for this call; security attributes
                // and template handle are null.
                let fallback = unsafe {
                    CreateFileW(
                        wide.as_ptr(),
                        desired_access,
                        FILE_SHARE_ALL,
                        ptr::null(),
                        CREATE_NEW,
                        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                        ptr::null_mut(),
                    )
                };
                if is_invalid_handle(fallback) {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: `fallback` is a valid newly created handle returned by `CreateFileW`,
                // transferred uniquely to `File` which closes it on drop.
                let file = unsafe { File::from_raw_handle(fallback) };
                warn_non_acl_filesystem(Some(code));
                return Ok(file);
            }
            return Err(err);
        }
        // SAFETY: `handle` is a newly created valid file handle returned by `CreateFileW`,
        // transferred uniquely to `File` which closes it on drop.
        let file = unsafe { File::from_raw_handle(handle) };
        warn_if_handle_volume_lacks_acls(file.as_raw_handle());
        Ok(file)
    }

    enum ExistingHandleAclAction {
        Harden,
        NonAclWarning(Option<u32>),
    }

    fn open_existing_private_file_with_access(
        wide: &[u16],
        path: &Path,
        desired_access: u32,
    ) -> io::Result<File> {
        // Single-handle flow: open ONCE with OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT |
        // FILE_FLAG_BACKUP_SEMANTICS, and desired_access | WRITE_DAC | READ_CONTROL so target
        // validation, DACL hardening, and caller I/O all act on the exact same handle with zero
        // path-reopen TOCTOU window.
        let (file, acl_action) = match open_existing_raw(
            wide,
            desired_access | FILE_READ_ATTRIBUTES | WRITE_DAC | READ_CONTROL,
            ACL_OPEN_FLAGS,
        ) {
            Ok(file) => (file, ExistingHandleAclAction::Harden),
            Err(err) => {
                // Probe without WRITE_DAC so we reject symlinks/directories with InvalidInput
                // and only fall back to opening without WRITE_DAC when the volume explicitly
                // lacks FILE_PERSISTENT_ACLS.
                let probe = open_existing_raw(wide, FILE_READ_ATTRIBUTES, ACL_OPEN_FLAGS)
                    .or_else(|_| open_existing_raw(wide, 0, ACL_OPEN_FLAGS));
                if let Ok(probe) = probe {
                    if let Err(invalid) = verify_handle_target(probe.as_raw_handle(), path, false)
                        && invalid.kind() == io::ErrorKind::InvalidInput
                    {
                        return Err(invalid);
                    }
                    if volume_supports_acls(probe.as_raw_handle()) == Some(false) {
                        let code = err.raw_os_error().and_then(|c| u32::try_from(c).ok());
                        let fallback = open_existing_raw(
                            wide,
                            desired_access | FILE_READ_ATTRIBUTES,
                            ACL_OPEN_FLAGS,
                        )?;
                        // Re-confirm on the returned handle itself that the volume lacks ACLs,
                        // preventing any cross-mount replacement from bypassing DACL enforcement.
                        if volume_supports_acls(fallback.as_raw_handle()) != Some(false) {
                            return Err(err);
                        }
                        (fallback, ExistingHandleAclAction::NonAclWarning(code))
                    } else {
                        return Err(err);
                    }
                } else {
                    return Err(err);
                }
            }
        };

        let handle = file.as_raw_handle();
        verify_handle_target(handle, path, false)?;
        match acl_action {
            ExistingHandleAclAction::Harden => harden_handle(handle, AclTargetKind::File)?,
            ExistingHandleAclAction::NonAclWarning(code) => warn_non_acl_filesystem(code),
        }
        Ok(file)
    }

    fn open_or_create_private_file_with_access(
        path: &Path,
        desired_access: u32,
    ) -> io::Result<File> {
        let wide = encode_windows_path(path)?;
        for _ in 0..3 {
            match create_new_private_file_with_access(&wide, desired_access) {
                Ok(file) => return Ok(file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    match open_existing_private_file_with_access(&wide, path, desired_access) {
                        Ok(file) => return Ok(file),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    if let Some(invalid) = classify_non_regular_target_error(&wide, path, false) {
                        return Err(invalid);
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("could not open or create private file: {}", path.display()),
        ))
    }

    /// Atomically creates a brand-new exclusive file (`CREATE_NEW`) with a protected
    /// owner-only DACL (`current user + SYSTEM`).
    pub fn create_new_private_file(path: &Path, read: bool) -> io::Result<File> {
        let wide = encode_windows_path(path)?;
        let desired_access = if read {
            GENERIC_READ | GENERIC_WRITE
        } else {
            GENERIC_WRITE | FILE_READ_ATTRIBUTES
        };
        create_new_private_file_with_access(&wide, desired_access)
    }

    /// Opens an existing regular file without following symlinks, applies a protected
    /// owner-only DACL on that exact handle, and returns the handle directly.
    pub(crate) fn open_existing_private_file(path: &Path, read: bool) -> io::Result<File> {
        let wide = encode_windows_path(path)?;
        let desired_access = if read {
            GENERIC_READ | GENERIC_WRITE
        } else {
            GENERIC_WRITE | FILE_READ_ATTRIBUTES
        };
        open_existing_private_file_with_access(&wide, path, desired_access)
    }

    /// Opens an existing regular file or atomically creates a new one, ensuring the file
    /// carries a protected owner-only DACL and rejecting symlinks or non-regular files.
    pub fn open_or_create_private_file(path: &Path, read: bool) -> io::Result<File> {
        let desired_access = if read {
            GENERIC_READ | GENERIC_WRITE
        } else {
            GENERIC_WRITE | FILE_READ_ATTRIBUTES
        };
        open_or_create_private_file_with_access(path, desired_access)
    }

    /// Opens an existing regular file for appending or creates a new one with a protected
    /// owner-only DACL, rejecting symlinks or non-regular files.
    pub fn open_or_create_private_file_append(path: &Path) -> io::Result<File> {
        open_or_create_private_file_with_access(path, APPEND_FILE_ACCESS)
    }

    /// Reads the live Windows DACL of `path` (file or directory) without following symlinks.
    pub fn inspect_path_dacl(path: &Path) -> io::Result<WindowsDaclSnapshot> {
        let wide = encode_windows_path(path)?;
        let file = open_existing_raw(&wide, READ_CONTROL, ACL_OPEN_FLAGS)?;

        let mut dacl: *mut c_void = ptr::null_mut();
        let mut sd: *mut c_void = ptr::null_mut();
        // SAFETY: `file.as_raw_handle()` is a valid handle with `READ_CONTROL`; `dacl` and
        // `sd` are valid out-pointers; `sd` is immediately wrapped in `LocalMemGuard`.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut dacl,
                ptr::null_mut(),
                &raw mut sd,
            )
        };
        let _sd_guard = LocalMemGuard(sd);
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        if sd.is_null() {
            return Err(io::Error::other(
                "GetSecurityInfo succeeded without returning a security descriptor",
            ));
        }

        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        // SAFETY: `sd` is a valid security descriptor owned by `_sd_guard` for this call.
        if unsafe { GetSecurityDescriptorControl(sd, &raw mut control, &raw mut revision) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let is_protected = (control & SE_DACL_PROTECTED) != 0;

        if dacl.is_null() {
            // A NULL DACL grants unrestricted access to Everyone.
            return Ok(WindowsDaclSnapshot {
                is_protected,
                has_inherited_aces: false,
                has_current_user_full_control: false,
                has_system_full_control: false,
                has_unexpected_trustees: true,
                has_builtin_users_ace: false,
                has_everyone_ace: true,
                has_authenticated_users_ace: false,
                all_aces_inheritable: false,
                ace_count: 0,
            });
        }

        let mut size_info = AclSizeInformation::default();
        // SAFETY: `dacl` points inside `sd` (alive via `_sd_guard`) and `size_info` matches
        // `ACL_SIZE_INFORMATION_CLASS`.
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut size_info).cast(),
                size_of::<AclSizeInformation>() as u32,
                ACL_SIZE_INFORMATION_CLASS,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        let current_user = current_user_sid()?;
        let system = local_system_sid()?;
        let users = build_well_known_sid(WIN_BUILTIN_USERS_SID)?;
        let everyone = build_well_known_sid(WIN_WORLD_SID)?;
        let auth_users = build_well_known_sid(WIN_AUTHENTICATED_USER_SID)?;

        let mut snapshot = WindowsDaclSnapshot {
            is_protected,
            has_inherited_aces: false,
            has_current_user_full_control: false,
            has_system_full_control: false,
            has_unexpected_trustees: false,
            has_builtin_users_ace: false,
            has_everyone_ace: false,
            has_authenticated_users_ace: false,
            all_aces_inheritable: size_info.ace_count > 0,
            ace_count: size_info.ace_count,
        };

        let required_inherit = (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE) as u8;
        let sid_offset = offset_of!(AccessAllowedAce, sid_start);
        let min_ace_bytes = size_of::<AccessAllowedAce>().max(sid_offset + MIN_SID_BYTES);

        for index in 0..size_info.ace_count {
            let mut ace_ptr: *mut c_void = ptr::null_mut();
            // SAFETY: `dacl` is a valid ACL owned by `_sd_guard` and `index < ace_count`.
            if unsafe { GetAce(dacl, index, &raw mut ace_ptr) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if ace_ptr.is_null() {
                return Err(io::Error::other("GetAce returned null pointer"));
            }

            // SAFETY: `ace_ptr` points to a valid ACE inside `dacl` beginning with `AceHeader`.
            let header = unsafe { ptr::read_unaligned(ace_ptr.cast::<AceHeader>()) };
            if (header.ace_flags & INHERITED_ACE) != 0 {
                snapshot.has_inherited_aces = true;
            }
            if (header.ace_flags & required_inherit) != required_inherit {
                snapshot.all_aces_inheritable = false;
            }

            if header.ace_type != ACCESS_ALLOWED_ACE_TYPE
                || usize::from(header.ace_size) < min_ace_bytes
            {
                snapshot.has_unexpected_trustees = true;
                continue;
            }

            // SAFETY: `header.ace_type == ACCESS_ALLOWED_ACE_TYPE` and `ace_size` is verified
            // to be at least `min_ace_bytes` (covering `AccessAllowedAce` and the SID header).
            let ace = unsafe { ptr::read_unaligned(ace_ptr.cast::<AccessAllowedAce>()) };
            // SAFETY: `sid_offset` is the exact offset of `SidStart` within `AccessAllowedAce`,
            // which lies inside the ACE bounds checked above.
            let ace_sid: *const c_void = unsafe { ace_ptr.cast::<u8>().add(sid_offset).cast() };
            // SAFETY: `ace_sid` points to at least `MIN_SID_BYTES` of the embedded SID inside
            // `_sd_guard`.
            if unsafe { IsValidSid(ace_sid) } == 0 {
                snapshot.has_unexpected_trustees = true;
                continue;
            }
            // SAFETY: `ace_sid` passed `IsValidSid` above and lives inside `_sd_guard`.
            let ace_sid_len =
                usize::try_from(unsafe { GetLengthSid(ace_sid) }).unwrap_or(usize::MAX);
            if ace_sid_len == 0 || ace_sid_len > usize::from(header.ace_size) - sid_offset {
                snapshot.has_unexpected_trustees = true;
                continue;
            }

            // SAFETY: Both SID pointers are validated, in-bounds, and alive for each comparison.
            let is_user = unsafe { EqualSid(ace_sid, current_user.as_ptr()) } != 0;
            // SAFETY: Both SID pointers are validated, in-bounds, and alive for each comparison.
            let is_system = unsafe { EqualSid(ace_sid, system.as_ptr()) } != 0;
            // SAFETY: Both SID pointers are validated, in-bounds, and alive for each comparison.
            let is_users = unsafe { EqualSid(ace_sid, users.as_ptr()) } != 0;
            // SAFETY: Both SID pointers are validated, in-bounds, and alive for each comparison.
            let is_everyone = unsafe { EqualSid(ace_sid, everyone.as_ptr()) } != 0;
            // SAFETY: Both SID pointers are validated, in-bounds, and alive for each comparison.
            let is_auth_users = unsafe { EqualSid(ace_sid, auth_users.as_ptr()) } != 0;

            if is_user && (ace.mask & FILE_ALL_ACCESS) == FILE_ALL_ACCESS {
                snapshot.has_current_user_full_control = true;
            }
            if is_system && (ace.mask & FILE_ALL_ACCESS) == FILE_ALL_ACCESS {
                snapshot.has_system_full_control = true;
            }
            if is_users {
                snapshot.has_builtin_users_ace = true;
            }
            if is_everyone {
                snapshot.has_everyone_ace = true;
            }
            if is_auth_users {
                snapshot.has_authenticated_users_ace = true;
            }
            if !is_user && !is_system {
                snapshot.has_unexpected_trustees = true;
            }
        }

        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_acl_filesystem_error_codes_match_only_unsupported_fs_errors() {
        assert!(is_non_acl_filesystem_error(ERROR_INVALID_FUNCTION));
        assert!(is_non_acl_filesystem_error(ERROR_NOT_SUPPORTED));
        assert!(is_non_acl_filesystem_error(ERROR_CALL_NOT_IMPLEMENTED));
        // Real security/permission/corruption errors must never be silently swallowed.
        assert!(!is_non_acl_filesystem_error(0));
        assert!(!is_non_acl_filesystem_error(5)); // ERROR_ACCESS_DENIED
        assert!(!is_non_acl_filesystem_error(87)); // ERROR_INVALID_PARAMETER
        assert!(!is_non_acl_filesystem_error(1336)); // ERROR_INVALID_ACL
        assert!(!is_non_acl_filesystem_error(1337)); // ERROR_INVALID_SID
        assert!(!is_non_acl_filesystem_error(1338)); // ERROR_INVALID_SECURITY_DESCR
    }

    #[test]
    fn name_surrogate_reparse_detection_blocks_links_and_allows_cloud_placeholders() {
        const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
        const IO_REPARSE_TAG_ONEDRIVE: u32 = 0x8000_0021;
        const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
        const IO_REPARSE_TAG_PROJFS: u32 = 0x9000_001C;

        assert!(is_name_surrogate_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_SYMLINK
        ));
        assert!(is_name_surrogate_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT | 0x10,
            IO_REPARSE_TAG_MOUNT_POINT
        ));
        // Cloud / OneDrive / ProjFS placeholders are not symlinks or junctions.
        assert!(!is_name_surrogate_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_ONEDRIVE
        ));
        assert!(!is_name_surrogate_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_CLOUD
        ));
        assert!(!is_name_surrogate_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_PROJFS
        ));
        // Regular files without the reparse attribute are never flagged.
        assert!(!is_name_surrogate_reparse_point(
            0x80,
            IO_REPARSE_TAG_SYMLINK
        ));
    }

    #[test]
    fn owner_only_acl_byte_len_computes_exact_aligned_sizes_and_rejects_invalid() {
        // Typical user SID (28 bytes: S-1-5-21-a-b-c-rid) + SYSTEM SID (12 bytes: S-1-5-18):
        // ACL header (8) + (8 + 28) + (8 + 12) = 8 + 36 + 20 = 64 bytes.
        assert_eq!(owner_only_acl_byte_len(&[28, 12]), Some(64));
        // Single SID when running as SYSTEM (12 bytes): 8 + (8 + 12) = 28 bytes.
        assert_eq!(owner_only_acl_byte_len(&[12]), Some(28));
        // Unaligned SID length rounds each ACE up to a 4-byte boundary.
        assert_eq!(owner_only_acl_byte_len(&[13]), Some(8 + 24));
        // Zero-length SID or u16 overflow rejected.
        assert_eq!(owner_only_acl_byte_len(&[0]), None);
        assert_eq!(owner_only_acl_byte_len(&[28, 0]), None);
        assert_eq!(owner_only_acl_byte_len(&[usize::MAX]), None);
        assert_eq!(owner_only_acl_byte_len(&[70_000]), None);
    }

    #[test]
    fn extended_length_windows_path_preserves_verbatim_and_converts_drive_and_unc() {
        assert_eq!(
            to_extended_length_windows_path(r"C:\Users\Alice\shale\shale.db"),
            r"\\?\C:\Users\Alice\shale\shale.db"
        );
        assert_eq!(
            to_extended_length_windows_path("D:/shared/dir/backup.db"),
            r"\\?\D:\shared\dir\backup.db"
        );
        assert_eq!(
            to_extended_length_windows_path(r"\\server\share\exports\chat.md"),
            r"\\?\UNC\server\share\exports\chat.md"
        );
        assert_eq!(
            to_extended_length_windows_path(r"\\?\C:\already\verbatim"),
            r"\\?\C:\already\verbatim"
        );
        assert_eq!(
            to_extended_length_windows_path(r"\\.\pipe\shale"),
            r"\\.\pipe\shale"
        );

        // Unpaired UTF-16 surrogates are preserved losslessly without UTF-8 conversion.
        let mut raw_wtf16: Vec<u16> = r"C:\dir\".encode_utf16().collect();
        raw_wtf16.push(0xD800);
        let extended = to_extended_length_windows_path_utf16(&raw_wtf16);
        let expected_prefix: Vec<u16> = r"\\?\C:\dir\".encode_utf16().collect();
        assert!(extended.starts_with(&expected_prefix));
        assert_eq!(extended.last().copied(), Some(0xD800));
    }

    #[test]
    fn select_windows_path_upgrades_short_relative_path_when_resolved_exceeds_threshold() {
        let long_cwd = format!(r"C:\{}\dir", "a".repeat(235));
        let resolved_long = format!(r"{long_cwd}\sub\shale.db");
        assert!(resolved_long.encode_utf16().count() + 1 >= WINDOWS_EXTENDED_PATH_THRESHOLD);

        // Short relative path whose resolved absolute path crosses 248 UTF-16 code units.
        let selected =
            select_windows_path_utf16(r"sub\shale.db".encode_utf16().collect(), false, || {
                Ok(resolved_long.encode_utf16().collect())
            })
            .unwrap();
        assert_eq!(
            String::from_utf16_lossy(&selected),
            format!(r"\\?\{resolved_long}")
        );

        // Short relative path inside a short CWD stays untouched.
        let selected_short =
            select_windows_path_utf16(r"sub\shale.db".encode_utf16().collect(), false, || {
                Ok(r"C:\tmp\sub\shale.db".encode_utf16().collect())
            })
            .unwrap();
        assert_eq!(String::from_utf16_lossy(&selected_short), r"sub\shale.db");

        // Short absolute path stays untouched without invoking the resolver.
        let selected_abs =
            select_windows_path_utf16(r"C:\tmp\shale.db".encode_utf16().collect(), true, || {
                panic!("short absolute path must not require resolution")
            })
            .unwrap();
        assert_eq!(String::from_utf16_lossy(&selected_abs), r"C:\tmp\shale.db");

        // Already-verbatim long path stays untouched without invoking the resolver.
        let verbatim_long = format!(r"\\?\{resolved_long}");
        let selected_verbatim =
            select_windows_path_utf16(verbatim_long.encode_utf16().collect(), true, || {
                panic!("verbatim path must not require resolution")
            })
            .unwrap();
        assert_eq!(String::from_utf16_lossy(&selected_verbatim), verbatim_long);
    }

    #[cfg(windows)]
    #[test]
    fn windows_acl_helpers_create_and_harden_files_and_dirs() {
        use std::io::{Read as _, Write as _};

        let root = tempfile::tempdir().unwrap();
        let broad = root.path().join("broad");
        std::fs::create_dir(&broad).unwrap();
        let output = std::process::Command::new("icacls")
            .arg(&broad)
            .arg("/grant")
            .arg("*S-1-5-32-545:(OI)(CI)F")
            .arg("/grant")
            .arg("*S-1-1-0:(OI)(CI)R")
            .output()
            .unwrap();
        assert!(output.status.success());

        let nested = broad.join("a").join("b");
        create_private_dir_all(&nested).unwrap();
        // Existing broad ancestor is untouched; newly created children are protected.
        assert!(inspect_path_dacl(&broad).unwrap().has_builtin_users_ace);
        for dir in [broad.join("a"), nested.clone()] {
            let dacl = inspect_path_dacl(&dir).unwrap();
            assert!(dacl.is_protected && !dacl.has_inherited_aces, "{dacl:?}");
            assert!(!dacl.has_builtin_users_ace && !dacl.has_everyone_ace);
            assert!(!dacl.has_unexpected_trustees);
            assert!(dacl.has_current_user_full_control && dacl.has_system_full_control);
            assert!(dacl.all_aces_inheritable);
        }

        // open_or_create_private_file_append creates and appends privately in broad dir,
        // and re-hardens an existing permissive file in place on a single handle.
        let log_path = broad.join("shale.log");
        {
            let mut log = open_or_create_private_file_append(&log_path).unwrap();
            log.write_all(b"line1\n").unwrap();
        }
        let grant_log = std::process::Command::new("icacls")
            .arg(&log_path)
            .arg("/grant")
            .arg("*S-1-5-32-545:M")
            .output()
            .unwrap();
        assert!(grant_log.status.success());
        assert!(inspect_path_dacl(&log_path).unwrap().has_builtin_users_ace);
        {
            let mut log = open_or_create_private_file_append(&log_path).unwrap();
            assert!(log.metadata().unwrap().len() == 6);
            log.write_all(b"line2\n").unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "line1\nline2\n"
        );
        let log_dacl = inspect_path_dacl(&log_path).unwrap();
        assert!(log_dacl.is_protected && !log_dacl.has_inherited_aces);
        assert!(!log_dacl.has_builtin_users_ace && !log_dacl.has_everyone_ace);
        assert!(!log_dacl.has_unexpected_trustees);
        assert!(log_dacl.has_current_user_full_control && log_dacl.has_system_full_control);

        // open_or_create_private_file (read=true and read=false) hardens an existing broad file
        // on a single handle while preserving read/write/truncate/lock semantics.
        let rw_path = broad.join("state.lock");
        std::fs::write(&rw_path, b"seed").unwrap();
        assert!(inspect_path_dacl(&rw_path).unwrap().has_builtin_users_ace);
        {
            let mut file = open_or_create_private_file(&rw_path, true).unwrap();
            file.try_lock().unwrap();
            let mut buf = String::new();
            file.read_to_string(&mut buf).unwrap();
            assert_eq!(buf, "seed");
        }
        let rw_dacl = inspect_path_dacl(&rw_path).unwrap();
        assert!(rw_dacl.is_protected && !rw_dacl.has_builtin_users_ace);
        assert!(!rw_dacl.has_unexpected_trustees);

        let w_path = broad.join("direct.txt");
        std::fs::write(&w_path, b"old-longer-content").unwrap();
        assert!(inspect_path_dacl(&w_path).unwrap().has_builtin_users_ace);
        {
            let mut file = open_or_create_private_file(&w_path, false).unwrap();
            file.set_len(0).unwrap();
            file.write_all(b"new").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&w_path).unwrap(), "new");
        let w_dacl = inspect_path_dacl(&w_path).unwrap();
        assert!(w_dacl.is_protected && !w_dacl.has_builtin_users_ace);
        assert!(!w_dacl.has_unexpected_trustees);

        // Directory hardening rejects regular files, and file helpers reject directories.
        assert_eq!(
            harden_private_dir(&log_path).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            harden_private_file(&nested).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            open_or_create_private_file(&nested, false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            open_or_create_private_file(&nested, true)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            open_or_create_private_file_append(&nested)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        // NTFS directory junctions (which require no elevation) are rejected without following
        // and without modifying the target directory's DACL.
        let junction_target = broad.join("junction_target");
        std::fs::create_dir(&junction_target).unwrap();
        let junction = broad.join("junction_link");
        let mklink = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&junction_target)
            .output()
            .unwrap();
        assert!(
            mklink.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&mklink.stderr)
        );
        assert_eq!(
            harden_private_dir(&junction).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            harden_private_file(&junction).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            open_or_create_private_file(&junction, false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            open_or_create_private_file_append(&junction)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(
            inspect_path_dacl(&junction_target)
                .unwrap()
                .has_builtin_users_ace,
            "junction target DACL must remain untouched"
        );

        // File symlinks (when permitted by the host) are rejected without following or overwriting.
        let link_target = broad.join("symlink_target.txt");
        std::fs::write(&link_target, b"victim").unwrap();
        let file_link = broad.join("file_symlink.txt");
        if std::os::windows::fs::symlink_file(&link_target, &file_link).is_ok() {
            assert_eq!(
                harden_private_file(&file_link).unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(
                open_or_create_private_file(&file_link, false)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(
                open_or_create_private_file_append(&file_link)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(std::fs::read_to_string(&link_target).unwrap(), "victim");
            assert!(
                inspect_path_dacl(&link_target)
                    .unwrap()
                    .has_builtin_users_ace,
                "symlink target DACL must remain untouched"
            );
        }
    }
}

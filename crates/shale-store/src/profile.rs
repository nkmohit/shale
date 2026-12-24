//! What Windows does with a user's local files at sign-out.

/// Whether files in the local data directory outlive the Windows session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileStorage {
    /// An ordinary profile. Both `AppData` directories stay on this computer.
    KeepsLocalFiles,
    /// A roaming, mandatory or temporary profile. Windows can delete the local
    /// directory at sign-out, and only the roaming one is saved elsewhere.
    #[cfg_attr(not(windows), allow(dead_code, reason = "only Windows reports it"))]
    MayDeleteLocalFiles,
}

/// Asks Windows about the current user's profile. If it does not answer, the
/// local directory is assumed not to be safe.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "the standard library does not offer `GetProfileType`"
)]
pub(crate) fn profile_storage() -> ProfileStorage {
    #[link(name = "userenv")]
    unsafe extern "system" {
        fn GetProfileType(flags: *mut u32) -> i32;
    }

    let mut flags = 0_u32;
    // SAFETY: `flags` is a valid, writable u32 for the duration of the call.
    let answered = unsafe { GetProfileType(&mut flags) } != 0;
    // Zero means a local profile. Every flag (temporary, roaming, mandatory,
    // roaming from another computer) names one that Windows may remove.
    if answered && flags == 0 {
        ProfileStorage::KeepsLocalFiles
    } else {
        ProfileStorage::MayDeleteLocalFiles
    }
}

/// Other systems have a single per-user data directory and never remove it.
#[cfg(not(windows))]
pub(crate) fn profile_storage() -> ProfileStorage {
    ProfileStorage::KeepsLocalFiles
}

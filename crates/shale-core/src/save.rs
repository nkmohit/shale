//! What the user allowed when a dialog returned a file to save to.
//!
//! A dialog's answer is about the file that existed at that moment. The write comes later, and
//! until then another Shale window or another program can put a different file there.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Identifies the exact file that existed at a path when Shale looked.
///
/// Two equal values mean that nobody has replaced or changed the file in between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    /// The volume and the number of the file on it. `None` if the system does not report them.
    pub file_id: Option<(u64, u64)>,
    pub size: u64,
    /// Time of the last change to the contents.
    pub modified: Option<SystemTime>,
}

/// What a save may do if a file already exists at the chosen path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavePermission {
    /// The user agreed to no replacement, because the name was free or because Shale does not
    /// know. The save may only create a new file.
    #[default]
    CreateOnly,
    /// The user agreed to replace this one file. Any other file at the path is kept.
    Replace(FileIdentity),
    /// The user wants to keep an existing file and save under the next free name.
    KeepBoth,
}

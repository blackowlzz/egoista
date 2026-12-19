//! Path guards the desktop applies to what a window hands it: project files, folders to
//! reveal, dropped folders, pasted files and images a chat shows.

mod dropped_folder_paths;
mod pasted_file;
mod project_file_path;
mod reveal_path;
mod viewed_image_path;

pub use dropped_folder_paths::{MAX_DROPPED_PROJECT_PATHS, dropped_folder_paths};
pub use pasted_file::{MAX_PASTED_FILE_BYTES, PastedFile, PastedPayload, pasted_file, save_pasted_file};
pub use project_file_path::project_file_path;
pub use reveal_path::revealable_path;
pub use viewed_image_path::{PickedImagePaths, viewed_image_path};

/// Why a path was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PathError(pub String);

impl PathError {
    pub(crate) fn new(message: &str) -> Self {
        PathError(message.to_owned())
    }
}

/// `~` and `~/…` (or `~\…`) under the user's home folder.
pub(crate) fn expand_home_path(value: &str) -> String {
    if value == "~" {
        return crate::home_dir().to_string_lossy().into_owned();
    }
    if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        return crate::home_dir().join(rest).to_string_lossy().into_owned();
    }
    value.to_owned()
}

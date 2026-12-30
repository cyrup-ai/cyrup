//! The real path of a file, in the form other programs understand.
//!
//! On Windows `std::fs::canonicalize` answers `\\?\C:\work`, a form that `git` refuses to create a
//! worktree in and that never equals the `C:\work` another program reports. These answer `C:\work`
//! wherever that names the same file. On every other system they are the plain call.

use std::io;
use std::path::{Path, PathBuf};

/// [`std::fs::canonicalize`], without Windows' `\\?\` form.
///
/// # Errors
///
/// As [`std::fs::canonicalize`]: the path does not exist, or a part of it cannot be read.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// [`canonicalize`] off the async runtime's threads, as [`tokio::fs::canonicalize`] does it.
///
/// # Errors
///
/// As [`canonicalize`].
#[allow(clippy::disallowed_methods)] // The one place that may: its answer is simplified here.
pub async fn canonicalize_async(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let real = tokio::fs::canonicalize(path).await?;
    Ok(dunce::simplified(&real).to_path_buf())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn both_answer_the_same_path_without_the_verbatim_form() {
        let here = std::env::current_dir().unwrap();
        let real = canonicalize(&here).unwrap();
        assert!(real.is_absolute());
        assert!(!real.to_string_lossy().starts_with(r"\\?\"), "{real:?}");
        assert_eq!(canonicalize_async(&here).await.unwrap(), real);
    }

    #[tokio::test]
    async fn a_missing_path_is_an_error() {
        assert!(canonicalize("no-such-file-here").is_err());
        assert!(canonicalize_async("no-such-file-here").await.is_err());
    }
}

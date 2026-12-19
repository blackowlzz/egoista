//! How a provider CLI keeps one sign-in apart from another.
//!
//! Each account is a config folder of its own, selected by a variable the
//! vendor documents. An adapter that supports several accounts implements
//! [`AccountHomeSource`] and applies it to every process it starts for an
//! account; shared code hands it an account's folder and never names the
//! variable itself. The CLI writes its credentials into that folder. Nothing
//! here reads them.

use std::path::{Path, PathBuf};

use crate::platform::Env;

/// One CLI's per-account config folder convention.
pub trait AccountHomeSource: Send + Sync {
    /// The folder the default account uses: the CLI's own, as `environment`
    /// (this process's when `None`) selects it.
    fn default_home(&self, environment: Option<&Env>) -> PathBuf;

    /// The variables that point the CLI at `home`, to lay over the inherited
    /// environment (pass them as [`CliOptions::env`](crate::cli::CliOptions::env)).
    fn environment(&self, home: &Path) -> Env;

    /// Settings a new account's folder starts with, as paths relative to the
    /// default folder. Only non-secret configuration, never a sign-in or token.
    fn seed_files(&self) -> &[&str];

    /// Entries only a folder this CLI has used holds, relative to it. Checked
    /// for existence alone, never opened, to offer folders already on the
    /// machine as further accounts.
    fn markers(&self) -> &[&str] {
        &[]
    }
}

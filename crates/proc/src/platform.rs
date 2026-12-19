//! Platform identity, environment maps and Windows path arithmetic.
//!
//! Windows lookups (PATH × PATHEXT, npm shims, registry PATH) are plain string
//! work on `C:\...` paths. They live here as string functions rather than on
//! `std::path`, so the exact Windows behaviour is unit-tested on every host.

use std::collections::BTreeMap;

/// An environment as a child process receives it.
///
/// Ordered so lookups that must pick one of several spellings (`Path` and
/// `PATH` on Windows) are deterministic.
pub type Env = BTreeMap<String, String>;

/// The operating-system family a decision is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    /// Windows (`win32`).
    Windows,
    /// macOS (`darwin`).
    MacOs,
    /// Linux.
    Linux,
    /// Any other Unix.
    OtherUnix,
}

impl Platform {
    /// The platform this binary was built for.
    pub const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::OtherUnix
        }
    }

    /// Whether this is Windows.
    pub const fn is_windows(self) -> bool {
        matches!(self, Self::Windows)
    }

    /// The PATH list separator: `;` on Windows, `:` elsewhere.
    pub const fn path_delimiter(self) -> char {
        if self.is_windows() { ';' } else { ':' }
    }
}

/// This process's environment as an [`Env`]. Variables whose name or value is
/// not valid Unicode are skipped; they are still inherited by children, which
/// are never given a cleared environment unless the caller asks for one.
pub fn process_env() -> Env {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// The value of `name` in `env`, comparing names case-insensitively the way
/// Windows does. With several spellings the upper-case one (an explicit
/// override such as `PATH` over an inherited `Path`) wins, then the last one.
pub(crate) fn env_get_ci<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    if let Some(value) = env.get(&name.to_ascii_uppercase()) {
        return Some(value);
    }
    env.iter().rfind(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Whether `c` is whitespace as JavaScript's `\s` sees it.
pub(crate) fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `path.posix.join` for the few absolute folders built here.
pub(crate) fn posix_join(base: &str, parts: &[&str]) -> String {
    let mut joined = String::from(base);
    for part in parts {
        if !joined.ends_with('/') && !joined.is_empty() {
            joined.push('/');
        }
        joined.push_str(part);
    }
    // Collapse doubled separators, as path.posix.normalize would.
    let mut out = String::with_capacity(joined.len());
    let mut previous_slash = false;
    for c in joined.chars() {
        if c == '/' && previous_slash {
            continue;
        }
        previous_slash = c == '/';
        out.push(c);
    }
    out
}

/// `path.win32` string arithmetic.
pub mod win32 {
    fn is_sep(c: char) -> bool {
        c == '\\' || c == '/'
    }

    /// Split `path` into (device, rooted, rest): `C:\a` -> ("C:", true, "a").
    fn split_root(path: &str) -> (String, bool, &str) {
        let bytes = path.as_bytes();
        // UNC: \\server\share\rest
        if bytes.len() >= 2 && is_sep(bytes[0] as char) && is_sep(bytes[1] as char) {
            let rest = &path[2..];
            let mut parts = rest.splitn(3, ['\\', '/']);
            let server = parts.next().unwrap_or("");
            let share = parts.next().unwrap_or("");
            if !server.is_empty() && !share.is_empty() {
                let tail = parts.next().unwrap_or("");
                return (format!("\\\\{server}\\{share}"), true, tail);
            }
        }
        if bytes.len() >= 2 && bytes[1] == b':' && (bytes[0] as char).is_ascii_alphabetic() {
            let device = path[..2].to_string();
            let rest = &path[2..];
            return match rest.chars().next() {
                Some(c) if is_sep(c) => (device, true, &rest[1..]),
                _ => (device, false, rest),
            };
        }
        match path.chars().next() {
            Some(c) if is_sep(c) => (String::new(), true, &path[1..]),
            _ => (String::new(), false, path),
        }
    }

    /// Whether `path` is absolute (`C:\x`, `\x` or `\\server\share`).
    pub fn is_absolute(path: &str) -> bool {
        split_root(path).1
    }

    /// `path.win32.normalize`.
    pub fn normalize(path: &str) -> String {
        if path.is_empty() {
            return ".".to_string();
        }
        let (device, rooted, rest) = split_root(path);
        let trailing = path.ends_with(['\\', '/']);
        let mut segments: Vec<&str> = Vec::new();
        for segment in rest.split(['\\', '/']) {
            match segment {
                "" | "." => {}
                ".." => {
                    if segments.last().is_some_and(|last| *last != "..") {
                        segments.pop();
                    } else if !rooted {
                        segments.push("..");
                    }
                }
                other => segments.push(other),
            }
        }
        let mut out = device;
        if rooted {
            out.push('\\');
        }
        out.push_str(&segments.join("\\"));
        if out.is_empty() {
            return ".".to_string();
        }
        if trailing && !segments.is_empty() {
            out.push('\\');
        }
        out
    }

    /// `path.win32.resolve`, given an absolute `cwd` as its first part.
    pub fn resolve(parts: &[&str]) -> String {
        let mut acc = String::new();
        for part in parts.iter().filter(|part| !part.is_empty()) {
            if is_absolute(part) || acc.is_empty() {
                acc = (*part).to_string();
            } else {
                acc.push('\\');
                acc.push_str(part);
            }
        }
        let mut normalized = normalize(&acc);
        let (device, rooted, rest) = split_root(&normalized);
        let root_len = device.len() + usize::from(rooted);
        if !rest.is_empty() && normalized.len() > root_len && normalized.ends_with('\\') {
            normalized.pop();
        }
        normalized
    }

    /// `path.win32.join`.
    pub fn join(parts: &[&str]) -> String {
        let joined: Vec<&str> = parts.iter().copied().filter(|part| !part.is_empty()).collect();
        if joined.is_empty() {
            return ".".to_string();
        }
        normalize(&joined.join("\\"))
    }

    /// `path.win32.dirname`.
    pub fn dirname(path: &str) -> String {
        let (device, rooted, rest) = split_root(path);
        let root = format!("{device}{}", if rooted { "\\" } else { "" });
        let trimmed = rest.trim_end_matches(['\\', '/']);
        match trimmed.rfind(['\\', '/']) {
            Some(index) => format!("{root}{}", &trimmed[..index]),
            None if !root.is_empty() => root,
            None => ".".to_string(),
        }
    }

    /// `path.win32.basename`.
    pub fn basename(path: &str) -> &str {
        let (_, _, rest) = split_root(path);
        let trimmed = rest.trim_end_matches(['\\', '/']);
        match trimmed.rfind(['\\', '/']) {
            Some(index) => &trimmed[index + 1..],
            None => trimmed,
        }
    }

    /// `path.win32.extname`: the last `.suffix` of the base name, if any.
    pub fn extname(path: &str) -> &str {
        let base = basename(path);
        match base.rfind('.') {
            Some(0) | None => "",
            Some(index) => &base[index..],
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn normalizes_and_resolves_like_node() {
            assert_eq!(normalize("C:\\tool & kit\\agent.cmd"), "C:\\tool & kit\\agent.cmd");
            assert_eq!(normalize("C:/a//b/../c/"), "C:\\a\\c\\");
            assert_eq!(resolve(&["C:\\work", "C:\\tools", "gh.EXE"]), "C:\\tools\\gh.EXE");
            assert_eq!(resolve(&["C:\\work", "C:\\work", "bin\\agent.EXE"]), "C:\\work\\bin\\agent.EXE");
            assert_eq!(join(&["C:\\Users\\tester", ".local", "bin"]), "C:\\Users\\tester\\.local\\bin");
            assert_eq!(dirname("C:\\tools\\gh.EXE"), "C:\\tools");
            assert_eq!(dirname("C:\\gh.EXE"), "C:\\");
            assert_eq!(basename("C:\\tools\\gh.EXE"), "gh.EXE");
            assert_eq!(extname("gh.exe"), ".exe");
            assert_eq!(extname("bin\\agent"), "");
            assert_eq!(extname(".bashrc"), "");
            assert_eq!(normalize("\\\\server\\share\\x\\..\\y"), "\\\\server\\share\\y");
        }
    }
}

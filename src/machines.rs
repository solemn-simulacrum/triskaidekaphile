//! The machines to build on, from a file instead of flags: what a NixOS
//! module writes once (`/etc/triskaidekaphile/machines`), so that a plain
//! `triskaidekaphile build DRV` uses the pool without every caller knowing
//! its URLs.
//!
//! One machine a line, its role and its URL; `#` starts a comment:
//!
//! ```text
//! store daemon                               # home: the first store
//! store grpc://callisto.example:50051?insecure=1
//! spare ssh-ng://saturn.example              # a desktop: only what is idle
//! ```

use std::path::{Path, PathBuf};

/// Where the machines file is looked for: `TRISKAIDEKAPHILE_MACHINES`, else
/// the system's.
pub fn default_path() -> PathBuf {
    std::env::var_os("TRISKAIDEKAPHILE_MACHINES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/triskaidekaphile/machines"))
}

/// The stores and spares a machines file names, in its order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Machines {
    /// The first is home.
    pub stores: Vec<String>,
    pub spares: Vec<String>,
}

impl Machines {
    pub fn parse(text: &str) -> Result<Machines, String> {
        let mut m = Machines::default();
        for (i, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut words = line.split_whitespace();
            let (Some(role), Some(url), None) = (words.next(), words.next(), words.next()) else {
                return Err(format!(
                    "line {}: expected `store URL` or `spare URL`, got `{line}`",
                    i + 1
                ));
            };
            match role {
                "store" => m.stores.push(url.to_string()),
                "spare" => m.spares.push(url.to_string()),
                _ => {
                    return Err(format!(
                        "line {}: `{role}` is neither store nor spare",
                        i + 1
                    ));
                }
            }
        }
        Ok(m)
    }

    /// The file at `path`, or `None` when there is none: no file means the
    /// local daemon alone, as without one.
    pub fn read(path: &Path) -> Result<Option<Machines>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Machines::parse(&text)
                .map(Some)
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_in_order_comments_and_blank_lines_ignored() {
        let m = Machines::parse(
            "# the pool\nstore daemon\n\nstore grpc://c:50051?insecure=1  # wired\nspare ssh-ng://saturn\n",
        )
        .unwrap();
        assert_eq!(m.stores, ["daemon", "grpc://c:50051?insecure=1"]);
        assert_eq!(m.spares, ["ssh-ng://saturn"]);
    }

    #[test]
    fn a_line_that_is_not_a_role_and_a_url_is_an_error() {
        assert!(Machines::parse("builder ssh-ng://x").is_err());
        assert!(Machines::parse("store").is_err());
        assert!(Machines::parse("store a b").is_err());
    }

    #[test]
    fn no_file_is_no_machines() {
        assert_eq!(Machines::read(Path::new("/nonexistent/machines")), Ok(None));
    }
}

//! Store paths as the worker protocol and ATerm derivations write them.
//!
//! A `StorePath` is validated once, at the boundary, so the rest of the crate
//! never handles a string that only looks like one.

use std::fmt;

/// The logical store directory. A chroot store (`local?root=DIR`) keeps the
/// same logical paths and moves only the bytes, so this is not configurable.
pub const STORE_DIR: &str = "/nix/store";

const HASH_LEN: usize = 32;
const MAX_NAME_LEN: usize = 211;
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathError(pub String);

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PathError {}

/// `<hash>-<name>`, without the store directory.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorePath(Box<str>);

impl StorePath {
    pub fn parse(full: &str) -> Result<StorePath, PathError> {
        let base = full
            .strip_prefix(STORE_DIR)
            .and_then(|r| r.strip_prefix('/'))
            .ok_or_else(|| PathError(format!("'{full}' is not in {STORE_DIR}")))?;
        StorePath::from_base_name(base)
    }

    pub fn from_base_name(base: &str) -> Result<StorePath, PathError> {
        let bad = |why: &str| Err(PathError(format!("'{base}' is not a store path: {why}")));
        if base.len() < HASH_LEN + 2 || base.as_bytes()[HASH_LEN] != b'-' {
            return bad("no hash part");
        }
        if !base.as_bytes()[..HASH_LEN]
            .iter()
            .all(|c| NIX32.contains(c))
        {
            return bad("hash part is not nix32");
        }
        let name = &base[HASH_LEN + 1..];
        if name.len() > MAX_NAME_LEN {
            return bad("name too long");
        }
        let ok = |c: u8| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c);
        if !name.bytes().all(ok) || name.starts_with('.') {
            return bad("name has a forbidden character");
        }
        Ok(StorePath(base.into()))
    }

    pub fn base_name(&self) -> &str {
        &self.0
    }

    pub fn name(&self) -> &str {
        &self.0[HASH_LEN + 1..]
    }

    pub fn full(&self) -> String {
        format!("{STORE_DIR}/{}", self.0)
    }
}

impl fmt::Display for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{STORE_DIR}/{}", self.0)
    }
}

impl fmt::Debug for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A store path that names a derivation. Only `DrvPath::new` makes one, so an
/// output path can never be passed where a `.drv` is meant.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct DrvPath(StorePath);

impl DrvPath {
    pub fn new(p: StorePath) -> Result<DrvPath, PathError> {
        if p.name().ends_with(".drv") {
            Ok(DrvPath(p))
        } else {
            Err(PathError(format!("'{p}' is not a derivation")))
        }
    }

    pub fn parse(full: &str) -> Result<DrvPath, PathError> {
        DrvPath::new(StorePath::parse(full)?)
    }

    pub fn path(&self) -> &StorePath {
        &self.0
    }

    /// The derivation's `name`, the `.drv` cut off.
    pub fn name(&self) -> &str {
        self.0.name().strip_suffix(".drv").expect("checked in new")
    }
}

impl fmt::Display for DrvPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// An output name such as `out` or `dev`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct OutputName(Box<str>);

impl OutputName {
    pub fn new(s: &str) -> Result<OutputName, PathError> {
        let ok = |c: u8| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c);
        if s.is_empty() || !s.bytes().all(ok) {
            return Err(PathError(format!("'{s}' is not an output name")));
        }
        Ok(OutputName(s.into()))
    }

    pub fn out() -> OutputName {
        OutputName("out".into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OutputName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `pname` when the derivation sets it, else the name up to the first `-`
/// followed by a digit (names.cc:DrvName). History is keyed on this, because
/// a drv path changes with every edit below it and so has no history exactly
/// when it is wanted (iets docs/executors-proposal.md).
pub fn pname_of(name: &str) -> &str {
    let b = name.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'-' && b.get(i + 1).is_some_and(|c| !c.is_ascii_alphabetic()) {
            return &name[..i];
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-triskaidekaphile-smoke-1";

    #[test]
    fn parses_and_prints_back() {
        let p = StorePath::parse(P).unwrap();
        assert_eq!(p.name(), "triskaidekaphile-smoke-1");
        assert_eq!(p.to_string(), P);
    }

    #[test]
    fn rejects_what_is_not_a_store_path() {
        assert!(StorePath::parse("/etc/passwd").is_err());
        assert!(StorePath::parse("/nix/store/short-x").is_err());
        // 'e' is not in the nix32 alphabet
        assert!(StorePath::parse("/nix/store/eb0n63amyzy9c0lha7qvkn8lshdf4p3k-x").is_err());
        assert!(StorePath::parse("/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-a/b").is_err());
    }

    #[test]
    fn only_a_drv_is_a_drv_path() {
        assert!(DrvPath::parse(P).is_err());
        let d = DrvPath::parse(&format!("{P}.drv")).unwrap();
        assert_eq!(d.name(), "triskaidekaphile-smoke-1");
    }

    #[test]
    fn pname_drops_the_version() {
        assert_eq!(pname_of("hello-2.12.1"), "hello");
        assert_eq!(pname_of("rust-1.80.0-dev"), "rust");
        assert_eq!(pname_of("crate-serde-1.0.200.tar.gz"), "crate-serde");
        assert_eq!(pname_of("stdenv-linux"), "stdenv-linux");
        assert_eq!(pname_of("source"), "source");
    }
}

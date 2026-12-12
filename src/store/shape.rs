//! A derivation's shape: what it is once its identity is blanked out.
//!
//! History keyed on pname knows `hello` from the last `hello`. It knows
//! nothing of a crate it has never seen, although every crate unpack build is
//! the same few lines of shell with a different tarball. The shape is a hash
//! of the builder, its arguments, the environment and the kinds of input, with
//! store paths, the derivation's own name, pname and version, hashes and URL
//! paths replaced by placeholders, and with fixed-output inputs counted as one
//! kind. Derivations with the same shape are taken to cost the same, as a
//! fallback below pname (`crate::history`).

use std::collections::BTreeMap;
use std::fmt;

/// FNV-1a, 64 bits: stable across Rust versions and platforms, which the
/// history file needs and `std::hash` does not promise.
#[derive(Clone, Copy)]
pub struct Fnv(u64);

impl Fnv {
    pub fn new() -> Fnv {
        Fnv(0xcbf2_9ce4_8422_2325)
    }

    pub fn bytes(&mut self, b: &[u8]) -> &mut Fnv {
        for &x in b {
            self.0 ^= u64::from(x);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
        // a separator, so ("ab", "c") and ("a", "bc") differ
        self.0 ^= 0xff;
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        self
    }

    pub fn finish(&self) -> u64 {
        self.0
    }
}

impl Default for Fnv {
    fn default() -> Self {
        Fnv::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Shape(pub u64);

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl fmt::Debug for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Shape({self})")
    }
}

/// Env attributes that name the derivation rather than describe the build.
const IDENTITY: &[&str] = &[
    "name",
    "pname",
    "version",
    "outputHash",
    "outputHashAlgo",
    "outputHashMode",
    // benches salt a build to make it new to every cache; a salted run must
    // find what earlier runs of the same build learned, as a version bump does
    "TRISKAIDEKAPHILE_SALT",
];

/// The part of the shape a derivation has on its own.
pub fn own(
    name: &str,
    pname: &str,
    version: Option<&str>,
    builder: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> u64 {
    let blank = |s: &str| normalize(s, name, pname, version);
    let mut h = Fnv::new();
    h.bytes(blank(builder).as_bytes());
    for a in args {
        h.bytes(blank(a).as_bytes());
    }
    for (k, v) in env {
        if IDENTITY.contains(&k.as_str()) {
            continue;
        }
        h.bytes(k.as_bytes()).bytes(blank(v).as_bytes());
    }
    h.finish()
}

/// The whole shape: the derivation's own part and the kinds of its inputs,
/// where an input's kind is its pname, or `<fod>` for a fixed-output one.
pub fn with_inputs(own: u64, mut input_kinds: Vec<&str>) -> Shape {
    input_kinds.sort_unstable();
    input_kinds.dedup();
    let mut h = Fnv::new();
    h.bytes(&own.to_le_bytes());
    for k in input_kinds {
        h.bytes(k.as_bytes());
    }
    Shape(h.finish())
}

fn normalize(s: &str, name: &str, pname: &str, version: Option<&str>) -> String {
    let mut out = blank_store_paths(s);
    out = blank_urls(&out);
    // longest first, so the name does not lose its version to the pname rule
    let mut ids: Vec<(&str, &str)> = vec![(name, "<name>"), (pname, "<pname>")];
    if let Some(v) = version.filter(|v| !v.is_empty()) {
        ids.push((v, "<version>"));
    }
    ids.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
    for (id, ph) in ids {
        if id.len() >= 2 {
            out = out.replace(id, ph);
        }
    }
    blank_hashes(&out)
}

/// What a derivation is to its package, when it is not the package itself:
/// its name with the pname and version blanked out and digits made `#`,
/// such as `<pname>-<version>-vendor` or `python#.#-<pname>-<version>`.
///
/// A pname alone does not tell the steps of one package apart. crane's
/// vendor step, `rhystic-tracker-1.9.3-vendor`, sets no pname, so it reads
/// as `rhystic-tracker` and was costed as the whole Rust build (3,027 s
/// on luna). The same goes for a package's `-binlore`, `-env`,
/// `-go-modules` and fhsenv parts, and for `python3.14-lz4` against the C
/// `lz4`. Over the 84,103 derivations in luna's store, 308 pname records
/// of the bench and live histories had a pname shared by more than one
/// role. The template keeps a version bump (and a Python or Perl bump) in
/// the same role, and the package itself has none, so its records keep
/// their keys.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Role(String);

impl Role {
    /// `version` is the derivation's `version` attribute. Without one, the
    /// version is read from the name: from after the pname up to its last
    /// part that starts with a digit (`1.9.3` of `1.9.3-vendor`, all of
    /// `0-unstable-2024-02-26`).
    pub fn of(name: &str, pname: &str, version: Option<&str>) -> Option<Role> {
        let version = version
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| version_in(name, pname));
        // stand-ins no store name can hold, so the second replacement
        // cannot match inside the first's placeholder
        const PNAME: char = '\u{1}';
        const VERSION: char = '\u{2}';
        let mut ids: Vec<(&str, char)> = vec![(pname, PNAME)];
        if let Some(v) = &version {
            ids.push((v, VERSION));
        }
        // longest first, so a version inside the pname (`python3`, `3`)
        // does not take the pname's place
        ids.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        let mut t = name.to_string();
        for (id, ph) in ids {
            if !id.is_empty() {
                t = t.replacen(id, ph.encode_utf8(&mut [0; 4]), 1);
            }
        }
        let mut out = String::with_capacity(t.len() + 16);
        for c in t.chars() {
            match c {
                PNAME => out.push_str("<pname>"),
                VERSION => out.push_str("<version>"),
                '0'..='9' if out.ends_with('#') => {}
                '0'..='9' => out.push('#'),
                c => out.push(c),
            }
        }
        (!matches!(out.as_str(), "<pname>-<version>" | "<pname>")).then_some(Role(out))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn version_in(name: &str, pname: &str) -> Option<String> {
    let tail = name.strip_prefix(pname)?.strip_prefix('-')?;
    let parts: Vec<&str> = tail.split('-').collect();
    let last = parts
        .iter()
        .rposition(|p| p.starts_with(|c: char| c.is_ascii_digit()))?;
    Some(parts[..=last].join("-"))
}

/// `/nix/store/<32 chars>-<name>` up to the next separator becomes `<sp>`.
fn blank_store_paths(s: &str) -> String {
    const PREFIX: &str = "/nix/store/";
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(PREFIX) {
        out.push_str(&rest[..i]);
        let tail = &rest[i + PREFIX.len()..];
        let end = tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '"' | '\'' | ':' | ';' | ')' | '}')
            })
            .unwrap_or(tail.len());
        out.push_str("<sp>");
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// `scheme://host/anything` becomes `scheme://host/<path>`: the same fetcher
/// against the same host is the same kind of work.
fn blank_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let host_end = tail
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(tail.len());
        out.push_str(&tail[..host_end]);
        let after = &tail[host_end..];
        if after.starts_with('/') {
            out.push_str("/<path>");
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            rest = &after[end..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Runs of 32 or more hex or nix32 characters (checksums, store hashes that
/// escaped the path rule) become `<hash>`.
fn blank_hashes(s: &str) -> String {
    let is_hashy = |c: char| c.is_ascii_digit() || c.is_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    for c in s.chars() {
        if is_hashy(c) {
            run.push(c);
            continue;
        }
        flush(&mut out, &mut run);
        out.push(c);
    }
    flush(&mut out, &mut run);
    return out;

    fn flush(out: &mut String, run: &mut String) {
        // a long word of letters only is prose, not a hash
        if run.len() >= 32 && run.chars().any(|c| c.is_ascii_digit()) {
            out.push_str("<hash>");
        } else {
            out.push_str(run);
        }
        run.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Two crate unpack builds as crane writes them, trimmed.
    fn unpack(name: &str, crate_: &str, version: &str, sum: &str, src: &str) -> u64 {
        let pname = format!("cargo-package-{crate_}");
        own(
            name,
            &pname,
            Some(version),
            "/nix/store/hasnvc0j36gg6qrdsfcx7yivx3c2bpqr-bash-5.3p20/bin/bash",
            &[
                "-e".into(),
                "/nix/store/shkw4qm9qcw5sc5n1k5jznc83ny02r39-default-builder.sh".into(),
            ],
            &env(&[
                ("name", name),
                ("pname", &pname),
                ("version", version),
                (
                    "installPhase",
                    &format!("mkdir -p $out\necho '{{\"files\":{{}}, \"package\":\"{sum}\"}}'"),
                ),
                (
                    "unpackPhase",
                    &format!("tar -xzf {src} -C crate --strip-components=1"),
                ),
                (
                    "out",
                    &format!("/nix/store/l77f6mx8jpn7mqqqac5skw2dayqqwbl1-{name}"),
                ),
            ]),
        )
    }

    #[test]
    fn two_crates_unpack_to_the_same_shape() {
        let a = unpack(
            "cargo-package-serde-1.0.229",
            "serde",
            "1.0.229",
            "4148590afebada386688f18773da617792bf2ef03ffc1e4cbd2b1d45b023e1f0",
            "/nix/store/0b7q91l3lza53ryhkg2qrkmz5iq5j5s0-cargo-src-serde-1.0.229",
        );
        let b = unpack(
            "cargo-package-tokio-1.54.1",
            "tokio",
            "1.54.1",
            "9a1f0b7c63ea0ce5e0b1e6d0f4b7c1a2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8",
            "/nix/store/1b7q91l3lza53ryhkg2qrkmz5iq5j5s0-cargo-src-tokio-1.54.1",
        );
        assert_eq!(a, b);
    }

    #[test]
    fn a_bench_salt_is_not_part_of_the_shape() {
        let salted = |salt: &str| {
            own(
                "x-1",
                "x",
                Some("1"),
                "/bin/sh",
                &[],
                &env(&[("buildCommand", "make"), ("TRISKAIDEKAPHILE_SALT", salt)]),
            )
        };
        assert_eq!(salted("r1-tk-1797072547"), salted("r2-nix-1797079999"));
    }

    #[test]
    fn a_different_script_is_a_different_shape() {
        let a = own(
            "x-1",
            "x",
            Some("1"),
            "/bin/sh",
            &[],
            &env(&[("buildCommand", "make")]),
        );
        let b = own(
            "x-1",
            "x",
            Some("1"),
            "/bin/sh",
            &[],
            &env(&[("buildCommand", "cargo build")]),
        );
        assert_ne!(a, b);
    }

    #[test]
    fn inputs_count_by_kind() {
        let o = 42;
        assert_eq!(
            with_inputs(o, vec!["bash", "<fod>", "stdenv-linux"]),
            with_inputs(o, vec!["stdenv-linux", "<fod>", "bash"])
        );
        assert_ne!(
            with_inputs(o, vec!["bash", "<fod>"]),
            with_inputs(o, vec!["bash", "openssl"])
        );
    }

    fn role(name: &str, pname: &str, version: Option<&str>) -> Option<String> {
        Role::of(name, pname, version).map(|r| r.to_string())
    }

    #[test]
    fn a_package_has_no_role_and_its_other_steps_do() {
        // the package itself, with and without attributes
        assert_eq!(
            role("rhystic-tracker-1.9.3", "rhystic-tracker", Some("1.9.3")),
            None
        );
        assert_eq!(role("hello-2.12.1", "hello", None), None);
        assert_eq!(role("stdenv-linux", "stdenv-linux", None), None);
        assert_eq!(
            role(
                "cockatrice-2026-10-25-Release-3.1.2",
                "cockatrice",
                Some("2026-10-25-Release-3.1.2")
            ),
            None
        );
        assert_eq!(role("foo-0-unstable-2024-02-26", "foo", None), None);
        // crane's vendor step sets neither pname nor version: both come
        // from the name, `pname_of` stopping at the first digit
        let vendor = role("rhystic-tracker-1.9.3-vendor", "rhystic-tracker", None);
        assert_eq!(vendor.as_deref(), Some("<pname>-<version>-vendor"));
        assert_eq!(
            role("rhystic-tracker-1.10.0-vendor", "rhystic-tracker", None),
            vendor
        );
        assert_eq!(
            role(
                "rhystic-tracker-1.9.3-vendor-staging",
                "rhystic-tracker",
                None
            )
            .as_deref(),
            Some("<pname>-<version>-vendor-staging")
        );
        assert_eq!(
            role("fluxer-2026.1129.234430-fhsenv-profile", "fluxer", None).as_deref(),
            Some("<pname>-<version>-fhsenv-profile")
        );
        assert_eq!(
            role("python3-3.14.7-env", "python3", Some("3.14.7")).as_deref(),
            Some("<pname>-<version>-env")
        );
    }

    #[test]
    fn a_role_survives_an_interpreter_bump() {
        let a = role("python3.14-lz4-4.4.4", "lz4", Some("4.4.4"));
        assert_eq!(a.as_deref(), Some("python#.#-<pname>-<version>"));
        assert_eq!(role("python3.13-lz4-4.3.2", "lz4", Some("4.3.2")), a);
        assert_eq!(role("lz4-1.10.0", "lz4", Some("1.10.0")), None);
    }

    #[test]
    fn a_pname_that_spells_part_of_a_placeholder_is_still_blanked_once() {
        assert_eq!(
            role("e-1.0-docs", "e", Some("1.0")).as_deref(),
            Some("<pname>-<version>-docs")
        );
    }

    #[test]
    fn urls_keep_only_their_host() {
        assert_eq!(
            blank_urls("get https://static.crates.io/crates/serde/serde-1.0.229/download now"),
            "get https://static.crates.io/<path> now"
        );
    }

    #[test]
    fn store_paths_and_hashes_are_blanked() {
        assert_eq!(
            blank_store_paths("tar -xzf /nix/store/0b7q91l3lza53ryhkg2qrkmz5iq5j5s0-x-1/f.tar"),
            "tar -xzf <sp>/f.tar"
        );
        assert_eq!(
            blank_hashes("sum 4148590afebada386688f18773da617792bf2ef0 ok"),
            "sum <hash> ok"
        );
        assert_eq!(
            blank_hashes("abcdefghijklmnopqrstuvwxyzabcdefghij"),
            "abcdefghijklmnopqrstuvwxyzabcdefghij"
        );
    }
}

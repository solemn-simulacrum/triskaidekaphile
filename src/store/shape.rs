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

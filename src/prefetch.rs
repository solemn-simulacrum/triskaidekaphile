//! Downloading NARs out of reference order.
//!
//! The daemon substitutes a path's references before it downloads the path,
//! so on the bench `rustc` (35–55 s of download) could not start until
//! `llvm-lib` (about 30 s) was valid. Nothing about the download needs that
//! order; only registration does. So vanalles downloads the compressed NARs
//! itself, as soon as the plan is made, into a local binary cache: a
//! directory laid out as a `file://` store. The daemon then substitutes from
//! that cache, in reference order, at disk speed.
//!
//! The daemon still checks everything: the cache holds the substituter's
//! narinfo verbatim, so the signature is the substituter's and the daemon
//! verifies it against its own `trusted-public-keys`, and it checks the NAR
//! hash when it unpacks. An unsigned narinfo (from a substituter marked
//! `trusted=true`) is not prefetched: the daemon would refuse it from here.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use crate::store::path::StorePath;

/// An HTTP binary cache the daemon substitutes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Substituter {
    /// Without a trailing slash or query.
    pub base: String,
    /// Lower is asked first, as Nix orders them.
    pub priority: u32,
}

/// The substituters of `nix.conf` and `NIX_CONFIG`, HTTP ones only, in the
/// order the daemon asks them. `!include` and the user's own `nix.conf` are
/// not read: a substituter only they add is simply not prefetched from.
pub fn configured(agent: &ureq::Agent) -> Vec<Substituter> {
    let mut text = fs::read_to_string("/etc/nix/nix.conf").unwrap_or_default();
    if let Ok(env) = std::env::var("NIX_CONFIG") {
        text.push('\n');
        text.push_str(&env);
    }
    let urls = substituter_urls(&text);
    let mut subs: Vec<Substituter> = thread::scope(|s| {
        let handles: Vec<_> = urls
            .iter()
            .map(|u| s.spawn(move || substituter(u, agent)))
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    // stable: equal priorities keep the order nix.conf gave them
    subs.sort_by_key(|s| s.priority);
    subs
}

/// `substituters` (last one wins) then `extra-substituters` (each adds).
fn substituter_urls(conf: &str) -> Vec<String> {
    let mut main = Vec::new();
    let mut extra = Vec::new();
    for line in conf.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v: Vec<String> = v.split_whitespace().map(str::to_string).collect();
        match k.trim() {
            "substituters" => main = v,
            "extra-substituters" => extra.extend(v),
            _ => {}
        }
    }
    main.extend(extra);
    main.dedup();
    main
}

fn substituter(url: &str, agent: &ureq::Agent) -> Option<Substituter> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let base = base.trim_end_matches('/').to_string();
    let from_url = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("priority="))
        .and_then(|p| p.parse().ok());
    // binary-cache-store.cc: the cache's own nix-cache-info, else 50
    let priority = from_url.unwrap_or_else(|| {
        agent
            .get(&format!("{base}/nix-cache-info"))
            .call()
            .ok()
            .and_then(|r| r.into_string().ok())
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("Priority:"))
                    .and_then(|p| p.trim().parse().ok())
            })
            .unwrap_or(50)
    });
    Some(Substituter { base, priority })
}

/// A narinfo worth prefetching from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarInfo {
    /// The substituter it came from.
    pub base: String,
    /// The file the narinfo's `URL:` names, relative to `base`.
    pub url: String,
    pub file_bytes: u64,
    /// The narinfo as served, written into the cache unchanged.
    pub raw: String,
}

/// `URL`, `FileSize` and whether there is a `Sig`, from a narinfo.
fn parse_narinfo(text: &str) -> Option<(String, u64, bool)> {
    let mut url = None;
    let mut size = 0;
    let mut signed = false;
    for line in text.lines() {
        match line.split_once(": ") {
            Some(("URL", v)) => url = Some(v.trim().to_string()),
            Some(("FileSize", v)) => size = v.trim().parse().unwrap_or(0),
            Some(("Sig", _)) => signed = true,
            _ => {}
        }
    }
    let url = url?;
    // a relative path inside the cache, never somewhere else on disk
    if url.starts_with('/') || url.contains("..") || url.contains("://") {
        return None;
    }
    Some((url, size, signed))
}

/// The first signed narinfo for `path`, asking in priority order.
fn lookup(subs: &[Substituter], path: &StorePath, agent: &ureq::Agent) -> Option<NarInfo> {
    let hash = &path.base_name()[..32];
    for s in subs {
        let Ok(resp) = agent.get(&format!("{}/{hash}.narinfo", s.base)).call() else {
            continue;
        };
        let Ok(raw) = resp.into_string() else {
            continue;
        };
        if let Some((url, file_bytes, true)) = parse_narinfo(&raw) {
            return Some(NarInfo {
                base: s.base.clone(),
                url,
                file_bytes,
                raw,
            });
        }
    }
    None
}

/// Narinfos for as many of `paths` as some substituter has signed, asked
/// over several connections at once.
pub fn lookup_all(
    subs: &[Substituter],
    paths: &[StorePath],
    agent: &ureq::Agent,
) -> BTreeMap<StorePath, NarInfo> {
    // most requests are misses on most substituters, which costs latency,
    // not bandwidth
    const WIDTH: usize = 64;
    let found = Mutex::new(BTreeMap::new());
    let next = Mutex::new(paths.iter());
    thread::scope(|s| {
        for _ in 0..WIDTH {
            s.spawn(|| {
                loop {
                    let Some(p) = next.lock().expect("queue").next() else {
                        break;
                    };
                    if let Some(info) = lookup(subs, p, agent) {
                        found.lock().expect("results").insert(p.clone(), info);
                    }
                }
            });
        }
    });
    found.into_inner().expect("results")
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(60))
        .build()
}

/// A local binary cache the daemon substitutes from.
pub struct NarCache {
    pub dir: PathBuf,
    keep: bool,
}

/// Ahead of every configured substituter (cache.nixos.org is 40).
const PRIORITY: u32 = 10;

impl NarCache {
    /// In `dir` and kept, or in a new temporary directory removed on drop.
    /// A new directory per run also means the daemon has never cached a
    /// miss for this cache's URL, so it will not skip a path it now has.
    pub fn new(dir: Option<PathBuf>) -> io::Result<NarCache> {
        let (dir, keep) = match dir {
            Some(d) => (d, true),
            None => {
                let d = std::env::temp_dir().join(format!("vanalles-nars-{}", std::process::id()));
                (d, false)
            }
        };
        fs::create_dir_all(dir.join("nar"))?;
        fs::write(
            dir.join("nix-cache-info"),
            format!("StoreDir: /nix/store\nWantMassQuery: 0\nPriority: {PRIORITY}\n"),
        )?;
        Ok(NarCache { dir, keep })
    }

    /// The substituter URL the daemon is given.
    pub fn url(&self) -> String {
        format!("file://{}?priority={PRIORITY}", self.dir.display())
    }

    /// Downloads the NAR `info` names, then writes its narinfo: a narinfo
    /// in the cache means the NAR beside it is complete. Returns the bytes
    /// downloaded.
    pub fn fetch(&self, path: &StorePath, info: &NarInfo, agent: &ureq::Agent) -> io::Result<u64> {
        let dest = self.dir.join(&info.url);
        let bytes = if dest.exists() {
            0
        } else {
            let url = format!("{}/{}", info.base, info.url);
            let resp = agent
                .get(&url)
                .call()
                .map_err(|e| io::Error::other(format!("{url}: {e}")))?;
            download(resp.into_reader(), &dest)?
        };
        let hash = &path.base_name()[..32];
        write_atomically(
            &self.dir.join(format!("{hash}.narinfo")),
            info.raw.as_bytes(),
        )?;
        Ok(bytes)
    }
}

impl Drop for NarCache {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn download(mut from: impl Read, dest: &Path) -> io::Result<u64> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp =
        dest.with_extension(format!("part-{:?}", thread::current().id()).replace(['(', ')'], ""));
    let mut f = fs::File::create(&tmp)?;
    let n = io::copy(&mut from, &mut f)?;
    f.sync_all()?;
    fs::rename(&tmp, dest)?;
    Ok(n)
}

fn write_atomically(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = dest.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_substituters_add_and_substituters_replace() {
        let conf = "substituters = https://a\nsubstituters = https://b https://c # note\nextra-substituters = https://d\n";
        assert_eq!(
            substituter_urls(conf),
            ["https://b", "https://c", "https://d"]
        );
    }

    #[test]
    fn a_narinfo_names_its_file_and_whether_it_is_signed() {
        let ni = "StorePath: /nix/store/x-y\nURL: nar/1abc.nar.xz\nCompression: xz\nFileSize: 1234\nSig: cache.nixos.org-1:AAAA\n";
        assert_eq!(
            parse_narinfo(ni),
            Some(("nar/1abc.nar.xz".into(), 1234, true))
        );
        let unsigned = "URL: nar/1abc.nar.zst\nFileSize: 5\n";
        assert_eq!(
            parse_narinfo(unsigned),
            Some(("nar/1abc.nar.zst".into(), 5, false))
        );
    }

    #[test]
    fn a_narinfo_cannot_point_outside_the_cache() {
        assert_eq!(parse_narinfo("URL: ../../etc/passwd\nSig: k:x\n"), None);
        assert_eq!(parse_narinfo("URL: /etc/passwd\nSig: k:x\n"), None);
        assert_eq!(parse_narinfo("URL: https://evil/x\nSig: k:x\n"), None);
    }

    #[test]
    fn a_priority_in_the_url_wins() {
        let s = substituter("http://127.0.0.1:1/?trusted=true&priority=30", &agent()).unwrap();
        assert_eq!(
            s,
            Substituter {
                base: "http://127.0.0.1:1".into(),
                priority: 30
            }
        );
        assert!(substituter("file:///x", &agent()).is_none());
    }
}

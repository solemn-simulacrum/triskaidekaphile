//! Downloading NARs out of reference order.
//!
//! The daemon substitutes a path's references before it downloads the path,
//! so on the bench `rustc` (35–55 s of download) could not start until
//! `llvm-lib` (about 30 s) was valid. Nothing about the download needs that
//! order; only registration does. So triskaidekaphile downloads the compressed NARs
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

/// What the substituters say about one path, asked directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The first substituter by priority that has it, and what its narinfo
    /// says.
    Cached(crate::worker::Substitutable),
    /// Every substituter answered 404.
    Nowhere,
    /// Some substituter did not answer (an error, a timeout), so only the
    /// daemon can say.
    Unknown,
}

/// `References`, `FileSize` and `NarSize` from a narinfo, the way the
/// daemon's `QuerySubstitutablePathInfos` reports them. References are base
/// names; the store is `/nix/store`, as a binary cache's always is.
fn substitutable_of(text: &str) -> Option<crate::worker::Substitutable> {
    let mut refs = Vec::new();
    let (mut file, mut nar) = (0, None);
    for line in text.lines() {
        match line.split_once(": ") {
            Some(("References", v)) => {
                for r in v.split_whitespace() {
                    refs.push(StorePath::from_base_name(r).ok()?);
                }
            }
            Some(("FileSize", v)) => file = v.trim().parse().ok()?,
            Some(("NarSize", v)) => nar = Some(v.trim().parse().ok()?),
            _ => {}
        }
    }
    Some(crate::worker::Substitutable {
        references: refs,
        download_size: file,
        nar_size: nar?,
    })
}

/// Every substituter about every path at once. The daemon asks them one
/// after another for each path, and a miss costs a round trip to each:
/// 0.4–0.5 s per remote cache here, about 2 s a path with nine of them.
/// Asked together, a path costs the slowest one.
///
/// Requests go out substituter by substituter, in priority order, and a
/// path a higher-priority substituter already has is not asked again: with
/// mostly hits (an empty store), asking all nine about every path made the
/// plan slower than the daemon's sequential walk, 15.7 s against 13.6 s.
pub fn ask_all(
    subs: &[Substituter],
    paths: &[StorePath],
    agent: &ureq::Agent,
) -> (BTreeMap<StorePath, Answer>, usize) {
    const WIDTH: usize = 64;
    let requests = std::sync::atomic::AtomicUsize::new(0);
    /// What one substituter said about one path.
    #[derive(Clone)]
    enum Said {
        Has(crate::worker::Substitutable),
        No,
        Silent,
    }
    let heard: Mutex<BTreeMap<(usize, usize), Said>> = Mutex::new(BTreeMap::new());
    // the lowest-index substituter known to have each path
    let first_hit: Mutex<Vec<usize>> = Mutex::new(vec![usize::MAX; paths.len()]);
    let pairs: Vec<(usize, usize)> = (0..subs.len())
        .flat_map(|s| (0..paths.len()).map(move |p| (p, s)))
        .collect();
    let next = Mutex::new(pairs.iter());
    thread::scope(|sc| {
        for _ in 0..WIDTH.min(pairs.len()) {
            sc.spawn(|| {
                loop {
                    let Some(&(p, s)) = next.lock().expect("queue").next() else {
                        break;
                    };
                    if first_hit.lock().expect("hits")[p] < s {
                        continue;
                    }
                    let hash = &paths[p].base_name()[..32];
                    requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let said = match agent
                        .get(&format!("{}/{hash}.narinfo", subs[s].base))
                        .call()
                    {
                        Ok(r) => match r.into_string().ok().and_then(|t| substitutable_of(&t)) {
                            Some(info) => Said::Has(info),
                            None => Said::Silent,
                        },
                        Err(ureq::Error::Status(404 | 403, _)) => Said::No,
                        Err(_) => Said::Silent,
                    };
                    if matches!(said, Said::Has(_)) {
                        let mut h = first_hit.lock().expect("hits");
                        h[p] = h[p].min(s);
                    }
                    heard.lock().expect("answers").insert((p, s), said);
                }
            });
        }
    });
    let heard = heard.into_inner().expect("answers");
    let answers = paths
        .iter()
        .enumerate()
        .map(|(p, path)| {
            let mut answer = Answer::Nowhere;
            // in priority order, so the first hit is the one the daemon takes;
            // a pair never asked comes after a hit
            for s in 0..subs.len() {
                match heard.get(&(p, s)) {
                    Some(Said::Has(info)) => {
                        answer = Answer::Cached(info.clone());
                        break;
                    }
                    Some(Said::No) | None => {}
                    Some(Said::Silent) => answer = Answer::Unknown,
                }
            }
            (path.clone(), answer)
        })
        .collect();
    (answers, requests.into_inner())
}

/// What substituters said about paths, kept between runs, as the daemon
/// keeps it: its cache made its plan of an empty store take 0.6 s against
/// 9.2 s for asking every cache afresh. A hit is kept for 30 days, Nix's
/// `narinfo-cache-positive-ttl`: a hit never changes (a store path is its
/// content) unless a cache collects it. A miss is kept for a minute, which
/// covers one run asking twice, and not an hour as Nix's
/// `narinfo-cache-negative-ttl` does: a miss may be pushed any time, and a
/// deploy is evaluated right when CI pushes its systems, where a stale miss
/// turns a substitute into a build.
pub struct Seen {
    path: std::path::PathBuf,
    entries: BTreeMap<String, SeenEntry>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SeenEntry {
    /// Unix seconds.
    at: u64,
    /// `None`: every substituter said 404.
    hit: Option<SeenHit>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SeenHit {
    references: Vec<String>,
    download_size: u64,
    nar_size: u64,
}

const HIT_TTL_S: u64 = 30 * 24 * 3600;
const MISS_TTL_S: u64 = 60;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Seen {
    pub fn default_path() -> std::path::PathBuf {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache"))
            })
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        base.join("triskaidekaphile/narinfo.json")
    }

    /// A missing or unreadable file is an empty cache.
    pub fn load(path: &Path) -> Seen {
        let now = unix_now();
        let mut entries: BTreeMap<String, SeenEntry> = fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        entries.retain(|_, e| {
            let ttl = if e.hit.is_some() {
                HIT_TTL_S
            } else {
                MISS_TTL_S
            };
            now.saturating_sub(e.at) < ttl
        });
        Seen {
            path: path.to_path_buf(),
            entries,
        }
    }

    /// `Some(Some(info))` a known hit, `Some(None)` a known miss, `None`
    /// not known.
    pub fn get(&self, p: &StorePath) -> Option<Option<crate::worker::Substitutable>> {
        let e = self.entries.get(&p.base_name()[..32])?;
        let Some(h) = &e.hit else {
            return Some(None);
        };
        Some(Some(crate::worker::Substitutable {
            references: h
                .references
                .iter()
                .map(|r| StorePath::from_base_name(r))
                .collect::<Result<_, _>>()
                .ok()?,
            download_size: h.download_size,
            nar_size: h.nar_size,
        }))
    }

    pub fn put(&mut self, p: &StorePath, info: Option<&crate::worker::Substitutable>) {
        self.entries.insert(
            p.base_name()[..32].to_string(),
            SeenEntry {
                at: unix_now(),
                hit: info.map(|i| SeenHit {
                    references: i
                        .references
                        .iter()
                        .map(|r| r.base_name().to_string())
                        .collect(),
                    download_size: i.download_size,
                    nar_size: i.nar_size,
                }),
            },
        );
    }

    pub fn save(&self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&self.entries).expect("plain data"))?;
        fs::rename(tmp, &self.path)
    }
}

/// The substituters, asked directly, with what they said remembered: the
/// planner asks them about missing outputs, and staging about paths it would
/// otherwise copy to a remote machine.
pub struct Caches<'a> {
    /// `None` when the daemon's substituters cannot all be asked from here;
    /// then nothing is answered and the daemon is asked instead.
    subs: Option<Vec<Substituter>>,
    agent: &'a ureq::Agent,
    seen: Mutex<Seen>,
    stats: Mutex<AskStats>,
}

/// What asking the caches cost over a run, so a plan can say where its
/// time went: a narinfo request is latency, 130 to 240 ms for a 404 from
/// cache.nixos.org or cachix even on a kept-alive connection, so the number
/// of rounds matters more than the number of paths.
#[derive(Debug, Default, Clone, Copy)]
pub struct AskStats {
    /// Calls to `Caches::ask`: rounds, each waiting for its slowest answer.
    pub rounds: usize,
    /// Paths answered from what was seen before.
    pub remembered: usize,
    /// Paths asked over HTTP.
    pub asked: usize,
    pub requests: usize,
    /// Paths some cache did not answer about, left to the daemon.
    pub unknown: usize,
    /// Wall time spent in rounds that asked anything.
    pub took: std::time::Duration,
}

impl<'a> Caches<'a> {
    pub fn new(subs: Option<Vec<Substituter>>, agent: &'a ureq::Agent, seen: Seen) -> Caches<'a> {
        Caches {
            subs,
            agent,
            seen: Mutex::new(seen),
            stats: Mutex::new(AskStats::default()),
        }
    }

    pub fn stats(&self) -> AskStats {
        *self.stats.lock().expect("stats")
    }

    /// Whether `ask` answers at all.
    pub fn askable(&self) -> bool {
        self.subs.is_some()
    }

    /// What the substituters say about each of `paths`: remembered answers
    /// first, the rest asked. Every path is `Unknown` when they cannot be
    /// asked from here.
    pub fn ask(&self, paths: &[StorePath]) -> BTreeMap<StorePath, Answer> {
        let Some(subs) = &self.subs else {
            return paths.iter().map(|p| (p.clone(), Answer::Unknown)).collect();
        };
        let mut out = BTreeMap::new();
        let mut ask = Vec::new();
        {
            let seen = self.seen.lock().expect("seen");
            for p in paths {
                match seen.get(p) {
                    Some(Some(info)) => {
                        out.insert(p.clone(), Answer::Cached(info));
                    }
                    Some(None) => {
                        out.insert(p.clone(), Answer::Nowhere);
                    }
                    None => ask.push(p.clone()),
                }
            }
        }
        let t = std::time::Instant::now();
        let (asked, requests) = if ask.is_empty() {
            (BTreeMap::new(), 0)
        } else {
            ask_all(subs, &ask, self.agent)
        };
        let mut seen = self.seen.lock().expect("seen");
        let mut unknown = 0;
        for (p, a) in asked {
            match &a {
                Answer::Cached(info) => seen.put(&p, Some(info)),
                Answer::Nowhere => seen.put(&p, None),
                Answer::Unknown => unknown += 1,
            }
            out.insert(p, a);
        }
        let mut st = self.stats.lock().expect("stats");
        st.rounds += 1;
        st.remembered += paths.len() - ask.len();
        st.asked += ask.len();
        st.requests += requests;
        st.unknown += unknown;
        if !ask.is_empty() {
            st.took += t.elapsed();
            if std::env::var_os("TRISKAIDEKAPHILE_DEBUG_NARINFO").is_some() {
                eprintln!(
                    "narinfo round: {} paths, {} requests, {:.2}s",
                    ask.len(),
                    requests,
                    t.elapsed().as_secs_f64()
                );
            }
        }
        out
    }

    /// The paths of `paths` a cache was heard to have, asking nobody. A
    /// miss is left out, as is everything when the caches cannot be asked
    /// from here: a planner asks again about what it would otherwise build.
    pub fn remembered(
        &self,
        paths: &[StorePath],
    ) -> BTreeMap<StorePath, crate::worker::Substitutable> {
        if self.subs.is_none() {
            return BTreeMap::new();
        }
        let seen = self.seen.lock().expect("seen");
        paths
            .iter()
            .filter_map(|p| match seen.get(p) {
                Some(Some(info)) => Some((p.clone(), info)),
                _ => None,
            })
            .collect()
    }

    /// A hit the daemon found where a substituter did not answer here.
    pub fn remember(&self, p: &StorePath, info: &crate::worker::Substitutable) {
        self.seen.lock().expect("seen").put(p, Some(info));
    }

    pub fn save(&self) -> io::Result<()> {
        if self.subs.is_none() {
            return Ok(());
        }
        self.seen.lock().expect("seen").save()
    }
}

/// The daemon's substituters, as `nix config show` resolves them (with
/// `!include`s and `extra-substituters`), when every one is an HTTP cache
/// this process can ask itself. `None` when any is not (`ssh://`, `s3://`,
/// `file://`, or one that does not answer): then only the daemon knows.
pub fn daemon_substituters(agent: &ureq::Agent) -> Option<Vec<Substituter>> {
    let out = std::process::Command::new("nix")
        .args(["config", "show", "substituters"])
        .output()
        .ok()?;
    let urls: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if !out.status.success() || urls.is_empty() {
        return None;
    }
    let found: Vec<Option<Substituter>> = thread::scope(|s| {
        let handles: Vec<_> = urls
            .iter()
            .map(|u| s.spawn(move || substituter(u, agent)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    let mut subs: Vec<Substituter> = found.into_iter().collect::<Option<_>>()?;
    subs.sort_by_key(|s| s.priority);
    Some(subs)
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
        // ureq keeps one idle connection per host by default; with dozens of
        // threads asking the same caches, every other request paid a TLS
        // handshake
        .max_idle_connections_per_host(64)
        .max_idle_connections(256)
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
                let d = std::env::temp_dir()
                    .join(format!("triskaidekaphile-nars-{}", std::process::id()));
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
    fn a_seen_hit_survives_a_round_trip_and_expires() {
        let dir =
            std::env::temp_dir().join(format!("triskaidekaphile-seen-{}", std::process::id()));
        let file = dir.join("narinfo.json");
        let p = StorePath::from_base_name("0123456789abcdfghijklmnpqrsvwxyz-foo-1.0").unwrap();
        let info = crate::worker::Substitutable {
            references: vec![p.clone()],
            download_size: 10,
            nar_size: 30,
        };
        let q = StorePath::from_base_name("1123456789abcdfghijklmnpqrsvwxyz-new-1.0").unwrap();
        let mut s = Seen::load(&file);
        assert_eq!(s.get(&p), None);
        s.put(&p, Some(&info));
        s.put(&q, None);
        s.save().unwrap();
        let mut back = Seen::load(&file);
        assert_eq!(back.get(&p), Some(Some(info)));
        assert_eq!(back.get(&q), Some(None));
        // two hours on (and a minute is enough): the miss is forgotten, the
        // hit kept
        back.entries.values_mut().for_each(|e| e.at -= 7200);
        back.save().unwrap();
        let later = Seen::load(&file);
        assert!(matches!(later.get(&p), Some(Some(_))));
        assert_eq!(later.get(&q), None);
        fs::remove_dir_all(dir).unwrap();
    }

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

//! A grpc:// store end to end, against a running nix-grpc-daemon whose URL
//! is in `TRISKAIDEKAPHILE_TEST_GRPC`; skipped without one, as in the Nix
//! build's sandbox. The daemon must trust its clients (`--trust-clients`)
//! and proxy to this machine's daemon, since the tests compare it with the
//! local socket and read build outputs from this store:
//!
//!   nix build --impure --file bench/grpc-daemon.nix
//!   ./result/bin/nix-grpc-daemon --listen 127.0.0.1:50551 --trust-clients
//!   TRISKAIDEKAPHILE_TEST_GRPC='grpc://127.0.0.1:50551?insecure=1' \
//!     cargo test --test grpc_daemon -- --nocapture --test-threads 1

use std::process::Command;
use std::time::{Duration, Instant};

use triskaidekaphile::executor::{Executor, Platform};
use triskaidekaphile::store::path::{DrvPath, StorePath};
use triskaidekaphile::worker::{Connection, DerivedPath, Options, Transport};

fn grpc() -> Option<Transport> {
    let url = std::env::var("TRISKAIDEKAPHILE_TEST_GRPC").ok()?;
    Some(Transport::parse(&url).expect("TRISKAIDEKAPHILE_TEST_GRPC"))
}

macro_rules! grpc_or_skip {
    () => {
        match grpc() {
            Some(t) => t,
            None => {
                eprintln!("no TRISKAIDEKAPHILE_TEST_GRPC; skipping");
                return;
            }
        }
    };
}

/// A derivation with no inputs, built by the sandbox's /bin/sh, so a test
/// build costs no stdenv. `salt` makes it new.
fn instantiate(name: &str, script: &str) -> DrvPath {
    instantiate_with(name, "\"/bin/sh\"", &["-c", script])
}

/// The sandbox's sh is a busybox without `sleep`: this machine's nixpkgs
/// coreutils, which its store has. GNU sleep adds up its arguments, so
/// `marker`, a fraction of a second, makes the process easy to find.
fn sleeper(name: &str, marker: &str) -> DrvPath {
    instantiate_with(
        name,
        "\"${(import <nixpkgs> { }).coreutils}/bin/sleep\"",
        &["300", marker],
    )
}

fn instantiate_with(name: &str, builder: &str, args: &[&str]) -> DrvPath {
    let salt = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let args: Vec<String> = args.iter().map(|a| format!("{a:?}")).collect();
    let expr = format!(
        "derivation {{ name = \"{name}\"; system = \"x86_64-linux\"; builder = {builder}; \
         args = [ {} ]; salt = \"{salt}\"; }}",
        args.join(" ")
    );
    let out = Command::new("nix-instantiate")
        .args(["--expr", &expr])
        .output()
        .expect("nix-instantiate");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    DrvPath::parse(String::from_utf8(out.stdout).unwrap().trim()).unwrap()
}

fn all_outputs(drv: &DrvPath) -> DerivedPath {
    DerivedPath::Built {
        drv: drv.clone(),
        outputs: Default::default(),
    }
}

fn out_path(drv: &DrvPath) -> String {
    let out = Command::new("nix-store")
        .args(["-q", "--outputs", &drv.to_string()])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn a_handshake_as_a_trusted_client() {
    let t = grpc_or_skip!();
    let mut times = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        let c = Connection::open(&t).unwrap();
        times.push(start.elapsed());
        assert_eq!(c.trusted, Some(true));
        assert!(!c.daemon_version.is_empty());
    }
    eprintln!("grpc open, first then the rest: {times:.2?}");
}

/// The handshake gate is for sshd. Streams on one HTTP/2 connection have
/// no such limit: 40 at once, as a run's start opens, all get through.
#[test]
fn forty_connections_at_once() {
    let t = grpc_or_skip!();
    let start = Instant::now();
    let conns: Vec<_> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..40).map(|_| s.spawn(|| Connection::open(&t))).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let failed: Vec<_> = conns.iter().filter_map(|c| c.as_ref().err()).collect();
    assert!(failed.is_empty(), "{failed:?}");
    eprintln!("40 grpc connections at once in {:.2?}", start.elapsed());
}

/// `substitute = false` and a `substituters` override both reach the
/// daemon: a substituter's path is found only without them. On an ssh
/// proxy neither would arrive (it keeps `SetOptions` to itself).
#[test]
fn set_options_reaches_the_daemon() {
    let t = grpc_or_skip!();
    // hello from the nixpkgs bench/ab-pkg.nix pins, which cache.nixos.org has
    let hello =
        StorePath::parse("/nix/store/dcg4mi1h810kl0q5skk995b8nb2idg1g-hello-2.12.3").unwrap();
    let ask = |o: Options| {
        let mut c = Connection::open(&t).unwrap();
        c.set_options(&o).unwrap();
        c.query_substitutable(std::slice::from_ref(&hello))
            .unwrap()
            .len()
    };
    assert_eq!(
        ask(Options::default()),
        1,
        "the control: a substituter has it"
    );
    let no_subst = Options {
        substitute: false,
        ..Options::default()
    };
    assert_eq!(ask(no_subst), 0, "substitute = false");
    let mut none = Options::default();
    none.overrides.push(("substituters".into(), String::new()));
    assert_eq!(ask(none), 0, "substituters = ''");
}

/// `cores` reaches the build, and an overridden `builders` is the one the
/// daemon's build hook tries; with `builders = ''` it builds here.
#[test]
fn cores_and_builders_reach_the_build() {
    let t = grpc_or_skip!();
    let script = "echo $NIX_BUILD_CORES > $out; \
                  while read l; do case \"$l\" in \"model name\"*) echo \"$l\" >> $out; break;; esac; done < /proc/cpuinfo";
    let drv = instantiate("tk-grpc-cores", script);
    let mut c = Connection::open(&t).unwrap();
    c.set_options(&Options {
        cores: 3,
        ..Options::default()
    })
    .unwrap();
    let r = c.build_paths(&[all_outputs(&drv)]).unwrap();
    assert!(r[0].status.success(), "{:?}", r[0]);
    let out = std::fs::read_to_string(out_path(&drv)).unwrap();
    eprintln!("built over grpc with cores = 3:\n{out}");
    assert_eq!(out.lines().next(), Some("3"));
    let here = std::fs::read_to_string("/proc/cpuinfo").unwrap();
    let model = out.lines().nth(1).unwrap();
    assert!(here.lines().any(|l| l == model), "built elsewhere: {model}");

    // a builder that cannot exist: if the override arrives, the hook tries
    // it, fails, and the daemon builds here after saying so
    let drv = instantiate("tk-grpc-builders", "echo > $out");
    let mut c = Connection::open(&t).unwrap();
    let o = Options {
        overrides: vec![(
            "builders".into(),
            "ssh-ng://tk-canary.invalid x86_64-linux - 1 1".into(),
        )],
        ..Options::default()
    };
    c.set_options(&o).unwrap();
    let r = c.build_paths(&[all_outputs(&drv)]).unwrap();
    eprintln!(
        "with a canary builder: {:?}, log {:?}",
        r[0].status, c.log_tail
    );
    assert!(
        c.log_tail.iter().any(|l| l.contains("tk-canary.invalid")),
        "{:?}",
        c.log_tail
    );
}

fn builder_running(marker: &str) -> bool {
    let argv = format!("sleep\x00300\x00{marker}\x00");
    std::fs::read_dir("/proc").unwrap().flatten().any(|e| {
        std::fs::read(e.path().join("cmdline"))
            .is_ok_and(|c| String::from_utf8_lossy(&c).ends_with(&argv))
    })
}

/// Cancelling a connection mid-build ends the build on the far side, as
/// closing the socket does: what frees a cancelled build's output lock.
/// The builder says nothing, so only the call's end can tell the daemon.
#[test]
fn a_cancelled_call_ends_its_build() {
    let t = grpc_or_skip!();
    let marker = format!("0.{}", std::process::id());
    let drv = sleeper("tk-grpc-cancel", &marker);
    let mut c = Connection::open(&t).unwrap();
    c.set_options(&Options::default()).unwrap();
    let cancel = c.canceller();
    let build = std::thread::spawn(move || {
        let r = c.build_paths(&[all_outputs(&drv)]);
        (r.map(|r| r[0].status), Instant::now())
    });
    let start = Instant::now();
    while !builder_running(&marker) {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the build never started"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let cut = Instant::now();
    cancel.cancel();
    let (r, returned) = build.join().unwrap();
    eprintln!(
        "the build call returned {:.2?} after the cut: {r:?}",
        returned - cut
    );
    assert!(r.is_err());
    while builder_running(&marker) {
        assert!(
            cut.elapsed() < Duration::from_secs(30),
            "the builder outlived its cancelled call by 30 s"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("the builder was gone {:.2?} after the cut", cut.elapsed());
}

fn executor(url: &str) -> Executor {
    Executor::new(
        url.to_string(),
        Transport::parse(url).unwrap(),
        triskaidekaphile::cost::Resources {
            cpu_milli: 8000,
            mem_mb: 8000,
            net_slots: 4,
            disk_iops: 100_000,
        },
        Platform::default(),
    )
}

/// 20 checkouts at once through an executor, as a run's start makes them:
/// how long until all are open, and how many were.
fn burst(e: &Executor) -> (Duration, usize) {
    let start = Instant::now();
    let conns: Vec<_> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..20).map(|_| s.spawn(|| e.checkout())).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let took = start.elapsed();
    let ok = conns.iter().filter(|c| c.is_ok()).count();
    (took, ok)
}

/// A grpc executor beside the ssh one on the same machine shares its
/// history key, and needs no handshake gate.
#[test]
fn an_executor_over_grpc() {
    let _ = grpc_or_skip!();
    let e = executor(&std::env::var("TRISKAIDEKAPHILE_TEST_GRPC").unwrap());
    assert!(e.profile.host.starts_with("ssh:"));
    assert_eq!(burst(&e).1, 20);
}

/// Connection open time, grpc against ssh-ng to the same machine
/// (`TRISKAIDEKAPHILE_TEST_SSH`, e.g. `ssh-ng://luna`): each open is a
/// handshake through to the daemon, one at a time, and then 20 at once
/// through an executor, as a run's start opens them (ssh's through the
/// handshake gate).
#[test]
fn open_time_against_ssh() {
    let _ = grpc_or_skip!();
    let Ok(ssh) = std::env::var("TRISKAIDEKAPHILE_TEST_SSH") else {
        eprintln!("no TRISKAIDEKAPHILE_TEST_SSH; skipping");
        return;
    };
    let grpc = std::env::var("TRISKAIDEKAPHILE_TEST_GRPC").unwrap();
    for url in [grpc, ssh] {
        let t = Transport::parse(&url).unwrap();
        let mut times: Vec<Duration> = (0..20)
            .map(|_| {
                let start = Instant::now();
                drop(Connection::open(&t).unwrap());
                start.elapsed()
            })
            .collect();
        times.sort();
        let (took, ok) = burst(&executor(&url));
        eprintln!(
            "{url}: one at a time min {:.1?} median {:.1?} max {:.1?}; \
             20 at once {took:.1?}, {ok} opened",
            times[0], times[10], times[19],
        );
    }
}

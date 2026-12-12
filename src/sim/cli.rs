//! `triskaidekaphile sim`: the simulator's gates, or one set's replays.

use std::io::Write;

use super::closed::{self, quantile};
use super::gates::{self, Gate2, ROUND_BOUND, WITHIN_SHARE};
use super::set::Set;

pub const USAGE: &str = "\
usage: triskaidekaphile sim gates [--seeds N] [-v]
       triskaidekaphile sim SET... [--seeds N] [-v]

gates: the simulator's checks against the recorded bench sets
(docs/research/simulator.md, Validation). SET: a bench/results directory
or its name; each round is replayed --seeds times (default 50) with the
real decisions, from the history the rounds before it would have left.
The decisions' own lines go to stderr only with -v.";

/// The decisions print as a real run does; a replay of hundreds of runs
/// would bury the result under them.
struct Quiet(Option<i32>);

unsafe extern "C" {
    fn dup(fd: i32) -> i32;
    fn dup2(from: i32, to: i32) -> i32;
}

impl Quiet {
    fn new(verbose: bool) -> Quiet {
        if verbose {
            return Quiet(None);
        }
        let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") else {
            return Quiet(None);
        };
        let _ = std::io::stderr().flush();
        // SAFETY: fd 2 is the process's stderr and `null` is open; the
        // saved copy is restored on drop
        unsafe {
            let saved = dup(2);
            dup2(std::os::fd::AsRawFd::as_raw_fd(&null), 2);
            Quiet((saved >= 0).then_some(saved))
        }
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        if let Some(fd) = self.0 {
            // SAFETY: `fd` is the stderr saved in `new`
            unsafe {
                dup2(fd, 2);
            }
        }
    }
}

fn yes(ok: bool) -> &'static str {
    if ok { "ok" } else { "FAILS" }
}

fn print_rounds(judged: &[closed::Judged]) {
    for j in judged {
        println!(
            "  {:>6} real {:8.1}  sim median {:8.1} (p5 {:8.1}, p95 {:8.1})  {:+6.1}%  its own schedule {:+6.1}%  builds real {:?} sim {:?}",
            j.round.tag(),
            j.real,
            j.median(),
            quantile(&j.sims, 0.05),
            quantile(&j.sims, 0.95),
            100.0 * (j.median() - j.real) / j.real,
            100.0 * (j.followed - j.real) / j.real,
            j.real_builds,
            j.builds()
                .iter()
                .map(|b| format!("{b:.1}"))
                .collect::<Vec<_>>(),
        );
    }
}

fn gates(seeds: u64, verbose: bool) -> Result<bool, String> {
    let mut all = true;
    println!("gate 1: the executor model, placements forced, each round held out");
    for (g, s, ok) in gates::check_gate1()? {
        all &= ok;
        println!(
            "  {:<32} {s}  (bound median x{:.2}{})  {}",
            g.group,
            g.median,
            g.p90.map_or(String::new(), |p| format!(", p90 x{p:.2}")),
            yes(ok)
        );
    }
    println!("gate 2: the real decisions, {seeds} seeds a round");
    let (mut within, mut rounds) = (0, 0);
    for (name, bound) in gates::gate2_sets() {
        let g = {
            let _q = Quiet::new(verbose);
            Gate2::run(name, bound, seeds)?
        };
        println!("{name}");
        print_rounds(&g.judged);
        let m = g.median_round();
        println!(
            "  median round {}: {:.1}% off (bound {:.0}%) {}; worst round {:.1}% (bound {:.0}%) {}; real within p5-p95 in {}/{}; builds within ±2 in {}/{}",
            m.round.tag(),
            100.0 * m.off(),
            100.0 * bound,
            yes(g.median_ok()),
            100.0 * g.worst(),
            100.0 * ROUND_BOUND,
            yes(g.worst() <= ROUND_BOUND),
            g.within(),
            g.judged.len(),
            g.builds_ok(),
            g.judged.len(),
        );
        if let Some(f) = &g.first {
            println!(
                "  warm-up's first round against its log: {} placed, {} on the same machine, {} with the same run terms",
                f.placed, f.same_machine, f.same_terms
            );
        }
        all &= g.median_ok() && g.worst() <= ROUND_BOUND && g.builds_ok() == g.judged.len();
        within += g.within();
        rounds += g.judged.len();
    }
    let share = within as f64 / rounds.max(1) as f64;
    all &= share >= WITHIN_SHARE;
    println!(
        "  real within the sim's p5-p95: {within} of {rounds} rounds ({:.0}%, bound {:.0}%) {}",
        100.0 * share,
        100.0 * WITHIN_SHARE,
        yes(share >= WITHIN_SHARE)
    );
    let t = {
        let _q = Quiet::new(verbose);
        gates::trend(seeds)?
    };
    let ok = t.sim_late > t.sim_early;
    all &= ok;
    println!(
        "  two1 in order, only history differing: r1-r2 {:.1} s, r4-r5 {:.1} s (real {:.1}, {:.1}); r4-r5 slower in {:.0}% of seeds {}",
        t.sim_early,
        t.sim_late,
        t.real_early,
        t.real_late,
        100.0 * t.slower_share,
        yes(ok)
    );
    let g3 = {
        let _q = Quiet::new(verbose);
        gates::gate3(seeds)?
    };
    println!(
        "gate 3: Nix on the same model, {:.2} s a remote build besides the build (fitted on full1)",
        g3.overhead
    );
    for (name, real, sim, quiet) in &g3.makespans {
        let off = (sim - real) / real;
        let ok = off.abs() <= 0.05;
        all &= ok;
        println!(
            "  {name:<24} real {real:7.1}  sim {sim:7.1}  {:+5.1}% (bound 5%) {}; with no noise {quiet:7.1} ({:+.1}%)",
            100.0 * off,
            yes(ok),
            100.0 * (quiet - real) / real
        );
    }
    let ok = g3.wave_sim == g3.wave;
    all &= ok;
    println!(
        "  full2 r1's first wave: {} builds; the hook puts {} where the log has them in the log's order, {} in the simulated order {}",
        g3.wave,
        g3.wave_hook,
        g3.wave_sim,
        yes(ok)
    );
    let ok = g3.deployed >= 1.25 * g3.full;
    all &= ok;
    println!(
        "  three6's deployed pool (Callisto 2, saturn 4): {:.1} s against full1's {:.1} s ({:+.0}%, bound +25%; real 180.3 against 120.3) {}",
        g3.deployed,
        g3.full,
        100.0 * (g3.deployed / g3.full - 1.0),
        yes(ok)
    );
    for (name, tk, nix) in &g3.versus {
        let faster = 1.0 - tk / nix;
        let ok = if name.ends_with("full2") {
            (0.08..=0.22).contains(&faster)
        } else {
            faster.abs() <= 0.15
        };
        all &= ok;
        println!(
            "  {name:<24} triskaidekaphile {tk:7.1}  Nix {nix:7.1}: {:.0}% faster (bound {}) {}",
            100.0 * faster,
            if name.ends_with("full2") {
                "8-22%"
            } else {
                "within 15% either way"
            },
            yes(ok)
        );
    }
    Ok(all)
}

pub fn main(args: &[String]) -> Result<bool, String> {
    let mut seeds = 50;
    let mut verbose = false;
    let mut sets = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--seeds" => {
                seeds = it
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or("--seeds takes a number")?
            }
            "-v" => verbose = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(true);
            }
            s if s.starts_with('-') => return Err(USAGE.into()),
            s => sets.push(s.to_string()),
        }
    }
    match sets.first().map(String::as_str) {
        None => Err(USAGE.into()),
        Some("gates") => gates(seeds, verbose),
        Some(_) => {
            for name in &sets {
                let set = Set::load(name)?;
                let judged = {
                    let _q = Quiet::new(verbose);
                    closed::judge(&set, seeds)
                };
                println!("{}", set.name);
                print_rounds(&judged);
                for j in &judged {
                    let n = j.fitted.len().max(1) as f64;
                    let mut placements: std::collections::BTreeMap<String, usize> =
                        std::collections::BTreeMap::new();
                    for l in &j.long_on {
                        let mut v: Vec<String> =
                            l.iter().map(|(name, on)| format!("{name}@{on}")).collect();
                        v.sort();
                        *placements.entry(v.join(" ")).or_default() += 1;
                    }
                    println!(
                        "  {:>6} fitted share of build seconds {:.0}%, last build fitted in {:.0}% of seeds, second runs median {}; long builds won on: {placements:?}",
                        j.round.tag(),
                        100.0 * j.fitted.iter().map(|f| f.0).sum::<f64>() / n,
                        100.0 * j.fitted.iter().filter(|f| f.1).count() as f64 / n,
                        closed::quantile(
                            &j.races.iter().map(|&r| r as f64).collect::<Vec<_>>(),
                            0.5
                        ),
                    );
                }
            }
            Ok(true)
        }
    }
}

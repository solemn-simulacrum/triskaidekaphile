//! Build dirs in RAM, decided per build (`crate::scratch`), against the
//! scripted world.

use super::*;
use crate::executor::RamDir;
use crate::history::{Footprint, Measured};
use crate::scratch::Scratch;
use crate::worker::usage::Reported;

#[test]
fn a_build_that_fails_in_ram_is_built_again_on_disk_and_kept_there() {
    let spec: &[Spec] = &[
        ("fits", K::Build, &[], 10.0, 1.0),
        ("overflows", K::Build, &[], 10.0, 1.0),
        ("unknown", K::Build, &[], 10.0, 1.0),
        ("too-big", K::Build, &[], 10.0, 1.0),
    ];
    let (mut plan, mut drvs) = plan_of(spec);
    let mut home = Profile::new(
        "daemon".into(),
        Resources {
            cpu_milli: 8000,
            mem_mb: 16000,
            net_slots: 4,
            disk_iops: 100_000,
        },
        Platform::new(&["x86_64-linux"], &[]),
    );
    home.physical_cores = 4;
    home.ram_dir = Some(RamDir {
        path: "/nix/var/nix/builds-ram".into(),
        free_mb: 4000,
    });
    let profiles = vec![home];
    // three of them ran on disk before, peaking at 100 MiB, or at 3 GiB,
    // which twice over is more than the RAM dir has
    let mut history = History::default();
    for (i, peak_mb) in [(0, 100), (1, 100), (3, 3000)] {
        let s = crate::cost::subject(&plan.nodes[i], JobKind::Build);
        let m = Measured {
            wall: secs(10.0),
            usage: Usage::Daemon(Reported {
                cpu: secs(10.0),
                peak_mem: Some(peak_mb << 20),
                disk: None,
            }),
            scratch: Scratch::Disk,
        };
        history.record_job(&s, &m);
        history.record_job_on(&s, "local", &m);
    }
    let seats: Vec<crate::cost::Seat> = profiles.iter().map(Profile::seat).collect();
    let estimates = crate::cost::estimate_all(&plan, &history, &seats);
    let rank = crate::cost::ranks(&plan, |n| estimates[0][n.ix()].duration);
    let holdings = Mutex::new(Holdings::new(1));
    let mut world = Scripted {
        now: Duration::ZERO,
        machines: vec![MACHINE],
        spec,
        profiles: &profiles,
        holdings: &holdings,
        answered: BTreeSet::new(),
        going: BTreeMap::new(),
        growths: VecDeque::new(),
    };
    let report = run(
        Inputs {
            plan: &mut plan,
            drvs: &mut drvs,
            profiles: &profiles,
            history: &mut history,
            estimates,
            rank,
            quiet: true,
            nar_cache: None,
            feeding: false,
            holdings: &holdings,
        },
        &mut world,
    );
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.requeued, 1);
    // every start, in order: (node, MiB of the RAM dir it was given)
    let starts: Vec<(u64, Option<u64>)> = serde_json::to_value(&report.events)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "start")
        .map(|e| (e["node"].as_u64().unwrap(), e["ram_mb"].as_u64()))
        .collect();
    let of = |node: u64| -> Vec<Option<u64>> {
        starts.iter().filter(|s| s.0 == node).map(|s| s.1).collect()
    };
    // a first run in RAM gets twice its disk peak and a quarter more
    assert_eq!(of(0), [Some(250)]);
    assert_eq!(of(1), [Some(250), None], "in RAM, then on disk");
    assert_eq!(of(2), [None], "never measured: disk");
    assert_eq!(of(3), [None], "7,500 MiB is more than the RAM dir has");
    let s = |i: usize| crate::cost::subject(&plan.nodes[i], JobKind::Build);
    assert_eq!(history.footprint(&s(1), "local"), Footprint::Refused);
    assert_eq!(history.footprint(&s(0), "local"), Footprint::OnDisk(100.0));
}

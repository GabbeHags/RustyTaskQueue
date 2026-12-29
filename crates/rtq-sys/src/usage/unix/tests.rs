use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process;

use proptest::prelude::*;

use super::*;

fn client_of(gpu: &str, id: u64, engines: &[(&str, u64, u64)], memory: Option<u64>) -> Client {
    Client {
        gpu: gpu.into(),
        id,
        engines: engines
            .iter()
            .map(|&(name, ns, capacity)| (name.into(), ns, capacity))
            .collect(),
        memory,
    }
}

fn used(id: &str, busy: f64, memory: u64) -> GpuUse {
    GpuUse {
        id: id.into(),
        busy,
        memory,
    }
}

#[test]
fn a_gpu_file_tells_engine_time_and_its_own_memory() {
    let info = "pos:\t0\ndrm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\n\
                drm-client-id:\t7\ndrm-engine-gfx:\t500 ns\ndrm-engine-enc:\t40 ns\n\
                drm-engine-capacity-enc:\t2\ndrm-memory-vram:\t9 KiB\n\
                drm-resident-vram0:\t2 MiB\ndrm-memory-gtt:\t4 KiB\n";
    let expected = client_of(
        "0000:03:00.0",
        7,
        &[("gfx", 500, 1), ("enc", 40, 2)],
        Some(2 << 20),
    );
    assert_eq!(client(info), Some(expected));
    assert_eq!(client("pos:\t0\n"), None);
}

#[test]
fn the_memory_of_each_region_of_a_gpu_is_added_up() {
    let asked = "drm-client-id:\t1\ndrm-memory-vram0:\t2 KiB\ndrm-memory-vram1:\t3 KiB\n";
    assert_eq!(client(asked).unwrap().memory, Some(5 << 10));
    let resident = "drm-resident-vram0:\t4 KiB\ndrm-resident-vram1:\t5 KiB\n";
    let both = format!("{asked}{resident}");
    assert_eq!(client(&both).unwrap().memory, Some(9 << 10));
}

#[test]
fn only_the_gpu_files_of_a_process_are_read() {
    let folder = std::env::temp_dir().join(format!("rtq-sys-fds-{}", process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(folder.join("fd")).unwrap();
    fs::create_dir_all(folder.join("fdinfo")).unwrap();
    // The links need not lead anywhere, so no GPU is needed.
    for (number, opened, id) in [("3", "/dev/dri/renderD128", 7), ("4", "/dev/null", 8)] {
        symlink(opened, folder.join("fd").join(number)).unwrap();
        let info = format!("drm-pdev:\ta\ndrm-client-id:\t{id}\n");
        fs::write(folder.join("fdinfo").join(number), info).unwrap();
    }
    assert_eq!(clients(&folder), [client_of("a", 7, &[], None)]);
    fs::remove_dir_all(&folder).unwrap();
    assert_eq!(clients(&folder), []);
}

#[cfg(target_os = "linux")]
#[test]
fn gpus_are_looked_at_where_their_use_is_reported() {
    // As on a machine with such a GPU, which the one that tests need not have.
    let mut meter = Meter::new();
    meter.reports = true;
    let before = meter.looked;
    let reading = meter.read(&[process::id()]);
    assert!(reading.busy_measured);
    assert!(reading.gpu_memory_measured);
    assert!(meter.looked > before);
}

#[test]
fn sizes_are_read_with_their_units() {
    assert_eq!(bytes("3"), Some(3));
    assert_eq!(bytes("3 kB"), Some(3 << 10));
    assert_eq!(bytes("3 KiB"), Some(3 << 10));
    assert_eq!(bytes("3 MiB"), Some(3 << 20));
    assert_eq!(bytes("3 GiB"), Some(3 << 30));
    assert_eq!(bytes("3 TiB"), None);
    assert_eq!(bytes(""), None);
    assert_eq!(bytes(&format!("{} KiB", u64::MAX)), None);
}

#[test]
fn a_gpu_is_as_busy_as_its_busiest_engine_since_the_last_look() {
    let mut engines = EngineTimes::new();
    let first = [
        client_of("a", 1, &[("gfx", 100, 1), ("enc", 600, 2)], Some(5)),
        client_of("a", 2, &[("gfx", 150, 1)], Some(7)),
        // The same open file, held by a second process.
        client_of("a", 2, &[("gfx", 150, 1)], Some(7)),
        client_of("idle", 3, &[("gfx", 0, 1)], None),
        client_of("memory only", 4, &[], Some(9)),
    ];
    // `gfx` had 250 of 1000 ns, and each of the two `enc` engines 300.
    let expected = [used("a", 30.0, 12), used("memory only", 0.0, 9)];
    assert_eq!(gpu_use(&mut engines, 1000.0, first), expected);
    let second = [client_of("a", 1, &[("gfx", 600, 1), ("enc", 600, 2)], None)];
    assert_eq!(gpu_use(&mut engines, 1000.0, second), [used("a", 50.0, 0)]);
    // More time than has passed, as the two looks are not taken at once.
    let third = [client_of("a", 1, &[("gfx", 9000, 1)], None)];
    assert_eq!(gpu_use(&mut engines, 1000.0, third), [used("a", 100.0, 0)]);
}

/// A folder like `/sys/class/drm`, with one device for each driver.
fn drm_class(name: &str, drivers: &[&str]) -> PathBuf {
    let class = std::env::temp_dir().join(format!("rtq-sys-drm-{name}-{}", process::id()));
    let _ = fs::remove_dir_all(&class);
    // As the kernel does, a file beside the devices.
    fs::create_dir_all(&class).unwrap();
    fs::write(class.join("version"), "drm 1.1.0\n").unwrap();
    for (card, driver) in drivers.iter().enumerate() {
        let device = class.join(format!("card{card}/device"));
        fs::create_dir_all(&device).unwrap();
        symlink(
            format!("../../bus/pci/drivers/{driver}"),
            device.join("driver"),
        )
        .unwrap();
    }
    class
}

#[test]
fn use_is_measured_when_any_gpu_has_a_driver_that_reports_it() {
    let cases: [(&[&str], bool); 9] = [
        (&[], false),
        (&["nvidia"], false),
        (&["amdgpu"], true),
        (&["i915"], true),
        (&["xe"], true),
        (&["msm"], true),
        (&["panfrost"], true),
        (&["v3d"], true),
        (&["nvidia", "i915"], true),
    ];
    for (drivers, reports) in cases {
        let class = drm_class("cases", drivers);
        assert_eq!(reports_use(&class), reports, "{drivers:?}");
        fs::remove_dir_all(class).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_look_tells_the_memory_of_running_processes() {
    let mut meter = Meter::new();
    // Far more than the kernel's count can be off by: it adds up the pages of
    // each processor only now and then.
    let held = std::hint::black_box(vec![1u8; 64 << 20]);
    let own = meter.read(&[process::id()]);
    assert!(
        own.memory.unwrap() >= u64::try_from(held.len()).unwrap() / 2,
        "{own:?}"
    );
    assert!(!own.memory_with_shared);
    let reports = reports_use(Path::new("/sys/class/drm"));
    assert_eq!(own.busy_measured, reports);
    assert_eq!(own.gpu_memory_measured, reports);
    // No process has this id.
    assert_eq!(meter.read(&[u32::MAX]).memory, None);
    assert_eq!(meter.read(&[]).memory, None);
}

#[test]
fn the_pages_of_a_small_process_are_counted() {
    let status = |all: u64| format!("Name:\tsh\nVmRSS:\t{all} kB\nRssAnon:\t0 kB\n");
    let rollup = || Some("Rss: 900 kB\nAnonymous: 100 kB\n".to_string());
    let limit = COUNT_BELOW >> 10;
    assert_eq!(own_memory(&status(limit - 1), rollup), Some(100 << 10));
    assert_eq!(own_memory(&status(limit), rollup), Some(0));
    assert_eq!(own_memory(&status(1), || None), Some(0));
    // A process that has ended but is not yet collected has no memory.
    assert_eq!(own_memory("Name:\tsh\n", rollup), None);
}

#[cfg(target_os = "linux")]
#[test]
fn a_small_process_is_not_said_to_use_no_memory() {
    let mut child = process::Command::new("sleep").arg("60").spawn().unwrap();
    let memory = anonymous(child.id());
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(memory.unwrap() > 0, "{memory:?}");
}

mod properties {
    use super::*;

    /// An engine: its name, time and how many there are of it.
    fn engine_list() -> impl Strategy<Value = Vec<(String, u64, u64)>> {
        prop::collection::btree_map("[a-z]{1,6}", (any::<u32>(), 1..5u64), 0..4).prop_map(|all| {
            all.into_iter()
                .map(|(name, (ns, capacity))| (name, u64::from(ns), capacity))
                .collect()
        })
    }

    fn any_client() -> impl Strategy<Value = Client> {
        (
            "[ab]",
            0..6u64,
            engine_list(),
            prop::option::of(0..1u64 << 40),
        )
            .prop_map(|(gpu, id, engines, memory)| Client {
                gpu,
                id,
                engines,
                memory,
            })
    }

    /// The text of the `fdinfo` file of a client.
    fn written(client: &Client) -> String {
        let mut text = format!(
            "pos:\t0\nflags:\t02\ndrm-pdev:\t{}\ndrm-client-id:\t{}\n",
            client.gpu, client.id
        );
        for (name, ns, capacity) in &client.engines {
            text += &format!("drm-engine-{name}:\t{ns} ns\n");
            if *capacity > 1 {
                text += &format!("drm-engine-capacity-{name}:\t{capacity}\n");
            }
        }
        if let Some(memory) = client.memory {
            text += &format!("drm-resident-vram:\t{memory}\n");
        }
        text
    }

    proptest! {
        #[test]
        fn only_a_small_process_has_its_pages_counted(
            all in prop_oneof![0..COUNT_BELOW >> 10, COUNT_BELOW >> 10..1 << 30],
            quick in 0..1u64 << 30,
            counted in prop::option::of(0..1u64 << 30),
        ) {
            let status = format!("VmRSS:\t{all} kB\nRssAnon:\t{quick} kB\n");
            let mut walked = false;
            let memory = own_memory(&status, || {
                walked = true;
                counted.map(|n| format!("Anonymous: {n} kB\n"))
            });
            let small = all < COUNT_BELOW >> 10;
            prop_assert_eq!(walked, small);
            let expected = counted.filter(|_| small).unwrap_or(quick);
            prop_assert_eq!(memory, Some(expected << 10));
        }

        #[test]
        fn a_written_gpu_file_reads_back(mut client in any_client()) {
            prop_assert_eq!(super::super::client(&written(&client)).map(|mut read| {
                read.engines.sort();
                read
            }), {
                client.engines.sort();
                Some(client)
            });
        }

        #[test]
        fn any_text_is_read_without_a_panic(text in "(drm-[a-z-]{0,20}:[ \t]?[0-9]{0,25}( [KMG]iB| ns)?\n|.{0,20}\n){0,12}") {
            client(&text);
        }

        #[test]
        fn a_look_counts_each_open_file_once(
            clients in prop::collection::vec(any_client(), 0..8),
            passed in 1..1_000_000u32,
        ) {
            let passed = f64::from(passed);
            let once = gpu_use(&mut EngineTimes::new(), passed, clients.clone());
            let twice: Vec<Client> = clients.iter().chain(&clients).cloned().collect();
            prop_assert_eq!(&once, &gpu_use(&mut EngineTimes::new(), passed, twice));

            let mut files = HashSet::new();
            let memory: u64 = clients
                .iter()
                .filter(|c| files.insert((&c.gpu, c.id)))
                .filter_map(|c| c.memory)
                .sum();
            prop_assert_eq!(once.iter().map(|g| g.memory).sum::<u64>(), memory);
            for gpu in &once {
                prop_assert!((0.0..=100.0).contains(&gpu.busy), "{:?}", gpu);
            }
        }

        #[test]
        fn a_second_look_at_the_same_times_finds_nothing_busy(
            clients in prop::collection::vec(any_client(), 0..8),
        ) {
            // Clients that share an id would be one open file with two states.
            let mut files = HashSet::new();
            let clients: Vec<Client> = clients
                .into_iter()
                .filter(|c| files.insert((c.gpu.clone(), c.id)))
                .collect();
            let mut engines = EngineTimes::new();
            gpu_use(&mut engines, 1.0, clients.clone());
            prop_assert!(gpu_use(&mut engines, 1.0, clients).iter().all(|g| g.busy == 0.0));
        }
    }
}

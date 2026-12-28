use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::time::Instant;

use crate::{GpuUse, Reading};

/// Reads what GPU drivers put in `/proc`. NVIDIA's own driver puts nothing
/// there, so its GPUs are not measured.
pub struct Meter {
    /// The time each client has had of each engine, in nanoseconds.
    engines: HashMap<(String, u64, String), u64>,
    looked: Instant,
    /// Whether a GPU here has a driver that reports use.
    reports: bool,
}

/// What one open GPU file says.
#[derive(Debug, Default, PartialEq)]
struct Client {
    gpu: String,
    id: u64,
    /// Nanoseconds of each engine, and how many such engines there are.
    engines: Vec<(String, u64, u64)>,
    memory: Option<u64>,
}

impl Meter {
    pub fn new() -> Meter {
        let reports = fs::read_dir("/sys/class/drm")
            .into_iter()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.ok()?.path().join("device/driver")).ok())
            .any(|driver| {
                let name = driver.file_name().and_then(|n| n.to_str());
                matches!(
                    name,
                    Some("amdgpu" | "i915" | "xe" | "msm" | "panfrost" | "v3d")
                )
            });
        Meter {
            engines: HashMap::new(),
            looked: Instant::now(),
            reports,
        }
    }

    pub fn read(&mut self, pids: &[u32]) -> Reading {
        let memory: Vec<u64> = pids.iter().filter_map(|&pid| anonymous(pid)).collect();
        let mut reading = Reading {
            memory: (!memory.is_empty()).then(|| memory.iter().sum()),
            busy_measured: self.reports,
            gpu_memory_measured: self.reports,
            ..Reading::default()
        };
        if !self.reports {
            return reading;
        }
        let now = Instant::now();
        let passed = now.duration_since(self.looked).as_nanos().max(1) as f64;
        self.looked = now;
        // The same open file is often held by several processes.
        let mut seen = HashSet::new();
        let mut busy: BTreeMap<(String, String), f64> = BTreeMap::new();
        let mut gpus: BTreeMap<String, GpuUse> = BTreeMap::new();
        for client in pids.iter().flat_map(|&pid| clients(pid)) {
            if !seen.insert((client.gpu.clone(), client.id)) {
                continue;
            }
            gpus.entry(client.gpu.clone()).or_default().memory += client.memory.unwrap_or(0);
            for (engine, total, capacity) in client.engines {
                let key = (client.gpu.clone(), client.id, engine.clone());
                // One not seen before was opened since the last look.
                let before = self.engines.insert(key, total).unwrap_or(0);
                let share = total.saturating_sub(before) as f64 / passed / capacity as f64;
                *busy.entry((client.gpu.clone(), engine)).or_default() += share * 100.0;
            }
        }
        for ((gpu, _), percent) in busy {
            let gpu = gpus.entry(gpu).or_default();
            gpu.busy = gpu.busy.max(percent.min(100.0));
        }
        reading.gpus = gpus
            .into_iter()
            .filter(|(_, gpu)| gpu.busy > 0.0 || gpu.memory > 0)
            .map(|(id, gpu)| GpuUse { id, ..gpu })
            .collect();
        reading
    }
}

impl Default for Meter {
    fn default() -> Meter {
        Meter::new()
    }
}

/// The RAM a process has to itself. Shared pages would count once for each
/// process, and splitting them fairly means walking its page tables, which
/// slows the process down.
fn anonymous(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .and_then(bytes)
}

/// Parses "12 KiB" and the like.
fn bytes(text: &str) -> Option<u64> {
    let mut words = text.split_whitespace();
    let number: u64 = words.next()?.parse().ok()?;
    let unit = match words.next() {
        None => 1,
        Some("kB" | "KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some("GiB") => 1 << 30,
        Some(_) => return None,
    };
    number.checked_mul(unit)
}

fn clients(pid: u32) -> Vec<Client> {
    let open = fs::read_dir(format!("/proc/{pid}/fd"));
    open.into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            // Only GPU files are read: a process can have very many others.
            if !fs::read_link(entry.path()).ok()?.starts_with("/dev/dri") {
                return None;
            }
            let name = entry.file_name();
            let info = format!("/proc/{pid}/fdinfo/{}", name.to_str()?);
            client(&fs::read_to_string(info).ok()?)
        })
        .collect()
}

/// Reads the format of the kernel's `drm-usage-stats`.
fn client(info: &str) -> Option<Client> {
    let mut found = Client::default();
    let mut id = None;
    let mut capacities = HashMap::new();
    // Newer drivers say what is in RAM; older ones what was asked for.
    let (mut resident, mut asked) = (None::<u64>, None::<u64>);
    for line in info.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if key == "drm-pdev" {
            found.gpu = value.to_string();
        } else if key == "drm-client-id" {
            id = value.parse().ok();
        } else if let Some(engine) = key.strip_prefix("drm-engine-capacity-") {
            capacities.insert(engine, value.parse::<u64>().unwrap_or(1).max(1));
        } else if let Some(engine) = key.strip_prefix("drm-engine-") {
            if let Some(ns) = value.strip_suffix("ns").and_then(|n| n.trim().parse().ok()) {
                found.engines.push((engine.to_string(), ns, 1));
            }
        } else if key.starts_with("drm-resident-vram") {
            resident = Some(resident.unwrap_or(0) + bytes(value)?);
        } else if key.starts_with("drm-memory-vram") {
            asked = Some(asked.unwrap_or(0) + bytes(value)?);
        }
    }
    for (engine, _, capacity) in &mut found.engines {
        *capacity = capacities.get(engine.as_str()).copied().unwrap_or(1);
    }
    found.id = id?;
    found.memory = resident.or(asked);
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::{Client, client};

    #[test]
    fn a_gpu_file_tells_engine_time_and_its_own_memory() {
        let info = "pos:\t0\ndrm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\n\
                    drm-client-id:\t7\ndrm-engine-gfx:\t500 ns\ndrm-engine-enc:\t40 ns\n\
                    drm-engine-capacity-enc:\t2\ndrm-memory-vram:\t9 KiB\n\
                    drm-resident-vram0:\t2 MiB\ndrm-memory-gtt:\t4 KiB\n";
        let expected = Client {
            gpu: "0000:03:00.0".into(),
            id: 7,
            engines: vec![("gfx".into(), 500, 1), ("enc".into(), 40, 2)],
            memory: Some(2 << 20),
        };
        assert_eq!(client(info), Some(expected));
        assert_eq!(client("pos:\t0\n"), None);
    }
}

//! What a set of processes uses of memory and of the GPUs, at one look. CPU
//! time is asked of the `ProcessTree`, as only it knows of ended processes.

pub use imp::Meter;

#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

/// What the processes use of one GPU.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuUse {
    /// Tells the GPUs apart from one look to the next.
    pub id: String,
    /// The busiest of its engines since the last look, in percent.
    pub busy: f64,
    /// Its own memory in use, in bytes; not the RAM that it shares.
    pub memory: u64,
}

/// One look. `None` is what cannot be measured here.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    /// Bytes of RAM.
    pub memory: Option<u64>,
    /// `memory` counts shared pages, once for each process that has them.
    pub memory_with_shared: bool,
    /// Whether how busy the GPUs are, and their memory, can be told.
    pub busy_measured: bool,
    pub gpu_memory_measured: bool,
    /// The GPUs that the processes use; others are left out.
    pub gpus: Vec<GpuUse>,
}

#[cfg(windows)]
mod windows {
    use std::collections::{BTreeMap, HashSet};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
        PdhOpenQueryW,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    use super::{GpuUse, Reading};

    /// The counters that Task Manager's GPU numbers come from too.
    pub struct Meter {
        query: PDH_HQUERY,
        busy: Option<PDH_HCOUNTER>,
        memory: Option<PDH_HCOUNTER>,
    }

    impl Meter {
        /// How busy a GPU was is counted from here to the first look.
        pub fn new() -> Meter {
            let mut query = std::ptr::null_mut();
            // SAFETY: no data source, and `query` is valid for writes.
            let opened = unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) } == 0;
            let add = |path: &str| {
                if !opened {
                    return None;
                }
                let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
                let mut counter = std::ptr::null_mut();
                // SAFETY: the query is open, the path ends with a zero and
                // `counter` is valid for writes.
                let status =
                    unsafe { PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) };
                (status == 0).then_some(counter)
            };
            let busy = add(r"\GPU Engine(*)\Utilization Percentage");
            let memory = add(r"\GPU Process Memory(*)\Dedicated Usage");
            let meter = Meter {
                query,
                busy,
                memory,
            };
            meter.collect();
            meter
        }

        fn collect(&self) -> bool {
            // SAFETY: only asked when a counter was added to the open query.
            (self.busy.is_some() || self.memory.is_some())
                && unsafe { PdhCollectQueryData(self.query) } == 0
        }

        pub fn read(&mut self, pids: &[u32]) -> Reading {
            let mut reading = Reading::default();
            let mut total = 0;
            let mut any = false;
            for (bytes, shared) in pids.iter().filter_map(|&pid| process_memory(pid)) {
                total += bytes;
                any = true;
                reading.memory_with_shared |= shared;
            }
            reading.memory = any.then_some(total);
            if !self.collect() {
                return reading;
            }
            let pids: HashSet<u32> = pids.iter().copied().collect();
            // Each engine of each GPU, over all the processes.
            let mut engines: BTreeMap<(String, String), f64> = BTreeMap::new();
            let mut memory: BTreeMap<String, u64> = BTreeMap::new();
            // No instance at all means no GPU that reports, not an idle one.
            if let Some(items) = self.busy.and_then(values) {
                reading.busy_measured = !items.is_empty();
                for (name, value) in items {
                    if let Some((pid, gpu, engine)) = instance(&name)
                        && pids.contains(&pid)
                    {
                        *engines.entry((gpu, engine)).or_default() += value;
                    }
                }
            }
            if let Some(items) = self.memory.and_then(values) {
                reading.gpu_memory_measured = !items.is_empty();
                for (name, value) in items {
                    if let Some((pid, gpu, _)) = instance(&name)
                        && pids.contains(&pid)
                    {
                        *memory.entry(gpu).or_default() += value.max(0.0) as u64;
                    }
                }
            }
            let mut gpus: BTreeMap<String, GpuUse> = BTreeMap::new();
            for ((id, _), busy) in engines {
                let gpu = gpus.entry(id).or_default();
                gpu.busy = gpu.busy.max(busy.min(100.0));
            }
            for (id, bytes) in memory {
                gpus.entry(id).or_default().memory = bytes;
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

    impl Drop for Meter {
        fn drop(&mut self) {
            if !self.query.is_null() {
                // SAFETY: the query is open, and closed only here.
                unsafe { PdhCloseQuery(self.query) };
            }
        }
    }

    /// The private working set, which is what Task Manager shows. Older Windows
    /// only tells the whole working set, and then the flag is set.
    fn process_memory(pid: u32) -> Option<(u64, bool)> {
        // SAFETY: opening a process by id.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: the handle is valid and nothing else owns it.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
        let ask = |counters: *mut PROCESS_MEMORY_COUNTERS, size: usize| {
            // SAFETY: the handle is open, and `size` fits in what the pointer
            // leads to.
            unsafe { K32GetProcessMemoryInfo(process.as_raw_handle(), counters, size as u32) != 0 }
        };
        let pointer = (&raw mut counters).cast();
        if ask(pointer, size_of::<PROCESS_MEMORY_COUNTERS_EX2>()) {
            return Some((counters.PrivateWorkingSetSize as u64, false));
        }
        ask(pointer, size_of::<PROCESS_MEMORY_COUNTERS>())
            .then_some((counters.WorkingSetSize as u64, true))
    }

    /// The name and value of every instance of a counter.
    fn values(counter: PDH_HCOUNTER) -> Option<Vec<(String, f64)>> {
        // `u64` keeps the items, and the doubles in them, aligned.
        let mut buffer: Vec<u64> = Vec::new();
        // More processes can appear between asking for the size and reading.
        for _ in 0..3 {
            let mut bytes = (buffer.len() * 8) as u32;
            let mut count = 0;
            let items = if buffer.is_empty() {
                std::ptr::null_mut()
            } else {
                buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>()
            };
            // SAFETY: the counter belongs to an open query, and `bytes` is the
            // size of what `items` points to.
            let status = unsafe {
                PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, items)
            };
            if status == PDH_MORE_DATA {
                buffer = vec![0; (bytes as usize).div_ceil(8) + 512];
                continue;
            }
            if status != 0 {
                return None;
            }
            if items.is_null() {
                return Some(Vec::new());
            }
            // SAFETY: the call filled in this many items at the start.
            let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
            return Some(
                items
                    .iter()
                    // 0 and 1 say that the value is good.
                    .filter(|item| item.FmtValue.CStatus <= 1)
                    .map(|item| {
                        // SAFETY: the name ends with a zero, further on in the
                        // same buffer.
                        let name = unsafe { wide_string(item.szName) };
                        // SAFETY: a double was asked for.
                        let value = unsafe { item.FmtValue.Anonymous.doubleValue };
                        (name, value)
                    })
                    .collect(),
            );
        }
        None
    }

    /// # Safety
    /// `text` must point to UTF-16 that ends with a zero.
    unsafe fn wide_string(text: *const u16) -> String {
        let mut length = 0;
        loop {
            // SAFETY: the zero has not been reached, so this is in the text.
            let at = unsafe { text.add(length) };
            // SAFETY: the same.
            if unsafe { *at } == 0 {
                break;
            }
            length += 1;
        }
        // SAFETY: that many units were just read.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
    }

    /// The process, GPU and engine of a name such as
    /// `pid_12_luid_0x00000000_0x0000d1a2_phys_0_eng_3_engtype_3D`. The names
    /// of the memory counter stop before the engine.
    fn instance(name: &str) -> Option<(u32, String, String)> {
        let (pid, rest) = name.strip_prefix("pid_")?.split_once('_')?;
        let (gpu, engine) = rest.split_once("_eng_").unwrap_or((rest, ""));
        Some((pid.parse().ok()?, gpu.to_string(), engine.to_string()))
    }

    #[cfg(test)]
    mod tests {
        use super::instance;

        #[test]
        fn counter_instances_name_a_process_a_gpu_and_an_engine() {
            let gpu = "luid_0x00000000_0x0000d1a2_phys_0";
            assert_eq!(
                instance(&format!("pid_12_{gpu}_eng_3_engtype_3D")),
                Some((12, gpu.into(), "3_engtype_3D".into()))
            );
            assert_eq!(
                instance(&format!("pid_7_{gpu}")),
                Some((7, gpu.into(), String::new()))
            );
            assert_eq!(instance("_Total"), None);
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::fs;
    use std::time::Instant;

    use super::{GpuUse, Reading};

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
}

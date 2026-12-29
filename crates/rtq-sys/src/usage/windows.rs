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

use crate::{GpuUse, Reading};

/// The counters that Task Manager's GPU numbers come from too.
pub struct Meter {
    query: PDH_HQUERY,
    busy: Option<PDH_HCOUNTER>,
    memory: Option<PDH_HCOUNTER>,
}

impl Meter {
    /// How busy a GPU was is counted from here to the first look.
    pub fn new() -> Meter {
        Meter::counting(
            r"\GPU Engine(*)\Utilization Percentage",
            r"\GPU Process Memory(*)\Dedicated Usage",
        )
    }

    /// Reads how busy the GPUs are, and their memory, from these counters.
    fn counting(busy: &str, memory: &str) -> Meter {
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
            let status = unsafe { PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) };
            (status == 0).then_some(counter)
        };
        let busy = add(busy);
        let memory = add(memory);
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
        let mut reading = add_up(pids.iter().filter_map(|&pid| process_memory(pid)));
        if self.collect() {
            let busy = self.busy.and_then(values);
            let memory = self.memory.and_then(values);
            add_gpus(&mut reading, pids, busy, memory);
        }
        reading
    }
}

/// The memory of all the processes, `None` if there is none to tell of, and
/// whether any of it counts shared pages.
fn add_up(processes: impl Iterator<Item = (u64, bool)>) -> Reading {
    let mut reading = Reading::default();
    for (bytes, shared) in processes {
        *reading.memory.get_or_insert(0) += bytes;
        reading.memory_with_shared |= shared;
    }
    reading
}

/// Adds what the processes use of each GPU, out of every instance of the two
/// counters. `None` is a counter that could not be read.
fn add_gpus(
    reading: &mut Reading,
    pids: &[u32],
    busy: Option<Vec<(String, f64)>>,
    memory: Option<Vec<(String, f64)>>,
) {
    let pids: HashSet<u32> = pids.iter().copied().collect();
    // Each engine of each GPU, over all the processes.
    let mut engines: BTreeMap<(String, String), f64> = BTreeMap::new();
    let mut bytes: BTreeMap<String, u64> = BTreeMap::new();
    // No instance at all means no GPU that reports, not an idle one.
    if let Some(items) = busy {
        reading.busy_measured = !items.is_empty();
        for (name, value) in items {
            if let Some((pid, gpu, engine)) = instance(&name)
                && pids.contains(&pid)
            {
                *engines.entry((gpu, engine)).or_default() += value;
            }
        }
    }
    if let Some(items) = memory {
        reading.gpu_memory_measured = !items.is_empty();
        for (name, value) in items {
            if let Some((pid, gpu, _)) = instance(&name)
                && pids.contains(&pid)
            {
                *bytes.entry(gpu).or_default() += value.max(0.0) as u64;
            }
        }
    }
    let mut gpus: BTreeMap<String, GpuUse> = BTreeMap::new();
    for ((id, _), busy) in engines {
        let gpu = gpus.entry(id).or_default();
        gpu.busy = gpu.busy.max(busy.min(100.0));
    }
    for (id, bytes) in bytes {
        gpus.entry(id).or_default().memory = bytes;
    }
    reading.gpus = gpus
        .into_iter()
        .filter(|(_, gpu)| gpu.busy > 0.0 || gpu.memory > 0)
        .map(|(id, gpu)| GpuUse { id, ..gpu })
        .collect();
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
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    use super::*;

    /// Counters that every Windows has, with or without a GPU.
    const WORKING_SET: &str = r"\Process(*)\Working Set";
    const PROCESS_ID: &str = r"\Process(*)\ID Process";
    const NO_COUNTER: &str = r"\No Such Object(*)\Nothing";

    const GPU: &str = "luid_0x00000000_0x0000d1a2_phys_0";
    const OTHER_GPU: &str = "luid_0x00000000_0x0000ffff_phys_0";

    fn engine(pid: u32, gpu: &str, engine: u32, busy: f64) -> (String, f64) {
        (format!("pid_{pid}_{gpu}_eng_{engine}_engtype_3D"), busy)
    }

    fn gpu_memory(pid: u32, gpu: &str, bytes: f64) -> (String, f64) {
        (format!("pid_{pid}_{gpu}"), bytes)
    }

    fn gpu_use(id: &str, busy: f64, memory: u64) -> GpuUse {
        GpuUse {
            id: id.into(),
            busy,
            memory,
        }
    }

    fn added(pids: &[u32], busy: Vec<(String, f64)>, memory: Vec<(String, f64)>) -> Reading {
        let mut reading = Reading::default();
        add_gpus(&mut reading, pids, Some(busy), Some(memory));
        reading
    }

    #[test]
    fn counter_instances_name_a_process_a_gpu_and_an_engine() {
        assert_eq!(
            instance(&format!("pid_12_{GPU}_eng_3_engtype_3D")),
            Some((12, GPU.into(), "3_engtype_3D".into()))
        );
        assert_eq!(
            instance(&format!("pid_7_{GPU}")),
            Some((7, GPU.into(), String::new()))
        );
        assert_eq!(instance("_Total"), None);
    }

    /// The memory that a look tells of these processes.
    fn summed(processes: &[(u64, bool)]) -> (Option<u64>, bool) {
        let reading = add_up(processes.iter().copied());
        (reading.memory, reading.memory_with_shared)
    }

    #[test]
    fn the_memory_of_processes_is_summed_and_one_shared_count_marks_the_sum() {
        assert_eq!(summed(&[]), (None, false));
        assert_eq!(summed(&[(0, false)]), (Some(0), false));
        assert_eq!(summed(&[(3, false), (5, false)]), (Some(8), false));
        assert_eq!(summed(&[(3, true), (5, false)]), (Some(8), true));
        assert_eq!(summed(&[(3, false), (5, true)]), (Some(8), true));
    }

    #[test]
    fn an_engine_is_summed_over_the_processes_and_the_busiest_counts() {
        let busy = vec![
            engine(1, GPU, 0, 20.0),
            engine(2, GPU, 0, 25.0),
            engine(1, GPU, 1, 30.0),
            // Not one of the processes asked about.
            engine(3, GPU, 0, 50.0),
            engine(1, OTHER_GPU, 0, 70.0),
            engine(2, OTHER_GPU, 0, 70.0),
        ];
        let reading = added(&[1, 2], busy, vec![]);
        assert_eq!(
            reading.gpus,
            [gpu_use(GPU, 45.0, 0), gpu_use(OTHER_GPU, 100.0, 0)]
        );
    }

    #[test]
    fn gpu_memory_is_summed_over_the_processes() {
        let memory = vec![
            gpu_memory(1, GPU, 100.0),
            gpu_memory(2, GPU, 11.0),
            gpu_memory(3, GPU, 1000.0),
            gpu_memory(1, OTHER_GPU, 5.0),
            gpu_memory(2, OTHER_GPU, -5.0),
        ];
        let reading = added(&[1, 2], vec![], memory);
        assert_eq!(
            reading.gpus,
            [gpu_use(GPU, 0.0, 111), gpu_use(OTHER_GPU, 0.0, 5)]
        );
    }

    #[test]
    fn a_gpu_that_the_processes_do_not_use_is_left_out() {
        let reading = added(
            &[1],
            vec![engine(1, GPU, 0, 0.0)],
            vec![gpu_memory(1, GPU, 0.0)],
        );
        assert_eq!(reading.gpus, []);
        assert!(reading.busy_measured);
        assert!(reading.gpu_memory_measured);
    }

    #[test]
    fn a_counter_without_instances_measures_nothing() {
        let reading = added(&[1], vec![], vec![]);
        assert!(!reading.busy_measured);
        assert!(!reading.gpu_memory_measured);

        let mut reading = Reading::default();
        add_gpus(&mut reading, &[1], None, None);
        assert!(!reading.busy_measured);
        assert!(!reading.gpu_memory_measured);
    }

    #[test]
    fn counters_are_collected_when_at_least_one_was_added() {
        assert!(Meter::counting(WORKING_SET, PROCESS_ID).collect());
        assert!(Meter::counting(WORKING_SET, NO_COUNTER).collect());
        assert!(Meter::counting(NO_COUNTER, WORKING_SET).collect());
        assert!(!Meter::counting(NO_COUNTER, NO_COUNTER).collect());
    }

    #[test]
    fn a_look_tells_the_memory_and_which_gpu_counters_answered() {
        let me = std::process::id();

        let reading = Meter::counting(WORKING_SET, PROCESS_ID).read(&[me]);
        assert!(reading.memory.is_some_and(|bytes| bytes > 1));
        assert!(reading.busy_measured);
        assert!(reading.gpu_memory_measured);

        let reading = Meter::counting(NO_COUNTER, NO_COUNTER).read(&[me]);
        assert!(reading.memory.is_some_and(|bytes| bytes > 1));
        assert!(!reading.busy_measured);
        assert!(!reading.gpu_memory_measured);
    }

    #[test]
    fn the_memory_of_a_running_process_is_told() {
        let (bytes, _) = process_memory(std::process::id()).unwrap();
        assert!(bytes > 1);
        // No process has this id: they are all multiples of four.
        assert_eq!(process_memory(u32::MAX), None);
    }

    #[test]
    fn every_instance_of_a_counter_has_its_name_and_value() {
        let meter = Meter::counting(PROCESS_ID, NO_COUNTER);
        let items = values(meter.busy.unwrap()).unwrap();
        let me = f64::from(std::process::id());
        let (name, _) = items.iter().find(|(_, value)| *value == me).unwrap();
        let exe = std::env::current_exe().unwrap();
        let exe = exe.file_stem().unwrap().to_str().unwrap();
        assert!(exe.starts_with(name.split('#').next().unwrap()), "{name}");
        assert!(items.len() > 1);
    }

    /// The memory that only this process has, in bytes.
    fn private_memory() -> usize {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        // SAFETY: the pseudo handle of this process is always open.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: `size` is that of what the pointer leads to.
        let asked = unsafe { K32GetProcessMemoryInfo(process, (&raw mut counters).cast(), size) };
        assert_ne!(asked, 0);
        counters.PrivateUsage
    }

    #[test]
    fn a_dropped_meter_closes_its_query() {
        let before = private_memory();
        for _ in 0..200 {
            drop(Meter::counting(WORKING_SET, NO_COUNTER));
        }
        // An open query holds about half a megabyte of what it has collected.
        // Other tests take a little memory of their own meanwhile.
        let left = private_memory().saturating_sub(before);
        assert!(left < 50 << 20, "{left} bytes left");
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;

    /// A process, a GPU, an engine and a value, as the counters tell them.
    fn instances() -> impl Strategy<Value = Vec<(u32, u8, u8, u32)>> {
        prop::collection::vec((0..4u32, 0..3u8, 0..3u8, 0..80u32), 0..24)
    }

    proptest! {
        /// Against the plain way to say it: of each GPU, the busiest engine
        /// and the memory of the processes asked about.
        #[test]
        fn a_look_tells_each_gpu_that_the_processes_use(
            busy in instances(),
            memory in instances(),
            pids in prop::collection::vec(0..4u32, 0..4),
        ) {
            let mut reading = Reading::default();
            let name = |pid, gpu, engine| format!("pid_{pid}_gpu{gpu}_eng_{engine}");
            let items = |all: &[(u32, u8, u8, u32)]| {
                all.iter()
                    .map(|&(pid, gpu, engine, value)| (name(pid, gpu, engine), f64::from(value)))
                    .collect()
            };
            add_gpus(&mut reading, &pids, Some(items(&busy)), Some(items(&memory)));

            let mut expected = Vec::new();
            for gpu in 0..3u8 {
                let of = |all: &[(u32, u8, u8, u32)], engine: Option<u8>| -> u32 {
                    all.iter()
                        .filter(|i| pids.contains(&i.0) && i.1 == gpu)
                        .filter(|i| engine.is_none_or(|engine| i.2 == engine))
                        .map(|i| i.3)
                        .sum()
                };
                let busiest = (0..3).map(|engine| of(&busy, Some(engine))).max().unwrap();
                let used = GpuUse {
                    id: format!("gpu{gpu}"),
                    busy: f64::from(busiest.min(100)),
                    memory: u64::from(of(&memory, None)),
                };
                if used.busy > 0.0 || used.memory > 0 {
                    expected.push(used);
                }
            }
            prop_assert_eq!(reading.gpus, expected);
            prop_assert_eq!(reading.busy_measured, !busy.is_empty());
            prop_assert_eq!(reading.gpu_memory_measured, !memory.is_empty());
        }

        #[test]
        fn the_memory_of_a_look_is_the_sum_over_the_processes(
            processes in prop::collection::vec((0..u64::from(u32::MAX), any::<bool>()), 0..16),
        ) {
            let reading = add_up(processes.iter().copied());
            let sum: u64 = processes.iter().map(|process| process.0).sum();
            prop_assert_eq!(reading.memory, (!processes.is_empty()).then_some(sum));
            let shared = processes.iter().any(|process| process.1);
            prop_assert_eq!(reading.memory_with_shared, shared);
        }
    }
}

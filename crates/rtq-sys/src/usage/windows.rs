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

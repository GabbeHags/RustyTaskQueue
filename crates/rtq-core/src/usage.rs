//! What a task used of the CPU, memory and GPUs over the time it ran.

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use rtq_sys::{GpuUse, Meter, ProcessTree, Reading};
use serde::{Deserialize, Serialize};

/// How long to wait between looks. Seldom, so that a benchmark is not slowed.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// The first look comes sooner, for tasks that are soon over.
const FIRST_LOOK: Duration = Duration::from_millis(500);
/// Looks closer together than this say too little, as CPU time is counted in
/// steps of several milliseconds. The last one, when a task ends, can be this
/// soon after the one before.
const SHORTEST: Duration = Duration::from_millis(250);
/// More than a graph on the page can show apart. Older points are merged in
/// pairs when there are more, however long the task runs.
const MAX_POINTS: usize = 600;

/// One number over time. The average and the maximum are kept apart from the
/// points, so that merging points does not change them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Series {
    /// `None` where it could not be measured.
    pub points: Vec<Option<f64>>,
    pub average: Option<f64>,
    pub max: Option<f64>,
    /// The seconds that the average is over.
    secs: f64,
}

impl Series {
    fn add(&mut self, value: Option<f64>, secs: f64) {
        self.points.push(value);
        let Some(value) = value else { return };
        let sum = self.average.unwrap_or(0.0) * self.secs + value * secs;
        self.secs += secs;
        let max = self.max.map_or(value, |max| max.max(value));
        // Rounding can put the mean of equal values a hair above them.
        self.average = Some((sum / self.secs).min(max));
        self.max = Some(max);
    }

    /// Merges the last two points, which cover `first` and `second` ms.
    fn merged(a: Option<f64>, first: u64, b: Option<f64>, second: u64) -> Option<f64> {
        match (a, b) {
            (Some(a), Some(b)) => {
                let (first, second) = (first as f64, second as f64);
                Some((a * first + b * second) / (first + second))
            }
            (a, b) => a.or(b),
        }
    }
}

/// What a task used of one GPU.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    #[serde(skip)]
    id: String,
    /// The busiest of its engines, in percent.
    pub busy: Series,
    /// Its own memory, in bytes.
    pub memory: Series,
}

/// What a task used, one point for each look or for several merged.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// The logical processors of the computer.
    pub cores: u32,
    /// How often rtq looks, in milliseconds. A shorter peak can be missed.
    pub look_ms: u64,
    /// When each point ends, in milliseconds after the task started.
    pub times: Vec<u64>,
    /// Processors in use.
    pub cpu: Series,
    /// RAM, in bytes, added up over the processes.
    pub memory: Series,
    /// The memory counts shared pages once for each process that has them.
    pub memory_with_shared: bool,
    pub busy_measured: bool,
    pub gpu_memory_measured: bool,
    /// The GPUs that the task used, in the order it began to.
    pub gpus: Vec<Gpu>,
    /// A GPU that was not used, which one used later starts as.
    #[serde(skip)]
    unused: Gpu,
    /// Points that cover less than this take in the next look.
    #[serde(skip)]
    point_ms: u64,
}

/// One look, and the CPU in use since the one before.
struct Sample {
    at_ms: u64,
    cpu: Option<f64>,
    reading: Reading,
}

impl Usage {
    pub(crate) fn new() -> Usage {
        Usage {
            cores: std::thread::available_parallelism().map_or(0, |n| n.get() as u32),
            look_ms: LOOK_EVERY.as_millis() as u64,
            ..Usage::default()
        }
    }

    fn series(&mut self) -> impl Iterator<Item = &mut Series> {
        [&mut self.cpu, &mut self.memory].into_iter().chain(
            self.gpus
                .iter_mut()
                .chain([&mut self.unused])
                .flat_map(|gpu| [&mut gpu.busy, &mut gpu.memory]),
        )
    }

    fn add(&mut self, sample: Sample) {
        let Sample {
            at_ms,
            cpu,
            reading,
        } = sample;
        let before = self.times.last().copied().unwrap_or(0);
        let secs = at_ms.saturating_sub(before) as f64 / 1000.0;
        self.memory_with_shared |= reading.memory_with_shared;
        self.busy_measured |= reading.busy_measured;
        self.gpu_memory_measured |= reading.gpu_memory_measured;
        for used in &reading.gpus {
            if !self.gpus.iter().any(|gpu| gpu.id == used.id) {
                let mut gpu = self.unused.clone();
                gpu.id.clone_from(&used.id);
                self.gpus.push(gpu);
            }
        }
        self.cpu.add(cpu, secs);
        self.memory.add(reading.memory.map(|n| n as f64), secs);
        // With no process left there is nothing to ask a GPU about.
        let there = reading.memory.is_some();
        let busy_measured = there && reading.busy_measured;
        let memory_measured = there && reading.gpu_memory_measured;
        let unused = GpuUse::default();
        for gpu in self.gpus.iter_mut().chain([&mut self.unused]) {
            let used = reading.gpus.iter().find(|used| used.id == gpu.id);
            let used = used.unwrap_or(&unused);
            gpu.busy.add(busy_measured.then_some(used.busy), secs);
            gpu.memory
                .add(memory_measured.then_some(used.memory as f64), secs);
        }
        self.times.push(at_ms);
        self.compact();
    }

    /// Keeps the number of points down, without touching averages and maxima.
    fn compact(&mut self) {
        let last = self.times.len() - 1;
        if last > 0 {
            let start = if last > 1 { self.times[last - 2] } else { 0 };
            let first = self.times[last - 1] - start;
            // The point before the new one is not yet as long as they are now.
            if first < self.point_ms {
                self.join(last - 1);
            }
        }
        if self.times.len() > MAX_POINTS {
            self.point_ms = 2 * self.times.last().copied().unwrap_or(0) / MAX_POINTS as u64;
            let mut at = 0;
            while at + 1 < self.times.len() {
                self.join(at);
                at += 1;
            }
        }
    }

    /// Merges the point at `at` with the one after it.
    fn join(&mut self, at: usize) {
        let start = if at > 0 { self.times[at - 1] } else { 0 };
        let first = self.times[at] - start;
        let second = self.times[at + 1] - self.times[at];
        for series in self.series() {
            let next = series.points.remove(at + 1);
            series.points[at] = Series::merged(series.points[at], first, next, second);
        }
        self.times.remove(at);
    }
}

/// Measures a running task until `ended` says so, by a message or by being
/// dropped. It has a thread of its own, as asking the GPU counters takes a
/// while, and the watching of processes must not wait for that.
pub(crate) fn measure(tree: &ProcessTree, usage: &Mutex<Usage>, ended: &Receiver<()>) {
    let started = Instant::now();
    let running = |wait| ended.recv_timeout(wait) == Err(RecvTimeoutError::Timeout);
    // A task that is over by now is left alone: there is nothing to say of it.
    if !running(SHORTEST) {
        return;
    }
    let mut meter = Meter::new();
    let mut looked = started;
    // The most CPU time seen, so that none is counted twice.
    let mut cpu_time = Duration::ZERO;
    // The processes of the last look, to find those that leave the group.
    let mut known = Vec::new();
    let mut due = started + FIRST_LOOK;
    loop {
        let going = running(due.saturating_duration_since(Instant::now()));
        let now = Instant::now();
        let passed = now.duration_since(looked);
        if going || passed >= SHORTEST {
            let cpu = tree.cpu_time(&known).map(|total| {
                let used = total.saturating_sub(cpu_time);
                cpu_time = cpu_time.max(total);
                used.as_secs_f64() / passed.as_secs_f64()
            });
            known = tree.members_now(&known);
            let pids: Vec<u32> = known.iter().map(|&(pid, _)| pid).collect();
            let reading = meter.read(&pids);
            usage.lock().unwrap_or_else(|e| e.into_inner()).add(Sample {
                at_ms: now.duration_since(started).as_millis() as u64,
                cpu,
                reading,
            });
            looked = now;
            due = now + LOOK_EVERY;
        }
        if !going {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(at_ms: u64, cpu: f64, gpus: &[(&str, f64)]) -> Sample {
        let gpus = gpus
            .iter()
            .map(|&(id, busy)| GpuUse {
                id: id.into(),
                busy,
                memory: 10,
            })
            .collect();
        Sample {
            at_ms,
            cpu: Some(cpu),
            reading: Reading {
                memory: Some(100),
                busy_measured: true,
                gpu_memory_measured: true,
                gpus,
                ..Reading::default()
            },
        }
    }

    #[test]
    fn averages_are_over_time_and_not_over_points() {
        let mut usage = Usage::new();
        usage.add(sample(1000, 4.0, &[]));
        usage.add(sample(4000, 0.0, &[]));
        assert_eq!(usage.cpu.average, Some(1.0));
        assert_eq!(usage.cpu.max, Some(4.0));
        assert!(usage.gpus.is_empty());
    }

    #[test]
    fn a_gpu_used_later_was_unused_before() {
        let mut usage = Usage::new();
        usage.add(sample(1000, 1.0, &[]));
        usage.add(sample(2000, 1.0, &[("a", 50.0)]));
        usage.add(sample(3000, 1.0, &[("b", 20.0)]));
        let busy: Vec<_> = usage.gpus.iter().map(|g| g.busy.points.clone()).collect();
        let some = |n: [f64; 3]| n.map(Some).to_vec();
        assert_eq!(busy, [some([0.0, 50.0, 0.0]), some([0.0, 0.0, 20.0])]);
        assert_eq!(usage.gpus[1].busy.average, Some(20.0 / 3.0));
    }

    #[test]
    fn a_long_task_keeps_few_points_and_the_same_average_and_maximum() {
        let mut usage = Usage::new();
        let count = 5 * MAX_POINTS as u64;
        for i in 1..=count {
            let cpu = if i == 7 { 9.0 } else { 1.0 };
            usage.add(sample(i * 1000, cpu, &[("a", 1.0)]));
        }
        assert!(usage.times.len() <= MAX_POINTS);
        assert!(usage.times.len() > MAX_POINTS / 4);
        assert_eq!(usage.times.last(), Some(&(count * 1000)));
        assert!(usage.times.is_sorted());
        for series in [&usage.cpu, &usage.memory, &usage.gpus[0].busy] {
            assert_eq!(series.points.len(), usage.times.len());
        }
        assert_eq!(usage.cpu.max, Some(9.0));
        let average = usage.cpu.average.unwrap();
        assert!((average - (1.0 + 8.0 / count as f64)).abs() < 1e-9);
        // Merged points are means, so the whole area under the graph is kept.
        let mut before = 0;
        let area: f64 = usage
            .times
            .iter()
            .zip(&usage.cpu.points)
            .map(|(&at, value)| {
                let width = (at - before) as f64 / 1000.0;
                before = at;
                width * value.unwrap()
            })
            .sum();
        assert!((area - (count as f64 + 8.0)).abs() < 1e-6, "{area}");
    }
}

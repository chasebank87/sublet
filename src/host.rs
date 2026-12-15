//! The Mac's cores and memory, and how much of them runs may use.
//!
//! Memory sizes here count a GB as 1024 MB, as macOS does for memory, so a
//! 64 GB Mac shows 64 GB. Disk sizes elsewhere count it as 1000 MB.

use crate::{runs, space::Limit};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

const FILE: &str = "host.json";
const MB: u64 = 1 << 20;
pub const GB: u64 = 1 << 30;
/// The size of a run that says nothing and has no built-in size.
const DEFAULT_CPU: u32 = 4;
const DEFAULT_MEMORY: u64 = 4 * GB;

/// The Mac itself.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Machine {
    pub cores: u32,
    pub memory: u64,
}

/// How hard macOS finds it to keep memory free.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pressure {
    Normal,
    Warn,
    Critical,
}

impl Pressure {
    /// From `kern.memorystatus_vm_pressure_level`: 1 is normal, 2 warn and
    /// 4 critical.
    fn from_level(level: i32) -> Self {
        match level {
            ..2 => Self::Normal,
            2..4 => Self::Warn,
            4.. => Self::Critical,
        }
    }
}

/// Reads the cores and memory with no child process, because a run decides
/// whether to start while it holds a lock.
pub fn machine() -> Result<Machine> {
    let cores: i32 = sysctl(c"hw.logicalcpu")?;
    let memory: u64 = sysctl(c"hw.memsize")?;
    let cores = u32::try_from(cores).ok().filter(|cores| *cores > 0);
    let cores = cores.context("hw.logicalcpu is not valid")?;
    ensure!(memory > 0, "hw.memsize is not valid");
    Ok(Machine { cores, memory })
}

pub fn pressure() -> Result<Pressure> {
    sysctl(c"kern.memorystatus_vm_pressure_level").map(Pressure::from_level)
}

#[cfg(target_os = "macos")]
fn sysctl<T: Copy + Default>(name: &std::ffi::CStr) -> Result<T> {
    let mut value = T::default();
    let mut size = std::mem::size_of::<T>();
    // SAFETY: the buffer is a `T`, and the call writes at most `size` bytes.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    ensure!(
        result == 0 && size == std::mem::size_of::<T>(),
        "read {}: {}",
        name.to_string_lossy(),
        io::Error::last_os_error()
    );
    Ok(value)
}

#[cfg(not(target_os = "macos"))]
fn sysctl<T>(name: &std::ffi::CStr) -> Result<T> {
    anyhow::bail!("read {}: only macOS has it", name.to_string_lossy())
}

/// Memory that macOS can hand out now without swapping: free and inactive
/// pages. Wired memory and other apps are already missing from it.
#[cfg(target_os = "macos")]
pub fn available() -> Result<u64> {
    use std::sync::OnceLock;
    // Each call adds a reference to the port, so it is asked for once.
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    #[allow(deprecated)]
    // SAFETY: the call takes nothing and returns a port name.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    // SAFETY: the struct is plain data, for which all zeros is valid.
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `count` is the struct's size in integers, and the call writes
    // at most that many into it.
    let result = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        )
    };
    ensure!(
        result == libc::KERN_SUCCESS,
        "read memory statistics: error {result}"
    );
    // SAFETY: a value the system library sets before the program starts.
    let page = unsafe { libc::vm_page_size } as u64;
    Ok(free_pages(&stats) * page)
}

/// Free and inactive pages. `free_count` already holds the speculative
/// pages, which `vm_stat` takes out of its "Pages free", and purgeable pages
/// sit in the active and inactive counts, so adding either counts them twice.
#[cfg(target_os = "macos")]
fn free_pages(stats: &libc::vm_statistics64) -> u64 {
    u64::from(stats.free_count) + u64::from(stats.inactive_count)
}

#[cfg(not(target_os = "macos"))]
pub fn available() -> Result<u64> {
    anyhow::bail!("read memory statistics: only macOS has them")
}

/// Settings in `host.json`. A missing field means the default, and `null`
/// means none.
///
/// Unknown keys are kept, not refused, so that a setting a later version adds,
/// such as `nice`, never breaks this one, and saving here does not drop it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// The cores that runs may hold at once.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub cpu: Option<Option<u32>>,
    /// The memory that runs may reserve at once.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory: Option<Option<u64>>,
    /// The most cores one run may have.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_cpu: Option<Option<u32>>,
    /// The most memory one run may reserve.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_memory: Option<Option<u64>>,
    /// The size of a run that says nothing and has no built-in size. A run
    /// always has a size, so these cannot be none.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_cpu: Option<u32>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_memory: Option<u64>,
    /// Keys from a later version.
    #[serde(flatten)]
    pub later: serde_json::Map<String, serde_json::Value>,
}

/// Keeps `null` apart from a missing field.
fn explicit<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// Refuses `null` for a setting that cannot be none.
fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

/// What runs may use, worked out from the Mac and the settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    /// The cores that runs may hold at once. None turns the check off.
    pub cpu: Option<u32>,
    /// The memory that runs may reserve at once. None turns the check off.
    pub memory: Option<u64>,
    /// Free memory that runs never count on.
    pub floor: u64,
    /// The most cores one run may have. Never above the budget or the Mac.
    pub max_cpu: u32,
    /// The most memory one run may reserve. Never above the budget or the Mac.
    pub max_memory: u64,
    pub default_cpu: u32,
    pub default_memory: u64,
}

/// The cores held back for macOS, the agents themselves and the user's apps.
fn kept_cores(cores: u32) -> u32 {
    cores.div_ceil(8).max(2)
}

/// The default core budget. A Mac with 2 cores still runs one run at a time.
pub fn default_cpu(machine: Machine) -> u32 {
    machine
        .cores
        .saturating_sub(kept_cores(machine.cores))
        .max(1)
}

/// The default memory budget. A Mac with 8 GB still runs a small run.
pub fn default_memory(machine: Machine) -> u64 {
    let kept = (machine.memory / 4).max(8 * GB);
    machine.memory.saturating_sub(kept).max(GB)
}

/// Free memory that runs never count on.
pub fn floor(machine: Machine) -> u64 {
    (machine.memory / 20).max(2 * GB)
}

impl Settings {
    pub fn budget(&self, machine: Machine) -> Budget {
        let cpu = self.cpu.unwrap_or(Some(default_cpu(machine)));
        let memory = self.memory.unwrap_or(Some(default_memory(machine)));
        // A maximum above the budget counts as the budget, and with no budget
        // one run still cannot use more than the Mac has.
        let max_cpu = [self.max_cpu.flatten(), cpu, Some(machine.cores)];
        let max_memory = [self.max_memory.flatten(), memory, Some(machine.memory)];
        Budget {
            cpu,
            memory,
            floor: floor(machine),
            max_cpu: max_cpu.into_iter().flatten().min().unwrap_or(1),
            max_memory: max_memory.into_iter().flatten().min().unwrap_or(GB),
            default_cpu: self.default_cpu.unwrap_or(DEFAULT_CPU),
            default_memory: self.default_memory.unwrap_or(DEFAULT_MEMORY),
        }
    }

    fn is_valid(&self) -> bool {
        let zero_cpu = [self.cpu, self.max_cpu, self.default_cpu.map(Some)];
        let zero_memory = [self.memory, self.max_memory, self.default_memory.map(Some)];
        !zero_cpu.contains(&Some(Some(0))) && !zero_memory.contains(&Some(Some(0)))
    }
}

/// The settings. A missing file means the defaults.
pub fn load(root: &Path) -> Result<Settings> {
    let text = match fs::read(root.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        result => result.with_context(|| format!("read {FILE}"))?,
    };
    // `sublet host set` reads the file too, so it cannot repair it.
    let path = root.join(FILE);
    let settings: Settings = serde_json::from_slice(&text)
        .with_context(|| format!("unreadable {}. Fix or remove it", path.display()))?;
    ensure!(
        settings.is_valid(),
        "{} is not valid. Fix or remove it",
        path.display()
    );
    Ok(settings)
}

fn save(root: &Path, settings: &Settings) -> Result<()> {
    crate::store::write_atomic(
        &root.join(FILE),
        &serde_json::to_vec_pretty(settings)?,
        0o600,
    )
}

/// A core count or `none`, for clap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cores(pub Option<u32>);

/// Parses a core count, from 1.
pub fn parse_cpu(text: &str) -> Result<u32, String> {
    text.parse()
        .ok()
        .filter(|cores| *cores > 0)
        .ok_or_else(|| format!("invalid core count {text:?}: use a whole number from 1"))
}

/// Like `parse_cpu`, or `none` for no limit.
pub fn parse_cpu_limit(text: &str) -> Result<Cores, String> {
    if text.eq_ignore_ascii_case("none") {
        return Ok(Cores(None));
    }
    parse_cpu(text).map(|cores| Cores(Some(cores)))
}

/// Parses a memory size, such as `12gb`, into bytes.
pub fn parse_memory(text: &str) -> Result<u64, String> {
    let error = || format!("invalid memory size {text:?}: use a whole number with mb, gb or tb");
    let split = text.find(|c: char| !c.is_ascii_digit()).ok_or_else(error)?;
    let (number, unit) = text.split_at(split);
    let unit = match unit.to_ascii_lowercase().as_str() {
        "mb" => MB,
        "gb" => GB,
        "tb" => GB << 10,
        _ => return Err(error()),
    };
    number
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .and_then(|number| number.checked_mul(unit))
        .ok_or_else(error)
}

/// Like `parse_memory`, or `none` for no limit.
pub fn parse_memory_limit(text: &str) -> Result<Limit, String> {
    if text.eq_ignore_ascii_case("none") {
        return Ok(Limit(None));
    }
    parse_memory(text).map(|bytes| Limit(Some(bytes)))
}

/// Formats memory, such as `48 GB` or `3.2 GB`.
pub fn memory(bytes: u64) -> String {
    let (value, unit) = if bytes < MB {
        return format!("{bytes} B");
    } else if bytes < GB {
        (bytes as f64 / MB as f64, "MB")
    } else {
        (bytes as f64 / GB as f64, "GB")
    };
    let text = format!("{value:.1}");
    let text = text.strip_suffix(".0").unwrap_or(&text);
    format!("{text} {unit}")
}

/// What `set` changes. Fields left out stay as they are.
#[derive(Debug, Default)]
pub struct Change {
    pub cpu: Option<Cores>,
    pub memory: Option<Limit>,
    pub max_cpu: Option<Cores>,
    pub max_memory: Option<Limit>,
    pub default_cpu: Option<u32>,
    pub default_memory: Option<u64>,
}

/// Changes the settings. It holds `runs.lock`, not the store's lock, so a
/// long cleanup does not hold it up.
pub fn set(root: &Path, change: Change) -> Result<()> {
    let _lock = runs::Runs::open(root)?.lock()?;
    let mut settings = load(root)?;
    if let Some(Cores(cpu)) = change.cpu {
        settings.cpu = Some(cpu);
    }
    if let Some(Limit(memory)) = change.memory {
        settings.memory = Some(memory);
    }
    if let Some(Cores(max)) = change.max_cpu {
        settings.max_cpu = Some(max);
    }
    if let Some(Limit(max)) = change.max_memory {
        settings.max_memory = Some(max);
    }
    if let Some(cpu) = change.default_cpu {
        settings.default_cpu = Some(cpu);
    }
    if let Some(memory) = change.default_memory {
        settings.default_memory = Some(memory);
    }
    ensure!(settings.is_valid(), "0 is not allowed; use none");
    save(root, &settings)
}

/// The cores that nothing used in the last minute, from the number of threads
/// that ran or were ready to. None are spare when it cannot be read.
#[cfg(target_os = "macos")]
pub fn spare_cores(machine: Machine) -> u32 {
    let mut load = [0f64; 1];
    // SAFETY: the call writes at most as many numbers as it is told.
    let read = unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
    match read {
        1 => machine.cores.saturating_sub(load[0].ceil() as u32),
        _ => 0,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn spare_cores(_machine: Machine) -> u32 {
    0
}

/// Warnings for settings above what the Mac has. They are still saved, as
/// someone may want more runs at once than there are cores.
pub fn too_big(change: &Change, machine: Machine) -> Vec<String> {
    let mut lines = Vec::new();
    let cores = [
        change.cpu.and_then(|c| c.0),
        change.max_cpu.and_then(|c| c.0),
    ];
    let cores = cores.into_iter().chain([change.default_cpu]).flatten();
    if let Some(cores) = cores.max().filter(|cores| *cores > machine.cores) {
        lines.push(format!(
            "{cores} cores is more than the {} this Mac has, so runs can slow each other down.",
            machine.cores
        ));
    }
    let sizes = [
        change.memory.and_then(|m| m.0),
        change.max_memory.and_then(|m| m.0),
        change.default_memory,
    ];
    if let Some(size) = sizes
        .into_iter()
        .flatten()
        .max()
        .filter(|m| *m > machine.memory)
    {
        lines.push(format!(
            "{} is more than the {} of memory this Mac has.",
            memory(size),
            memory(machine.memory)
        ));
    }
    lines
}

/// Prints what runs may use.
pub fn show(root: &Path) -> Result<()> {
    let settings = load(root)?;
    let machine = machine()?;
    for line in lines(&settings, machine, available(), pressure()) {
        say!("{line}");
    }
    Ok(())
}

fn lines(
    settings: &Settings,
    machine: Machine,
    free: Result<u64>,
    pressure: Result<Pressure>,
) -> Vec<String> {
    let budget = settings.budget(machine);
    let cores = |n: u32| match n {
        1 => "1 core".to_string(),
        n => format!("{n} cores"),
    };
    let default = |set: bool| if set { "" } else { " (default)" };
    let mut lines = Vec::new();
    let mut line = |label: &str, value: String| lines.push(format!("{label:<15} {value}"));
    line(
        "cpu",
        match budget.cpu {
            Some(cpu) => format!(
                "{cpu} of {} cores{}",
                machine.cores,
                default(settings.cpu.is_some())
            ),
            None => format!("none, of {} cores", machine.cores),
        },
    );
    line(
        "memory",
        match budget.memory {
            Some(bytes) => format!(
                "{} of {}{}",
                memory(bytes),
                memory(machine.memory),
                default(settings.memory.is_some())
            ),
            None => format!("none, of {}", memory(machine.memory)),
        },
    );
    line("floor", format!("{} kept free", memory(budget.floor)));
    // A maximum above the budget counts as the budget, and says so.
    let max_cpu = match settings.max_cpu.flatten() {
        Some(set) if set > budget.max_cpu => format!(" (set to {set}, above the budget)"),
        _ => default(settings.max_cpu.is_some()).into(),
    };
    line(
        "max cpu",
        format!("{} per run{max_cpu}", cores(budget.max_cpu)),
    );
    let max_memory = match settings.max_memory.flatten() {
        Some(set) if set > budget.max_memory => {
            format!(" (set to {}, above the budget)", memory(set))
        }
        _ => default(settings.max_memory.is_some()).into(),
    };
    line(
        "max memory",
        format!("{} per run{max_memory}", memory(budget.max_memory)),
    );
    line(
        "default cpu",
        format!(
            "{} per run{}",
            cores(budget.default_cpu),
            default(settings.default_cpu.is_some())
        ),
    );
    line(
        "default memory",
        format!(
            "{} per run{}",
            memory(budget.default_memory),
            default(settings.default_memory.is_some())
        ),
    );
    line(
        "free memory",
        match free {
            Ok(bytes) => memory(bytes),
            Err(e) => format!("unknown, {e:#}"),
        },
    );
    line(
        "pressure",
        match pressure {
            Ok(Pressure::Normal) => "normal".into(),
            Ok(Pressure::Warn) => format!(
                "warn, so runs keep {} free instead of {}",
                memory(budget.floor * 2),
                memory(budget.floor)
            ),
            Ok(Pressure::Critical) => "critical, so no run starts until it drops".into(),
            Err(e) => format!("unknown, {e:#}"),
        },
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    const MAC_16: Machine = Machine {
        cores: 16,
        memory: 64 * GB,
    };
    const MAC_18: Machine = Machine {
        cores: 18,
        memory: 128 * GB,
    };

    #[test]
    fn the_budget_comes_from_the_mac() {
        let budget = Settings::default().budget(MAC_16);
        assert_eq!((budget.cpu, budget.memory), (Some(14), Some(48 * GB)));
        assert_eq!(memory(budget.floor), "3.2 GB");
        let budget = Settings::default().budget(MAC_18);
        assert_eq!((budget.cpu, budget.memory), (Some(15), Some(96 * GB)));
        assert_eq!(memory(budget.floor), "6.4 GB");
        assert_eq!((budget.max_cpu, budget.max_memory), (15, 96 * GB));
        assert_eq!((budget.default_cpu, budget.default_memory), (4, 4 * GB));
        // 64 cores keep 8 back. Small Macs keep at least 2 cores, 8 GB and a
        // 2 GB floor, but can still run something.
        let budget = |cores, memory| {
            let budget = Settings::default().budget(Machine { cores, memory });
            (budget.cpu, budget.memory, self::memory(budget.floor))
        };
        let big = (Some(56), Some(384 * GB), "25.6 GB".to_string());
        assert_eq!(budget(64, 512 * GB), big);
        let small = (Some(2), Some(8 * GB), "2 GB".to_string());
        assert_eq!(budget(4, 16 * GB), small);
        let smallest = (Some(1), Some(GB), "2 GB".to_string());
        assert_eq!(budget(2, 8 * GB), smallest);
    }

    #[test]
    fn this_mac_can_be_read() {
        let mac = machine().unwrap();
        assert!(mac.cores > 0 && mac.memory >= GB, "{mac:?}");
        let free = available().unwrap();
        assert!(free > 0 && free <= mac.memory, "{free}");
        pressure().unwrap();
        assert_eq!(Pressure::from_level(1), Pressure::Normal);
        assert_eq!(Pressure::from_level(2), Pressure::Warn);
        assert_eq!(Pressure::from_level(4), Pressure::Critical);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn free_memory_counts_each_page_once() {
        // SAFETY: the struct is plain data, for which all zeros is valid.
        let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        // Numbers read on a Mac: the speculative pages are inside
        // `free_count`, and purgeable pages inside active and inactive.
        stats.free_count = 431_195;
        stats.speculative_count = 44_300;
        stats.inactive_count = 200_000;
        stats.purgeable_count = 118_504;
        assert_eq!(free_pages(&stats), 631_195);
    }

    #[test]
    fn settings_change_the_budget() {
        let settings = Settings {
            cpu: Some(Some(8)),
            memory: Some(None),
            default_cpu: Some(2),
            default_memory: Some(GB),
            ..Default::default()
        };
        let budget = settings.budget(MAC_16);
        assert_eq!((budget.cpu, budget.memory), (Some(8), None));
        assert_eq!((budget.max_cpu, budget.max_memory), (8, 64 * GB));
        assert_eq!((budget.default_cpu, budget.default_memory), (2, GB));
        let off = Settings {
            cpu: Some(None),
            ..Default::default()
        };
        assert_eq!(off.budget(MAC_16).max_cpu, 16);
    }

    #[test]
    fn maximums_above_the_budget_count_as_the_budget() {
        let settings = |max_cpu, max_memory| Settings {
            cpu: Some(Some(8)),
            max_cpu: Some(max_cpu),
            max_memory: Some(max_memory),
            ..Default::default()
        };
        let budget = settings(Some(14), Some(100 * GB)).budget(MAC_16);
        assert_eq!((budget.max_cpu, budget.max_memory), (8, 48 * GB));
        let budget = settings(Some(6), Some(12 * GB)).budget(MAC_16);
        assert_eq!((budget.max_cpu, budget.max_memory), (6, 12 * GB));
        let budget = settings(None, None).budget(MAC_16);
        assert_eq!((budget.max_cpu, budget.max_memory), (8, 48 * GB));
        let shown = lines(
            &settings(Some(14), None),
            MAC_16,
            Ok(GB),
            Ok(Pressure::Normal),
        );
        assert!(
            shown.contains(&"max cpu         8 cores per run (set to 14, above the budget)".into()),
            "{shown:#?}"
        );
    }

    #[test]
    fn settings_are_optional() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), Settings::default());
        let path = dir.path().join(FILE);
        let good = r#"{"cpu":8,"memory":null,"max_cpu":6,"default_memory":2147483648}"#;
        fs::write(&path, good).unwrap();
        let settings = load(dir.path()).unwrap();
        assert_eq!(settings.cpu, Some(Some(8)));
        assert_eq!(settings.memory, Some(None));
        assert_eq!(settings.max_cpu, Some(Some(6)));
        assert_eq!(settings.max_memory, None);
        assert_eq!(settings.default_memory, Some(2 * GB));
        for bad in [
            "{".to_string(),
            good.replace("\"cpu\":8", "\"cpu\":0"),
            good.replace("\"max_cpu\":6", "\"max_cpu\":0"),
            good.replace("2147483648", "0"),
            good.replace("2147483648", "null"),
            good.replace("\"cpu\":8", "\"cpu\":-8"),
        ] {
            fs::write(&path, &bad).unwrap();
            assert!(load(dir.path()).is_err(), "{bad}");
        }
        // A key from a later version, such as `nice`, still loads, and a
        // change here keeps it.
        let later = good.replace("{", "{\"nice\":10,");
        fs::write(&path, &later).unwrap();
        assert_eq!(load(dir.path()).unwrap().cpu, Some(Some(8)));
        let change = Change {
            cpu: Some(Cores(Some(6))),
            ..Default::default()
        };
        set(dir.path(), change).unwrap();
        let settings = load(dir.path()).unwrap();
        assert_eq!(settings.cpu, Some(Some(6)));
        assert_eq!(settings.later.get("nice"), Some(&serde_json::json!(10)));
    }

    #[test]
    fn set_keeps_other_settings_and_spaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let change = Change {
            cpu: Some(Cores(Some(8))),
            memory: Some(Limit(None)),
            ..Default::default()
        };
        set(root, change).unwrap();
        let change = Change {
            max_memory: Some(Limit(Some(12 * GB))),
            default_cpu: Some(2),
            ..Default::default()
        };
        set(root, change).unwrap();
        let settings = load(root).unwrap();
        let expected = Settings {
            cpu: Some(Some(8)),
            memory: Some(None),
            max_memory: Some(Some(12 * GB)),
            default_cpu: Some(2),
            ..Default::default()
        };
        assert_eq!(settings, expected);
        let text = fs::read_to_string(root.join(FILE)).unwrap();
        assert!(text.contains("\"memory\": null"), "{text}");
        assert!(!text.contains("max_cpu"), "{text}");
        assert!(!root.join("spaces.json").exists());
        // Back to the default is not possible by flag, but `none` is.
        let change = Change {
            cpu: Some(Cores(None)),
            ..Default::default()
        };
        set(root, change).unwrap();
        assert_eq!(load(root).unwrap().cpu, Some(None));
        let zero = Change {
            default_cpu: Some(0),
            ..Default::default()
        };
        assert!(set(root, zero).is_err());
        assert_eq!(load(root).unwrap().default_cpu, Some(2));
        // A broken file says how to get past it, since `set` reads it too.
        for text in ["{", "{\"cpu\": 0}"] {
            fs::write(root.join(FILE), text).unwrap();
            let error = format!("{:#}", set(root, Change::default()).unwrap_err());
            assert!(
                error.contains("host.json") && error.contains("Fix or remove it"),
                "{error}"
            );
        }
    }

    #[test]
    fn parses_values() {
        assert_eq!(parse_cpu("8"), Ok(8));
        assert_eq!(parse_cpu_limit("none"), Ok(Cores(None)));
        assert_eq!(parse_cpu_limit("NONE"), Ok(Cores(None)));
        assert_eq!(parse_cpu_limit("3"), Ok(Cores(Some(3))));
        for bad in ["0", "", "-1", "1.5", "8 cores", "99999999999"] {
            assert!(parse_cpu(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_memory("12gb"), Ok(12 * GB));
        assert_eq!(parse_memory("512MB"), Ok(512 * MB));
        assert_eq!(parse_memory("1tb"), Ok(1024 * GB));
        assert_eq!(parse_memory_limit("none"), Ok(Limit(None)));
        for bad in [
            "0gb",
            "gb",
            "12",
            "1.5gb",
            "-1gb",
            "99999999999999tb",
            "1kb",
        ] {
            assert!(parse_memory(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn formats_memory() {
        for (bytes, text) in [
            (0, "0 B"),
            (512 * MB, "512 MB"),
            (GB, "1 GB"),
            (48 * GB, "48 GB"),
            (GB * 58 / 10, "5.8 GB"),
            (3_435_973_836, "3.2 GB"),
        ] {
            assert_eq!(memory(bytes), text);
        }
    }

    #[test]
    fn shows_the_budget() {
        let shown = lines(
            &Settings::default(),
            MAC_16,
            Ok(40 * GB),
            Ok(Pressure::Normal),
        );
        let expected = [
            "cpu             14 of 16 cores (default)",
            "memory          48 GB of 64 GB (default)",
            "floor           3.2 GB kept free",
            "max cpu         14 cores per run (default)",
            "max memory      48 GB per run (default)",
            "default cpu     4 cores per run (default)",
            "default memory  4 GB per run (default)",
            "free memory     40 GB",
            "pressure        normal",
        ];
        assert_eq!(shown, expected);
        let settings = Settings {
            cpu: Some(None),
            memory: Some(None),
            ..Default::default()
        };
        let shown = lines(&settings, MAC_18, Err(anyhow!("no")), Ok(Pressure::Warn));
        assert_eq!(shown[0], "cpu             none, of 18 cores");
        assert_eq!(shown[1], "memory          none, of 128 GB");
        assert_eq!(shown[7], "free memory     unknown, no");
        assert_eq!(
            shown[8],
            "pressure        warn, so runs keep 12.8 GB free instead of 6.4 GB"
        );
        let shown = lines(&settings, MAC_18, Ok(GB), Ok(Pressure::Critical));
        assert!(shown[8].contains("critical"), "{}", shown[8]);
    }
}

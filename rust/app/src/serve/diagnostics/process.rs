use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

#[derive(Clone, Debug)]
pub(crate) struct RawProcessSample {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) start_time_ms: u64,
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) status: String,
    pub(crate) cpu_time_ms: u64,
    pub(crate) resident_bytes: u64,
    pub(crate) virtual_bytes: u64,
    pub(crate) io_read_bytes: u64,
    pub(crate) io_write_bytes: u64,
    pub(crate) io_semantics: &'static str,
}

#[derive(Clone, Debug)]
pub(crate) struct TreeProcessSample {
    pub(crate) raw: RawProcessSample,
    pub(crate) depth: u32,
    pub(crate) child_pids: Vec<u32>,
}

pub(crate) struct ProcessTreeScan {
    pub(crate) scanned_count: usize,
    pub(crate) inaccessible_count: usize,
    pub(crate) processes: Vec<TreeProcessSample>,
}

/// Two-pass process tree scan:
/// Pass 1 reads only `(pid, ppid)` for all processes to build the `root_pid` subtree.
/// Pass 2 queries expensive OS handles/files (cmdline, memory, CPU times, IO) ONLY for subtree PIDs.
pub(crate) fn scan_process_tree(root_pid: u32) -> Result<ProcessTreeScan, String> {
    #[cfg(windows)]
    {
        scan_windows_tree(root_pid)
    }
    #[cfg(target_os = "linux")]
    {
        scan_linux_tree(root_pid)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        scan_ps_tree(root_pid)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = root_pid;
        Err("Process scanning is not supported on this platform.".to_owned())
    }
}

fn bfs_subtree(
    root_pid: u32,
    all_pids: &HashSet<u32>,
    children: &HashMap<u32, Vec<u32>>,
) -> Vec<(u32, u32, Vec<u32>)> {
    let mut order = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    if all_pids.contains(&root_pid) {
        queue.push_back((root_pid, 0u32));
        visited.insert(root_pid);
    }
    while let Some((pid, depth)) = queue.pop_front() {
        let mut child_pids = children.get(&pid).cloned().unwrap_or_default();
        child_pids.sort_unstable();
        child_pids.retain(|child| *child != pid && all_pids.contains(child));
        for &child in &child_pids {
            if visited.insert(child) {
                queue.push_back((child, depth + 1));
            }
        }
        order.push((pid, depth, child_pids));
    }
    order
}

pub(crate) fn signal_pid(pid: u32, signal: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        let sig = match signal {
            "SIGINT" => libc::SIGINT,
            "SIGKILL" => libc::SIGKILL,
            other => return Err(format!("Unsupported signal: {other}")),
        };
        let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().to_string())
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };
        let _ = signal;
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let ok = TerminateProcess(handle, 1);
            let err = if ok == 0 {
                Some(std::io::Error::last_os_error().to_string())
            } else {
                None
            };
            CloseHandle(handle);
            match err {
                Some(msg) => Err(msg),
                None => Ok(()),
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, signal);
        Err("Process signaling is not supported on this platform.".to_owned())
    }
}

pub(crate) struct HostMetrics {
    pub(crate) cpu_utilization: Option<f64>,
    pub(crate) cpu_count: u64,
    pub(crate) available_memory_bytes: u64,
    pub(crate) total_memory_bytes: u64,
    pub(crate) disk_free_bytes: Option<u64>,
    pub(crate) disk_total_bytes: Option<u64>,
}

pub(crate) fn sample_host_metrics(state_dir: &Path) -> HostMetrics {
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1);

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

        let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        let (total_memory_bytes, available_memory_bytes) =
            if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
                (mem.ullTotalPhys, mem.ullAvailPhys)
            } else {
                (0, 0)
            };

        let (disk_free_bytes, disk_total_bytes) = {
            let mut wide: Vec<u16> = state_dir.as_os_str().encode_wide().collect();
            wide.push(0);
            let mut free_avail = 0u64;
            let mut total_bytes = 0u64;
            let mut total_free = 0u64;
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide.as_ptr(),
                    &mut free_avail,
                    &mut total_bytes,
                    &mut total_free,
                )
            };
            if ok != 0 {
                (Some(free_avail), Some(total_bytes))
            } else {
                (None, None)
            }
        };

        HostMetrics {
            cpu_utilization: windows_cpu_utilization(),
            cpu_count,
            available_memory_bytes,
            total_memory_bytes,
            disk_free_bytes,
            disk_total_bytes,
        }
    }

    #[cfg(not(windows))]
    {
        let (total_memory_bytes, available_memory_bytes) = unix_memory_bytes();
        let (disk_free_bytes, disk_total_bytes) = unix_disk_bytes(state_dir);
        HostMetrics {
            cpu_utilization: unix_cpu_utilization(),
            cpu_count,
            available_memory_bytes,
            total_memory_bytes,
            disk_free_bytes,
            disk_total_bytes,
        }
    }
}

#[cfg(windows)]
fn windows_cpu_utilization() -> Option<f64> {
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    static PREV: Mutex<Option<(u64, u64)>> = Mutex::new(None);
    let ft_to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);

    let mut idle = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = idle;
    let mut user = idle;
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let idle_ticks = ft_to_u64(idle);
    let total_ticks = ft_to_u64(kernel).saturating_add(ft_to_u64(user));

    let mut guard = PREV.lock().ok()?;
    let result = guard.and_then(|(prev_idle, prev_total)| {
        let d_total = total_ticks.saturating_sub(prev_total);
        let d_idle = idle_ticks.saturating_sub(prev_idle);
        if d_total == 0 {
            None
        } else {
            Some(((d_total.saturating_sub(d_idle)) as f64 / d_total as f64).clamp(0.0, 1.0))
        }
    });
    *guard = Some((idle_ticks, total_ticks));
    result
}

#[cfg(windows)]
fn scan_windows_tree(root_pid: u32) -> Result<ProcessTreeScan, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessIoCounters, GetProcessTimes, IO_COUNTERS, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(
            process: HANDLE,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    const WINDOWS_EPOCH_TO_UNIX_MS: u64 = 11_644_473_600_000;
    let ft_to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error().to_string());
    }

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    // Pass 1: collect lightweight topology (pid, ppid) without OpenProcess or name copies.
    let mut all_pids = HashSet::with_capacity(256);
    let mut ppid_map: HashMap<u32, u32> = HashMap::with_capacity(256);
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut scanned_count = 0usize;

    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while has_entry {
        scanned_count += 1;
        let pid = entry.th32ProcessID;
        let ppid = entry.th32ParentProcessID;
        all_pids.insert(pid);
        ppid_map.insert(pid, ppid);
        if pid != ppid && ppid != 0 {
            children.entry(ppid).or_default().push(pid);
        }
        has_entry = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };

    // Pass 2: query detailed metrics ONLY for processes in the root_pid subtree.
    let subtree = bfs_subtree(root_pid, &all_pids, &children);
    let mut processes = Vec::with_capacity(subtree.len());
    let mut inaccessible_count = 0usize;

    for (pid, depth, child_pids) in subtree {
        let ppid = ppid_map.get(&pid).copied().unwrap_or(0);
        let mut name = String::new();
        let mut command = String::new();
        let mut start_time_ms = 0u64;
        let mut cpu_time_ms = 0u64;
        let mut resident_bytes = 0u64;
        let mut virtual_bytes = 0u64;
        let mut io_read_bytes = 0u64;
        let mut io_write_bytes = 0u64;

        if pid != 0 {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                inaccessible_count += 1;
            } else {
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                if unsafe {
                    QueryFullProcessImageNameW(
                        handle,
                        PROCESS_NAME_WIN32,
                        buf.as_mut_ptr(),
                        &mut len,
                    )
                } != 0
                {
                    command = String::from_utf16_lossy(&buf[..len as usize]);
                    name = Path::new(&command)
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| command.clone());
                }

                let mut creation = FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                };
                let mut exit_t = creation;
                let mut kernel = creation;
                let mut user = creation;
                if unsafe {
                    GetProcessTimes(handle, &mut creation, &mut exit_t, &mut kernel, &mut user)
                } != 0
                {
                    let created_ms = ft_to_u64(creation) / 10_000;
                    start_time_ms = created_ms.saturating_sub(WINDOWS_EPOCH_TO_UNIX_MS);
                    cpu_time_ms = ft_to_u64(kernel).saturating_add(ft_to_u64(user)) / 10_000;
                }

                let mut mem: ProcessMemoryCounters = unsafe { std::mem::zeroed() };
                mem.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
                if unsafe { K32GetProcessMemoryInfo(handle, &mut mem, mem.cb) } != 0 {
                    resident_bytes = mem.working_set_size as u64;
                    virtual_bytes = mem.pagefile_usage as u64;
                }

                let mut io: IO_COUNTERS = unsafe { std::mem::zeroed() };
                if unsafe { GetProcessIoCounters(handle, &mut io) } != 0 {
                    io_read_bytes = io.ReadTransferCount;
                    io_write_bytes = io.WriteTransferCount;
                }

                unsafe { CloseHandle(handle) };
            }
        }

        processes.push(TreeProcessSample {
            raw: RawProcessSample {
                pid,
                ppid,
                start_time_ms,
                name,
                command,
                status: "Running".to_owned(),
                cpu_time_ms,
                resident_bytes,
                virtual_bytes,
                io_read_bytes,
                io_write_bytes,
                io_semantics: "all-io",
            },
            depth,
            child_pids,
        });
    }

    Ok(ProcessTreeScan {
        scanned_count,
        inaccessible_count,
        processes,
    })
}

#[cfg(target_os = "linux")]
fn scan_linux_tree(root_pid: u32) -> Result<ProcessTreeScan, String> {
    use std::fs;
    let boot_time_ms = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("btime ")?.trim().parse::<u64>().ok())
        })
        .unwrap_or(0)
        .saturating_mul(1_000);
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;

    let entries = fs::read_dir("/proc").map_err(|e| e.to_string())?;
    let mut all_pids = HashSet::with_capacity(256);
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut stat_cache: HashMap<u32, String> = HashMap::with_capacity(256);
    let mut scanned_count = 0usize;
    let mut inaccessible_count = 0usize;

    // Pass 1: read /proc/<pid>/stat only to extract pid + ppid.
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        scanned_count += 1;
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            inaccessible_count += 1;
            continue;
        };
        let Some(close_paren) = stat.rfind(')') else {
            continue;
        };
        let mut after = stat[close_paren + 2..].split_whitespace();
        let _state = after.next();
        let ppid = after
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        all_pids.insert(pid);
        if pid != ppid && ppid != 0 {
            children.entry(ppid).or_default().push(pid);
        }
        stat_cache.insert(pid, stat);
    }

    // Pass 2: parse full metrics + cmdline + io ONLY for subtree PIDs.
    let subtree = bfs_subtree(root_pid, &all_pids, &children);
    let mut processes = Vec::with_capacity(subtree.len());
    for (pid, depth, child_pids) in subtree {
        let Some(stat) = stat_cache.get(&pid) else {
            continue;
        };
        let Some(open_paren) = stat.find('(') else {
            continue;
        };
        let Some(close_paren) = stat.rfind(')') else {
            continue;
        };
        let name = stat[open_paren + 1..close_paren].to_owned();
        let fields: Vec<&str> = stat[close_paren + 2..].split_whitespace().collect();
        if fields.len() < 22 {
            continue;
        }
        let status = match fields[0] {
            "R" => "Running",
            "S" | "D" => "Sleeping",
            "T" | "t" => "Stopped",
            "Z" => "Zombie",
            _ => "Unknown",
        }
        .to_owned();
        let ppid = fields[1].parse::<u32>().unwrap_or(0);
        let utime = fields[11].parse::<u64>().unwrap_or(0);
        let stime = fields[12].parse::<u64>().unwrap_or(0);
        let starttime = fields[19].parse::<u64>().unwrap_or(0);
        let vsize = fields[20].parse::<u64>().unwrap_or(0);
        let rss_pages = fields[21].parse::<u64>().unwrap_or(0);

        let proc_dir = Path::new("/proc").join(pid.to_string());
        let command = fs::read(proc_dir.join("cmdline"))
            .ok()
            .map(|bytes| {
                bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| name.clone());

        let (io_read_bytes, io_write_bytes) = fs::read_to_string(proc_dir.join("io"))
            .ok()
            .map(|io_text| {
                let mut r = 0u64;
                let mut w = 0u64;
                for line in io_text.lines() {
                    if let Some(v) = line.strip_prefix("read_bytes:") {
                        r = v.trim().parse().unwrap_or(0);
                    } else if let Some(v) = line.strip_prefix("write_bytes:") {
                        w = v.trim().parse().unwrap_or(0);
                    }
                }
                (r, w)
            })
            .unwrap_or((0, 0));

        processes.push(TreeProcessSample {
            raw: RawProcessSample {
                pid,
                ppid,
                start_time_ms: boot_time_ms
                    .saturating_add(starttime.saturating_mul(1_000) / clk_tck),
                name,
                command,
                status,
                cpu_time_ms: (utime + stime).saturating_mul(1_000) / clk_tck,
                resident_bytes: rss_pages.saturating_mul(page_size),
                virtual_bytes: vsize,
                io_read_bytes,
                io_write_bytes,
                io_semantics: "storage",
            },
            depth,
            child_pids,
        });
    }

    Ok(ProcessTreeScan {
        scanned_count,
        inaccessible_count,
        processes,
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn scan_ps_tree(root_pid: u32) -> Result<ProcessTreeScan, String> {
    let output = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,rss=,vsz=,comm="])
        .output()
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut by_pid = HashMap::new();
    let mut all_pids = HashSet::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut scanned_count = 0usize;

    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        scanned_count += 1;
        let rss_kb = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let vsz_kb = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let command = parts.collect::<Vec<_>>().join(" ");
        let name = Path::new(&command)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| command.clone());
        all_pids.insert(pid);
        if pid != ppid && ppid != 0 {
            children.entry(ppid).or_default().push(pid);
        }
        by_pid.insert(
            pid,
            RawProcessSample {
                pid,
                ppid,
                start_time_ms: 0,
                name,
                command,
                status: "Running".to_owned(),
                cpu_time_ms: 0,
                resident_bytes: rss_kb.saturating_mul(1024),
                virtual_bytes: vsz_kb.saturating_mul(1024),
                io_read_bytes: 0,
                io_write_bytes: 0,
                io_semantics: "all-io",
            },
        );
    }

    let subtree = bfs_subtree(root_pid, &all_pids, &children);
    let processes = subtree
        .into_iter()
        .filter_map(|(pid, depth, child_pids)| {
            Some(TreeProcessSample {
                raw: by_pid.remove(&pid)?,
                depth,
                child_pids,
            })
        })
        .collect();

    Ok(ProcessTreeScan {
        scanned_count,
        inaccessible_count: 0,
        processes,
    })
}

#[cfg(not(windows))]
fn unix_cpu_utilization() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        use std::sync::Mutex;
        static PREV: Mutex<Option<(u64, u64)>> = Mutex::new(None);
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let line = stat.lines().next()?.strip_prefix("cpu ")?;
        let vals: Vec<u64> = line
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();
        let idle = vals.get(3).copied().unwrap_or(0) + vals.get(4).copied().unwrap_or(0);
        let total: u64 = vals.iter().sum();
        let mut guard = PREV.lock().ok()?;
        let result = guard.and_then(|(p_idle, p_total)| {
            let d_total = total.saturating_sub(p_total);
            let d_idle = idle.saturating_sub(p_idle);
            (d_total > 0)
                .then(|| ((d_total.saturating_sub(d_idle)) as f64 / d_total as f64).clamp(0.0, 1.0))
        });
        *guard = Some((idle, total));
        result
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(not(windows))]
fn unix_memory_bytes() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            let mut total = 0u64;
            let mut avail = 0u64;
            for line in meminfo.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0)
                        * 1024;
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0)
                        * 1024;
                }
            }
            return (total, avail);
        }
    }
    (0, 0)
}

#[cfg(not(windows))]
fn unix_disk_bytes(path: &Path) -> (Option<u64>, Option<u64>) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return (None, None);
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) } == 0 {
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        (
            Some((stat.f_bavail as u64).saturating_mul(block_size)),
            Some((stat.f_blocks as u64).saturating_mul(block_size)),
        )
    } else {
        (None, None)
    }
}

//! The few Win32 calls `Contained` needs on Windows, without pulling in a crate:
//! a job object that holds everything a command starts, plus a way to find
//! processes that were started from inside the job but aren't in it.
//!
//! Why the second part: a Microsoft Store app launched through its execution
//! alias (the Store `python3`, for one) is created by a Windows service and
//! only re-parented to the process that asked for it. It never joins that
//! process's job, so `TerminateJobObject` misses it. A coder's
//! `python3 -m http.server &` once outlived its run that way and kept the
//! worktree from being deleted. So the job reports every process that joins it
//! (a completion port), and on stop we also end any process whose parent was a
//! member and that was created after that parent (so a reused pid can't
//! match).

use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::time::{Duration, Instant};

type Handle = *mut c_void;

/// JOBOBJECT_BASIC_ACCOUNTING_INFORMATION; times in 100ns units.
#[repr(C)]
#[derive(Default)]
struct Accounting {
    total_user: i64,
    total_kernel: i64,
    period_user: i64,
    period_kernel: i64,
    page_faults: u32,
    total_processes: u32,
    active_processes: u32,
    terminated_processes: u32,
}

/// JOBOBJECT_EXTENDED_LIMIT_INFORMATION (with its BASIC part inlined).
#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    per_process_user_time: i64,
    per_job_user_time: i64,
    limit_flags: u32,
    min_working_set: usize,
    max_working_set: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
    io_counters: [u64; 6],
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}

/// JOBOBJECT_ASSOCIATE_COMPLETION_PORT.
#[repr(C)]
struct CompletionPort {
    key: *mut c_void,
    port: Handle,
}

/// PROCESSENTRY32W.
#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    pid: u32,
    heap_id: usize,
    module_id: u32,
    threads: u32,
    parent: u32,
    priority: i32,
    flags: u32,
    exe: [u16; 260],
}

const BASIC_ACCOUNTING: i32 = 1;
const BASIC_PROCESS_ID_LIST: i32 = 3;
const ASSOCIATE_COMPLETION_PORT: i32 = 7;
const EXTENDED_LIMITS: i32 = 9;
const KILL_ON_JOB_CLOSE: u32 = 0x2000;
const MSG_NEW_PROCESS: u32 = 6;
const SNAP_PROCESS: u32 = 2;
const QUERY_LIMITED: u32 = 0x1000;
const TERMINATE: u32 = 0x1;
const SYNCHRONIZE: u32 = 0x0010_0000;
const INVALID_HANDLE: Handle = -1isize as Handle;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
    fn QueryInformationJobObject(job: Handle, class: i32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
    fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, len: u32) -> i32;
    fn CreateIoCompletionPort(file: Handle, existing: Handle, key: usize, threads: u32) -> Handle;
    fn GetQueuedCompletionStatus(
        port: Handle,
        bytes: *mut u32,
        key: *mut usize,
        overlapped: *mut *mut c_void,
        millis: u32,
    ) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn GetProcessTimes(process: Handle, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    fn GetSystemTimeAsFileTime(now: *mut u64);
    fn CloseHandle(handle: Handle) -> i32;
}

/// An owned kernel handle, closed on drop.
struct Owned(Handle);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it once.
        unsafe { CloseHandle(self.0) };
    }
}

pub struct Job {
    job: Owned,
    /// Reports each process that joins the job, if it could be set up.
    port: Option<Owned>,
    /// Every process that has been in the job (or was found escaping it):
    /// pid -> creation time, or the job's own if it was gone before we looked.
    family: HashMap<u32, u64>,
    /// When the job was made (FILETIME ticks).
    born: u64,
}

// Kernel handles are usable from any thread.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    /// A job whose processes all die when it is closed, so nothing outlives
    /// Dibber either.
    pub fn new() -> Option<Self> {
        // SAFETY: null attributes and name are allowed; the handle is owned below.
        let h = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if h.is_null() {
            return None;
        }
        let job = Owned(h);
        let limits = ExtendedLimits { limit_flags: KILL_ON_JOB_CLOSE, ..Default::default() };
        // SAFETY: valid job handle; the struct is the one this class takes, with its size.
        unsafe {
            SetInformationJobObject(
                job.0,
                EXTENDED_LIMITS,
                (&limits as *const ExtendedLimits).cast(),
                size_of::<ExtendedLimits>() as u32,
            )
        };
        // SAFETY: INVALID_HANDLE with no existing port creates a new one.
        let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE, std::ptr::null_mut(), 0, 1) };
        let port = (!port.is_null()).then_some(Owned(port)).filter(|p| {
            let assoc = CompletionPort { key: std::ptr::null_mut(), port: p.0 };
            // SAFETY: valid handles; the struct is the one this class takes, with its size.
            unsafe {
                SetInformationJobObject(
                    job.0,
                    ASSOCIATE_COMPLETION_PORT,
                    (&assoc as *const CompletionPort).cast(),
                    size_of::<CompletionPort>() as u32,
                ) != 0
            }
        });
        let mut born = 0u64;
        // SAFETY: out-pointer to a local (FILETIME is two u32s).
        unsafe { GetSystemTimeAsFileTime(&mut born) };
        Some(Self { job, port, family: HashMap::new(), born })
    }

    /// Put `child` (and so everything it starts from now on) in the job.
    pub fn assign(&mut self, child: &Child) -> bool {
        // SAFETY: both handles are valid for the duration of the call.
        let ok = unsafe { AssignProcessToJobObject(self.job.0, child.as_raw_handle() as Handle) != 0 };
        if ok {
            self.family.insert(child.id(), created(child.id()).unwrap_or(self.born));
        }
        ok
    }

    /// Note the processes that joined since last time, while their creation
    /// time can still be read. Cheap; call it while waiting on the command.
    pub fn track(&mut self) {
        let Some(port) = &self.port else { return };
        let (mut msg, mut key, mut data) = (0u32, 0usize, std::ptr::null_mut());
        // SAFETY: valid port; out-pointers are to locals. A 0 timeout never blocks.
        while unsafe { GetQueuedCompletionStatus(port.0, &mut msg, &mut key, &mut data, 0) } != 0 {
            if msg == MSG_NEW_PROCESS {
                let pid = data as usize as u32;
                let born = created(pid).unwrap_or(self.born);
                self.family.entry(pid).or_insert(born);
            }
        }
    }

    /// Stop everything in the job and everything that escaped it. Returns the
    /// names of the processes that were running besides `root`, and of those
    /// still running afterwards.
    pub fn stop(&mut self, root: u32) -> (Vec<String>, Vec<String>) {
        self.track();
        let procs = snapshot();
        let name = |pid: u32| procs.iter().find(|p| p.pid == pid).map_or(format!("pid {pid}"), |p| p.name.clone());
        let members = self.pids();
        for &pid in &members {
            let born = created(pid).unwrap_or(self.born);
            self.family.entry(pid).or_insert(born);
        }
        let escaped = self.escaped(&procs, &members);
        let background = members
            .iter()
            .chain(escaped.iter().map(|(pid, _)| pid))
            .filter(|&&p| p != root)
            .map(|&p| name(p))
            .collect();

        // SAFETY: valid job handle.
        unsafe { TerminateJobObject(self.job.0, 1) };
        let mut survivors = Vec::new();
        for (pid, handle) in &escaped {
            // SAFETY: the handle was opened with TERMINATE | SYNCHRONIZE for this process.
            let gone = unsafe { TerminateProcess(handle.0, 1) != 0 && WaitForSingleObject(handle.0, 2000) == 0 };
            if !gone {
                survivors.push(name(*pid));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.active() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        survivors.extend(self.pids().into_iter().map(name));
        (background, survivors)
    }

    /// Processes outside the job whose parent is (or was) in the family and
    /// that started after it, transitively, opened so they can be stopped.
    fn escaped(&mut self, procs: &[Proc], members: &[u32]) -> Vec<(u32, Owned)> {
        let mut found = Vec::new();
        loop {
            let mut grew = false;
            for p in procs {
                if members.contains(&p.pid) || found.iter().any(|(pid, _)| *pid == p.pid) {
                    continue;
                }
                let Some(&parent_born) = self.family.get(&p.parent) else { continue };
                // The parent's pid may have been reused since: then this is
                // only its child if it is younger than the parent we knew and
                // older than the process that has the pid now.
                let pid_now = created(p.parent).filter(|&now| now != parent_born);
                // SAFETY: plain open; the handle is owned below.
                let h = unsafe { OpenProcess(TERMINATE | SYNCHRONIZE | QUERY_LIMITED, 0, p.pid) };
                if h.is_null() {
                    continue;
                }
                let handle = Owned(h);
                let Some(born) = times(handle.0) else { continue };
                if born < parent_born || pid_now.is_some_and(|now| born >= now) {
                    continue;
                }
                self.family.insert(p.pid, born);
                found.push((p.pid, handle));
                grew = true;
            }
            if !grew {
                return found;
            }
        }
    }

    /// Ids of the processes in the job that are still running.
    pub fn pids(&self) -> Vec<u32> {
        // JOBOBJECT_BASIC_PROCESS_ID_LIST: two u32 counts, then ULONG_PTR ids.
        const MAX: usize = 1024;
        let mut buf = vec![0usize; 1 + MAX];
        // SAFETY: valid job handle; the buffer is as long as the length we pass.
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.0,
                BASIC_PROCESS_ID_LIST,
                buf.as_mut_ptr().cast(),
                (buf.len() * size_of::<usize>()) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        let listed = (buf[0] >> 32) as usize;
        buf[1..=listed.min(MAX)].iter().map(|&p| p as u32).collect()
    }

    fn accounting(&self) -> Option<Accounting> {
        let mut info = Accounting::default();
        // SAFETY: valid job handle; `info` is the struct this class fills, with its size.
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.0,
                BASIC_ACCOUNTING,
                (&mut info as *mut Accounting).cast(),
                size_of::<Accounting>() as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(info)
    }

    fn active(&self) -> u32 {
        self.accounting().map_or(0, |a| a.active_processes)
    }

    /// User + kernel CPU time of every process that has been in the job.
    pub fn cpu_time(&self) -> Option<Duration> {
        let info = self.accounting()?;
        let ticks = (info.total_user + info.total_kernel).max(0) as u64;
        Some(Duration::from_nanos(ticks * 100))
    }
}

/// One row of the process list.
struct Proc {
    pid: u32,
    parent: u32,
    name: String,
}

/// Every running process.
fn snapshot() -> Vec<Proc> {
    // SAFETY: plain snapshot; the handle is owned below.
    let h = unsafe { CreateToolhelp32Snapshot(SNAP_PROCESS, 0) };
    if h == INVALID_HANDLE {
        return Vec::new();
    }
    let snap = Owned(h);
    // SAFETY: PROCESSENTRY32W is plain data; all zeros is a valid value.
    let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
    entry.size = size_of::<ProcessEntry>() as u32;
    let mut out = Vec::new();
    // SAFETY: valid snapshot; `entry` has its size set.
    let mut more = unsafe { Process32FirstW(snap.0, &mut entry) } != 0;
    while more {
        let len = entry.exe.iter().position(|&c| c == 0).unwrap_or(entry.exe.len());
        out.push(Proc { pid: entry.pid, parent: entry.parent, name: String::from_utf16_lossy(&entry.exe[..len]) });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap.0, &mut entry) } != 0;
    }
    out
}

/// When the process with this id was created (FILETIME ticks), if it is
/// running and readable.
fn created(pid: u32) -> Option<u64> {
    // SAFETY: plain open; the handle is owned below.
    let h = unsafe { OpenProcess(QUERY_LIMITED, 0, pid) };
    if h.is_null() {
        return None;
    }
    let handle = Owned(h);
    times(handle.0)
}

fn times(process: Handle) -> Option<u64> {
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: valid process handle; out-pointers are to locals (FILETIME is two u32s).
    let ok = unsafe { GetProcessTimes(process, &mut c, &mut e, &mut k, &mut u) };
    (ok != 0).then_some(c)
}

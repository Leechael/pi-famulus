//! Tiny Unix process-control seam (design doc §3.4).
//!
//! All production `unsafe` for this crate lives here. Callers use the safe
//! wrappers below; the only unavoidable `unsafe` is `CommandExt::pre_exec`,
//! which the std/tokio API marks unsafe because the closure runs between
//! fork and exec (async-signal-safe only).
//!
//! Invariants documented per function.

use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;

/// POSIX SIGTERM — process-group stop (§3.2 / §3.4).
pub const SIGTERM: i32 = libc::SIGTERM;
/// POSIX SIGKILL — hard kill after grace (§3.2 / §3.4).
pub const SIGKILL: i32 = libc::SIGKILL;

/// A `std::process::Command` whose child inherits only fds 0, 1 and 2
/// (see [`stdio_only`]). Every process this crate starts is built here or
/// by [`command_tokio`] (enforced by `sys::spawn_guard`); a spawn that
/// passes a descriptor on purpose adds it back in a later `pre_exec` hook,
/// which runs after this one ([`apply_runner_setup_tokio`], [`pass_fds`]).
///
/// # Safety boundary
/// `pre_exec` is the only `unsafe` call site. The closure calls only
/// `fcntl` and (Linux) the `close_range` syscall, both async-signal-safe,
/// and allocates nothing: the fd bound is computed here, before fork.
pub fn command_std(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    let limit = fd_scan_limit();
    // SAFETY: see above; `limit` is a captured integer.
    unsafe {
        cmd.pre_exec(move || stdio_only(limit));
    }
    cmd
}

/// [`command_std`] for tokio; tokio keeps the std command's hooks.
pub fn command_tokio(program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    command_std(program).into()
}

/// Make the child a session leader (`setsid`) so `pgid == pid` and
/// [`signal_group`] can address the whole tree with `kill(-pgid, …)`. Used
/// when detaching the daemon itself from a short-lived CLI. `cmd` comes
/// from [`command_std`], so the child inherits only fds 0, 1 and 2.
///
/// # Safety boundary
/// `pre_exec` is the only `unsafe` call site. The closure calls only
/// `setsid`, which is async-signal-safe.
pub fn apply_new_session_std(cmd: &mut std::process::Command) {
    // SAFETY: see above.
    unsafe {
        cmd.pre_exec(new_session);
    }
}

fn new_session() -> io::Result<()> {
    if unsafe { libc::setsid() } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Runs in the forked child, before exec (every [`command_std`]).
///
/// Every fd ≥ 3 is marked close-on-exec, so the new program starts with
/// stdin/stdout/stderr only. Rust sets FD_CLOEXEC on its descriptors, but
/// on macOS only after `pipe()`/`socket()`/`accept()` return. A fork in
/// that window by another thread would otherwise give the child a copy:
/// of a client connection (a task starting while a client connects), whose
/// client then sees no EOF when the daemon closes it; or of another
/// child's stdin/stdout pipe (a hosted wrapper's stdin while a tool probe
/// starts), whose reader then sees no EOF until this unrelated child exits.
/// The same applies to anything the process inherited without the flag.
/// Linux creates them with the flag atomically; only the last case applies.
///
/// The fds are marked, not closed: std's fork path reports exec failures to
/// the parent over a close-on-exec pipe, which must stay open until exec.
/// The effect after exec is the same.
fn stdio_only(limit: i32) -> io::Result<()> {
    // Linux ≥ 5.11: one syscall. Older kernels (ENOSYS / EINVAL) fall back.
    #[cfg(target_os = "linux")]
    {
        let r = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) };
        if r == 0 {
            return Ok(());
        }
    }
    for fd in 3..limit {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        }
    }
    Ok(())
}

/// Let `fds` survive `cmd`'s exec: clears their close-on-exec flag after
/// [`command_std`]'s sweep has run (hooks run in the order added). Used by
/// the in-place upgrade, which hands these descriptors to the new image.
///
/// # Safety boundary
/// The closure calls only `fcntl` (through [`clear_cloexec`]) and reads
/// the captured vector, which was allocated before; it allocates nothing.
pub fn pass_fds(cmd: &mut std::process::Command, fds: Vec<RawFd>) {
    // SAFETY: see above.
    unsafe {
        cmd.pre_exec(move || {
            for &fd in &fds {
                clear_cloexec(fd)?;
            }
            Ok(())
        });
    }
}

/// Fixed descriptor numbers a task runner (`pi-famulus __run`) starts with:
/// the read end of the daemon's lifeline and the write end of its own status
/// pipe (see `crate::runner`).
pub const RUNNER_LIFELINE_FD: i32 = 3;
pub const RUNNER_STATUS_FD: i32 = 4;

/// Spawn setup for a task runner built with [`command_tokio`]: session
/// leader as in [`apply_new_session_std`], and then `lifeline` and `status`
/// at [`RUNNER_LIFELINE_FD`] / [`RUNNER_STATUS_FD`] without close-on-exec.
/// Both sources must be ≥ 5 (see [`dup_cloexec_high`]) so neither `dup2`
/// can land on the other's source.
///
/// # Safety boundary
/// As for [`apply_new_session_std`]; the closure adds two `dup2` calls,
/// which are async-signal-safe.
pub fn apply_runner_setup_tokio(cmd: &mut tokio::process::Command, lifeline: i32, status: i32) {
    // SAFETY: see above; only integers are captured.
    unsafe {
        cmd.pre_exec(move || {
            new_session()?;
            if libc::dup2(lifeline, RUNNER_LIFELINE_FD) < 0 || libc::dup2(status, RUNNER_STATUS_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// A pipe with close-on-exec on both ends: (read, write).
pub fn pipe_cloexec() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `pipe` fills the two-element array we own.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both fds were just created and are owned by nobody else.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    set_cloexec(r.as_raw_fd())?;
    set_cloexec(w.as_raw_fd())?;
    Ok((r, w))
}

/// A close-on-exec duplicate of `fd` numbered ≥ 10, clear of the fixed
/// runner slots 3 and 4.
pub fn dup_cloexec_high(fd: &OwnedFd) -> io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC on a valid fd returns a new fd we then own.
    let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `n` is a fresh descriptor owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(n) })
}

/// Set FD_CLOEXEC on a raw descriptor.
pub fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on an fd number; an invalid fd yields EBADF.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Block `sig` in the calling thread (threads spawned later inherit the
/// mask). A blocked signal stays pending instead of acting. Children inherit
/// the mask too; see [`unblock_in_child`].
pub fn block_signal(sig: i32) -> io::Result<()> {
    // SAFETY: builds a signal set we own and changes only this thread's mask.
    let rc = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut())
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok(())
}

/// Blocking `read` on a raw fd, retrying EINTR. 0 = EOF.
pub fn read_raw(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: reads into the buffer we own, at most its length.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Write all of `data` to a raw fd, retrying EINTR.
pub fn write_raw(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: writes from a buffer we own, at most its length.
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        data = &data[n as usize..];
    }
    Ok(())
}

pub fn getpid() -> u32 {
    std::process::id()
}

/// Pids in process group `pgid` (zombies included, which is fine: they are
/// reaped by their parent within moments).
#[cfg(target_os = "macos")]
pub fn group_members(pgid: u32) -> io::Result<Vec<u32>> {
    let mut buf: Vec<libc::pid_t> = vec![0; 256];
    loop {
        let bytes = (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: the kernel writes at most `bytes` into `buf`. libproc
        // returns a pid count here (it divides the byte count itself).
        let n = unsafe { libc::proc_listpgrppids(pgid as libc::pid_t, buf.as_mut_ptr().cast(), bytes) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = n as usize;
        if count < buf.len() {
            return Ok(buf[..count].iter().filter(|p| **p > 0).map(|p| *p as u32).collect());
        }
        buf.resize(buf.len() * 2, 0);
    }
}

/// Pids in process group `pgid`, from `/proc/<pid>/stat` (field 5).
#[cfg(not(target_os = "macos"))]
pub fn group_members(pgid: u32) -> io::Result<Vec<u32>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc")?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        // "pid (comm) state ppid pgrp …": comm may contain spaces/parens.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
            continue;
        };
        if rest.split_whitespace().nth(2).and_then(|g| g.parse::<u32>().ok()) == Some(pgid) {
            out.push(pid);
        }
    }
    Ok(out)
}

/// Cumulative user/system CPU ticks by process group (see [`group_usage_by_pgid`]).
#[cfg(test)]
pub fn group_cpu_ticks_by_pgid(pgids: &[u32]) -> io::Result<HashMap<u32, (u64, u64)>> {
    Ok(group_usage_by_pgid(pgids)?
        .into_iter()
        .map(|(pgid, (user, system, _))| (pgid, (user, system)))
        .collect())
}

/// One `/proc` walk for all requested process groups, returning cumulative
/// user/system CPU ticks and summed resident set size (KiB) by process group.
/// Unreadable or racing processes are skipped; a missing group entry means no
/// member was readable.
#[cfg(target_os = "linux")]
pub fn group_usage_by_pgid(pgids: &[u32]) -> io::Result<HashMap<u32, (u64, u64, u64)>> {
    let wanted: HashSet<u32> = pgids.iter().copied().collect();
    let mut totals = HashMap::new();
    if wanted.is_empty() {
        return Ok(totals);
    }
    let page_kb = page_size_kb();
    for entry in std::fs::read_dir("/proc")?.flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `comm` can contain spaces and parentheses. Fields after its last
        // `)` begin with state (field 3): pgrp is index 2, utime/stime 11/12,
        // rss (pages) 21.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let (Some(pgrp), Some(user), Some(system)) =
            (fields.get(2), fields.get(11), fields.get(12))
        else {
            continue;
        };
        let (Ok(pgrp), Ok(user), Ok(system)) = (
            pgrp.parse::<u32>(),
            user.parse::<u64>(),
            system.parse::<u64>(),
        ) else {
            continue;
        };
        if wanted.contains(&pgrp) {
            let rss_pages = fields.get(21).and_then(|r| r.parse::<i64>().ok()).unwrap_or(0).max(0) as u64;
            let total = totals.entry(pgrp).or_insert((0u64, 0u64, 0u64));
            total.0 = total.0.saturating_add(user);
            total.1 = total.1.saturating_add(system);
            total.2 = total.2.saturating_add(rss_pages.saturating_mul(page_kb));
        }
    }
    Ok(totals)
}

#[cfg(target_os = "linux")]
fn page_size_kb() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        (n as u64 / 1024).max(1)
    } else {
        4
    }
}

/// Cumulative user/system CPU in milliseconds and summed resident size (KiB)
/// for each requested process group, across live members
/// (`proc_listpgrppids` + `PROC_PIDTASKINFO`). Unreadable or racing processes
/// are skipped; a missing group entry means no member was readable. Callers
/// treat the CPU unit as ticks at 1000 Hz so [`clock_ticks_per_second`]
/// converts them back to milliseconds unchanged.
#[cfg(target_os = "macos")]
pub fn group_usage_by_pgid(pgids: &[u32]) -> io::Result<HashMap<u32, (u64, u64, u64)>> {
    let mut totals = HashMap::new();
    for &pgid in pgids {
        let Ok(members) = group_members(pgid) else {
            continue;
        };
        let mut user = 0u64;
        let mut system = 0u64;
        let mut rss_kb = 0u64;
        let mut any = false;
        for pid in members {
            let Some((u, s, r)) = pid_usage(pid) else {
                continue;
            };
            user = user.saturating_add(u);
            system = system.saturating_add(s);
            rss_kb = rss_kb.saturating_add(r);
            any = true;
        }
        if any {
            totals.insert(pgid, (user, system, rss_kb));
        }
    }
    Ok(totals)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn group_usage_by_pgid(_pgids: &[u32]) -> io::Result<HashMap<u32, (u64, u64, u64)>> {
    Ok(HashMap::new())
}

/// Mach absolute time → milliseconds for one Darwin pid (`pti_total_user` /
/// `pti_total_system`), plus resident size in KiB. `None` if the process is
/// gone or `proc_pidinfo` did not fill a complete `proc_taskinfo`.
#[cfg(target_os = "macos")]
fn pid_usage(pid: u32) -> Option<(u64, u64, u64)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: `proc_pidinfo` filled the whole struct.
    let info = unsafe { info.assume_init() };
    let (numer, denom) = mach_timebase();
    let to_ms = |ticks: u64| ticks.saturating_mul(numer) / denom / 1_000_000;
    Some((to_ms(info.pti_total_user), to_ms(info.pti_total_system), info.pti_resident_size / 1024))
}

/// Cached `mach_timebase_info` (numer, denom). Falls back to 1/1 if the
/// kernel refuses the call, which leaves Mach ticks unscaled.
///
/// Declared locally: libc's `mach_timebase_info` is deprecated in favour of
/// the `mach2` crate, which we do not take as a dependency for one call.
#[cfg(target_os = "macos")]
fn mach_timebase() -> (u64, u64) {
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
    }
    static TB: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *TB.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 0, denom: 1 };
        // SAFETY: writes only into the stack `info` we own.
        let kr = unsafe { mach_timebase_info(&mut info) };
        if kr == 0 && info.denom != 0 {
            (info.numer as u64, info.denom as u64)
        } else {
            (1, 1)
        }
    })
}

/// Linux clock ticks per second, kept behind the sys module's unsafe boundary.
#[cfg(target_os = "linux")]
pub fn clock_ticks_per_second() -> Option<u64> {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (ticks > 0).then_some(ticks as u64)
}

/// Darwin samples are already milliseconds; 1000 Hz makes
/// `ticks * 1000 / hz` a no-op in [`crate::task::live_group_usage_many`].
#[cfg(target_os = "macos")]
pub fn clock_ticks_per_second() -> Option<u64> {
    Some(1_000)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn clock_ticks_per_second() -> Option<u64> {
    None
}

/// Cumulative host-wide CPU counters from `/proc/stat`.
///
/// `iowait` is grouped into `idle` so disk/network I/O wait does not inflate
/// reported CPU saturation.
#[cfg(target_os = "linux")]
pub fn host_cpu_ticks() -> Option<super::HostCpuTicks> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    parse_linux_proc_stat_cpu(&text)
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_stat_cpu(text: &str) -> Option<super::HostCpuTicks> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let mut fields = line.split_whitespace().skip(1);
    let user: u64 = fields.next()?.parse().ok()?;
    let nice: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    let idle: u64 = fields.next()?.parse().ok()?;
    let iowait: u64 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let irq: u64 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let softirq: u64 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let steal: u64 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some(super::HostCpuTicks {
        user,
        nice,
        system: system
            .saturating_add(irq)
            .saturating_add(softirq)
            .saturating_add(steal),
        idle: idle.saturating_add(iowait),
        wraps_u32: false,
    })
}

/// Cumulative host-wide CPU counters from Mach `host_statistics(HOST_CPU_LOAD_INFO)`.
///
/// Unlike `getloadavg(1m)`, this counts actual CPU ticks (user + system + nice
/// vs idle) without uninterruptible I/O wait thread inflation.
#[cfg(target_os = "macos")]
pub fn host_cpu_ticks() -> Option<super::HostCpuTicks> {
    const HOST_CPU_LOAD_INFO: libc::c_int = 3;
    const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;
    const CPU_STATE_USER: usize = 0;
    const CPU_STATE_SYSTEM: usize = 1;
    const CPU_STATE_IDLE: usize = 2;
    const CPU_STATE_NICE: usize = 3;

    #[repr(C)]
    struct HostCpuLoadInfo {
        cpu_ticks: [u32; 4],
    }

    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics(
            host_priv: u32,
            flavor: libc::c_int,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> libc::kern_return_t;
    }

    // Cache the host send right once so repeated polls do not leak Mach port refs.
    static HOST_PORT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let host = *HOST_PORT.get_or_init(|| unsafe { mach_host_self() });

    let mut info = HostCpuLoadInfo { cpu_ticks: [0; 4] };
    let mut count = HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: `info` has 4 `u32` (== 4 `integer_t`) slots matching `count`.
    let kr = unsafe {
        host_statistics(
            host,
            HOST_CPU_LOAD_INFO,
            info.cpu_ticks.as_mut_ptr().cast::<i32>(),
            &mut count,
        )
    };
    if kr != 0 || count < HOST_CPU_LOAD_INFO_COUNT {
        return None;
    }
    Some(super::HostCpuTicks {
        user: info.cpu_ticks[CPU_STATE_USER] as u64,
        system: info.cpu_ticks[CPU_STATE_SYSTEM] as u64,
        nice: info.cpu_ticks[CPU_STATE_NICE] as u64,
        idle: info.cpu_ticks[CPU_STATE_IDLE] as u64,
        wraps_u32: true,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn host_cpu_ticks() -> Option<super::HostCpuTicks> {
    None
}

/// Is `sig` pending (blocked and delivered) for this process?
pub fn signal_pending(sig: i32) -> bool {
    // SAFETY: fills a signal set we own.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigpending(&mut set) == 0 && libc::sigismember(&set, sig) == 1
    }
}

/// Unblock `sig` in `cmd`'s child just before exec. A `sig` that reached
/// the child while blocked (between fork and exec) was kept pending and is
/// delivered at this point, with the default action.
///
/// # Safety boundary
/// `pre_exec` closure calls only `sigemptyset`/`sigaddset`/`pthread_sigmask`
/// on a stack set: async-signal-safe, no allocation.
pub fn unblock_in_child(cmd: &mut std::process::Command, sig: i32) {
    // SAFETY: see above.
    unsafe {
        cmd.pre_exec(move || {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            let rc = libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
            Ok(())
        });
    }
}

/// Does group `pgid` have a member other than its leader (pid == pgid)?
/// The leader of a task's group is its runner, which is not a leftover:
/// neither alive (guarding) nor as an unreaped zombie. Falls back to the
/// `kill(-pgid, 0)` probe if the group cannot be enumerated.
pub fn group_has_others(pgid: u32) -> bool {
    match group_members(pgid) {
        Ok(pids) => pids.iter().any(|p| *p != pgid),
        Err(_) => group_alive(pgid),
    }
}

/// Clear FD_CLOEXEC so `fd` survives an exec (the in-place upgrade hands
/// these descriptors to the new image).
pub fn clear_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on an integer fd; no memory is touched.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Non-blocking `waitpid` on one child: `Ok(None)` while it runs,
/// `Ok(Some(status))` once reaped. Used for runners the process did not
/// spawn itself in this image (after an in-place upgrade they are still its
/// children, but no tokio `Child` exists for them).
///
/// # Safety boundary
/// `waitpid` writes only into the `status` integer we own.
pub fn waitpid_nohang(pid: u32) -> io::Result<Option<std::process::ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: plain pid, pointer to a local integer.
        let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
        if rc == 0 {
            return Ok(None);
        }
        if rc > 0 {
            return Ok(Some(std::process::ExitStatus::from_raw(status)));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(e);
    }
}

/// `pid` as `kill` takes it, for a signal to one process or one group. 0
/// would address the caller's own group and 1 is init, or, for a group, every
/// process there is; a number that does not fit would turn negative. None of
/// them names a task: it is the caller's mistake, refused without a system
/// call. An error, not "already gone", so that a caller that looks sees it.
fn signalable(pid: u32) -> io::Result<libc::pid_t> {
    match libc::pid_t::try_from(pid) {
        Ok(pid) if pid > 1 => Ok(pid),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal pid {pid}"),
        )),
    }
}

/// `kill(pid, sig)`; `ESRCH` (already gone) is success. Refuses 0 and 1.
pub fn kill_pid(pid: u32, sig: i32) -> io::Result<()> {
    let pid = signalable(pid)?;
    // SAFETY: plain integers; a positive pid addresses one process.
    let rc = unsafe { libc::kill(pid, sig) };
    if rc == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(e)
    }
}

/// Upper bound for the fd scan in [`stdio_only`], computed in the parent
/// before fork (the child must not allocate).
///
/// The highest fd open right now (from `/dev/fd`), plus slack for fds other
/// threads open before the fork. A new fd takes the lowest free number, so
/// it lands at most one past the current highest per concurrent open.
/// Never above the soft RLIMIT_NOFILE, where no fd can exist. That limit
/// alone is not used as the bound, because it is often 10^6 (raised by
/// shells and cargo): even capped at 65536 it made every spawn cost ~65k
/// syscalls. Without `/dev/fd`, the limit (capped) is the bound.
fn fd_scan_limit() -> i32 {
    const CAP: i64 = 1 << 16;
    const SLACK: i64 = 64;
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    let soft = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0 {
        i64::try_from(rl.rlim_cur).unwrap_or(CAP).min(CAP)
    } else {
        CAP
    };
    let highest = std::fs::read_dir("/dev/fd").ok().and_then(|d| {
        d.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<i64>().ok())
            .max()
    });
    match highest {
        Some(h) => (h + 1 + SLACK).min(soft) as i32,
        None => soft as i32,
    }
}

/// Signal the process group led by `pid` (session leader ⇒ `pgid == pid`).
/// `ESRCH` (already dead) is treated as success. Refuses 0 and 1.
///
/// # Safety boundary
/// `kill` with a negative pid is a single libc call; no fd ownership.
pub fn signal_group(pid: u32, sig: i32) -> io::Result<()> {
    let pid = signalable(pid)?;
    // SAFETY: `pid`/`sig` are plain integers; negative pid means process group.
    let rc = unsafe { libc::kill(-pid, sig) };
    if rc == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(e)
    }
}

/// Local broken-down time for epoch seconds (`localtime_r`).
///
/// # Safety boundary
/// `localtime_r` writes only into the `tm` we own.
pub fn localtime(secs: i64) -> super::LocalTime {
    let t = secs as libc::time_t;
    // SAFETY: both pointers are valid for the duration of the call.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    super::LocalTime {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        min: tm.tm_min as u32,
        sec: tm.tm_sec as u32,
    }
}

/// Whether stdin (fd 0) is a terminal.
pub fn stdin_is_tty() -> bool {
    // SAFETY: isatty on a valid fd number has no side effects.
    unsafe { libc::isatty(0) == 1 }
}

/// Whether stdout (fd 1) is a terminal.
pub fn stdout_is_tty() -> bool {
    // SAFETY: isatty on a valid fd number has no side effects.
    unsafe { libc::isatty(1) == 1 }
}

/// Interactive TUI requires both stdin and stdout to be terminals.
pub fn stdio_interactive() -> bool {
    stdin_is_tty() && stdout_is_tty()
}

/// Columns of the terminal on stdout, or None when stdout is not a tty.
///
/// # Safety boundary
/// `isatty` and `ioctl(TIOCGWINSZ)` only read fd 1 and fill our `winsize`.
pub fn stdout_tty_columns() -> Option<usize> {
    // SAFETY: isatty on a valid fd number has no side effects.
    if unsafe { libc::isatty(1) } != 1 {
        return None;
    }
    // SAFETY: TIOCGWINSZ fills the winsize we pass.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return Some(ws.ws_col as usize);
        }
    }
    Some(80)
}

/// `kill(-pgid, 0)`: does any process remain in the group led by `pgid`?
/// POSIX does not reuse a pid while a process group with that id exists, so
/// a group we have watched continuously is still ours while this is true.
pub fn group_alive(pgid: u32) -> bool {
    if pgid == 0 {
        return false;
    }
    // SAFETY: signal 0 to a negative pid is a pure existence check.
    let rc = unsafe { libc::kill(-(pgid as i32), 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// `kill(pid, 0)` liveness probe. `EPERM` counts as alive (process exists
/// but we lack permission to signal it).
pub fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 is a pure existence check; no side effects on success.
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// CPU and peak memory of every child this process has waited for, and of
/// every descendant those children waited for in turn (`RUSAGE_CHILDREN`).
/// Returns `(user_us, sys_us, max_rss_kb)`. `max_rss_kb` is the peak of the
/// single largest such process, not a sum. A process nobody waited for (one
/// that was orphaned and reaped by init, or still runs) is not included.
/// `ru_maxrss` is KiB on Linux and bytes on Darwin; this returns KiB.
pub fn children_usage() -> io::Result<(u64, u64, u64)> {
    // SAFETY: getrusage fills a stack-allocated rusage; no aliasing.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) != 0 {
            return Err(io::Error::last_os_error());
        }
        usage
    };
    let us = |tv: libc::timeval| (tv.tv_sec.max(0) as u64) * 1_000_000 + tv.tv_usec.max(0) as u64;
    let rss = usage.ru_maxrss.max(0) as u64;
    let rss_kb = if cfg!(target_os = "macos") || cfg!(target_os = "ios") { rss / 1024 } else { rss };
    Ok((us(usage.ru_utime), us(usage.ru_stime), rss_kb))
}

/// Peak resident set size for this process (bytes on Darwin, KiB on Linux).
/// Used only by optional leak/RSS regression tests.
#[cfg(test)]
pub fn max_rss_raw() -> u64 {
    // SAFETY: getrusage fills a stack-allocated rusage; no aliasing.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
            return 0;
        }
        usage.ru_maxrss as u64
    }
}

/// Normalize [`max_rss_raw`] to bytes on both Darwin and Linux.
#[cfg(test)]
pub fn max_rss_bytes() -> u64 {
    let raw = max_rss_raw();
    if cfg!(target_os = "macos") || cfg!(target_os = "ios") {
        raw // Darwin: bytes
    } else {
        raw.saturating_mul(1024) // Linux: kilobytes
    }
}

/// Renice a process group. Non-root Unix nice is one-way (`0 -> 10 -> 19`).
pub fn set_group_nice(pgid: u32, nice: i32) -> io::Result<()> {
    let rc = unsafe { libc::setpriority(libc::PRIO_PGRP, pgid as libc::id_t, nice) };
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe without close-on-exec: the state every pipe std makes for a
    /// child's stdin or stdout is in on macOS between `pipe()` and `fcntl`.
    /// Returns (read end, made non-blocking; write end).
    fn unsafe_window_pipe() -> (std::fs::File, std::fs::File) {
        let mut fds = [0; 2];
        // SAFETY: `pipe` fills the array we own; both fds are then owned below.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: F_SETFL on an fd we just created.
        unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) };
        unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) }
    }

    fn eof_within(mut rd: std::fs::File, timeout: std::time::Duration) -> bool {
        use std::io::Read;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if matches!(rd.read(&mut [0u8; 1]), Ok(0)) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    /// Sent as signal 0, which delivers nothing: without the refusal these
    /// calls only look, and the test fails instead of taking the run, or
    /// every process of the user, with it.
    #[test]
    fn group_0_and_pid_1_are_never_signalled() {
        for pid in [0, 1, u32::MAX] {
            for (what, sent) in [
                ("group", signal_group(pid, 0)),
                ("process", kill_pid(pid, 0)),
            ] {
                let refused = sent.expect_err(&format!("{what} {pid} was signalled"));
                assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{what} {pid}");
            }
        }
    }

    /// A child built by `command_std` inherits only stdio, whatever the
    /// process has open without close-on-exec when it forks. A child that
    /// kept the write end here would hold back the reader's EOF until it
    /// exits, as a `sleep` started by another thread held a hosted
    /// wrapper's stdin pipe.
    #[test]
    fn command_std_children_inherit_only_stdio() {
        let (rd, wr) = unsafe_window_pipe();
        let mut child = command_std("/bin/sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        drop(wr);
        let eof = eof_within(rd, std::time::Duration::from_secs(3));
        let _ = child.kill();
        let _ = child.wait();
        assert!(eof, "a command_std child kept the pipe's write end open");
    }

    /// As above for `command_tokio`, and through the task runner's setup,
    /// which hands fds 3 and 4 on after the sweep.
    #[tokio::test]
    async fn command_tokio_children_inherit_only_stdio() {
        let (rd, wr) = unsafe_window_pipe();
        let (_life_read, life_write) = pipe_cloexec().unwrap();
        let (_status_read, status_write) = pipe_cloexec().unwrap();
        let life_write = dup_cloexec_high(&life_write).unwrap();
        let status_write = dup_cloexec_high(&status_write).unwrap();
        let mut plain = command_tokio("/bin/sleep");
        plain.arg("30").kill_on_drop(true);
        let mut runner = command_tokio("/bin/sh");
        runner
            .args(["-c", "[ -e /dev/fd/3 ] && [ -e /dev/fd/4 ] && echo passed; exec /bin/sleep 30"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        apply_runner_setup_tokio(&mut runner, life_write.as_raw_fd(), status_write.as_raw_fd());
        let mut plain = plain.spawn().unwrap();
        let mut runner = runner.spawn().unwrap();
        drop(wr);
        let eof = tokio::task::spawn_blocking(move || eof_within(rd, std::time::Duration::from_secs(3)))
            .await
            .unwrap();
        let mut line = String::new();
        let mut stdout = tokio::io::BufReader::new(runner.stdout.take().unwrap());
        let read = tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut line);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), read).await;
        let _ = plain.kill().await;
        let _ = runner.kill().await;
        assert!(eof, "a command_tokio child kept the pipe's write end open");
        assert_eq!(line, "passed\n", "the runner setup must still pass fds 3 and 4");
    }

    /// A process we start in a fresh group shows up as that group's member
    /// (and only it); once it is gone the group is empty.
    #[test]
    fn group_members_lists_a_real_group() {
        let mut child = command_std("/bin/sleep");
        child.arg("30");
        apply_new_session_std(&mut child);
        let mut child = child.spawn().unwrap();
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while group_members(pid).unwrap() != vec![pid] {
            assert!(std::time::Instant::now() < deadline, "members: {:?}", group_members(pid));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        signal_group(pid, SIGKILL).unwrap();
        child.wait().unwrap();
        assert!(group_members(pid).unwrap().is_empty());
    }

    /// A busy child in its own group accumulates user+system ticks that grow
    /// between two samples. Guards both the Linux `/proc` walk and Darwin
    /// `proc_pidinfo` path.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn group_cpu_ticks_grow_for_a_busy_child() {
        assert!(clock_ticks_per_second().is_some());
        let mut child = command_std("/bin/sh");
        child.args(["-c", "while :; do :; done"]);
        apply_new_session_std(&mut child);
        let mut child = child.spawn().unwrap();
        let pgid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while group_members(pgid).unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "busy child never joined its group");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let first = group_cpu_ticks_by_pgid(&[pgid]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let second = group_cpu_ticks_by_pgid(&[pgid]).unwrap();
        signal_group(pgid, SIGKILL).unwrap();
        let _ = child.wait();
        let (u1, s1) = first.get(&pgid).copied().unwrap_or((0, 0));
        let (u2, s2) = second.get(&pgid).copied().expect("second sample should see the group");
        assert!(
            u2.saturating_add(s2) > u1.saturating_add(s1),
            "cpu ticks should grow: {first:?} -> {second:?}"
        );
        assert!(group_cpu_ticks_by_pgid(&[]).unwrap().is_empty());
    }

    /// A live group reports a nonzero resident size alongside its CPU.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn group_usage_reports_resident_memory() {
        let mut child = command_std("/bin/sh");
        child.args(["-c", "sleep 5"]);
        apply_new_session_std(&mut child);
        let mut child = child.spawn().unwrap();
        let pgid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let rss = loop {
            if let Some((_, _, rss)) = group_usage_by_pgid(&[pgid]).unwrap().get(&pgid).copied() {
                break rss;
            }
            assert!(std::time::Instant::now() < deadline, "group never became visible");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        signal_group(pgid, SIGKILL).unwrap();
        let _ = child.wait();
        assert!(rss > 0, "resident size should be positive");
    }

    #[test]
    fn parse_linux_proc_stat_cpu_groups_iowait_into_idle() {
        let sample = "cpu  100 10 40 500 50 5 5 10 0 0\ncpu0 50 5 20 250 25 2 3 5 0 0\n";
        let ticks = parse_linux_proc_stat_cpu(sample).expect("parsed");
        assert_eq!(ticks.user, 100);
        assert_eq!(ticks.nice, 10);
        assert_eq!(ticks.system, 60); // 40 + 5 + 5 + 10
        assert_eq!(ticks.idle, 550); // 500 + 50
        assert!(!ticks.wraps_u32);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn host_cpu_ticks_advances_on_live_host() {
        let first = host_cpu_ticks().expect("first host cpu sample");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let frac = loop {
            std::thread::sleep(std::time::Duration::from_millis(25));
            let second = host_cpu_ticks().expect("second host cpu sample");
            if let Some(f) = second.busy_fraction_since(first) {
                break f;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "host_cpu_ticks did not advance within 3s: {first:?}"
            );
        };
        assert!((0.0..=1.0).contains(&frac), "fraction out of range: {frac}");
    }
}

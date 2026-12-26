//! macOS: libproc for the process table, kqueue for events.
//!
//! From sweepup-mcp, `src/platform/macos.rs`; its `experiments/README.md` has the measurements.

use super::{Event, Lineage, Pid, Process};
use std::ffi::{CStr, c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::time::Duration;

// ---------------------------------------------------------------- process table

/// `struct proc_uniqidentifierinfo` from the published xnu source. Apple's public headers leave
/// it out, so `lineage` checks the size the kernel returns and [`check_support`] runs first.
#[repr(C)]
#[derive(Default)]
struct UniqueIds {
    uuid: [u8; 16],
    id: u64,
    parent_id: u64,
    /// Which program run this is: changes with every fork and exec.
    version: i32,
    /// The version of the process that started this one, as it was then.
    parent_version: i32,
    reserved: [u64; 2],
}
const PROC_PIDUNIQIDENTIFIERINFO: c_int = 17;

/// Asks `proc_pidinfo` for processes that have exited but are not reaped yet as well. The middle
/// process of a double fork is often already in that state when we get to look at it.
const INCLUDE_EXITED: u64 = 1;

/// `pbi_status` of a process that has exited but is not reaped (`SZOMB` in `sys/proc.h`).
const SZOMB: u32 = 5;

fn pidinfo<T>(pid: Pid, flavor: c_int, info: &mut T) -> bool {
    let size = size_of::<T>() as c_int;
    let info: *mut T = info;
    unsafe { libc::proc_pidinfo(pid, flavor, INCLUDE_EXITED, info.cast(), size) == size }
}

/// Works for every user's processes. `None` when there is no such process.
pub fn lineage(pid: Pid) -> Option<Lineage> {
    let mut ids = UniqueIds::default();
    pidinfo(pid, PROC_PIDUNIQIDENTIFIERINFO, &mut ids).then_some(Lineage {
        id: ids.id,
        parent_id: ids.parent_id,
    })
}

/// Whether launchd is the parent only because the real one has exited. False for what launchd
/// started itself, which includes every app opened through `open` or the Finder.
///
/// The parent's unique id cannot tell: an exec after re-parenting replaces it with launchd's.
/// The parent's version is kept.
pub fn is_orphan(pid: Pid) -> bool {
    let (mut own, mut launchd) = (UniqueIds::default(), UniqueIds::default());
    process(pid).is_some_and(|p| p.parent == 1)
        && pidinfo(pid, PROC_PIDUNIQIDENTIFIERINFO, &mut own)
        && pidinfo(1, PROC_PIDUNIQIDENTIFIERINFO, &mut launchd)
        && own.parent_version != launchd.version
}

/// The kernel keeps this many bytes of a program's name.
pub const NAME_LIMIT: usize = 31;

/// `None` when there is no such process, or when it runs as another user.
pub fn process(pid: Pid) -> Option<Process> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    if !pidinfo(pid, libc::PROC_PIDTBSDINFO, &mut info) {
        return None;
    }
    let name = if info.pbi_name[0] != 0 {
        &info.pbi_name[..]
    } else {
        &info.pbi_comm[..]
    };
    let name: Vec<u8> = name
        .iter()
        .map(|c| *c as u8)
        .take_while(|c| *c != 0)
        .collect();
    Some(Process {
        pid: info.pbi_pid as Pid,
        parent: info.pbi_ppid as Pid,
        group: info.pbi_pgid as Pid,
        session: unsafe { libc::getsid(pid) },
        started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        command: String::from_utf8_lossy(&name).into_owned(),
        exited: info.pbi_status == SZOMB,
    })
}

pub fn all_pids() -> Vec<Pid> {
    list(|buf, bytes| unsafe { libc::proc_listallpids(buf, bytes) })
}

/// The current children of a process, including exited ones it has not reaped.
pub fn child_pids(parent: Pid) -> Vec<Pid> {
    list(|buf, bytes| unsafe { libc::proc_listchildpids(parent, buf, bytes) })
}

/// Both calls fill what fits and return how many that was, so a full buffer means "ask again".
fn list(call: impl Fn(*mut c_void, c_int) -> c_int) -> Vec<Pid> {
    let mut buf: Vec<Pid> = vec![0; 4096];
    loop {
        let bytes = buf.len() * size_of::<Pid>();
        let n = call(buf.as_mut_ptr().cast(), bytes as c_int).max(0) as usize;
        if n < buf.len() {
            buf.truncate(n);
            return buf;
        }
        buf.resize(buf.len() * 2, 0);
    }
}

pub fn own_pid() -> Pid {
    std::process::id() as Pid
}

pub fn parent_pid() -> Pid {
    unsafe { libc::getppid() }
}

/// The tracker cannot work without the ids above, and they are not a documented interface.
/// Better to say so at the start than to leave processes behind quietly.
pub fn check_support() -> Result<(), String> {
    match lineage(own_pid()) {
        Some(own) if own.id > own.parent_id => Ok(()),
        _ => Err("this version of macOS does not report process lineage as expected".into()),
    }
}

// ---------------------------------------------------------------- signals

/// The bare system call. Use `signal::deliver`, which checks the target first.
pub(crate) fn kill(pid: Pid, signal: i32) -> io::Result<()> {
    check(unsafe { libc::kill(pid, signal) }).map(drop)
}

fn check(result: c_int) -> io::Result<c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

extern "C" fn ignore(_: c_int) {}

/// Keeps `signal` from ending this process, so the event queue can report it instead. Returns
/// false when it was already ignored, as `nohup` does with SIGHUP.
///
pub fn catch(signal: i32) -> bool {
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, ptr::null(), &mut old);
        if old.sa_sigaction == libc::SIG_IGN {
            return false;
        }
        let mut new: libc::sigaction = std::mem::zeroed();
        new.sa_sigaction = ignore as extern "C" fn(c_int) as usize;
        new.sa_flags = libc::SA_RESTART;
        libc::sigaction(signal, &new, ptr::null_mut());
    }
    true
}

// ---------------------------------------------------------------- event queue

pub struct Events {
    queue: OwnedFd,
}

impl Events {
    pub fn new() -> io::Result<Events> {
        // A kqueue is not inherited across fork, so nothing else sees this descriptor.
        let fd = check(unsafe { libc::kqueue() })?;
        Ok(Events {
            queue: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn add(&self, ident: usize, filter: i16, fflags: u32, data: isize) -> io::Result<()> {
        let change = libc::kevent {
            ident,
            filter,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags,
            data,
            udata: ptr::null_mut(),
        };
        let fd = self.queue.as_raw_fd();
        check(unsafe { libc::kevent(fd, &change, 1, ptr::null_mut(), 0, ptr::null()) }).map(drop)
    }

    /// Reports forks and the exit of any process, related to us or not.
    pub fn watch_process(&self, pid: Pid) -> io::Result<()> {
        let what = libc::NOTE_FORK | libc::NOTE_EXIT;
        self.add(pid as usize, libc::EVFILT_PROC, what, 0)
    }

    pub fn watch_signal(&self, signal: i32) -> io::Result<()> {
        self.add(signal as usize, libc::EVFILT_SIGNAL, 0, 0)
    }

    /// Waits for events, or until `timeout`. An interrupted wait returns no events.
    pub fn wait(&self, timeout: Duration) -> Vec<Event> {
        let mut raw: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        let limit = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        let fd = self.queue.as_raw_fd();
        let n = unsafe { libc::kevent(fd, ptr::null(), 0, raw.as_mut_ptr(), 64, &limit) };
        let mut events = Vec::new();
        for ev in &raw[..n.max(0) as usize] {
            let pid = ev.ident as Pid;
            match ev.filter {
                libc::EVFILT_PROC => {
                    if ev.fflags & libc::NOTE_FORK != 0 {
                        events.push(Event::Forked(pid));
                    }
                    if ev.fflags & libc::NOTE_EXIT != 0 {
                        events.push(Event::Exited(pid));
                    }
                }
                libc::EVFILT_SIGNAL => events.push(Event::Signal(ev.ident as i32)),
                _ => {}
            }
        }
        events
    }
}

/// Asks for real-time scheduling for this thread, as audio programs do. No privileges needed.
///
/// The middle process of a double fork may live for a tenth of a millisecond, and on a busy
/// machine an ordinary thread waits longer than that for a processor. In the experiment this
/// took the share of detached processes caught under load from as low as 22% to 100%. It costs
/// nothing while there is nothing to do, and the kernel takes it away from a thread that uses
/// more than it asked for.
#[allow(deprecated)] // libc points to the mach2 crate; one dependency is enough
pub fn react_fast() -> bool {
    unsafe {
        let mut ratio = libc::mach_timebase_info { numer: 1, denom: 1 };
        libc::mach_timebase_info(&mut ratio);
        let micros = |n: u64| (n * 1000 * ratio.denom as u64 / ratio.numer as u64) as u32;
        let mut policy = libc::thread_time_constraint_policy_data_t {
            period: 0,
            computation: micros(500),
            constraint: micros(1000),
            preemptible: 1,
        };
        let thread = libc::pthread_mach_thread_np(libc::pthread_self());
        libc::thread_policy_set(
            thread,
            libc::THREAD_TIME_CONSTRAINT_POLICY as u32,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        ) == libc::KERN_SUCCESS
    }
}

// ---------------------------------------------------------------- the machine and this process

/// Names this run of the machine. Process ids and unique ids mean nothing after a restart.
pub fn boot_session() -> Option<String> {
    let mut text = [0u8; 64];
    let mut size = text.len();
    let got = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            text.as_mut_ptr().cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    let text = CStr::from_bytes_until_nul(&text).ok()?.to_str().ok()?;
    (got == 0 && !text.is_empty()).then(|| text.to_string())
}

/// What Activity Monitor calls memory, in bytes.
pub fn memory(pid: Pid) -> Option<u64> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let place: *mut libc::rusage_info_v4 = &mut info;
    let got = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, place.cast()) };
    (got == 0).then_some(info.ri_phys_footprint)
}

/// Leaves the terminal's session, so that closing the terminal does not reach this process.
pub fn leave_terminal() {
    unsafe { libc::setsid() };
}

/// Whether something can be read from `file`, or its other end is closed, within `limit`.
pub fn readable(file: &impl AsRawFd, limit: Duration) -> bool {
    let mut fd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut fd, 1, limit.as_millis() as c_int) == 1 }
}

/// Whether the process was started with exactly `variable` (`NAME=value`) in its environment.
/// The kernel hides the environment of Apple's own programs and of other users' processes.
pub fn has_variable(pid: Pid, variable: &str) -> bool {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // The kernel's limit for arguments and environment together (`ARG_MAX`).
    let mut buf = vec![0u8; 1024 * 1024];
    let mut size = buf.len();
    let got = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    got == 0 && environment(&buf[..size]).any(|v| v == variable.as_bytes())
}

/// The variables in what `KERN_PROCARGS2` returns: the number of arguments, the program's path,
/// some NULs, the arguments and then the environment, each ended by a NUL.
fn environment(raw: &[u8]) -> impl Iterator<Item = &[u8]> {
    let (count, rest) = raw.split_first_chunk::<4>().unwrap_or((&[0; 4], &[]));
    let count = i32::from_ne_bytes(*count).max(0) as usize;
    let path = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
    let rest = &rest[path..];
    let start = rest.iter().position(|b| *b != 0).unwrap_or(rest.len());
    rest[start..].split(|b| *b == 0).skip(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argument_is_not_a_variable() {
        let raw = |count: i32, rest: &[u8]| [&count.to_ne_bytes()[..], rest].concat();
        let all = raw(2, b"/bin/x\0\0\0\0x\0A=1\0B=2\0C=3\0\0");
        let found: Vec<&[u8]> = environment(&all).filter(|v| !v.is_empty()).collect();
        assert_eq!(found, [b"B=2", b"C=3"]);
        for broken in [&b""[..], b"\x01", &raw(9, b"/x\0\0a\0"), &raw(-1, b"")] {
            assert!(!environment(broken).any(|v| v == b"a"));
        }
    }

    #[test]
    fn a_variable_is_found_in_a_running_process() {
        // This test program: started by cargo, which sets this for it.
        let cargo = std::env::var("CARGO_PKG_NAME").unwrap();
        assert!(has_variable(own_pid(), &format!("CARGO_PKG_NAME={cargo}")));
        assert!(!has_variable(own_pid(), "CARGO_PKG_NAME=other"));
        assert!(!has_variable(own_pid(), "CARGO_PKG_NAME="));
    }
}

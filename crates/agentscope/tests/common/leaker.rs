//! Plays the agent and what it leaves behind in the tests. The arguments are a list of actions,
//! done in order. Nothing here lives longer than a minute, whatever goes wrong.

use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

static ON_TERM: OnceLock<String> = OnceLock::new();

// `spawn-sleep` leaves its child behind on purpose.
#[allow(clippy::zombie_processes)]
fn main() {
    let mut args = std::env::args().skip(1);
    while let Some(action) = args.next() {
        let mut arg = || args.next().expect("missing argument");
        match action.as_str() {
            "pid" => write_pid(&arg()),
            // Double fork and setsid: the grandchild ends up as a child of launchd.
            "detach" => detach(&arg(), linger),
            // The same, then exec a program that is not Apple's, once launchd is the parent.
            "detach-exec" => {
                let file = arg();
                detach(&format!("{file}.first"), || {
                    while unsafe { libc::getppid() } != 1 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    let own = std::env::current_exe().unwrap();
                    let _ = Command::new(own).args(["pid", &file, "linger"]).exec();
                });
            }
            "detach-stubborn" => detach(&arg(), || {
                unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
                linger()
            }),
            // The same, then exec /bin/sleep.
            "detach-sleep" => detach(&arg(), || {
                let argv = [c"sleep".as_ptr(), c"50".as_ptr(), std::ptr::null()];
                unsafe { libc::execv(c"/bin/sleep".as_ptr(), argv.as_ptr()) };
            }),
            // Detach the program given first, under its own name.
            "detach-program" => {
                let (program, file) = (CString::new(arg()).unwrap(), arg());
                detach(&file, || {
                    let argv = [program.as_ptr(), c"linger".as_ptr(), std::ptr::null()];
                    unsafe { libc::execv(program.as_ptr(), argv.as_ptr()) };
                });
            }
            // The same, and that program starts /bin/sleep.
            "detach-parent" => {
                let (program, file) = (CString::new(arg()).unwrap(), arg());
                let child = CString::new(arg()).unwrap();
                detach(&file, || {
                    let argv = [
                        program.as_ptr(),
                        c"spawn-sleep".as_ptr(),
                        child.as_ptr(),
                        c"linger".as_ptr(),
                        std::ptr::null(),
                    ];
                    unsafe { libc::execv(program.as_ptr(), argv.as_ptr()) };
                });
            }
            // Without a fork, so the child never has this program's name.
            "spawn-sleep" => {
                let file = arg();
                let child = Command::new("/bin/sleep").arg("50").spawn().unwrap();
                write(&file, child.id());
            }
            // Detached, and exits by itself after a moment.
            "detach-brief" => detach(&arg(), || std::thread::sleep(Duration::from_millis(300))),
            // Detached. Starts another detached process once the file given second exists.
            "detach-later" => {
                let (file, go, late) = (arg(), arg(), arg());
                detach(&file, || {
                    wait_for(&go);
                    detach(&late, linger);
                    linger()
                });
            }
            // Detached. On SIGTERM, starts a new detached process and exits. If there is a file
            // with the second name and `.hold`, only once that is gone.
            "detach-respawn" => {
                let (file, late) = (arg(), arg());
                detach(&file, || {
                    ON_TERM.set(late).unwrap();
                    let handler = respawn as extern "C" fn(i32) as libc::sighandler_t;
                    unsafe { libc::signal(libc::SIGTERM, handler) };
                    linger()
                });
            }
            // An ordinary child.
            "child" => {
                let file = arg();
                fork(|| {
                    write_pid(&file);
                    linger()
                });
            }
            // What the agent can see of how it was started.
            "describe" => unsafe {
                let children = libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG);
                println!(
                    "pid={} group={} session={} children={}",
                    libc::getpid(),
                    libc::getpgrp(),
                    libc::getsid(0),
                    if children == -1 { "none" } else { "some" }
                );
            },
            "echo" => {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text).unwrap();
                print!("{text}");
                std::io::stdout().flush().unwrap();
            }
            "wait-for" => wait_for(&arg()),
            "linger" => linger(),
            "exit" => std::process::exit(arg().parse().unwrap()),
            // For an argument that must not be recorded anywhere.
            "ignore" => drop(arg()),
            other => panic!("unknown action {other}"),
        }
    }
}

fn linger() {
    std::thread::sleep(Duration::from_secs(60));
}

fn wait_for(file: &str) {
    for _ in 0..6000 {
        if fs::exists(file).unwrap() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Appears in one step, so a reader never sees half a number.
fn write_pid(file: &str) {
    write(file, std::process::id());
}

fn write(file: &str, pid: u32) {
    let new = format!("{file}.new");
    fs::write(&new, pid.to_string()).unwrap();
    fs::rename(new, file).unwrap();
}

/// This program has one thread, so the child may go on using the standard library.
fn fork(f: impl FnOnce()) -> i32 {
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        f();
        unsafe { libc::_exit(0) };
    }
    pid
}

fn detach(file: &str, then: impl FnOnce()) {
    let middle = fork(|| {
        unsafe { libc::setsid() };
        fork(|| {
            write_pid(file);
            then();
        });
    });
    unsafe { libc::waitpid(middle, std::ptr::null_mut(), 0) };
}

extern "C" fn respawn(_: i32) {
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
    let late = ON_TERM.get().unwrap();
    write_pid(&format!("{late}.asked"));
    while fs::exists(format!("{late}.hold")).unwrap() {
        std::thread::sleep(Duration::from_millis(5));
    }
    detach(late, || {
        // Blocked while a handler runs, and inherited from there.
        unsafe {
            let mut term = std::mem::zeroed();
            libc::sigemptyset(&mut term);
            libc::sigaddset(&mut term, libc::SIGTERM);
            libc::sigprocmask(libc::SIG_UNBLOCK, &term, std::ptr::null_mut());
        }
        linger()
    });
    unsafe { libc::_exit(0) };
}

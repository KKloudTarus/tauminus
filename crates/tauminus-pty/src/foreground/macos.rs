// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! macOS: the PTY's foreground process group, identified with libproc and
//! sysctl. The leader counts only when it is on this terminal, in front of it
//! and in the shell's session, and is still the same process, running the same
//! program, after it was read.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

// nix has no libproc or KERN_PROCARGS2 wrapper; its re-exported libc does.
use nix::errno::Errno;
use nix::libc;
use tauminus_app::ports::Foreground;

/// What libproc reports about a process that ties it to this terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Member {
    pid: u32,
    group: u32,
    /// The controlling terminal's device and its foreground group.
    tty: u32,
    foreground: u32,
    /// Start time in seconds and microseconds: with the pid, the process's identity.
    started: (u64, u64),
    /// The program's short and long names, which an exec replaces while the
    /// pid and start time stay.
    program: ([libc::c_char; 16], [libc::c_char; 32]),
}

/// `leader` is the PTY's foreground group, `tty` the PTY's own device path.
/// A group that cannot be verified as this terminal's is something running,
/// never an agent.
pub(crate) fn in_front(leader: Option<i32>, shell: Option<i32>, tty: Option<&Path>) -> Foreground {
    let Some(pid) = leader.filter(|&pid| pid > 0 && Some(pid) != shell) else {
        return Foreground::Idle;
    };
    let Some(tty) = tty
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| u32::try_from(meta.rdev()).ok())
    else {
        return Foreground::Running;
    };
    on_terminal(pid, shell, tty)
}

/// The same for the shell `shell` alone, whose terminal another process holds.
pub(crate) fn of_shell(shell: i32) -> Foreground {
    let Some(it) = member(shell) else {
        return Foreground::Idle;
    };
    match i32::try_from(it.foreground) {
        Ok(pid) if pid > 0 && pid != shell => on_terminal(pid, Some(shell), it.tty),
        _ => Foreground::Idle,
    }
}

fn on_terminal(pid: i32, shell: Option<i32>, tty: u32) -> Foreground {
    let Some(before) = member(pid) else {
        return Foreground::Running;
    };
    let session = session(pid).ok();
    let of_shell = shell.and_then(|shell| self::session(shell).ok());
    if !before.leads(pid, tty) || session.is_none() || session != of_shell {
        return Foreground::Running;
    }
    while_same(before, || {
        let Ok(exe) = executable(pid) else {
            return Foreground::Running;
        };
        super::classify_executable(Path::new(&exe), || arguments(pid).map(std::io::Cursor::new))
    })
}

/// What `look` finds of the process `before` was read from. The pid may be
/// reused, or the process may run another program, while its path and
/// arguments are read: the answer then is of neither.
fn while_same(before: Member, look: impl FnOnce() -> Foreground) -> Foreground {
    let found = look();
    if i32::try_from(before.pid).ok().and_then(member) == Some(before) {
        found
    } else {
        Foreground::Running
    }
}

impl Member {
    fn leads(&self, pid: i32, tty: u32) -> bool {
        u32::try_from(pid)
            .is_ok_and(|pid| self.pid == pid && self.group == pid && self.foreground == pid)
            && self.tty == tty
    }
}

#[expect(
    unsafe_code,
    reason = "libproc has no safe wrapper in nix; the call fills one owned, correctly sized struct"
)]
fn member(pid: i32) -> Option<Member> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = i32::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `info` is writable for `size` bytes, the size of the struct
    // PROC_PIDTBSDINFO fills.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: proc_pidinfo wrote the whole struct, which was zeroed before.
    let info = unsafe { info.assume_init() };
    Some(Member {
        pid: info.pbi_pid,
        group: info.pbi_pgid,
        tty: info.e_tdev,
        foreground: info.e_tpgid,
        started: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        program: (info.pbi_comm, info.pbi_name),
    })
}

#[expect(
    unsafe_code,
    reason = "getsid takes a plain pid and returns a plain pid"
)]
pub(super) fn session(pid: i32) -> Result<i32, Errno> {
    Errno::clear();
    // SAFETY: no pointers; an unknown or inaccessible pid returns -1.
    let sid = unsafe { libc::getsid(pid) };
    if sid > 0 { Ok(sid) } else { Err(Errno::last()) }
}

#[expect(
    unsafe_code,
    reason = "libproc has no safe wrapper in nix; the call writes into an owned buffer of the given size"
)]
pub(super) fn executable(pid: i32) -> Result<String, Errno> {
    let size = u32::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).map_err(|_| Errno::EINVAL)?;
    let mut path = vec![0u8; size as usize];
    Errno::clear();
    // SAFETY: `path` is writable for `size` bytes.
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), size) };
    match usize::try_from(len) {
        Ok(len) if len > 0 => path.truncate(len),
        _ => return Err(Errno::last()),
    }
    String::from_utf8(path).map_err(|_| Errno::EILSEQ)
}

/// Whether libproc lets this process look at `pid`: not at another user's.
#[expect(
    unsafe_code,
    reason = "libproc has no safe wrapper in nix; the call fills one owned, correctly sized struct"
)]
pub(super) fn readable(pid: i32) -> Result<(), Errno> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = i32::try_from(size_of::<libc::proc_bsdinfo>()).map_err(|_| Errno::EINVAL)?;
    Errno::clear();
    // SAFETY: `info` is writable for `size` bytes, the size of the struct
    // PROC_PIDTBSDINFO fills; it is not read.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written == size {
        Ok(())
    } else {
        Err(Errno::last())
    }
}

/// The folder a process runs in, for a script path relative to it.
#[expect(
    unsafe_code,
    reason = "libproc has no safe wrapper in nix; the call fills one owned, correctly sized struct"
)]
pub(super) fn working_directory(pid: i32) -> Option<String> {
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = i32::try_from(size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: `info` is writable for `size` bytes, the size of the struct
    // PROC_PIDVNODEPATHINFO fills.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: proc_pidinfo wrote the whole struct, which was zeroed before.
    path_of(&unsafe { info.assume_init() }.pvi_cdir)
}

/// The most open files looked at: a run opens its own early, in low slots.
const MAX_FILES: usize = 256;

/// The flavor of `proc_pidfdinfo` that fills a [`VnodeFile`]
/// (`PROC_PIDFDVNODEPATHINFO` in `sys/proc_info.h`; libc lacks it).
const VNODE_PATH: libc::c_int = 2;

/// `struct vnode_fdinfowithpath` of `sys/proc_info.h`, which libc lacks.
#[repr(C)]
struct VnodeFile {
    /// `struct proc_fileinfo`: the flags, the status, the offset, the type and
    /// the guard flags, 24 bytes aligned to 8.
    _file: [i64; 3],
    vnode: libc::vnode_info_path,
}

/// The size in the SDK's header. With another one every file would be left out.
const _: () = assert!(size_of::<VnodeFile>() == 1200);

/// The paths of the files and folders `pid` has open, the lowest descriptors
/// first. One closed meanwhile, refused or without a path is left out.
#[expect(
    unsafe_code,
    reason = "libproc has no safe wrapper in nix; the call writes into an owned buffer of the given size"
)]
pub(super) fn open_files(pid: i32) -> Result<Vec<String>, Errno> {
    let empty = libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    };
    let mut open = vec![empty; MAX_FILES];
    let size = i32::try_from(size_of_val(open.as_slice())).map_err(|_| Errno::EINVAL)?;
    Errno::clear();
    // SAFETY: `open` is writable for `size` bytes. The kernel writes whole
    // `proc_fdinfo` records, as many as fit.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            open.as_mut_ptr().cast(),
            size,
        )
    };
    match usize::try_from(written) {
        Ok(written) if written > 0 => open.truncate(written / size_of::<libc::proc_fdinfo>()),
        _ if Errno::last_raw() == 0 => return Ok(Vec::new()),
        _ => return Err(Errno::last()),
    }
    let vnode = u32::try_from(libc::PROX_FDTYPE_VNODE).map_err(|_| Errno::EINVAL)?;
    let mut paths = Vec::new();
    for file in open.iter().filter(|file| file.proc_fdtype == vnode) {
        match open_file(pid, file.proc_fd) {
            Ok(path) => paths.extend(path),
            // The process ended: a list with a gap would say that a file is
            // not open.
            Err(Errno::ESRCH) => return Err(Errno::ESRCH),
            // Closed meanwhile, or refused: macOS keeps some single files of
            // a readable process to itself.
            Err(_) => {}
        }
    }
    Ok(paths)
}

#[expect(
    unsafe_code,
    reason = "libproc has no safe wrapper in nix; the call fills one owned, correctly sized struct"
)]
fn open_file(pid: i32, descriptor: i32) -> Result<Option<String>, Errno> {
    let mut file = std::mem::MaybeUninit::<VnodeFile>::zeroed();
    let size = i32::try_from(size_of::<VnodeFile>()).map_err(|_| Errno::EINVAL)?;
    Errno::clear();
    // SAFETY: `file` is writable for `size` bytes, the size of the struct
    // PROC_PIDFDVNODEPATHINFO fills.
    let written = unsafe {
        libc::proc_pidfdinfo(pid, descriptor, VNODE_PATH, file.as_mut_ptr().cast(), size)
    };
    if written != size {
        return Err(Errno::last());
    }
    // SAFETY: proc_pidfdinfo wrote the whole struct, which was zeroed before
    // and holds only integers.
    Ok(path_of(&unsafe { file.assume_init() }.vnode))
}

fn path_of(vnode: &libc::vnode_info_path) -> Option<String> {
    let path: Vec<u8> = vnode
        .vip_path
        .iter()
        .flatten()
        .map(|&c| c.cast_unsigned())
        .take_while(|&b| b != 0)
        .collect();
    String::from_utf8(path).ok().filter(|p| !p.is_empty())
}

/// A process's group, its terminal's foreground group and device, and its
/// start, as libproc has them: for a test of the kernel record's layout.
#[cfg(test)]
pub(super) fn facts(pid: i32) -> Option<(u32, u32, u32, (u64, u64))> {
    member(pid).map(|m| (m.group, m.foreground, m.tty, m.started))
}

/// How many threads a process has, for tests that count what a wait leaves.
#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "libproc has no safe wrapper in nix; the call fills one owned, correctly sized struct"
)]
pub(super) fn threads(pid: i32) -> Option<usize> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = i32::try_from(size_of::<libc::proc_taskinfo>()).ok()?;
    // SAFETY: `info` is writable for `size` bytes, the size of the struct
    // PROC_PIDTASKINFO fills.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: proc_pidinfo wrote the whole struct, which was zeroed before.
    usize::try_from(unsafe { info.assume_init() }.pti_threadnum).ok()
}

/// The kernel's `kinfo_proc` records for `KERN_PROC` and `which`: all
/// processes, or one, with no record for a pid that names none. Unlike
/// libproc it answers for other users' processes too.
#[expect(
    unsafe_code,
    reason = "sysctl has no safe wrapper in nix; each call writes into an owned buffer of the given size"
)]
pub(super) fn process_records(which: &[libc::c_int]) -> Option<Vec<u8>> {
    let mut mib = vec![libc::CTL_KERN, libc::KERN_PROC];
    mib.extend_from_slice(which);
    let names = u32::try_from(mib.len()).ok()?;
    // Processes may start between the size and the read: try again then.
    for _ in 0..4 {
        let mut size = 0;
        // SAFETY: asks only for the size; no buffer and no new value.
        let sized = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                names,
                std::ptr::null_mut(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if sized != 0 {
            return None;
        }
        // The kernel already adds room for a few more processes.
        let mut buffer = vec![0u8; size];
        // SAFETY: `buffer` is writable for `size` bytes; no new value is set.
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                names,
                buffer.as_mut_ptr().cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read == 0 {
            buffer.truncate(size);
            return Some(buffer);
        }
        if Errno::last() != Errno::ENOMEM {
            return None;
        }
    }
    None
}

/// The process's arguments, NUL-terminated from `argv[0]`, as Linux's `cmdline` has them.
pub(super) fn arguments(pid: i32) -> Option<Vec<u8>> {
    argv(&procargs(pid)?).map(<[u8]>::to_vec)
}

/// The path the process's program was started by, as `exec` was given it:
/// the kernel keeps it when the file goes. `None` for another user's process.
pub(super) fn started_by(pid: i32) -> Option<Vec<u8>> {
    let procargs = procargs(pid)?;
    let path = procargs.get(4..)?.split(|&b| b == 0).next()?;
    (!path.is_empty()).then(|| path.to_vec())
}

/// The kernel's `KERN_PROCARGS2` answer, whose shape [`argv`] says.
#[expect(
    unsafe_code,
    reason = "sysctl has no safe wrapper in nix; each call writes into an owned value of the given size"
)]
fn procargs(pid: i32) -> Option<Vec<u8>> {
    let mut most: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `most` is writable for `size` bytes; no new value is set.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut most).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    let mut buffer = vec![0u8; usize::try_from(most).ok().filter(|&n| n > 0)?];
    let mut size = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: `buffer` is writable for `size` bytes; no new value is set.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    buffer.truncate(size);
    Some(buffer)
}

/// `KERN_PROCARGS2` holds `argc`, the executable path, NUL padding up to the
/// next 8-byte boundary from the path's start, then the arguments. Returns
/// exactly the `argc` arguments, each NUL-terminated, or `None` for a buffer
/// that does not have that shape.
///
/// The arguments are found by position, not by skipping NULs: an empty
/// `argv[0]` is a NUL too, and the kernel still counts `argc` strings, so
/// skipping would move every argument along and take the first environment
/// string as the last argument.
fn argv(procargs: &[u8]) -> Option<&[u8]> {
    let (argc, rest) = procargs.split_first_chunk::<4>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc))
        .ok()
        .filter(|&n| n > 0)?;
    let path_end = rest.iter().position(|&b| b == 0)?;
    let start = (path_end + 1).next_multiple_of(8);
    if !rest.get(path_end..start)?.iter().all(|&b| b == 0) {
        return None;
    }
    let rest = &rest[start..];
    let mut end = 0;
    for _ in 0..argc {
        end += rest.get(end..)?.iter().position(|&b| b == 0)? + 1;
    }
    Some(&rest[..end])
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use tauminus_app::ports::ForegroundAgent;

    use super::*;

    fn procargs(argc: i32, tail: &[u8]) -> Vec<u8> {
        let mut out = argc.to_ne_bytes().to_vec();
        out.extend_from_slice(tail);
        out
    }

    /// The kernel's layout: the path, NULs up to 8 bytes past a multiple of
    /// 8 from the path's start, then `argc` strings.
    fn real(argc: i32, path: &str, tail: &[u8]) -> Vec<u8> {
        let mut out = path.as_bytes().to_vec();
        out.resize((path.len() + 1).next_multiple_of(8), 0);
        out.extend_from_slice(tail);
        procargs(argc, &out)
    }

    const CODEX: &[u8] = b"/opt/lib/node_modules/@openai/codex/bin/codex.js";

    fn script_of(buffer: &[u8]) -> Foreground {
        let args = argv(buffer).map(<[u8]>::to_vec);
        crate::foreground::classify("node", || args.map(std::io::Cursor::new))
    }

    #[test]
    fn arguments_start_at_the_aligned_offset_after_the_path() {
        for path in [
            "/usr/bin/node",
            "/opt/homebrew/bin/node",
            "/x/bin/node1234",
            "/x/node",
        ] {
            let tail = [b"node\0".as_slice(), CODEX, b"\0"].concat();
            let buffer = real(2, path, &tail);
            assert_eq!(argv(&buffer), Some(tail.as_slice()), "{path}");
            assert_eq!(
                script_of(&buffer),
                Foreground::Agent(ForegroundAgent::Codex)
            );
        }
    }

    #[test]
    fn arguments_stop_at_argc_before_any_environment() {
        let buffer = real(1, "/usr/bin/node", b"node\0PATH=/x/bin/codex\0");
        assert_eq!(argv(&buffer), Some(&b"node\0"[..]));
    }

    /// Real tails from `exec("/bin/cat", ["", ...])`. The kernel counts `argc`
    /// strings after skipping NULs, so it adds one string past the arguments:
    /// an empty one, or the first environment string.
    #[test]
    fn an_empty_first_argument_keeps_every_argument_in_place() {
        let tail = [b"/dev/stdin\0".as_slice(), CODEX, b"\0\0"].concat();
        let buffer = real(3, "/bin/cat", &[b"\0".as_slice(), &tail].concat());
        assert_eq!(
            argv(&buffer),
            Some(
                [b"\0/dev/stdin\0".as_slice(), CODEX, b"\0"]
                    .concat()
                    .as_slice()
            )
        );
        assert_eq!(script_of(&buffer), Foreground::Running);

        let env = [b"X=".as_slice(), CODEX].concat();
        let buffer = real(
            2,
            "/bin/cat",
            &[b"\0/tmp/x.js\0".as_slice(), &env, b"\0"].concat(),
        );
        assert_eq!(argv(&buffer), Some(&b"\0/tmp/x.js\0"[..]));
        assert_eq!(script_of(&buffer), Foreground::Running);
    }

    #[test]
    fn malformed_argument_buffers_are_unknown() {
        assert_eq!(argv(b""), None);
        assert_eq!(argv(&procargs(1, b"")), None);
        assert_eq!(argv(&real(0, "/bin/x", b"x\0")), None);
        assert_eq!(argv(&procargs(1, b"/bin/x-without-end")), None);
        // Short of the aligned offset, or short of `argc` strings.
        assert_eq!(argv(&procargs(1, b"/bin/x\0")), None);
        assert_eq!(argv(&real(2, "/bin/x", b"x\0y")), None);
        // Something other than padding between the path and the arguments.
        assert_eq!(argv(&procargs(1, b"/bin/cat\0junk\0\0\0cat\0")), None);
    }

    #[test]
    fn a_member_leads_only_its_own_group_on_this_terminal() {
        let member = Member {
            pid: 40,
            group: 40,
            tty: 7,
            foreground: 40,
            started: (1, 2),
            program: ([0; 16], [0; 32]),
        };
        assert!(member.leads(40, 7));
        assert!(
            !Member {
                foreground: 41,
                ..member
            }
            .leads(40, 7)
        );
        assert!(!member.leads(40, 8));
        assert!(!member.leads(41, 7));
        assert!(
            !Member {
                group: 39,
                ..member
            }
            .leads(40, 7)
        );
        assert!(!member.leads(-40, 7));
    }

    #[test]
    fn no_foreground_group_or_the_shell_itself_is_idle() {
        assert_eq!(in_front(None, Some(10), None), Foreground::Idle);
        assert_eq!(in_front(Some(10), Some(10), None), Foreground::Idle);
        assert_eq!(in_front(Some(0), Some(10), None), Foreground::Idle);
    }

    const CLAUDE: Foreground = Foreground::Agent(ForegroundAgent::ClaudeCode);

    /// Waits until `pid` runs the program whose path ends in `program`.
    fn runs(pid: i32, program: &str) {
        let start = Instant::now();
        while !executable(pid).is_ok_and(|path| path.ends_with(program)) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{pid} never ran {program}"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn an_agent_counts_only_in_the_session_of_the_shell() {
        let home = tempfile::tempdir().unwrap();
        let claude = home.path().join(".local/share/claude/versions/9.9.9");
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        crate::foreground::native_tests::copy_program("/bin/sleep", &claude);
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut command = CommandBuilder::new(&claude);
        command.arg("30");
        let mut shown = pair.slave.spawn_command(command).unwrap();
        let pid = shown.process_id().unwrap().cast_signed();
        runs(pid, "/9.9.9");
        let tty = member(pid).unwrap().tty;

        assert_eq!(on_terminal(pid, Some(pid), tty), CLAUDE);
        // This test is a process of another session.
        let me = std::process::id().cast_signed();
        assert_ne!(session(me), session(pid));
        assert_eq!(on_terminal(pid, Some(me), tty), Foreground::Running);
        assert_eq!(on_terminal(pid, None, tty), Foreground::Running);

        shown.kill().unwrap();
        // It ends only once nobody holds its terminal.
        drop(pair);
        shown.wait().unwrap();
    }

    #[test]
    fn a_process_that_changes_while_it_is_read_is_running() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "echo; read -r x; exec /bin/sleep 30"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id().cast_signed();
        let started = child.stdout.as_mut().unwrap();
        started.read_exact(&mut [0]).unwrap();

        let shell = member(pid).unwrap();
        assert_eq!(while_same(shell, || CLAUDE), CLAUDE);
        // The same pid and start time, but another program by the end.
        let read = while_same(shell, || {
            child.stdin.take().unwrap().write_all(b"\n").unwrap();
            runs(pid, "/bin/sleep");
            CLAUDE
        });
        assert_eq!(read, Foreground::Running);
        // The process ends while it is read.
        let sleep = member(pid).unwrap();
        let read = while_same(sleep, || {
            child.kill().unwrap();
            child.wait().unwrap();
            CLAUDE
        });
        assert_eq!(read, Foreground::Running);
    }

    #[test]
    fn an_unverifiable_group_is_running_not_an_agent() {
        // Our own process is not on a terminal we were given.
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!(in_front(Some(me), Some(1), None), Foreground::Running);
        assert_eq!(
            in_front(Some(me), Some(1), Some(Path::new("/dev/null"))),
            Foreground::Running
        );
    }
}

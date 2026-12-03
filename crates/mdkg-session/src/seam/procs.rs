//! The kernel's process table, process identity, working directory and
//! boot identity reads. These use libproc and sysctl on macOS and `/proc`
//! on Linux, in process. Other targets report unsupported reads.
//!
//! A recorded start time reads as `ps -o lstart=` prints it in UTC with
//! the C locale ("Thu Nov 12 14:52:12 2026"), so records written by
//! builds that asked `ps` still verify. A live caller's start token keeps
//! the native sub-second precision.
//!
//! macOS shows another user's process (launchd, `login`, `sudo`, the
//! system's daemons) only as a pid: its parent comes from the kernel's
//! list of each process's children, and its group from the list of a
//! group's members when a check asks about that group. Its start time and
//! state stay unread, so it never verifies as a record's process. On
//! Linux a process whose `/proc/<pid>/stat` can't be read (a `hidepid`
//! mount) is such a process too, with no row at all.
//!
//! A process that is listed but can't be read, and is still running, is
//! never left out: it stays in [`Snapshot::foreign`], so a walk through
//! it fails and a group it may be in counts as running (uncertainty,
//! never a process shown gone).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::classify::Proc;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use unsupported as os;

/// The working folder of `pid`, read in-process (no process is started):
/// `/proc/<pid>/cwd` on Linux, `proc_pidinfo`'s vnode path on macOS.
/// `None` when it can't be read, the process is gone, or it's another
/// user's.
pub fn folder(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let info =
            libproc::libproc::proc_pid::pidinfo::<VnodePathInfo>(i32::try_from(pid).ok()?, 0)
                .ok()?;
        let path = &info.cdir_path;
        let len = path.iter().position(|b| *b == 0).unwrap_or(path.len());
        (len > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&path[..len])))
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        os::folder(pid)
    }
}

/// `struct proc_vnodepathinfo` from <sys/proc_info.h>: the current and
/// root folders, each a `struct vnode_info` (152 bytes) and a
/// `MAXPATHLEN` path. Only the current folder's path is read.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodePathInfo {
    cdir_info: [u8; 152],
    cdir_path: [u8; 1024],
    rdir_info: [u8; 152],
    rdir_path: [u8; 1024],
}

#[cfg(target_os = "macos")]
impl libproc::libproc::proc_pid::PIDInfo for VnodePathInfo {
    fn flavor() -> libproc::libproc::proc_pid::PidInfoFlavor {
        libproc::libproc::proc_pid::PidInfoFlavor::VNodePathInfo
    }
}

/// One process's parent. An unavailable PID or unreadable identity has no answer.
pub fn parent(pid: u32) -> Option<u32> {
    os::parent(pid)
}

/// One named value from a process's environment at exec. An unreadable
/// process is distinct from a missing value. Another user's hidden
/// environment cannot identify one of this user's turns.
pub fn environment_value(pid: u32, key: &str) -> Result<Option<String>, String> {
    os::environment_value(pid, key)
        .ok_or_else(|| format!("process {pid}'s environment can't be read"))
}

/// Whether `pid` is this user's own systemd user manager (`systemd
/// --user`), the one place a person-only ancestry walk may stop above an
/// environment it can't read (SVCANCESTRY, task-01a22acd-48c6).
///
/// Why the walk needs it: the walk reads each ancestor's turn mark and
/// stops only at the first process, and an environment of this user's
/// that it can't read fails it closed. A command run as a systemd user
/// service has the user manager as its parent. The manager
/// runs as this user but holds `CAP_WAKE_ALARM` (user@.service grants
/// it), so the kernel's ptrace access check refuses its
/// `/proc/<pid>/environ` and every walk from a service refused.
///
/// How it's known, from the kernel and never from an environment: the
/// parent is pid 1, it runs as this user (each of the four ids on
/// `/proc/<pid>/status`'s `Uid:` line), and `/proc/<pid>/cgroup` is
/// exactly the one line `0::/user.slice/user-<uid>.slice/user@<uid>.service/init.scope`.
/// Anything else it reads isn't the manager. For a child of pid 1, a
/// read that fails (its status, its cgroup, or this process's own user)
/// is an error, never a "no", so a person-only walk refuses rather than
/// go on to read that process's environment (review F1). A user
/// process can't pass as it: one started under the manager has the
/// manager, a subreaper, as its parent (or ancestor) and never pid 1, and
/// one outside it (a login session's scope) can't move into `init.scope`,
/// because a move needs write access to the common ancestor's
/// `cgroup.procs`, and `user-<uid>.slice` is root's.
///
/// Why it can't be an agent turn: pid 1 starts the manager, with an
/// environment from pid 1 and PAM; mdkg's launcher never starts it and
/// never sets its environment, so it can't carry a turn mark. Its parent
/// is pid 1, where the walk ends anyway: stopping here only skips the
/// manager's own environment, which the kernel may not show.
///
/// The residual this accepts: from inside a turn, `systemd-run --user`
/// can now start a command whose ancestry is only the manager, which
/// passes where it refused before. A double fork that reparents to pid 1
/// already left the turn's ancestry the same way, so this adds no new
/// kind of escape (the walk guards against mistakes, not a hostile agent).
///
/// Linux only; `Ok(false)` elsewhere.
pub fn user_manager(pid: u32) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    {
        os::user_manager(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Ok(false)
    }
}

/// [`user_manager`] over its reads: `parent` (its parent, `None` when
/// unknown), `own` (this process's user) and `read` (one of its
/// `/proc/<pid>/` files, `None` when that can't be read). Only a child of
/// pid 1 has the rest read, and any of those reads failing is an error.
#[cfg(any(test, target_os = "linux"))]
fn read_user_manager(
    pid: u32,
    parent: Option<u32>,
    own: impl FnOnce() -> Option<u32>,
    read: impl Fn(&str) -> Option<String>,
) -> Result<bool, String> {
    let parent = parent.ok_or_else(|| format!("process {pid}'s parent is unknown"))?;
    if parent != 1 {
        // Every ancestor is asked: read the rest only at the top.
        return Ok(false);
    }
    let file =
        |name: &str| read(name).ok_or_else(|| format!("process {pid}'s {name} can't be read"));
    let status = file("status")?;
    let cgroup = file("cgroup")?;
    let own = own().ok_or("this process's user can't be read")?;
    Ok(status_uid(&status).is_some_and(|owner| is_user_manager(parent, owner, own, &cgroup)))
}

/// [`user_manager`]'s rule over what it read: `parent` and `owner` of the
/// process, `own` (this process's user), and its `/proc/<pid>/cgroup`.
#[cfg(any(test, target_os = "linux"))]
fn is_user_manager(parent: u32, owner: u32, own: u32, cgroup: &str) -> bool {
    let line = cgroup.strip_suffix('\n').unwrap_or(cgroup);
    parent == 1
        && owner == own
        && line == format!("0::/user.slice/user-{own}.slice/user@{own}.service/init.scope")
}

/// The user a `/proc/<pid>/status` names, only when its real, effective,
/// saved and filesystem ids are that one user.
#[cfg(any(test, target_os = "linux"))]
fn status_uid(status: &str) -> Option<u32> {
    let ids = status.lines().find_map(|l| l.strip_prefix("Uid:"))?;
    let ids = ids
        .split_whitespace()
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    match ids.as_slice() {
        [uid, rest @ ..] if rest.len() == 3 && rest.iter().all(|id| id == uid) => Some(*uid),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_value<'a>(entries: impl Iterator<Item = &'a [u8]>, key: &str) -> Option<String> {
    let mut entries = entries;
    entries.find_map(|entry| {
        let value = entry.strip_prefix(key.as_bytes())?.strip_prefix(b"=")?;
        Some(String::from_utf8_lossy(value).into_owned())
    })
}

/// This boot's id, read in place: `sysctlbyname` on macOS, the same
/// string `sysctl -n kern.bootsessionuuid` prints, with no process
/// started (BOOTUUID). Trimmed; `None` when it can't be read, isn't a
/// string or UTF-8, or is empty.
pub(crate) fn read_boot() -> Option<String> {
    #[cfg(target_os = "linux")]
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    #[cfg(target_os = "macos")]
    let id = {
        use sysctl::Sysctl as _;
        match sysctl::Ctl::new("kern.bootsessionuuid")
            .and_then(|c| c.value())
            .ok()?
        {
            sysctl::CtlValue::String(id) => id,
            _ => return None,
        }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let id = String::new();
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// Every process now: the rows read in place, and the pids of the
/// processes that couldn't be read (other users'), whose rows, when
/// there are any, hold only their parent.
pub(super) struct Snapshot {
    pub rows: BTreeMap<u32, Proc>,
    pub foreign: BTreeSet<u32>,
}

/// The table, or why it can't be read. Never a partial table that would
/// show a process gone: only a process that ended while the table was
/// read (`kill(pid, 0)` finds none) is left out, as `ps` leaves it out.
pub(super) fn table() -> std::io::Result<Snapshot> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        os::table().map_err(std::io::Error::other)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        os::table()
    }
}

/// The pids in process group `group`, other users' included, or `None`
/// when they can't be listed. macOS lists them; Linux can't list an
/// unread process's group, so it answers only for a group with no
/// process at all. Either way an empty list is one the kernel confirmed.
pub(super) fn group_members(group: u32) -> Option<Vec<u32>> {
    os::group_members(group)
}

/// One process's identity, read in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// Its start time, as [`lstart`] prints it.
    pub started: String,
    /// The native start for comparing identities on this boot.
    start: u64,
    /// Whether it has exited and not been reaped yet.
    pub zombie: bool,
    /// The executable it runs, `None` when that can't be read.
    pub executable: Option<std::path::PathBuf>,
}

/// What [`identity`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The process, a zombie included.
    Found(Identity),
    /// No process has this pid (`kill(pid, 0)` says `ESRCH`).
    Absent,
    /// It runs but couldn't be read in place: a sandbox refused the read,
    /// or it's another user's process. Never proof that it's gone.
    Refused,
    /// This platform has no process identity reader.
    #[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
    Unsupported,
}

impl Lookup {
    fn running(self) -> std::io::Result<bool> {
        match self {
            Self::Found(identity) => Ok(!identity.zombie),
            Self::Absent | Self::Refused => Ok(false),
            #[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
            Self::Unsupported => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "process identity is unsupported on this platform",
            )),
        }
    }
}

/// The identity of the process `pid`: libproc on macOS, `/proc` on Linux.
/// One process is read, never the table, and no process is started.
pub fn identity(pid: u32) -> Lookup {
    os::identity(pid)
}

/// Whether the caller can signal a readable process that hasn't exited.
/// Signal zero alone also reaches a zombie, so check its identity too.
pub(crate) fn running(pid: u32) -> std::io::Result<bool> {
    if signal_zero(pid).is_err() {
        return Ok(false);
    }
    identity(pid).running()
}

fn read_identity(pid: u32) -> std::io::Result<Option<Identity>> {
    match identity(pid) {
        Lookup::Found(i) => Ok(Some(i)),
        Lookup::Absent => Ok(None),
        Lookup::Refused => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("process {pid}'s start time can't be read in place"),
        )),
        #[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
        Lookup::Unsupported => Err(std::io::ErrorKind::Unsupported.into()),
    }
}

/// A live process's start token, with each platform's native precision.
pub(crate) fn start_token(pid: u32) -> std::io::Result<Option<String>> {
    Ok(read_identity(pid)?.map(|i| i.start.to_string()))
}

/// Start evidence from one kernel lookup, for turn and supervisor records.
#[derive(Debug, Clone)]
pub struct ProcessStart {
    pub text: String,
    pub token: StartToken,
}

/// Native ticks (Linux) or microseconds (macOS), and the boot when readable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StartToken {
    pub native: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

impl ProcessStart {
    pub fn current() -> Option<&'static Self> {
        static START: std::sync::OnceLock<Option<ProcessStart>> = std::sync::OnceLock::new();
        START
            .get_or_init(|| Self::read(std::process::id()).ok().flatten())
            .as_ref()
    }

    pub fn read(pid: u32) -> std::io::Result<Option<Self>> {
        Ok(read_identity(pid)?.map(|i| Self {
            text: i.started,
            token: StartToken {
                native: i.start,
                boot_id: crate::host::this_boot(),
            },
        }))
    }

    /// Different native starts prove PID reuse even within one displayed
    /// second. Equal native starts on an unknown boot still need the
    /// recorded text, since Linux counts ticks from boot.
    pub fn compare(
        &self,
        text: Option<&str>,
        token: Option<&StartToken>,
    ) -> Option<super::classify::Starts> {
        use super::classify::{Starts, compare_starts};
        if let Some(then) = token {
            if then.native != self.token.native {
                return Some(Starts::Other);
            }
            if let (Some(old), Some(now)) = (&then.boot_id, &self.token.boot_id) {
                return Some(if old == now {
                    Starts::Same
                } else {
                    Starts::Other
                });
            }
        }
        text.map(|then| compare_starts(then, &self.text))
    }
}

/// `secs` since the Unix epoch as `ps -o lstart=` prints it in UTC with
/// the C locale: `%a %b %e %H:%M:%S %Y`, the day of the month padded with
/// a space.
pub fn lstart(secs: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = secs.div_euclid(86_400);
    let of_day = secs.rem_euclid(86_400);
    let (y, m, d) = mdkg_format::time::civil_from_days(days);
    format!(
        "{} {} {:>2} {:02}:{:02}:{:02} {y}",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(m - 1) as usize],
        d,
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60,
    )
}

/// The seconds since the Unix epoch a start time names, read back from
/// [`lstart`]'s text with any spacing; `None` when it isn't that text.
pub(crate) fn lstart_secs(text: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let f: Vec<&str> = text.split_whitespace().collect();
    let [_, month, day, time, year] = f.as_slice() else {
        return None;
    };
    let m = MONTHS.iter().position(|n| n == month)? as u32 + 1;
    let d: u32 = day.parse().ok()?;
    let y: i64 = year.parse().ok()?;
    let mut hms = time.split(':').map(|n| n.parse::<i64>().ok());
    let (h, mi, s) = (hms.next()??, hms.next()??, hms.next()??);
    if hms.next().is_some() || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    Some(mdkg_format::time::days_from_civil(y, m, d) * 86_400 + h * 3600 + mi * 60 + s)
}

/// Whether no process has `pid`: `kill(pid, 0)` says `ESRCH`.
pub(crate) fn absent(pid: u32) -> bool {
    signal_zero(pid) == Err(rustix::io::Errno::SRCH)
}

fn signal_zero(pid: u32) -> rustix::io::Result<()> {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or(rustix::io::Errno::INVAL)?;
    rustix::process::test_kill_process(pid)
}

/// Whether no process is in group `group`: `kill(-group, 0)` says
/// `ESRCH`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn group_absent(group: u32) -> bool {
    i32::try_from(group)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|g| {
            rustix::process::test_kill_process_group(g) == Err(rustix::io::Errno::SRCH)
        })
}

/// A `/proc/<pid>/stat` line's parent, group, state and start time (in
/// clock ticks after boot). The command, in parentheses, can hold any
/// text, so the fields are read after its last `)`.
#[cfg(any(test, target_os = "linux"))]
fn parse_stat(stat: &str) -> Option<(u32, u32, bool, u64)> {
    let rest: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    // rest[0] is field 3 (state); field n is rest[n - 3].
    let state = rest.first()?;
    let parent = rest.get(1)?.parse().ok()?;
    let group = rest.get(2)?.parse().ok()?;
    let ticks = rest.get(19)?.parse().ok()?;
    Some((parent, group, state.starts_with('Z'), ticks))
}

/// A start time `ticks` clock ticks (`hz` a second) after the boot at
/// `boot`, as [`lstart`] prints it.
#[cfg(any(test, target_os = "linux"))]
fn proc_start(boot: i64, hz: u64, ticks: u64) -> String {
    lstart(boot + (ticks / hz.max(1)) as i64)
}

/// The Linux table from `/proc`'s entries: `read` reads a pid's `stat`,
/// and `absent` says whether a pid has ended. An entry that can't be
/// listed fails the table; a process that can't be read is left out only
/// when it has ended, and otherwise is a process with no row. A `stat`
/// that doesn't parse fails the table unless its process has ended.
#[cfg(any(test, target_os = "linux"))]
fn proc_table(
    boot: i64,
    hz: u64,
    entries: impl IntoIterator<Item = std::io::Result<std::ffi::OsString>>,
    read: impl Fn(u32) -> std::io::Result<String>,
    absent: impl Fn(u32) -> bool,
) -> Result<Snapshot, String> {
    let mut rows = BTreeMap::new();
    let mut foreign = BTreeSet::new();
    for entry in entries {
        let name = entry.map_err(|e| format!("cannot list processes: {e}"))?;
        let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        match read(pid) {
            Ok(stat) => match parse_stat(&stat) {
                Some((parent, group, zombie, ticks)) => {
                    rows.insert(
                        pid,
                        Proc {
                            parent,
                            group,
                            started: proc_start(boot, hz, ticks),
                            zombie,
                        },
                    );
                }
                // Reaped as it was read: the kernel prints a released
                // process's parent as 0 and its group and session as -1,
                // which no pid reads as. It has ended, so it's left out
                // like one whose read failed.
                None if absent(pid) => {}
                None => return Err("invalid process identity".into()),
            },
            // Ended since the list was taken.
            Err(_) if absent(pid) => {}
            Err(_) => {
                foreign.insert(pid);
            }
        }
    }
    Ok(Snapshot { rows, foreign })
}

#[cfg(target_os = "macos")]
mod os {
    use super::{Identity, Lookup, Proc, Snapshot};
    use libproc::libproc::bsd_info::BSDInfo;
    use libproc::libproc::proc_pid::pidinfo;
    use libproc::processes::{ProcFilter, pids_by_type};
    use std::collections::{BTreeMap, BTreeSet};

    /// `SZOMB`, from <sys/proc.h>.
    const ZOMBIE: u32 = 5;

    enum ProcessQuery {
        ShortInfo(u32),
        Args(u32),
        ArgMax,
    }

    fn query(query: ProcessQuery, out: &mut [u8]) -> Option<usize> {
        let checked_pid = |pid| i32::try_from(pid).ok().filter(|&p| p > 0);
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX, 0];
        let (short_info_pid, mib_len) = match query {
            ProcessQuery::ShortInfo(pid) => (Some(checked_pid(pid)?), 0),
            ProcessQuery::Args(pid) => {
                mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, checked_pid(pid)?];
                (None, 3)
            }
            ProcessQuery::ArgMax => (None, 2),
        };
        let mut len = out.len();
        let short_len = i32::try_from(len).ok()?;
        // SAFETY: both Darwin APIs copy bytes into `out` (no typed access).
        // The slice is initialized and uniquely borrowed, both capacities
        // come from its length, and the MIB and length pointers live across
        // the calls. sysctl's new-value pointer is null for this read.
        #[allow(unsafe_code, reason = "PROCTABLE D2 permits this Darwin process read")]
        let read = unsafe {
            if let Some(pid) = short_info_pid {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDT_SHORTBSDINFO,
                    1,
                    out.as_mut_ptr().cast(),
                    short_len,
                ) == short_len
            } else {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    mib_len,
                    out.as_mut_ptr().cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                ) == 0
            }
        };
        (read && len <= out.len()).then_some(len)
    }

    // Unlike full BSDInfo, XNU allows this flavor across users. The Rust
    // libc layout gives the field offsets without interpreting a byte
    // buffer as an aligned struct.
    fn parent_and_owner(pid: u32) -> Option<(u32, u32)> {
        type Info = libc::proc_bsdshortinfo;
        let mut bytes = [0; size_of::<Info>()];
        query(ProcessQuery::ShortInfo(pid), &mut bytes)?;
        let field = |offset: usize| {
            let raw = bytes.get(offset..offset + size_of::<u32>())?;
            Some(u32::from_ne_bytes(raw.try_into().ok()?))
        };
        Some((
            field(std::mem::offset_of!(Info, pbsi_ppid))?,
            field(std::mem::offset_of!(Info, pbsi_uid))?,
        ))
    }

    pub(super) fn parent(pid: u32) -> Option<u32> {
        parent_and_owner(pid).map(|(parent, _)| parent)
    }

    fn argument_capacity() -> Option<usize> {
        static CAPACITY: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        *CAPACITY.get_or_init(|| {
            let mut arg_max = [0; size_of::<i32>()];
            if query(ProcessQuery::ArgMax, &mut arg_max) != Some(arg_max.len()) {
                return None;
            }
            // XNU applies KERN_ARGMAX after reserving a native int for argc.
            usize::try_from(i32::from_ne_bytes(arg_max))
                .ok()
                .filter(|&n| n > 0)?
                .checked_add(size_of::<i32>())
        })
    }

    pub(super) fn environment_value(pid: u32, key: &str) -> Option<Option<String>> {
        let (_, owner) = parent_and_owner(pid)?;
        let own = rustix::process::geteuid().as_raw();
        if own != 0 && owner != own {
            return Some(None);
        }
        // At capacity XNU may have returned only the tail. Fail closed
        // instead of treating a truncated argument as an environment value.
        let mut args = vec![0; argument_capacity()?];
        let len = query(ProcessQuery::Args(pid), &mut args)?;
        if len == args.len() {
            return None;
        }
        args_environment_value(&args[..len], key)
    }

    fn args_environment_value(bytes: &[u8], key: &str) -> Option<Option<String>> {
        let (argc, strings) = bytes.split_at_checked(size_of::<i32>())?;
        let argc = usize::try_from(i32::from_ne_bytes(argc.try_into().ok()?)).ok()?;
        let path_end = strings.iter().position(|b| *b == 0)?;
        // XNU aligns the saved path's terminator to the target's pointer
        // width. Its stripped "executable_path=" prefix is 16 bytes.
        // All macOS targets here are 64-bit. A run of zeroes is ambiguous:
        // argv[0] (and subsequent arguments) can themselves be empty.
        let argv = strings.get((path_end + 1).next_multiple_of(8)..)?;
        let mut fields = argv
            .split_inclusive(|b| *b == 0)
            .map_while(|field| field.strip_suffix(b"\0"));
        for _ in 0..argc {
            fields.next()?;
        }
        // Empty environment strings can precede real entries. The
        // returned slice and each entry's NUL bound the search.
        Some(super::find_value(fields.filter(|f| !f.is_empty()), key))
    }

    #[test]
    fn short_bsd_info_reports_the_parent() {
        let expected = rustix::process::getppid().unwrap().as_raw_pid() as u32;
        assert_eq!(parent(std::process::id()), Some(expected));
        assert_eq!(parent(0), None);
        assert_eq!(parent(u32::MAX), None);
    }

    #[test]
    fn short_bsd_info_reports_the_effective_owner() {
        let (_, owner) = parent_and_owner(std::process::id()).unwrap();
        assert_eq!(owner, rustix::process::geteuid().as_raw());
    }

    #[test]
    fn darwin_empty_environment_entries_do_not_hide_a_later_mark() {
        let mut args = 1_i32.to_ne_bytes().to_vec();
        args.extend_from_slice(b"/actual\0fixture\0OTHER=one\0\0MARK=live\0");
        assert_eq!(
            args_environment_value(&args, "MARK"),
            Some(Some("live".into()))
        );
        // A value outside the returned byte range cannot be read.
        assert_eq!(
            args_environment_value(&args[..args.len() - 1], "MARK"),
            Some(None)
        );
    }

    #[test]
    fn darwin_arguments_cannot_supply_an_environment_mark() {
        let argv = b"/bin/fake\0\0\0\0\0\0\0\0MARK=argument\0";
        let mut args = 2_i32.to_ne_bytes().to_vec();
        args.extend_from_slice(argv);
        // The saved path takes 16 bytes, then an empty argv[0], then
        // argv[1]. The environment may be redacted by macOS.
        assert_eq!(args_environment_value(&args, "MARK"), Some(None));
        for bytes in [&args[..2], &args[..8], &args[..args.len() - 1]] {
            assert_eq!(args_environment_value(bytes, "MARK"), None);
        }
        args.extend_from_slice(b"MARK_SUFFIX=other\0MARK=two words\0\0");
        assert_eq!(
            args_environment_value(&args, "MARK"),
            Some(Some("two words".into()))
        );
    }

    /// A process's identity. A non-zero argument lets the kernel find a
    /// zombie too, as `ps` lists it.
    fn info(pid: u32) -> Option<BSDInfo> {
        pidinfo::<BSDInfo>(i32::try_from(pid).ok()?, 1).ok()
    }

    #[test]
    fn start_token_keeps_the_native_microseconds() {
        let pid = std::process::id();
        let i = info(pid).unwrap();
        let stamp = super::start_token(pid)
            .unwrap()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(stamp / 1_000_000, i.pbi_start_tvsec);
        assert_eq!(stamp % 1_000_000, i.pbi_start_tvusec);
    }

    fn row(info: &BSDInfo) -> Proc {
        Proc {
            parent: info.pbi_ppid,
            group: info.pbi_pgid,
            started: super::lstart(info.pbi_start_tvsec as i64),
            zombie: info.pbi_status == ZOMBIE,
        }
    }

    pub(super) fn table() -> Result<Snapshot, String> {
        let pids =
            pids_by_type(ProcFilter::All).map_err(|e| format!("cannot list processes: {e}"))?;
        let mut rows = BTreeMap::new();
        let mut foreign = BTreeSet::new();
        for &pid in &pids {
            match info(pid) {
                Some(i) => {
                    rows.insert(pid, row(&i));
                }
                // Ended since the list was taken.
                None if super::absent(pid) => {}
                None => {
                    foreign.insert(pid);
                }
            }
        }
        // Another user's process's parent: the process whose children
        // include it. The kernel's first and launchd's children first,
        // then other users' processes (a daemon's parent is usually one),
        // then the rest, until every one is placed.
        let mut unplaced = foreign.clone();
        let order: Vec<u32> = [0, 1]
            .into_iter()
            .chain(foreign.iter().copied())
            .chain(rows.keys().copied())
            .collect();
        for parent in order {
            if unplaced.is_empty() {
                break;
            }
            let Ok(children) = pids_by_type(ProcFilter::ByParentProcess { ppid: parent }) else {
                continue;
            };
            for child in children {
                if child != parent && unplaced.remove(&child) {
                    rows.insert(
                        child,
                        Proc {
                            parent,
                            group: 0,
                            started: String::new(),
                            zombie: false,
                        },
                    );
                }
            }
        }
        // One whose parent wasn't found ended meanwhile, or its parent
        // did (it's launchd's now, after launchd's list was read), or a
        // list failed. Left out only when it has ended; otherwise it stays
        // a process with no row, so a walk through it fails rather than
        // guesses, and its group counts as running.
        for pid in unplaced {
            if super::absent(pid) {
                foreign.remove(&pid);
            }
        }
        Ok(Snapshot { rows, foreign })
    }

    /// libproc reads an empty list as an error, with whatever `errno` an
    /// earlier call left set (a refused read of another user's process
    /// sets it), so an error is taken as an empty group only when
    /// `kill(-group, 0)` confirms no process is in it.
    pub(super) fn group_members(group: u32) -> Option<Vec<u32>> {
        match pids_by_type(ProcFilter::ByProgramGroup { pgrpid: group }) {
            Ok(pids) => Some(pids),
            Err(_) => super::group_absent(group).then(Vec::new),
        }
    }

    pub(super) fn identity(pid: u32) -> Lookup {
        match info(pid) {
            Some(i) => Lookup::Found(Identity {
                started: super::lstart(i.pbi_start_tvsec as i64),
                start: i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec,
                zombie: i.pbi_status == ZOMBIE,
                // A zombie has no executable left to name.
                executable: i32::try_from(pid)
                    .ok()
                    .and_then(|p| libproc::proc_pid::pidpath(p).ok())
                    .filter(|p| !p.is_empty())
                    .map(std::path::PathBuf::from),
            }),
            None if super::absent(pid) => Lookup::Absent,
            None => Lookup::Refused,
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::{Identity, Lookup, Snapshot};

    /// The boot time in seconds since the epoch, `/proc/stat`'s `btime`,
    /// as `ps` reads it for `lstart`.
    fn boot_time() -> Option<i64> {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        stat.lines()
            .find_map(|l| l.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()
    }

    fn hz() -> u64 {
        rustix::param::clock_ticks_per_second()
    }

    /// One of a process's own `/proc/<pid>/` files: `stat`, and the
    /// `status` and `cgroup` [`user_manager`] reads.
    fn stat(pid: u32, file: &str) -> std::io::Result<String> {
        std::fs::read_to_string(format!("/proc/{pid}/{file}"))
    }

    pub(super) fn parent(pid: u32) -> Option<u32> {
        super::parse_stat(&stat(pid, "stat").ok()?).map(|(parent, _, _, _)| parent)
    }

    pub(super) fn environment_value(pid: u32, key: &str) -> Option<Option<String>> {
        use std::os::unix::fs::MetadataExt as _;
        match std::fs::read(format!("/proc/{pid}/environ")) {
            Ok(bytes) => Some(super::find_value(bytes.split(|b| *b == 0), key)),
            Err(_) => {
                let owner = std::fs::metadata(format!("/proc/{pid}")).ok()?.uid();
                let own = std::fs::metadata("/proc/self").ok()?.uid();
                (owner != own).then_some(None)
            }
        }
    }

    pub(super) fn user_manager(pid: u32) -> Result<bool, String> {
        use std::os::unix::fs::MetadataExt as _;
        super::read_user_manager(
            pid,
            parent(pid),
            || Some(std::fs::metadata("/proc/self").ok()?.uid()),
            |file| stat(pid, file).ok(),
        )
    }

    pub(super) fn table() -> Result<Snapshot, String> {
        let boot = boot_time().ok_or("cannot read the boot time")?;
        let entries =
            std::fs::read_dir("/proc").map_err(|e| format!("cannot list processes: {e}"))?;
        super::proc_table(
            boot,
            hz(),
            entries.map(|e| e.map(|e| e.file_name())),
            |pid| stat(pid, "stat"),
            super::absent,
        )
    }

    /// Another user's process (one with no row) can't be placed in its
    /// group, so only a group with no process at all is listed.
    pub(super) fn group_members(group: u32) -> Option<Vec<u32>> {
        super::group_absent(group).then(Vec::new)
    }

    pub(super) fn identity(pid: u32) -> Lookup {
        match stat(pid, "stat") {
            Ok(stat) => match (boot_time(), super::parse_stat(&stat)) {
                (Some(boot), Some((_, _, zombie, ticks))) => Lookup::Found(Identity {
                    started: super::proc_start(boot, hz(), ticks),
                    start: ticks,
                    zombie,
                    executable: std::fs::read_link(format!("/proc/{pid}/exe")).ok(),
                }),
                // Reaped as it was read (see `proc_table`).
                (_, None) if super::absent(pid) => Lookup::Absent,
                _ => Lookup::Refused,
            },
            Err(_) if super::absent(pid) => Lookup::Absent,
            Err(_) => Lookup::Refused,
        }
    }
}

#[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
mod unsupported {
    use super::{Lookup, PathBuf, Snapshot};

    pub(super) fn folder(_: u32) -> Option<PathBuf> {
        None
    }

    pub(super) fn parent(_: u32) -> Option<u32> {
        None
    }

    pub(super) fn environment_value(_: u32, _: &str) -> Option<Option<String>> {
        None
    }

    pub(super) fn table() -> std::io::Result<Snapshot> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "process table is unsupported on this platform",
        ))
    }

    pub(super) fn group_members(_: u32) -> Option<Vec<u32>> {
        None
    }

    pub(super) fn identity(_: u32) -> Lookup {
        Lookup::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_process_reads_never_report_absence() {
        let pid = std::process::id();
        assert_eq!(unsupported::folder(pid), None);
        assert_eq!(unsupported::parent(pid), None);
        assert_eq!(unsupported::environment_value(pid, "MDKG_TEST_MARK"), None);
        assert_eq!(unsupported::group_members(pid), None);
        let lookup = unsupported::identity(pid);
        assert_eq!(lookup, Lookup::Unsupported);
        assert_eq!(
            lookup.running().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert!(
            matches!(unsupported::table(), Err(e) if e.kind() == std::io::ErrorKind::Unsupported)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn mark_fixture_command() -> std::process::Command {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", "seam::procs::tests::mark_fixture"])
            .env_clear()
            .stdin(std::process::Stdio::piped());
        cmd
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn parent_and_named_environment_are_read_without_spawning() {
        const KEY: &str = "MDKG_TEST_PROCESS_MARK";
        let mut child = mark_fixture_command()
            .env(KEY, "a test mark with spaces")
            .spawn()
            .unwrap();
        let before = mdkg_git::children::spawned_here();
        let parent = parent(child.id());
        let mark = environment_value(child.id(), KEY);
        let missing = environment_value(child.id(), "MDKG_TEST_OTHER_MARK");
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert_eq!(mdkg_git::children::spawned_here(), before);
        assert_eq!(parent, Some(std::process::id()));
        assert_eq!(mark, Ok(Some("a test mark with spaces".into())));
        assert_eq!(missing, Ok(None));
    }

    #[test]
    fn only_the_kernel_identified_user_manager_is_one() {
        let line = "0::/user.slice/user-1000.slice/user@1000.service/init.scope";
        let with_newline = format!("{line}\n");
        assert!(is_user_manager(1, 1000, 1000, &with_newline));
        assert!(is_user_manager(1, 1000, 1000, line));
        // Each input that fails keeps the walk's refusal.
        assert!(!is_user_manager(2, 1000, 1000, &with_newline), "parent");
        assert!(!is_user_manager(0, 1000, 1000, &with_newline), "parent");
        assert!(!is_user_manager(1, 0, 1000, &with_newline), "owner");
        assert!(!is_user_manager(1, 1001, 1000, &with_newline), "owner");
        for cgroup in [
            // Another user's manager, and a path naming two users.
            "0::/user.slice/user-1001.slice/user@1001.service/init.scope\n",
            "0::/user.slice/user-1000.slice/user@1001.service/init.scope\n",
            // A unit under the manager, a login session, a nested scope.
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.service\n",
            "0::/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/init.scope/x\n",
            // A hybrid hierarchy's extra lines, padding, nothing at all.
            "1:name=systemd:/user.slice\n0::/user.slice/user-1000.slice/user@1000.service/init.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/init.scope\n\n",
            " 0::/user.slice/user-1000.slice/user@1000.service/init.scope\n",
            "",
        ] {
            assert!(!is_user_manager(1, 1000, 1000, cgroup), "{cgroup:?}");
        }
    }

    #[test]
    fn a_status_names_its_user_only_when_every_id_is_that_user() {
        let status = |ids: &str| format!("Name:\tsystemd\nUid:\t{ids}\nGid:\t5\t5\t5\t5\n");
        assert_eq!(status_uid(&status("1000\t1000\t1000\t1000")), Some(1000));
        for ids in [
            "0\t1000\t1000\t1000",
            "1000\t0\t1000\t1000",
            "1000\t1000\t0\t1000",
            "1000\t1000\t1000\t0",
            "1000\t1000\t1000",
            "1000\t1000\t1000\t1000\t1000",
            "1000\tx\t1000\t1000",
            "",
        ] {
            assert_eq!(status_uid(&status(ids)), None, "{ids:?}");
        }
        assert_eq!(status_uid("Name:\tsystemd\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn processes_that_are_not_the_user_manager_read_as_not_it() {
        // This test and pid 1 (its parent is 0) aren't it; a pid that
        // can't exist can't be read, an error.
        assert_eq!(user_manager(std::process::id()), Ok(false));
        assert_eq!(user_manager(1), Ok(false));
        assert!(user_manager(u32::MAX).is_err());
    }

    #[test]
    fn a_failed_read_of_a_pid_1_child_is_an_error_not_a_no() {
        let status = "Uid:\t1000\t1000\t1000\t1000\n".to_string();
        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/init.scope\n".to_string();
        let files = |status: Option<&String>, cgroup: Option<&String>| {
            let (status, cgroup) = (status.cloned(), cgroup.cloned());
            move |name: &str| match name {
                "status" => status.clone(),
                "cgroup" => cgroup.clone(),
                _ => None,
            }
        };
        let own = || Some(1000);
        let all = files(Some(&status), Some(&cgroup));
        assert_eq!(read_user_manager(30, Some(1), own, &all), Ok(true));
        // F1: each failed read of a pid-1 child refuses.
        let no_cgroup = files(Some(&status), None);
        assert_eq!(
            read_user_manager(30, Some(1), own, no_cgroup),
            Err("process 30's cgroup can't be read".into())
        );
        let no_status = files(None, Some(&cgroup));
        assert_eq!(
            read_user_manager(30, Some(1), own, no_status),
            Err("process 30's status can't be read".into())
        );
        assert_eq!(
            read_user_manager(30, Some(1), || None, &all),
            Err("this process's user can't be read".into())
        );
        assert_eq!(
            read_user_manager(30, None, own, &all),
            Err("process 30's parent is unknown".into())
        );
        // Below the top nothing else is read, and nothing can fail.
        let unreadable = files(None, None);
        assert_eq!(
            read_user_manager(30, Some(29), || None, unreadable),
            Ok(false)
        );
        // What it read, and isn't the manager, is a plain no.
        let other = "0::/user.slice/user-1000.slice/session-3.scope\n".to_string();
        let session = files(Some(&status), Some(&other));
        assert_eq!(read_user_manager(30, Some(1), own, session), Ok(false));
        let mixed = "Uid:\t0\t1000\t1000\t1000\n".to_string();
        let setuid = files(Some(&mixed), Some(&cgroup));
        assert_eq!(read_user_manager(30, Some(1), own, setuid), Ok(false));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn no_process_is_the_user_manager_off_linux() {
        assert_eq!(user_manager(1), Ok(false));
        assert_eq!(user_manager(std::process::id()), Ok(false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_reads_a_turn_mark_with_a_large_environment() {
        const KEY: &str = "MDKG_RUN_TURN";
        let padding = "x".repeat(100_000);
        let mut child = mark_fixture_command()
            .env("MDKG_TEST_PADDING_1", &padding)
            .env("MDKG_TEST_PADDING_2", &padding)
            .env("MDKG_TEST_PADDING_3", &padding)
            .env(KEY, "large-env-mark")
            .spawn()
            .unwrap();
        let mark = environment_value(child.id(), KEY);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert_eq!(mark, Ok(Some("large-env-mark".into())));
    }

    #[test]
    #[ignore = "spawned by the process-environment tests"]
    fn mark_fixture() {
        std::io::stdin().read_line(&mut String::new()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn another_users_environment_is_empty_for_this_users_check() {
        use std::os::unix::fs::MetadataExt as _;
        let own = std::fs::metadata("/proc/self").unwrap().uid();
        let init = std::fs::metadata("/proc/1").unwrap().uid();
        if own != init {
            assert_eq!(environment_value(1, "MDKG_TEST_PROCESS_MARK"), Ok(None));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn start_token_keeps_the_native_ticks() {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let (_, _, _, ticks) = parse_stat(&stat).unwrap();
        let stamp = start_token(std::process::id())
            .unwrap()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(stamp, ticks);
    }

    #[test]
    fn lstart_prints_as_ps_does_in_utc() {
        assert_eq!(lstart(0), "Thu Jan  1 00:00:00 1970");
        assert_eq!(lstart(1_794_521_276), "Thu Nov 12 22:07:56 2026");
        assert_eq!(lstart(951_782_400), "Tue Feb 29 00:00:00 2000");
        for secs in [0, 951_782_400, 1_794_521_276, 4_102_444_799] {
            assert_eq!(lstart_secs(&lstart(secs)), Some(secs));
        }
        assert_eq!(
            lstart_secs("Thu Nov  12 22:07:56 2026"),
            Some(1_794_521_276)
        );
        assert_eq!(lstart_secs("Thu Nov 12 22:07 2026"), None);
        assert_eq!(lstart_secs(""), None);
    }

    /// The kernel reads the start of a newly launched process in the
    /// legacy UTC format, while the process is still alive.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_child_start_time_is_read_in_place() {
        let unix_seconds = || std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
        let before = unix_seconds();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let spawned = mdkg_git::children::spawned_here();
        let observed = identity(child.id());
        let after = unix_seconds();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(mdkg_git::children::spawned_here(), spawned);
        let Lookup::Found(i) = observed else {
            panic!("the child process could not be read: {observed:?}");
        };
        let started = lstart_secs(&i.started).expect("a start time in the legacy format");
        assert!((before - 1..=after + 1).contains(&started), "{}", i.started);
        assert_eq!(identity(child.id()), Lookup::Absent);
    }

    /// One process's identity: its executable, and an exited child not
    /// yet reaped read as a zombie with its start time, then absent once
    /// reaped.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn identity_and_liveness_distinguish_running_zombie_and_reaped() {
        assert!(running(std::process::id()).unwrap());
        assert!(!running(0).unwrap());
        assert!(!running(u32::MAX).unwrap());
        let Lookup::Found(me) = identity(std::process::id()) else {
            panic!("this process unread");
        };
        assert!(!me.zombie);
        let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let read = std::fs::canonicalize(me.executable.expect("an executable")).unwrap();
        assert_eq!(read, exe);
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let zombie = loop {
            match identity(pid) {
                Lookup::Found(i) if i.zombie => break i,
                Lookup::Found(_) => {}
                other => panic!("an unreaped child reads as {other:?}"),
            }
            assert!(std::time::Instant::now() < until, "the child never exited");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(lstart_secs(&zombie.started).is_some(), "{}", zombie.started);
        assert_eq!(signal_zero(pid), Ok(()));
        assert!(!running(pid).unwrap());
        child.wait().unwrap();
        assert!(!running(pid).unwrap());
        assert_eq!(identity(pid), Lookup::Absent);
        assert_eq!(identity(u32::MAX >> 1), Lookup::Absent);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_table_reads_our_process_and_its_child_in_place() {
        let pid = std::process::id();
        let parent = rustix::process::getppid().unwrap().as_raw_pid() as u32;
        let group = rustix::process::getpgrp().as_raw_pid() as u32;
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let spawned = mdkg_git::children::spawned_here();
        let snapshot = table();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(mdkg_git::children::spawned_here(), spawned);

        let snapshot = snapshot.expect("read the process table");
        let own = &snapshot.rows[&pid];
        assert_eq!((own.parent, own.group, own.zombie), (parent, group, false));
        let row = &snapshot.rows[&child.id()];
        assert_eq!((row.parent, row.group, row.zombie), (pid, group, false));
        assert!(lstart_secs(&row.started).is_some(), "{}", row.started);
        for pid in &snapshot.foreign {
            assert!(snapshot.rows.contains_key(pid) || !absent(*pid), "{pid}");
        }
        if cfg!(target_os = "macos") {
            assert_eq!(snapshot.rows.get(&1).map(|p| p.parent), Some(0));
        }
    }

    #[test]
    fn a_proc_stat_line_reads_past_a_command_with_parentheses() {
        let line = "42 (a) b) (c) S 7 42 42 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 12345 0 0";
        assert_eq!(parse_stat(line), Some((7, 42, false, 12345)));
        let zombie = "43 (x) Z 7 43 43 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 99 0 0";
        assert_eq!(parse_stat(zombie), Some((7, 43, true, 99)));
    }

    /// `/proc`'s table: a process that can't be read is left out only
    /// when it has ended; one still running stays as a process with no
    /// row; an entry that can't be listed fails the table.
    #[test]
    fn an_unread_proc_entry_is_uncertain_unless_it_ended() {
        let stat = |pid: u32, parent: u32| {
            format!("{pid} (x) S {parent} {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 250 0 0")
        };
        let entries = ["1", "self", "40", "41", "42"].map(|n| Ok(n.into()));
        let read = |pid: u32| match pid {
            1 => Ok(stat(1, 0)),
            40 => Ok(stat(40, 1)),
            _ => Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        };
        // 41 has ended; 42 still runs.
        let table = proc_table(1_000, 100, entries, read, |pid| pid == 41).unwrap();
        assert_eq!(table.rows.keys().copied().collect::<Vec<_>>(), [1, 40]);
        assert_eq!(table.rows[&40].parent, 1);
        assert_eq!(table.rows[&40].started, lstart(1_002));
        assert_eq!(table.foreign.iter().copied().collect::<Vec<_>>(), [42]);
        let failed = proc_table(
            1_000,
            100,
            [Ok("1".into()), Err(std::io::Error::other("listing failed"))],
            read,
            |_| false,
        );
        assert!(failed.is_err());
        let garbled = proc_table(
            1_000,
            100,
            [Ok("1".into())],
            |_| Ok("1 (x)".into()),
            |_| false,
        );
        assert!(garbled.is_err());
        // A process reaped while it was read: `/proc/<pid>/stat` names
        // no parent and a group of -1 once its signal state is released
        // (seen under process churn on Linux, where it failed the whole
        // table). Ended, so left out; the same line for a pid that still
        // runs is an identity that can't be read.
        let reaped = |_| {
            Ok("43 (sh) X 0 -1 -1 0 -1 4227084 102 82 0 0 0 0 0 0 20 0 0 0 7859231 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 8 0 0 0 0 0 0 0 0 0 0 0 0 0\n".into())
        };
        let table = proc_table(1_000, 100, [Ok("43".into())], reaped, |_| true).unwrap();
        assert!(table.rows.is_empty() && table.foreign.is_empty());
        assert!(proc_table(1_000, 100, [Ok("43".into())], reaped, |_| false).is_err());
    }

    /// A group's members: an empty list only when the kernel confirms no
    /// process is in the group.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_group_reads_empty_only_when_no_process_is_in_it() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();
        assert_eq!(group_members(gone), Some(vec![]));
        let ours = rustix::process::getpgrp().as_raw_pid() as u32;
        let members = group_members(ours);
        // macOS lists our group's members; Linux lists no group with a
        // process in it.
        assert_eq!(members.is_some(), cfg!(target_os = "macos"));
        if let Some(members) = members {
            assert!(members.contains(&std::process::id()));
        }
    }
}

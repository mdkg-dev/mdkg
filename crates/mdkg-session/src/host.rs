//! This machine, as a lease or live-turn record names one: its host name
//! ([`this_host`]) and the boot it runs in ([`this_boot`]), a process's
//! start time ([`started`]), and whether a lease record's holder is gone
//! ([`holder_gone`]).

/// A process's opaque start token for matching a live caller on this boot.
/// It keeps the microseconds from libproc on macOS and the raw start
/// ticks from `/proc/<pid>/stat` on Linux. The read is in process.
/// `None` means the pid is absent. An error means its start couldn't be read.
pub fn start_token(pid: u32) -> std::io::Result<Option<String>> {
    crate::seam::procs::start_token(pid)
}

/// This host's name, as `uname -n` prints it (the `uname(2)` nodename),
/// read afresh on each call, so a renamed host is seen at once and no
/// `uname` binary has to be found. `None` when it's empty or not UTF-8:
/// a name that can't be read never proves a process is on another host.
pub fn this_host() -> Option<String> {
    let uname = rustix::system::uname();
    let name = uname.nodename().to_str().ok()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// This boot's id, read once per process: `kern.bootsessionuuid` on
/// macOS, `/proc/sys/kernel/random/boot_id` on Linux. A fresh random id
/// at each boot, so it names one boot of one machine. `None` when it
/// can't be read, which never proves anything.
pub fn this_boot() -> Option<String> {
    static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BOOT.get_or_init(crate::seam::procs::read_boot).clone()
}

/// Whether no process with `pid` runs on this host, by `kill(pid, 0)`'s
/// `ESRCH`: for when the start time can't be read. Any other answer (it runs, or
/// isn't ours to signal), and a pid that isn't one process's, proves
/// nothing.
pub fn pid_absent(pid: u32) -> bool {
    crate::seam::procs::absent(pid)
}

/// A process's start time, `None` when it isn't running, read in place
/// (libproc on macOS, `/proc` on Linux, [`crate::seam::procs::identity`]).
/// An error when it can't be read, which never proves a process gone
/// (review of 08ff0f9): a sandbox that refuses the read, or another
/// user's process. No process is started to ask instead.
pub fn started(pid: u32) -> std::io::Result<Option<String>> {
    use crate::seam::procs::{Lookup, identity};
    match identity(pid) {
        Lookup::Found(i) => Ok(Some(i.started)),
        Lookup::Absent => Ok(None),
        Lookup::Refused => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("process {pid} can't be read in place"),
        )),
        #[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
        Lookup::Unsupported => Err(std::io::ErrorKind::Unsupported.into()),
    }
}

/// Whether the process a lease record names is gone. It's on this machine
/// when its boot is this one (whatever the host is called now), or when
/// it names this host; a holder elsewhere is never gone. Then it's gone
/// when it ran in another boot of this host (every process ended at the
/// reboot), or its pid isn't running or runs with another start time (a
/// start a second off, which on Linux can be the same process read
/// another way, isn't another: [`crate::seam::classify::Starts::Near`]).
/// When the start time can't be read, `kill(pid, 0)` finding no such
/// process still proves it gone; nothing else does.
pub fn holder_gone(r: &crate::state::LeaseRecord) -> bool {
    let boot = this_boot();
    let this_boot_here = !r.boot_id.is_empty() && boot.as_deref() == Some(r.boot_id.as_str());
    let named_here = this_host().is_some_and(|h| h == r.host);
    if !this_boot_here && !named_here {
        return false;
    }
    if !this_boot_here && !r.boot_id.is_empty() && boot.is_some() {
        return true;
    }
    match started(r.pid) {
        Ok(None) => true,
        Ok(Some(now)) => {
            !r.started.is_empty()
                && crate::seam::classify::compare_starts(&now, &r.started)
                    == crate::seam::classify::Starts::Other
        }
        Err(_) => pid_absent(r.pid),
    }
}

#[cfg(test)]
mod tests {
    /// This boot's id is read in place: no process starts for it, read
    /// afresh or through the cache.
    #[test]
    fn this_boot_starts_no_process() {
        let before = mdkg_git::children::spawned_here();
        let fresh = crate::seam::procs::read_boot();
        let cached = super::this_boot();
        assert_eq!(mdkg_git::children::spawned_here(), before);
        assert_eq!(fresh, cached);
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let id = fresh.expect("this boot's id is readable here");
            assert_ne!(uuid::Uuid::parse_str(&id).unwrap(), uuid::Uuid::nil());
        }
    }
}

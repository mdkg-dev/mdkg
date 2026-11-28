// The workspace lint level must reject all three calls in an unannotated module.
pub mod unannotated {
    pub fn take_machine_lock(file: &std::fs::File) {
        let _ = file.lock();
        let _ = file.try_lock();
        let _ = rustix::fs::flock(file, rustix::fs::FlockOperation::LockExclusive);
    }
}

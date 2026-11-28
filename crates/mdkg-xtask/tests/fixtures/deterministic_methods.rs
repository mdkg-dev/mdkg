pub fn file_locks(file: &std::fs::File) {
    macro_rules! lock {
        ($f:expr) => {
            $f.lock()
        };
    }
    let _ = lock!(file);
    let _ = ::std::fs::File::try_lock(file);
    let _ = file.lock_shared();
    let _ = ::std::fs::File::try_lock_shared(file);
}

#[cfg(product_policy)]
pub fn directly_use_governed_methods() {
    use std::env::var as setting;
    use std::fs::read_dir as entries;

    let _ = setting("FIXTURE");
    let _ = ::std::env::var_os("FIXTURE");
    let _ = ::std::env::vars();
    let _ = ::std::env::vars_os();

    let _ = entries(".");
    let dir = std::path::PathBuf::from(".");
    let _ = dir.read_dir();
    macro_rules! command {
        () => { std::process::Command::new("fixture") };
    }
    let _ = command!();
}

#[cfg(rustix_policy)]
pub fn rustix_directory_reader(file: &std::fs::File) {
    let _ = rustix::fs::Dir::read_from(file);
}

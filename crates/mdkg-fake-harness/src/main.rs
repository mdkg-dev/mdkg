//! `mdkg-fake-harness`: plays the script its fixture file holds (see the
//! library's docs), then exits, aborts or hangs as the run ends.

use mdkg_fake_harness::{End, FAKE_FAILED, Invocation, Script, play, script_path};

fn main() {
    let lossy = |s: std::ffi::OsString| s.to_string_lossy().into_owned();
    let inv = Invocation {
        argv: std::env::args_os().skip(1).map(lossy).collect(),
        cwd: std::env::current_dir().unwrap_or_default(),
        env: std::env::vars_os()
            .map(|(k, v)| (lossy(k), lossy(v)))
            .collect(),
    };
    let ended = Script::read(&script_path(&inv)).and_then(|script| {
        play(
            &script,
            &inv,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        )
    });
    match ended {
        Ok(End::Exit(code)) => std::process::exit(code),
        Ok(End::Abort) => std::process::abort(),
        // Until a signal ends it: parked, with no timer and no work.
        Ok(End::Hang) => loop {
            std::thread::park();
        },
        Err(why) => {
            eprintln!("mdkg-fake-harness: {why}");
            std::process::exit(FAKE_FAILED);
        }
    }
}

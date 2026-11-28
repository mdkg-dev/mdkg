//! [`Stamp`] against what the real `git var GIT_COMMITTER_IDENT` prints
//! after the identity, in a scratch folder with a cleared environment (no
//! user's config is read), for each time zone in a child of this test
//! binary with that `TZ`.

use super::*;
use std::process::Command;

/// What git prints after the identity now: `(<epoch>, <+zzzz>)`.
fn git_stamp() -> (i64, String) {
    let dir = std::env::temp_dir();
    let (program, path) = crate::git_program();
    let mut c = Command::new(program);
    c.env_clear()
        .env("PATH", path)
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_COMMITTER_NAME", "Zone")
        .env("GIT_COMMITTER_EMAIL", "zone@example.invalid");
    if let Some(tz) = std::env::var_os("TZ") {
        c.env("TZ", tz);
    }
    let out = c
        .arg("-C")
        .arg(dir)
        .args(["var", "GIT_COMMITTER_IDENT"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let line = String::from_utf8(out.stdout).unwrap();
    let mut parts = line.trim_end().rsplitn(3, ' ');
    let tz = parts.next().unwrap().to_owned();
    let at = parts.next().unwrap().parse().unwrap();
    assert_eq!(parts.next(), Some("Zone <zone@example.invalid>"));
    (at, tz)
}

#[test]
fn renders_as_git_prints() {
    let cases = [
        (0, 0, "0 +0000"),
        (1_795_275_347, -420, "1795275347 -0700"),
        (1_795_275_347, 330, "1795275347 +0530"),
        (1_795_275_347, -210, "1795275347 -0330"),
        (5, 14 * 60, "5 +1400"),
    ];
    for (seconds, offset_minutes, want) in cases {
        let stamp = Stamp {
            seconds,
            offset_minutes,
        };
        assert_eq!(stamp.render(), want);
    }
}

/// The time zone, from this process's `TZ` as git takes it.
#[test]
fn time_zones() {
    let exe = std::env::current_exe().unwrap();
    // Each TZ, and whether this process dates in it (else git's answer).
    for (tz, ours) in [
        (Some("Asia/Kolkata"), true),
        (Some("America/St_Johns"), true),
        (Some(":Europe/London"), true),
        (Some("UTC"), true),
        (Some("EST5EDT"), true),
        (Some(""), false),
        (Some("Not/AZone"), false),
        (Some("../zoneinfo/UTC"), false),
        (Some("/usr/share/zoneinfo/UTC"), false),
        // POSIX rules with a DST name and no rule: jiff reads UTC.
        (Some("CET-1CEST"), false),
        (Some("AEST-10AEDT"), false),
        (Some("EET-2EEST"), false),
        (Some("NZST-12NZDT"), false),
        // Extended hours, which the C libraries read differently.
        (Some("EST5EDT,M3.2.0/-1,M11.1.0/26"), false),
        (None, true),
    ] {
        // A zone file this system lacks is left to git too.
        let ours = ours
            && tz.is_none_or(|tz| {
                let name = tz.strip_prefix(':').unwrap_or(tz);
                std::path::Path::new(ZONEINFO).join(name).is_file()
            });
        let mut child = Command::new(&exe);
        child
            .args([
                "--exact",
                "plumbing::ident::tests::time_zone_child",
                "--nocapture",
            ])
            .env("MDKG_IDENT_TZ_CHILD", if ours { "ours" } else { "git's" })
            .env_remove("TZDIR");
        match tz {
            Some(tz) => child.env("TZ", tz),
            None => child.env_remove("TZ"),
        };
        let out = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "TZ={tz:?}: {stdout}");
        assert!(
            stdout.contains("time zone child checked"),
            "TZ={tz:?}: the child ran"
        );
    }
}

#[test]
fn time_zone_child() {
    let Some(want) = std::env::var_os("MDKG_IDENT_TZ_CHILD") else {
        return;
    };
    let Some(ours) = Stamp::now() else {
        assert_eq!(want, "git's", "this process dates in this TZ");
        println!("time zone child checked");
        return;
    };
    assert_eq!(want, "ours", "this TZ is left to git");
    let (at, tz) = git_stamp();
    let rendered = ours.render();
    let (seconds, zone) = rendered.split_once(' ').unwrap();
    assert_eq!(zone, tz, "time zone");
    let seconds: i64 = seconds.parse().unwrap();
    assert!((seconds - at).abs() <= 5, "{seconds} vs {at}");
    println!("time zone child checked");
}

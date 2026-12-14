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

struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Environment identity trimming matches `git -c user.useConfigOnly=true var
/// GIT_COMMITTER_IDENT`, while empty or crud-only overrides still refuse
/// without falling back to configuration.
#[test]
fn configured_env_normalization_matches_git() {
    let dir = ScratchDir(
        std::env::temp_dir().join(format!("mdkg-ident-configured-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&dir.0);
    let repo = dir.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let (program, path) = crate::git_program();
    let git_cmd = |extra_env: &[(&str, &str)], args: &[&str]| {
        let mut c = Command::new(program);
        c.env_clear()
            .env("PATH", path)
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for (k, v) in extra_env {
            c.env(k, v);
        }
        c.arg("-C").arg(&repo).args(args).output().unwrap()
    };

    let init = git_cmd(&[("GIT_CONFIG_GLOBAL", "/dev/null")], &["init", "-q"]);
    assert!(init.status.success(), "{init:?}");

    let cfg = dir.0.join("global.gitconfig");
    std::fs::write(
        &cfg,
        "[user]\n\tname = Config User\n\temail = config@example.invalid\n",
    )
    .unwrap();
    let cfg_str = cfg.to_str().unwrap();

    for (name, email) in [
        (" Pat Example ", "pat@example.invalid"),
        (" ,\"Pat Example\";: ", " <pat@example.invalid> "),
        ("Pat Example Jr.", "pat@example.invalid"),
        (" Pat Example Jr., ", "pat@example.invalid"),
        (".Pat Example", ".pat@example.invalid"),
        ("Pat Example Jr.", "pat@example.invalid."),
        ("Pat <alias> Example", "pat<x>@example.invalid"),
        ("Pat\nExample", "pat\n@example.invalid"),
        ("\t\r\n Pat Example \r\n\t", "  pat@example.invalid  "),
    ] {
        let out = git_cmd(
            &[
                ("GIT_CONFIG_GLOBAL", cfg_str),
                ("GIT_COMMITTER_NAME", name),
                ("GIT_COMMITTER_EMAIL", email),
            ],
            &[
                "-c",
                "user.useConfigOnly=true",
                "var",
                "GIT_COMMITTER_IDENT",
            ],
        );
        assert!(out.status.success(), "{name:?} / {email:?}: {out:?}");
        let line = String::from_utf8(out.stdout).unwrap();
        let mut parts = line.trim_end_matches('\n').rsplitn(3, ' ');
        let _tz = parts.next().unwrap();
        let _at = parts.next().unwrap();
        let git_who = parts.next().unwrap();

        let settings = CommitConfig {
            files: vec![cfg.clone()],
            committer_name: Some(name.into()),
            committer_email: Some(email.into()),
            ..Default::default()
        };
        let ours = configured(&repo, &settings).expect("normalized env identity");
        assert_eq!(format!("{} <{}>", ours.name, ours.email), git_who);
    }

    // Empty or crud-only GIT_COMMITTER_NAME is refused by both git and
    // `configured`, without falling back to `user.name`.
    for bad_name in [
        "",
        "   ",
        " ,:;<> ",
        " < > ",
        " \"'\\,:; ",
        "\t\r\n",
        "<><>",
        ",,::;;",
    ] {
        let out = git_cmd(
            &[
                ("GIT_CONFIG_GLOBAL", cfg_str),
                ("GIT_COMMITTER_NAME", bad_name),
            ],
            &[
                "-c",
                "user.useConfigOnly=true",
                "var",
                "GIT_COMMITTER_IDENT",
            ],
        );
        assert!(
            !out.status.success(),
            "git unexpectedly accepted name {bad_name:?}: {out:?}"
        );
        let settings = CommitConfig {
            files: vec![cfg.clone()],
            committer_name: Some(bad_name.into()),
            ..Default::default()
        };
        assert!(
            configured(&repo, &settings).is_err(),
            "configured unexpectedly accepted name {bad_name:?}"
        );
    }

    // Empty or crud-only GIT_COMMITTER_EMAIL is refused by `configured`
    // without falling back to `user.email`.
    for bad_email in ["", "   ", " <> ", " \"'\\,:; "] {
        let settings = CommitConfig {
            files: vec![cfg.clone()],
            committer_email: Some(bad_email.into()),
            ..Default::default()
        };
        assert!(
            configured(&repo, &settings).is_err(),
            "configured unexpectedly accepted email {bad_email:?}"
        );
    }
}

/// `Ident::stored_as_is` matches Git's `ident.c` crud rules: periods at
/// either edge are valid, while edge CRUD/control characters, interior
/// `<`/`>`/`\n`, empty fields, and out-of-range offsets are rejected.
#[test]
fn stored_as_is_matches_git_crud_rules() {
    let make = |name: &str, email: &str, offset_minutes: i32| super::super::Ident {
        name: name.to_owned(),
        email: email.to_owned(),
        offset_minutes,
        reflog_seconds: None,
    };

    for (name, email) in [
        ("Pat Example", "pat@example.invalid"),
        ("Pat Example Jr.", "pat@example.invalid"),
        (".Pat Example", "pat@example.invalid"),
        ("Pat Example Jr.", "pat@example.invalid."),
        ("Pat Example", ".pat@example.invalid"),
    ] {
        assert!(
            make(name, email, 0).stored_as_is(),
            "expected valid stored_as_is for {name:?} <{email:?}>"
        );
    }

    for bad_name in [
        "",
        " ",
        " Pat Example",
        "Pat Example ",
        "\tPat Example",
        "Pat Example\r",
        "Pat Example\x01",
        ",Pat Example",
        "Pat Example,",
        ":Pat Example",
        "Pat Example;",
        "\"Pat Example",
        "Pat Example'",
        "\\Pat Example",
        "Pat<alias>Example",
        "Pat>Example",
        "Pat\nExample",
        " ,:;<> ",
    ] {
        assert!(
            !make(bad_name, "pat@example.invalid", 0).stored_as_is(),
            "expected invalid stored_as_is for name {bad_name:?}"
        );
    }

    for bad_email in [
        "",
        " pat@example.invalid",
        "pat@example.invalid ",
        "pat@example.invalid,",
        "<pat@example.invalid>",
        "pat<x>@example.invalid",
        "pat\n@example.invalid",
    ] {
        assert!(
            !make("Pat Example", bad_email, 0).stored_as_is(),
            "expected invalid stored_as_is for email {bad_email:?}"
        );
    }

    assert!(!make("Pat Example", "pat@example.invalid", 24 * 60).stored_as_is());
    assert!(!make("Pat Example", "pat@example.invalid", -24 * 60).stored_as_is());
}

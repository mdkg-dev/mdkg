use std::{fs, path::Path};

use serde_json::Value;

use super::{GRAPH, Scratch, check_of, codes, common};

const LEGACY: &str = "refs/heads/mdkg-graph";

fn ok(s: &Scratch, dir: &Path, args: &[&str]) -> Value {
    let mut json = args.to_vec();
    json.push("--json");
    let (code, value) = s.mdkg_in(dir, &json);
    assert_eq!(code, 0, "{args:?}: {value}");
    value
}

fn clone(s: &Scratch) -> std::path::PathBuf {
    let dest = s.0.join("clone");
    s.git_in(
        &s.0,
        &[
            "clone",
            "-q",
            &s.repo().to_string_lossy(),
            &dest.to_string_lossy(),
        ],
    );
    s.git_in(&dest, &["config", "user.name", "Clone Test"]);
    s.git_in(&dest, &["config", "user.email", "clone@example.invalid"]);
    dest
}

fn init_ref(s: &Scratch, graph: &str) {
    s.code("main");
    if graph == LEGACY {
        s.git(&["config", "mdkg.graph.ref", LEGACY]);
        ok(s, &s.repo(), &["init"]);
    } else {
        ok(s, &s.repo(), &["init", "--setup", "local"]);
    }
}

fn assert_graph(s: &Scratch, dir: &Path, graph: &str, tip: &str) {
    assert_eq!(
        s.git_in(dir, &["config", "--local", "mdkg.graph.ref"]),
        graph
    );
    assert_eq!(s.git_in(dir, &["rev-parse", graph]), tip);
}

#[test]
fn fresh_setup_initializes_the_default_ref() {
    for setup in ["local", "personal", "professional"] {
        for command in ["init", "install"] {
            let s = Scratch::new();
            let top = s.repo();
            if command == "install" {
                s.checkout_graph("main");
            } else {
                s.code("main");
            }
            let mut args = vec![command, "--setup", setup];
            match setup {
                "personal" => {
                    s.git(&["remote", "add", "origin", "./code.git"]);
                }
                "professional" => {
                    s.git(&["remote", "add", "private", "./graph.git"]);
                    args.extend(["--graph-remote", "private"]);
                }
                _ => (),
            }
            ok(&s, &top, &args);
            assert_eq!(s.config("mdkg.graph.ref").as_deref(), Some(GRAPH));
            s.git(&["cat-file", "-e", &format!("{GRAPH}:.mdkg/config.json")]);
            assert_eq!(s.git(&["branch", "--list", "mdkg-graph"]), "");
        }
    }
}

#[test]
fn fresh_checkout_mode_uses_the_default_branch_in_the_graph_slot() {
    let s = Scratch::new();
    let top = s.repo();
    s.checkout_graph("main");
    ok(&s, &top, &["install", "--checkout-mode"]);
    let graph = top.join(".worktrees/graph");
    assert_eq!(s.git_in(&graph, &["symbolic-ref", "HEAD"]), GRAPH);
    assert_eq!(s.config("mdkg.graph.ref"), None);
}

#[test]
fn a_clone_with_only_the_default_graph_adopts_it() {
    let s = Scratch::new();
    init_ref(&s, GRAPH);
    let dest = clone(&s);
    ok(&s, &dest, &["install", "--setup", "personal"]);
    assert_graph(&s, &dest, GRAPH, &s.git(&["rev-parse", GRAPH]));
}

#[test]
fn a_clone_with_only_the_legacy_graph_adopts_it() {
    let s = Scratch::new();
    init_ref(&s, LEGACY);
    let dest = clone(&s);
    let (code, refused) = s.mdkg_in(
        &dest,
        &["init", "--setup", "personal", "--new-graph", "--json"],
    );
    assert_eq!(code, 1, "{refused}");
    assert!(
        codes(&refused).contains(&"init.graph_fetched".to_owned()),
        "{refused}"
    );
    assert!(
        refused
            .to_string()
            .contains("refs/remotes/origin/mdkg-graph")
    );
    ok(&s, &dest, &["install", "--setup", "personal"]);
    assert_graph(&s, &dest, LEGACY, &s.git(&["rev-parse", LEGACY]));
    assert_eq!(s.git_in(&dest, &["branch", "--list", "mdkg-sync"]), "");
}

#[test]
fn local_init_can_start_a_new_graph_beside_fetched_graphs() {
    for both in [false, true] {
        let s = Scratch::new();
        init_ref(&s, LEGACY);
        if both {
            s.git(&["update-ref", GRAPH, LEGACY]);
        }
        let dest = clone(&s);
        ok(&s, &dest, &["init", "--setup", "local", "--new-graph"]);
        assert_eq!(s.git_in(&dest, &["config", "mdkg.graph.ref"]), GRAPH);
        assert_ne!(
            s.git_in(&dest, &["rev-parse", GRAPH]),
            s.git(&["rev-parse", LEGACY])
        );
        assert_eq!(s.git_in(&dest, &["branch", "--list", "mdkg-graph"]), "");
    }
}

#[test]
fn professional_setup_only_adopts_from_its_own_remote() {
    for private_has_graph in [false, true] {
        let s = Scratch::new();
        init_ref(&s, LEGACY);
        let dest = clone(&s);
        s.git_in(&dest, &["remote", "add", "private", "./private.git"]);
        if private_has_graph {
            s.git_in(
                &dest,
                &[
                    "update-ref",
                    "refs/remotes/private/mdkg-sync",
                    "refs/remotes/origin/mdkg-graph",
                ],
            );
        }
        ok(
            &s,
            &dest,
            &[
                "install",
                "--setup",
                "professional",
                "--graph-remote",
                "private",
            ],
        );
        assert_eq!(s.git_in(&dest, &["config", "mdkg.graph.ref"]), GRAPH);
        assert_eq!(s.git_in(&dest, &["config", "mdkg.graph.remote"]), "private");
        assert_eq!(s.git_in(&dest, &["branch", "--list", "mdkg-graph"]), "");
        if private_has_graph {
            assert_graph(&s, &dest, GRAPH, &s.git(&["rev-parse", LEGACY]));
        } else {
            assert_eq!(s.git_in(&dest, &["branch", "--list", "mdkg-sync"]), "");
        }
    }
}

#[test]
fn both_conventional_graphs_require_an_explicit_choice_before_mutation() {
    for layout in ["remote", "mixed", "local"] {
        let s = Scratch::new();
        init_ref(&s, GRAPH);
        if layout == "remote" {
            s.git(&["update-ref", LEGACY, GRAPH]);
        }
        let dest = clone(&s);
        if layout != "remote" {
            s.git_in(
                &dest,
                &["update-ref", LEGACY, "refs/remotes/origin/mdkg-sync"],
            );
        }
        if layout == "local" {
            s.git_in(
                &dest,
                &["update-ref", GRAPH, "refs/remotes/origin/mdkg-sync"],
            );
            s.git_in(
                &dest,
                &["update-ref", "-d", "refs/remotes/origin/mdkg-sync"],
            );
        }
        let refs = s.git_in(&dest, &["show-ref"]);
        let config = fs::read(dest.join(".git/config")).expect("config");
        for command in ["install", "init"] {
            let (code, refused) = s.mdkg_in(&dest, &[command, "--setup", "personal", "--json"]);
            assert_ne!(code, 0, "{layout}: {refused}");
            assert!(
                codes(&refused).contains(&"graph.ref_invalid".to_owned()),
                "{refused}"
            );
            let message = refused.to_string();
            for branch in [GRAPH, LEGACY] {
                assert!(
                    message.contains(&format!("git config mdkg.graph.ref {branch}")),
                    "{refused}"
                );
            }
            assert!(
                message.contains("mdkg install --setup <personal|professional|local>"),
                "{refused}"
            );
            assert_eq!(s.git_in(&dest, &["show-ref"]), refs, "{command}: refs");
            assert_eq!(fs::read(dest.join(".git/config")).expect("config"), config);
        }
        s.git_in(&dest, &["config", "mdkg.graph.ref", LEGACY]);
        ok(&s, &dest, &["install", "--setup", "personal"]);
        assert_graph(&s, &dest, LEGACY, &s.git(&["rev-parse", GRAPH]));
    }
}

#[test]
fn explicit_choice_recovers_with_an_existing_coordinator_after_turn_release() {
    use mdkg_coord::{Command, Mode, Outcome, Scope};
    use mdkg_coord_sqlite::Store;

    for (setup, local) in [("personal", false), ("local", true)] {
        let s = Scratch::new();
        init_ref(&s, LEGACY);
        s.git(&["update-ref", GRAPH, LEGACY]);
        let dest = clone(&s);
        let tip = s.git(&["rev-parse", LEGACY]);
        if local {
            for branch in [GRAPH, LEGACY] {
                s.git_in(&dest, &["update-ref", branch, &tip]);
            }
        }
        let mut store = Store::open_for_repo(&dest, 7_200_000).expect("coordinator");
        let now = mdkg_format::time::now_ms();
        let owner = "active-turn";
        let scope = "run:active";
        let Outcome::Lease { lease } = store
            .execute(&Command::Claim {
                owner: owner.into(),
                scope: Scope::new(scope),
                mode: Mode::Exclusive,
                now,
                request: None,
                node: None,
                branch: None,
            })
            .expect("claim turn")
        else {
            panic!("turn not claimed")
        };
        let args = ["install", "--setup", setup, "--json"];
        let (code, refused) = s.mdkg_in(&dest, &args);
        assert_ne!(code, 0, "{refused}");
        assert!(
            codes(&refused).contains(&"graph.ref_invalid".into()),
            "{refused}"
        );

        s.git_in(&dest, &["config", "mdkg.graph.ref", LEGACY]);
        let (code, refused) = s.mdkg_in(&dest, &args);
        assert_ne!(code, 0, "{refused}");
        assert!(
            codes(&refused).contains(&"coord.lease_held".into()),
            "{refused}"
        );
        let coord = store.coordinator().expect("coordinator");
        assert!(mdkg_api::leases::turn::holds_live(
            &coord, owner, scope, now
        ));
        store
            .execute(&Command::Release {
                owner: owner.into(),
                lease,
                now,
            })
            .expect("release turn");

        ok(&s, &dest, &args[..3]);
        assert_graph(&s, &dest, LEGACY, &tip);
        ok(&s, &dest, &["status"]);
    }
}

#[test]
fn configured_legacy_ref_survives_install_sync_doctor_and_rollback() {
    let s = Scratch::new();
    init_ref(&s, LEGACY);
    s.git(&["update-ref", GRAPH, LEGACY]);
    let dest = clone(&s);
    s.git_in(&dest, &["config", "mdkg.graph.ref", LEGACY]);
    s.git_in(&dest, &["config", "mdkg.mainRef", "main"]);
    ok(&s, &dest, &["install", "--setup", "personal", "--view"]);
    let tip = s.git(&["rev-parse", LEGACY]);
    assert_graph(&s, &dest, LEGACY, &tip);
    ok(&s, &dest, &["graph", "remote", "approve"]);
    ok(&s, &dest, &["graph", "sync", "--no-push"]);
    let doctor = ok(&s, &dest, &["doctor"]);
    assert!(
        check_of(&doctor, "graph.ref").to_string().contains(LEGACY),
        "{doctor}"
    );
    assert_graph(&s, &dest, LEGACY, &tip);
    let graph = dest.join(".worktrees/graph");
    ok(&s, &dest, &["install", "--checkout-mode"]);
    assert_eq!(s.git_in(&graph, &["symbolic-ref", "HEAD"]), LEGACY);
    assert_eq!(s.git_in(&graph, &["rev-parse", "HEAD"]), tip);
    assert_eq!(s.git_in(&dest, &["branch", "--list", "mdkg-sync"]), "");
}

#[test]
fn a_legacy_graph_checkout_still_settles_work_and_detaches_for_ref_mode() {
    let s = Scratch::new();
    let top = s.repo();
    s.code("main");
    ok(&s, &top, &["init", "--work", "shared"]);
    common::claimable_work_template(&top, "task");
    s.git(&["add", ".mdkg"]);
    s.git(&["commit", "-q", "-m", "Initial graph"]);
    s.git(&["branch", "mdkg-graph"]);
    ok(&s, &top, &["install"]);
    let graph = top.join(".worktrees/graph");
    assert_eq!(s.git_in(&graph, &["symbolic-ref", "HEAD"]), LEGACY);
    ok(&s, &top, &["doctor"]);
    let task = ok(
        &s,
        &graph,
        &["new", "task", "Legacy checkout", "--status", "todo"],
    );
    let id = task["data"]["node"]["id"].as_str().expect("task ID");
    let path = ".mdkg/legacy.md";
    fs::write(graph.join(path), "Graph design on the legacy branch\n").expect("design");
    let commit = ok(&s, &graph, &["graph", "commit", path, "-m", "Add design"]);
    assert_eq!(commit["data"]["branch"], LEGACY);
    s.git(&["commit", "-q", "--allow-empty", "-m", "Advance main"]);
    let sync = ok(&s, &top, &["graph", "sync-checkout"]);
    assert_eq!(sync["data"]["outcome"], "merged", "{sync}");
    assert!(
        s.git_in(&graph, &["log", "-1", "--format=%s"])
            .contains("into mdkg-graph")
    );
    ok(&s, &graph, &["claim", id]);
    ok(&s, &graph, &["done", id]);
    ok(&s, &top, &["graph", "sync-checkout"]);
    let before = s.git(&["rev-parse", LEGACY]);
    ok(&s, &top, &["install", "--setup", "local"]);
    let tip = s.git(&["rev-parse", LEGACY]);
    assert_eq!(s.git(&["rev-parse", &format!("{tip}^")]), before);
    assert_eq!(
        s.git(&["diff", "--name-only", &before, &tip]),
        ".mdkg/README.md"
    );
    assert_graph(&s, &top, LEGACY, &tip);
    assert_eq!(s.git_in(&graph, &["rev-parse", "HEAD"]), tip);
    assert_eq!(
        s.git_in(&graph, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );
}

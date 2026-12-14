//! `cargo run --quiet --locked -p mdkg-xtask -- <command>`: see the
//! library's docs.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use mdkg_xtask::check::{self, CheckOptions, Failure};
use mdkg_xtask::ci_env;
use mdkg_xtask::leaks::{self, Extra};
use mdkg_xtask::machine::Flags;
use mdkg_xtask::release_gate::{self, ProbeTimeoutSecs};

#[derive(Debug, Parser)]
#[command(name = "xtask", about = "This repository's check runner")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the gates a change passes before it merges.
    Check {
        /// Check only what the change since BASE affects (the planner
        /// selects it in process), on a clean committed checkout.
        #[arg(long, value_name = "BASE")]
        affected: Option<String>,
        /// The CI-like run: verify DIR's export receipt for this
        /// checkout's HEAD, commit DIR in process, and run `xtask check`
        /// there in a cleared environment (exits 10-19 refuse; see
        /// docs/releasing.md).
        #[arg(long, value_name = "DIR", conflicts_with_all = ["affected", "main"])]
        ci_env: Option<PathBuf>,
        /// The export's receipt (with --ci-env).
        #[arg(long, value_name = "FILE", requires = "ci_env")]
        receipt: Option<PathBuf>,
        /// Skip what main's runs already tested: an explicit branch or
        /// remote-tracking ref.
        #[arg(long, value_name = "REF", requires = "affected")]
        main: Option<String>,
        /// Cargo's build jobs (else CARGO_BUILD_JOBS, else the profile).
        #[arg(long, value_name = "N")]
        jobs: Option<String>,
        /// nextest's test threads (else NEXTEST_TEST_THREADS, else the
        /// profile).
        #[arg(long, value_name = "N")]
        test_threads: Option<String>,
        /// Maximum wait for each probe process, in seconds.
        #[arg(long, value_name = "SECONDS", default_value_t = release_gate::DEFAULT_PROBE_TIMEOUT_SECS, conflicts_with = "ci_env")]
        probe_timeout_secs: ProbeTimeoutSecs,
    },
    /// Check changed files and affected workspace packages, including local edits.
    FastCheck {
        /// Include committed changes since this revision.
        #[arg(long, value_name = "SHA")]
        base: Option<String>,
        /// Run diff-scoped mutation tests on touched pure crates.
        #[arg(long)]
        mutate: bool,
    },
    /// Build, then run `cargo nextest run <ARGS>` under the machine test
    /// lock, with the machine's limits.
    Test {
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    /// Print each machine limit, its value and its source.
    Machine,
    /// Run the architecture guard on the current checkout.
    Guard,
    /// The credential gate: every tracked or unignored file, and each
    /// link's text, read for credential shapes.
    Credentials,
    /// Pin the workflows' actions by commit and dist's install (after
    /// `dist generate`), or check or look up the pins.
    Pins {
        /// Fail if a workflow uses an unpinned action or installs dist any
        /// other way (offline).
        #[arg(long, conflicts_with = "resolve")]
        check: bool,
        /// Look each pin's tag up (network, read only) and print the
        /// table, for review before a new tag's commit is pinned.
        #[arg(long)]
        resolve: bool,
    },
    /// Write THIRD_PARTY_NOTICES.md from the locked dependencies, or check
    /// that it's current.
    Notices {
        /// Fail if the file isn't what it would write.
        #[arg(long)]
        check: bool,
    },
    /// Warm timings of mdkg read calls on one graph.
    BenchCalls(mdkg_xtask::bench::BenchArgs),
    /// List, NUL-delimited, the paths the public export of COMMIT ships
    /// (export-public.sh archives exactly these).
    ExportPaths {
        /// The exported commit, a full id.
        #[arg(long, value_name = "COMMIT")]
        rev: String,
        /// The repository holding COMMIT (else this checkout).
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
    /// Remove script-files rows from OUT only for regular files classified
    /// as scripts at COMMIT and excluded by its policy. Keep missing paths
    /// and non-scripts. Remove dropped cases from conformance/passing.txt.
    ExportProject {
        /// The exported commit, a full id.
        #[arg(long, value_name = "COMMIT")]
        rev: String,
        /// The repository holding COMMIT (else this checkout).
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// The folder export-public.sh wrote.
        #[arg(value_name = "OUT")]
        out: PathBuf,
    },
    /// Run this repository's public-export content policy checks (home
    /// folders, personal email addresses, Markdown local links and internal
    /// provenance IDs) over a written export folder, and optionally enforce
    /// the private leak rules file too.
    ExportCheck {
        /// Optional private rules file (e.g. scripts/export-private-rules.toml).
        #[arg(long, value_name = "FILE")]
        rules: Option<PathBuf>,
        /// A wave's receipt for OUT: this checkout must be exactly the
        /// receipt's head and OUT the tree it hashed, before the scan and
        /// after (refusals exit 10-18 as `check --ci-env`'s).
        #[arg(long, value_name = "FILE")]
        receipt: Option<PathBuf>,
        /// The written export folder to check.
        #[arg(value_name = "OUT")]
        out: PathBuf,
    },
    /// The private leak check: the rules file's rules over a tree
    /// (committed files of a checkout, or a projected export folder), and
    /// over a binary's MCP initialize and tools/list answers or a corpus.
    Leaks(LeaksArgs),
    /// The single-host pre-release gate and its receipt
    /// (mdkg.release-gate.host.v1).
    ReleaseGate {
        #[command(subcommand)]
        command: GateCommand,
    },
}

#[derive(Debug, Args)]
#[command(group(
    clap::ArgGroup::new("extra")
        .required(true)
        .multiple(false)
        .args(["bin", "corpus", "tree_only"])
))]
struct LeaksArgs {
    /// The private rules file (scripts/export-private-rules.toml).
    #[arg(long, value_name = "FILE")]
    rules: PathBuf,
    /// The tree to scan: a Git checkout (its HEAD's committed files) or a
    /// plain folder.
    #[arg(long, value_name = "DIR")]
    tree: PathBuf,
    /// Also scan this binary's `mcp` initialize and tools/list answers,
    /// started in a sandbox.
    #[arg(long, value_name = "PATH")]
    bin: Option<PathBuf>,
    /// Also scan this corpus file (a captured tools/list answer).
    #[arg(long, value_name = "FILE")]
    corpus: Option<PathBuf>,
    /// Scan the tree alone (`xtask check`'s public export step only).
    #[arg(long)]
    tree_only: bool,
    #[command(flatten)]
    probe: ProbeOptions,
}

#[derive(Debug, Subcommand)]
enum GateCommand {
    /// Run the gate on a clean checkout E with its candidate binary, and
    /// write the host receipt.
    Check {
        /// The private rules file.
        #[arg(long, value_name = "FILE")]
        rules: PathBuf,
        /// The clean committed checkout E.
        #[arg(long, value_name = "DIR")]
        tree: PathBuf,
        /// A binary by role, `candidate=<path>` required (repeatable).
        #[arg(long = "bin", value_name = "ROLE=PATH", required = true)]
        bins: Vec<String>,
        /// Where the receipt goes.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        #[command(flatten)]
        probe: ProbeOptions,
    },
    /// Verify a host receipt for E: strict parse, every case passed,
    /// every required case there, each binary unchanged. Executes the recorded
    /// binary paths with --version under the trusted-alpha model.
    Verify {
        /// The receipt.
        #[arg(long, value_name = "FILE")]
        receipt: PathBuf,
        /// The commit E the receipt must be for.
        #[arg(long, value_name = "E")]
        expected_head: String,
        /// The case ids it must hold, comma-separated (repeatable).
        #[arg(long, value_name = "IDS", required = true)]
        required_cases: Vec<String>,
        /// Also require the receipt to record this rules file (by SHA-256).
        /// Optional for the basic verify contract's three flags, but a release
        /// should always pass it: without it, a receipt made with any
        /// rules file verifies.
        #[arg(long, value_name = "FILE")]
        rules: Option<PathBuf>,
        #[command(flatten)]
        probe: ProbeOptions,
    },
}

#[derive(Debug, Args)]
struct ProbeOptions {
    /// Maximum wait for each probe process, in seconds.
    #[arg(long, value_name = "SECONDS", default_value_t = release_gate::DEFAULT_PROBE_TIMEOUT_SECS)]
    probe_timeout_secs: ProbeTimeoutSecs,
}

#[cfg(test)]
#[test]
fn probe_timeout_is_validated_at_every_cli_entry_point() {
    let commands: &[&[&str]] = &[
        &["xtask", "check"],
        &[
            "xtask", "leaks", "--rules", "rules", "--tree", "tree", "--bin", "mdkg",
        ],
        &[
            "xtask",
            "release-gate",
            "check",
            "--rules",
            "rules",
            "--tree",
            "tree",
            "--bin",
            "candidate=mdkg",
            "--out",
            "receipt",
        ],
        &[
            "xtask",
            "release-gate",
            "verify",
            "--receipt",
            "receipt",
            "--expected-head",
            "head",
            "--required-cases",
            "leaks.mcp",
        ],
    ];
    for command in commands {
        let parse = |seconds| {
            Cli::try_parse_from(
                command
                    .iter()
                    .copied()
                    .chain(["--probe-timeout-secs", seconds]),
            )
        };
        for seconds in ["1", "3600"] {
            assert!(parse(seconds).is_ok(), "{command:?}, timeout {seconds}");
        }
        for seconds in ["0", "3601", "18446744073709551615"] {
            let error = parse(seconds).expect_err("timeout out of range");
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
            let shown = error.to_string();
            assert!(
                shown.contains("--probe-timeout-secs") && shown.contains("1..=3600"),
                "{shown}"
            );
        }
    }
}

fn export_check_command(
    root: &std::path::Path,
    rules: Option<&std::path::Path>,
    receipt: Option<&std::path::Path>,
    out: &std::path::Path,
) -> Result<(), Failure> {
    match receipt {
        Some(receipt) => {
            let args = ci_env::receipted::Args { dir: out, receipt };
            let checked = ci_env::receipted::run_with_head(
                root,
                &args,
                &|name| std::env::var_os(name),
                |head, verified_dir| {
                    let loaded = match rules {
                        Some(path) => Some(
                            ci_env::receipted::load_rules(root, head, path)
                                .map_err(|e| e.to_string())?,
                        ),
                        None => None,
                    };
                    mdkg_xtask::export::scan::check_with_rules(verified_dir, loaded.as_ref())
                },
            )?;
            println!(
                "export-check: passed ({} at {}, {} files, digest {})",
                out.display(),
                checked.head,
                checked.digested.files,
                checked.digested.hex
            );
        }
        None => {
            let loaded = match rules {
                Some(path) => Some(
                    leaks::load(path)
                        .map_err(|e| Failure::Gate(e.to_string()))?
                        .0,
                ),
                None => None,
            };
            mdkg_xtask::export::scan::check_with_rules(out, loaded.as_ref())
                .map_err(Failure::Gate)?;
            println!("export-check: passed ({})", out.display());
        }
    }
    Ok(())
}

fn leaks_command(root: &std::path::Path, args: LeaksArgs) -> Result<(), Failure> {
    let extra = match (args.bin, args.corpus) {
        (Some(bin), _) => Extra::Bin(bin),
        (None, Some(corpus)) => Extra::Corpus(corpus),
        (None, None) => Extra::TreeOnly,
    };
    leaks::run(
        &args.rules,
        &args.tree,
        &extra,
        &leaks::child_path(root),
        args.probe.probe_timeout_secs.duration(),
    )
    .map_err(|e| Failure::Gate(e.to_string()))?;
    println!("leaks: none found ({})", args.tree.display());
    Ok(())
}

fn gate_command(root: &std::path::Path, command: GateCommand) -> Result<(), Failure> {
    let path = leaks::child_path(root);
    let fail = |e: release_gate::GateError| Failure::Gate(e.to_string());
    match command {
        GateCommand::Check {
            rules,
            tree,
            bins,
            out,
            probe,
        } => {
            let args = release_gate::CheckArgs {
                rules: &rules,
                tree: &tree,
                bins: &bins,
                out: &out,
                probe_timeout_secs: probe.probe_timeout_secs,
            };
            let receipt = release_gate::check(&args, &path).map_err(fail)?;
            println!(
                "release-gate check: {} passed at {}; receipt {}",
                receipt
                    .cases
                    .iter()
                    .map(|c| c.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                receipt.head,
                out.display()
            );
        }
        GateCommand::Verify {
            receipt,
            expected_head,
            required_cases,
            rules,
            probe,
        } => {
            release_gate::verify(
                &receipt,
                &expected_head,
                &required_cases,
                rules.as_deref(),
                &path,
                probe.probe_timeout_secs.duration(),
            )
            .map_err(fail)?;
            println!(
                "release-gate verify: {} holds for {expected_head}",
                receipt.display()
            );
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let gate = |r: Result<(), String>| r.map_err(Failure::Gate);
    let result = mdkg_xtask::checkout()
        .map_err(Failure::Gate)
        .and_then(|root| match cli.command {
            Command::Check {
                ci_env: Some(dir),
                receipt,
                jobs,
                test_threads,
                ..
            } => ci_env::run(
                &root,
                &ci_env::Args {
                    dir: &dir,
                    receipt: receipt.as_deref(),
                    flags: &Flags { jobs, test_threads },
                },
                &|name| std::env::var_os(name),
            ),
            Command::Check {
                affected,
                main,
                jobs,
                test_threads,
                probe_timeout_secs,
                ..
            } => check::check(
                &root,
                &CheckOptions {
                    affected,
                    main,
                    flags: Flags { jobs, test_threads },
                    probe_timeout_secs,
                },
            ),
            Command::FastCheck { base, mutate } => {
                mdkg_xtask::fast_check::run(&root, base.as_deref(), mutate)
            }
            Command::Test { args } => check::test(&root, &args),
            Command::Machine => check::machine(),
            Command::Guard => check::guard_only(&root),
            Command::Credentials => gate(mdkg_xtask::credentials::check(&root)),
            Command::Pins { check, resolve } => gate(if check {
                mdkg_xtask::pins::check(&root)
            } else if resolve {
                mdkg_xtask::pins::resolve(&root)
            } else {
                mdkg_xtask::pins::rewrite_workflows(&root)
            }),
            Command::Notices { check } => gate(if check {
                mdkg_xtask::notices::check(&root)
            } else {
                mdkg_xtask::notices::write(&root)
            }),
            Command::BenchCalls(args) => gate(mdkg_xtask::bench::run(&args)),
            Command::ExportPaths { rev, repo } => gate(mdkg_xtask::export::list(
                repo.as_deref().unwrap_or(&root),
                &rev,
            )),
            Command::ExportProject { rev, repo, out } => gate(mdkg_xtask::export::project(
                repo.as_deref().unwrap_or(&root),
                &rev,
                &out,
            )),
            Command::ExportCheck {
                rules,
                receipt,
                out,
            } => export_check_command(&root, rules.as_deref(), receipt.as_deref(), &out),
            Command::Leaks(args) => leaks_command(&root, args),
            Command::ReleaseGate { command } => gate_command(&root, command),
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("{}", failure.message());
            ExitCode::from(failure.code())
        }
    }
}

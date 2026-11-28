//! `cargo run --quiet --locked -p mdkg-xtask -- <command>`: see the
//! library's docs.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use mdkg_xtask::check::{self, CheckOptions, Failure};
use mdkg_xtask::ci_env;
use mdkg_xtask::machine::Flags;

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
                ..
            } => check::check(
                &root,
                &CheckOptions {
                    affected,
                    main,
                    flags: Flags { jobs, test_threads },
                },
            ),
            Command::Test { args } => check::test(&root, &args),
            Command::Machine => check::machine(),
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
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("{}", failure.message());
            ExitCode::from(failure.code())
        }
    }
}

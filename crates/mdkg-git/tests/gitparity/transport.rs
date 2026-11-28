//! Recorded replies at the Git command boundary. This keeps a fallback
//! discovery or config read available to the rest of a primitive.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Output};
use std::sync::OnceLock;

pub fn install() {
    mdkg_git::children::install_git_fixture(reply);
}

fn key(cmd: &Command, input: Option<&[u8]>) -> (String, Vec<u8>, PathBuf) {
    let scope = super::scrub::Home::current()
        .expect("scrubbed transport")
        .name();
    let root = super::corpus::get().root.clone();
    let mut request = Vec::new();
    for arg in cmd.get_args() {
        request.extend_from_slice(&normalize_arg(arg, &root));
        request.push(0);
    }
    for (key, value) in cmd.get_envs() {
        if matches!(
            key.to_str(),
            Some(
                "GIT_DIR"
                    | "GIT_WORK_TREE"
                    | "GIT_COMMON_DIR"
                    | "GIT_INDEX_FILE"
                    | "GIT_CONFIG"
                    | "GIT_CONFIG_GLOBAL"
                    | "GIT_CONFIG_SYSTEM"
                    | "GIT_REF_PARANOIA"
                    | "GIT_CONFIG_COUNT"
            )
        ) && let Some(value) = value
        {
            request.extend_from_slice(key.as_bytes());
            request.push(b'=');
            request.extend_from_slice(&normalize_arg(value, &root));
            request.push(0);
        }
    }
    if let Some(input) = input {
        request.push(0);
        request.extend_from_slice(input);
    }
    (scope.to_owned(), request, root)
}

fn normalize_arg(arg: &OsStr, root: &std::path::Path) -> Vec<u8> {
    let arg = arg.as_bytes();
    let text = replace(arg, root.as_os_str().as_bytes(), b"<corpus>");
    let Some((start, rest)) = split(&text, b"<corpus>/scratch/") else {
        return text;
    };
    let (name, path) = split(rest, b"/").unwrap_or((rest, b""));
    let Some((pid, name)) = split(name, b"-") else {
        return text;
    };
    let Some(end) = name.iter().rposition(|b| *b == b'-') else {
        return text;
    };
    if !pid.iter().all(u8::is_ascii_digit) || !name[end + 1..].iter().all(u8::is_ascii_digit) {
        return text;
    }
    let mut out = Vec::new();
    out.extend_from_slice(start);
    out.extend_from_slice(b"<corpus>/scratch/");
    out.extend_from_slice(&name[..end]);
    if !path.is_empty() {
        out.push(b'/');
        out.extend_from_slice(path);
    }
    out
}

fn split<'a>(bytes: &'a [u8], word: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = bytes
        .windows(word.len())
        .position(|candidate| candidate == word)?;
    Some((&bytes[..at], &bytes[at + word.len()..]))
}

fn replace(bytes: &[u8], word: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while let Some((start, end)) = split(rest, word) {
        out.extend_from_slice(start);
        out.extend_from_slice(to);
        rest = end;
    }
    out.extend_from_slice(rest);
    out
}

fn checkout(cmd: &Command) -> &[u8] {
    let folder = cmd
        .get_args()
        .skip_while(|arg| *arg != "-C")
        .nth(1)
        .expect("command checkout");
    folder.as_bytes()
}

type Request = (String, Vec<u8>);

fn reply(cmd: &Command, input: Option<&[u8]>) -> io::Result<Output> {
    let args: Vec<_> = cmd.get_args().collect();
    if args.ends_with(&[OsStr::new("cat-file"), OsStr::new("--batch-command")]) {
        let root = super::corpus::get().root.join("reftable");
        assert_eq!(
            checkout(cmd),
            root.as_os_str().as_bytes(),
            "recorded batch checkout"
        );
        let request = input.expect("cat-file request");
        return Ok(Output {
            status: ExitStatus::from_raw(0),
            stdout: batch_reply(request),
            stderr: Vec::new(),
        });
    }
    static REPLIES: OnceLock<BTreeMap<Request, Output>> = OnceLock::new();
    let replies = REPLIES.get_or_init(|| {
        let mut replies = BTreeMap::new();
        for line in include_str!("fixtures/transport.tsv").lines() {
            let fields: Vec<_> = line.split('\t').collect();
            let [scope, key, status, stdout, stderr, "."] = fields[..] else {
                panic!("invalid transport row: {line}");
            };
            let decode = super::inputs::hex_bytes;
            let key = (scope.to_owned(), decode(key));
            let status = ExitStatus::from_raw(status.parse::<i32>().expect("Git exit code") << 8);
            let response = Output {
                status,
                stdout: decode(stdout),
                stderr: decode(stderr),
            };
            assert!(
                replies.insert(key, response).is_none(),
                "duplicate transport request"
            );
        }
        replies
    });
    let (scope, request, root) = key(cmd, input);
    let output = replies.get(&(scope, request)).unwrap_or_else(|| {
        panic!("no recorded transport reply for {:?}", cmd.get_args());
    });
    let restore = |bytes: &[u8]| {
        let bytes = replace(bytes, b"<corpus>", root.as_os_str().as_bytes());
        replace(&bytes, b"<checkout>", checkout(cmd))
    };
    Ok(Output {
        status: output.status,
        stdout: restore(&output.stdout),
        stderr: restore(&output.stderr),
    })
}

fn batch_reply(request: &[u8]) -> Vec<u8> {
    static REPLIES: OnceLock<BTreeMap<Vec<u8>, Vec<u8>>> = OnceLock::new();
    let replies = REPLIES.get_or_init(|| {
        let mut replies = BTreeMap::new();
        for line in include_str!("fixtures/batch.tsv").lines() {
            let fields: Vec<_> = line.split('\t').collect();
            let [request, stdout, "."] = fields[..] else {
                panic!("invalid batch fixture row: {line}");
            };
            let hex = super::inputs::hex_bytes;
            assert!(
                replies.insert(hex(request), hex(stdout)).is_none(),
                "duplicate batch request"
            );
        }
        replies
    });
    replies
        .get(request)
        .unwrap_or_else(|| {
            panic!(
                "no recorded batch reply for {:?}",
                super::probe::lossless(request)
            )
        })
        .clone()
}

//! Admission for an operator-enrolled stdio peer.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use mdkg_format::settings::{Input, Layer, MAX_BYTES, Origin};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::Line;
use crate::config::CallerEnv;

pub const FEATURES: [&str; 3] = ["peer_v1", "watch_lease_v1", "disk_full_v1"];
pub const PEER_V1_MAX_VERBS: [&str; 5] = [
    "coordination.status",
    "msg.send",
    "msg.wait",
    "msg.ack",
    "msg.inbox",
];

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct PeerStatus {
    pub name: String,
    pub graph_id: String,
    pub actor: String,
    pub mailbox: String,
    pub verbs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerEntry {
    graph_id: String,
    root: Option<PathBuf>,
    actor: String,
    mailbox: Option<String>,
    verbs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Map {
    schema: String,
    #[serde(default = "default_reserve")]
    min_free_bytes: u64,
    peers: BTreeMap<String, PeerEntry>,
}

fn default_reserve() -> u64 {
    16_777_216
}
fn invalid(reason: impl std::fmt::Display) -> GraphError {
    GraphError::failure(
        Code::ConfigInvalid,
        format!("invalid peer configuration: {reason}"),
    )
}
fn unreadable(reason: impl std::fmt::Display) -> GraphError {
    GraphError::failure(
        Code::ConfigUnreadable,
        format!("cannot inspect peer configuration: {reason}"),
    )
}
fn denied() -> GraphError {
    GraphError::usage(
        Code::ApiActorNotAllowed,
        "this peer binding does not authorize the actor or mailbox",
    )
}
fn unknown() -> GraphError {
    GraphError::not_found(
        Code::ApiGraphUnknown,
        "the committed graph does not match the peer binding",
    )
}
pub(super) fn valid_owner(s: &str) -> bool {
    mdkg_format::Uuid7::parse(s).is_ok_and(|id| id.version() == 7)
}

pub fn check_peer_name(name: &str) -> Result<(), GraphError> {
    if !name.starts_with('-')
        && mdkg_format::actor::is_name(name, 64, |c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
        })
    {
        Ok(())
    } else {
        Err(invalid("invalid peer name"))
    }
}

impl Map {
    fn parse(path: &Path, bytes: &[u8]) -> Result<Self, GraphError> {
        let input = Input::parse(Origin::file(Layer::User, path), bytes).map_err(invalid)?;
        let map: Self = serde_json::from_value(input.value).map_err(invalid)?;
        if map.schema != "mdkg.peers.v1" {
            return Err(invalid("unsupported schema"));
        }
        for (name, p) in &map.peers {
            check_peer_name(name)?;
            if !uuid::Uuid::parse_str(&p.graph_id).is_ok_and(|id| id.to_string() == p.graph_id)
                || p.root.as_ref().is_some_and(|r| !r.is_absolute())
                || mdkg_format::actor::check_actor(&p.actor).is_err()
                || mdkg_session::orchestration::agent::check_name(&p.actor).is_err()
                || mdkg_format::actor::has_person_prefix(&p.actor)
                || mdkg_ops::is_reserved(&p.actor)
                || p.mailbox.as_ref().is_some_and(|m| m != &p.actor)
                || !p.verbs.iter().any(|v| v == "coordination.status")
                || !p
                    .verbs
                    .iter()
                    .all(|v| PEER_V1_MAX_VERBS.contains(&v.as_str()))
                || p.verbs.iter().collect::<BTreeSet<_>>().len() != p.verbs.len()
            {
                return Err(invalid(format!("invalid enrollment for {name}")));
            }
        }
        Ok(map)
    }
}

fn map_path(env: &CallerEnv) -> Result<PathBuf, GraphError> {
    let base = match env
        .xdg_config_home
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        Some(path) => path.clone(),
        None => env
            .home
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| unreadable("missing configuration home"))?
            .join(".config"),
    };
    if !base.is_absolute() {
        return Err(invalid("configuration home must be absolute"));
    }
    Ok(base.join("mdkg/peers.json"))
}

fn outside_git(dir: &OwnedFd) -> Result<(), GraphError> {
    let exists = |name: &str| match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(unreadable(e)),
    };
    if exists(".git")? || (exists("objects")? && exists("refs")? && exists("HEAD")?) {
        return Err(unreadable("configuration home is inside a Git repository"));
    }
    Ok(())
}

fn verify(dirs: &[OwnedFd], names: &[&OsStr]) -> Result<(), GraphError> {
    for (pair, name) in dirs.windows(2).zip(names) {
        let named = fs::statat(&pair[0], *name, AtFlags::SYMLINK_NOFOLLOW).map_err(unreadable)?;
        let held = fs::fstat(&pair[1]).map_err(unreadable)?;
        if (named.st_dev, named.st_ino) != (held.st_dev, held.st_ino) {
            return Err(unreadable("configuration path changed"));
        }
    }
    Ok(())
}

fn read_map(path: &Path) -> Result<Option<Map>, GraphError> {
    let root = fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(unreadable)?;
    walk(root, path.strip_prefix("/").map_err(invalid)?)
}

fn walk(root: OwnedFd, path: &Path) -> Result<Option<Map>, GraphError> {
    let names: Vec<_> = path
        .components()
        .map(|c| match c {
            Component::Normal(name) => Ok(name),
            _ => Err(invalid("invalid component in configuration path")),
        })
        .collect::<Result<_, _>>()?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dirs = vec![root];
    for (i, name) in names.iter().enumerate() {
        let parent = &dirs[i];
        outside_git(parent)?;
        let leaf = i + 1 == names.len();
        let kind = if leaf {
            OFlags::NONBLOCK
        } else {
            OFlags::DIRECTORY
        };
        let fd = match fs::openat(parent, *name, flags | kind, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                verify(&dirs, &names)?;
                return Ok(None);
            }
            Err(e) => return Err(unreadable(e)),
        };
        if i + 2 >= names.len() {
            let st = fs::fstat(&fd).map_err(unreadable)?;
            if st.st_uid != rustix::process::getuid().as_raw() || st.st_mode & 0o022 != 0 {
                return Err(unreadable(
                    "peer map and directory must be owned by this user and writable only by the owner",
                ));
            }
            if leaf
                && (FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
                    || u64::try_from(st.st_size).unwrap_or(u64::MAX) > MAX_BYTES)
            {
                return Err(unreadable(
                    "peer map must be a regular file of at most 1 MiB",
                ));
            }
        }
        dirs.push(fd);
    }
    verify(&dirs, &names)?;
    let file = std::fs::File::from(
        rustix::io::dup(dirs.last().ok_or_else(|| unreadable("missing file"))?)
            .map_err(unreadable)?,
    );
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    verify(&dirs, &names)?;
    Map::parse(path, &bytes).map(Some)
}

#[derive(Debug)]
pub struct BoundPeer {
    pub status: PeerStatus,
    pub min_free_bytes: u64,
}

fn authority(
    root: &Path,
) -> Result<Option<mdkg_session::orchestration::AuthorityGraph>, GraphError> {
    mdkg_git::fresh_reads();
    mdkg_session::orchestration::authority_graph_checked(root).map_err(crate::agents::run_error)
}

/// Resolve admission before any request can open the store.
pub fn bind(
    root: &Path,
    gate: Option<&crate::graph_ref::Authority>,
    name: Option<&str>,
    env: &CallerEnv,
) -> Result<(String, Option<BoundPeer>), GraphError> {
    if let Some(name) = name {
        check_peer_name(name)?;
    }
    if let Some(g) = gate {
        crate::serve::ref_mode_root(root, &g.graph_id)?;
    }
    let map = read_map(&map_path(env)?)?;
    bind_enrollment(root, gate, name, map)
}

fn bind_enrollment(
    root: &Path,
    gate: Option<&crate::graph_ref::Authority>,
    name: Option<&str>,
    map: Option<Map>,
) -> Result<(String, Option<BoundPeer>), GraphError> {
    let committed = match gate {
        Some(g) => Some(g.graph_id.clone()),
        None => authority(root)?.map(|ag| ag.authority.graph_id),
    };
    let graph = match committed {
        Some(id) => {
            if gate.is_none()
                && mdkg_graph::config::load(root)?
                    .graph_id
                    .is_some_and(|g| g.to_string() != id)
            {
                return Err(GraphError::conflict(
                    Code::GraphIdentityMismatch,
                    "working and committed graph identities differ",
                ));
            }
            id
        }
        None if map.is_none() && name.is_none() => crate::serve::graph_id(root, None)?,
        None => return Err(unknown()),
    };
    let Some(mut map) = map else {
        return if name.is_none() {
            Ok((graph, None))
        } else {
            Err(invalid("no peer map"))
        };
    };
    let Some(name) = name else {
        let common = crate::serve::common_dir(root)?;
        for p in map.peers.values() {
            if p.graph_id == graph {
                return Err(denied());
            }
            if let Some(path) = &p.root
                && crate::serve::common_dir(path)? == common
            {
                return Err(denied());
            }
        }
        return Ok((graph, None));
    };
    let entry = map
        .peers
        .remove(name)
        .ok_or_else(|| invalid("unknown peer name"))?;
    if entry.graph_id != graph {
        return Err(unknown());
    }
    if let Some(path) = entry.root
        && std::fs::canonicalize(path).map_err(unreadable)?
            != std::fs::canonicalize(root).map_err(unreadable)?
    {
        return Err(unknown());
    }
    let status = PeerStatus {
        name: name.to_owned(),
        graph_id: entry.graph_id,
        mailbox: entry.actor.clone(),
        actor: entry.actor,
        verbs: entry.verbs,
    };
    Ok((
        graph,
        Some(BoundPeer {
            status,
            min_free_bytes: map.min_free_bytes,
        }),
    ))
}

impl BoundPeer {
    fn check_definition(&self, root: &Path) -> Result<(), GraphError> {
        let ag = authority(root)?.ok_or_else(unknown)?;
        if ag.authority.graph_id != self.status.graph_id {
            return Err(unknown());
        }
        let dir = Path::new(&ag.graph_root)
            .join(&ag.dir)
            .join("agents")
            .join(format!("{}.json", self.status.actor));
        let repo = mdkg_git::source::SourceRepo::at_checkout_root(&ag.top).map_err(unreadable)?;
        let bytes = repo
            .read_regular_file(
                &ag.authority.commit,
                dir.to_str().ok_or_else(denied)?,
                MAX_BYTES,
            )
            .map_err(unreadable)?
            .ok_or_else(denied)?;
        let value = Input::parse(Origin::file(Layer::Project, dir), &bytes)
            .map_err(invalid)?
            .value;
        crate::agents::definition::Definition::split(&self.status.actor, &value)?;
        Ok(())
    }

    pub fn admit(&self, root: &Path, req: &mut Line) -> Result<Option<Diagnostic>, GraphError> {
        self.check_definition(root)?;
        let pure = self.constrain(req)?;
        req.read_only |= pure;
        if (!pure || req.op == "coordination.status")
            && self.min_free_bytes > 0
            && crate::store::available_bytes(root)? < self.min_free_bytes
        {
            let e = crate::store::disk_full();
            if pure {
                return Ok(Some(Diagnostic::warning(e.code(), e.diagnostic.message)));
            }
            return Err(e);
        }
        Ok(None)
    }

    fn constrain(&self, req: &mut Line) -> Result<bool, GraphError> {
        let p = &self.status;
        if !p.verbs.contains(&req.op) {
            return Err(GraphError::usage(
                Code::RemoteUnsupported,
                "operation is outside the peer verb list",
            ));
        }
        if req.actor.as_ref() != Some(&p.actor) {
            return Err(denied());
        }
        if !req.body.is_object() {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "expected an object request",
            ));
        }
        if matches!(req.op.as_str(), "msg.ack" | "msg.wait" | "msg.inbox") {
            let mailbox = &req.body["mailbox"];
            if !mailbox.is_null() && mailbox.as_str() != Some(&p.mailbox) {
                return Err(denied());
            }
            req.body["mailbox"] = p.mailbox.clone().into();
        }
        let bad =
            |e: serde_json::Error| GraphError::usage(Code::UsageInvalidArguments, e.to_string());
        match req.op.as_str() {
            "coordination.status" => {
                req.body["no_observe"] = true.into();
                Ok(true)
            }
            "msg.inbox" => {
                let r: crate::mail::reads::InboxRequest =
                    serde_json::from_value(req.body.clone()).map_err(bad)?;
                Ok(r.no_mark && r.mark_shown.is_empty() && !r.lease_requests)
            }
            "msg.wait" => {
                let r: crate::mail::reads::WaitRequest =
                    serde_json::from_value(req.body.clone()).map_err(bad)?;
                if r.watch.is_some() && req.watch_owner.as_ref().is_some_and(|s| !valid_owner(s)) {
                    return Err(GraphError::usage(
                        Code::UsageInvalidArguments,
                        "watch_owner must be a lowercase UUIDv7",
                    ));
                }
                req.body["timeout"] = wait_seconds(&r).into();
                Ok(r.watch.is_none() && r.no_mark && !r.done)
            }
            _ => Ok(false),
        }
    }
}

pub(super) fn wait_seconds(r: &crate::mail::reads::WaitRequest) -> u64 {
    if r.done {
        0
    } else {
        r.timeout.unwrap_or(120).min(120)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::unix::fs::{PermissionsExt, symlink};
    const GRAPH: &str = "0192f3a0-0000-7000-8000-00000000a001";
    fn enrollment() -> Value {
        json!({"schema":"mdkg.peers.v1","peers":{"mac":{"graph_id":GRAPH,"actor":"lane","verbs":PEER_V1_MAX_VERBS}}})
    }

    #[test]
    fn trusted_configuration_walk_distinguishes_absence_from_links_and_git() {
        let root = std::env::temp_dir().join(format!("peer-config-{}", mdkg_format::Uuid7::now()));
        let base = root.join(".config");
        let dir = base.join("mdkg");
        let path = dir.join("peers.json");
        std::fs::create_dir(&root).unwrap();
        let read = || {
            let fd = std::fs::File::open(&root).unwrap();
            walk(fd.into(), path.strip_prefix(&root).unwrap())
        };
        assert!(read().unwrap().is_none());
        std::fs::create_dir(&base).unwrap();
        assert!(read().unwrap().is_none());
        std::fs::create_dir(&dir).unwrap();
        assert!(read().unwrap().is_none());
        std::fs::write(&path, enrollment().to_string()).unwrap();
        assert!(read().unwrap().is_some());
        for node in [&dir, &path] {
            let perms = std::fs::metadata(node).unwrap().permissions();
            std::fs::set_permissions(node, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert_eq!(read().err().unwrap().code(), Code::ConfigUnreadable);
            std::fs::set_permissions(node, perms).unwrap();
        }
        std::fs::remove_file(&path).unwrap();
        symlink("missing", &path).unwrap();
        assert_eq!(read().err().unwrap().code(), Code::ConfigUnreadable);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&base, root.join("physical")).unwrap();
        symlink("physical", &base).unwrap();
        assert_eq!(read().err().unwrap().code(), Code::ConfigUnreadable);
        std::fs::remove_dir_all(root.join("physical")).unwrap();
        assert_eq!(read().err().unwrap().code(), Code::ConfigUnreadable);
        std::fs::remove_file(&base).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(read().err().unwrap().code(), Code::ConfigUnreadable);
        std::fs::remove_dir_all(root).unwrap();
        let env = CallerEnv {
            home: Some("/home/test".into()),
            xdg_config_home: Some("relative".into()),
            ..Default::default()
        };
        assert_eq!(map_path(&env).unwrap_err().code(), Code::ConfigInvalid);
    }

    #[test]
    fn enrollment_uses_committed_identity_and_protects_the_common_store() {
        let repo = super::super::tests::Repo::new("enrollment");
        let root = repo.root();
        let git = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        };
        let map = || {
            let mut value = enrollment();
            value["peers"]["mac"]["root"] = json!(root);
            Some(Map::parse(Path::new("peers.json"), value.to_string().as_bytes()).unwrap())
        };
        assert!(bind_enrollment(root, None, None, None).is_ok());
        assert_eq!(
            bind_enrollment(root, None, Some("mac"), map())
                .unwrap_err()
                .code(),
            Code::ApiGraphUnknown
        );
        git(&["add", ".mdkg"]);
        git(&["commit", "-qm", "graph"]);
        let missing = bind_enrollment(root, None, Some("mac"), None).unwrap_err();
        assert_eq!(missing.code(), Code::ConfigInvalid);
        assert!(missing.diagnostic.message.contains("no peer map"));
        let (_, mac) = bind_enrollment(root, None, Some("mac"), map()).unwrap();
        assert_eq!(mac.unwrap().status.mailbox, "lane");
        assert_eq!(
            bind_enrollment(root, None, None, map()).unwrap_err().code(),
            Code::ApiActorNotAllowed
        );
        let sibling = root.join("sibling");
        std::fs::create_dir_all(sibling.join(".mdkg")).unwrap();
        let config = root.join(".mdkg/config.json");
        let other = std::fs::read_to_string(&config)
            .unwrap()
            .replace(GRAPH, "0192f3a0-0000-7000-8000-00000000a002");
        std::fs::write(sibling.join(".mdkg/config.json"), &other).unwrap();
        git(&["add", "sibling"]);
        git(&["commit", "-qm", "sibling"]);
        assert_eq!(
            bind_enrollment(&sibling, None, None, map())
                .unwrap_err()
                .code(),
            Code::ApiActorNotAllowed
        );
        std::fs::write(config, &other).unwrap();
        for name in [None, Some("mac")] {
            assert_eq!(
                bind_enrollment(root, None, name, map()).unwrap_err().code(),
                Code::GraphIdentityMismatch
            );
        }
    }

    #[test]
    fn enrollment_and_verb_limits() {
        let path = Path::new("peers.json");
        for (key, bad) in [
            ("actor", json!("launcher:x")),
            ("actor", json!("human:x")),
            ("mailbox", json!("other")),
            ("root", json!("relative")),
            ("verbs", json!(["msg.wait"])),
            (
                "verbs",
                json!(["coordination.status", "coordination.status"]),
            ),
            ("verbs", json!(["coordination.status", "lease.claim"])),
            ("extra", json!(true)),
        ] {
            let mut v = enrollment();
            v["peers"]["mac"][key] = bad;
            assert!(Map::parse(path, v.to_string().as_bytes()).is_err());
        }
        for name in ["", "-p", "UP", "a/b", &"x".repeat(65)] {
            assert!(check_peer_name(name).is_err());
        }
        assert!(Map::parse(path, br#"{"schema":"mdkg.peers.v1","peers":{},"peers":{}}"#).is_err());
        let peer = BoundPeer {
            status: PeerStatus {
                name: "mac".into(),
                graph_id: GRAPH.into(),
                actor: "lane".into(),
                mailbox: "lane".into(),
                verbs: PEER_V1_MAX_VERBS.map(str::to_owned).to_vec(),
            },
            min_free_bytes: 0,
        };
        let request = |op, body| {
            serde_json::from_value::<Line>(
                json!({"v":1,"id":"r","graph":GRAPH,"op":op,"actor":"lane","body":body}),
            )
            .unwrap()
        };
        for op in ["msg.wait", "msg.inbox", "msg.ack"] {
            for body in [json!({}), json!({"mailbox":null})] {
                let mut req = request(op, body);
                peer.constrain(&mut req).unwrap();
                assert_eq!(req.body["mailbox"], "lane");
            }
            assert_eq!(
                peer.constrain(&mut request(op, json!({"mailbox":"role:r"})))
                    .unwrap_err()
                    .code(),
                Code::ApiActorNotAllowed
            );
        }
        for timeout in [json!(180), json!("180"), Value::Null] {
            let mut req = request("msg.wait", json!({"timeout":timeout,"no_mark":"true"}));
            assert!(peer.constrain(&mut req).unwrap());
            assert_eq!(req.body["timeout"], 120);
        }
        for (op, body) in [
            ("msg.wait", json!({"watch":"w","no_mark":true})),
            ("msg.inbox", json!({"no_mark":true,"lease_requests":true})),
            ("msg.inbox", json!({"no_mark":true,"mark_shown":["1"]})),
        ] {
            assert!(!peer.constrain(&mut request(op, body)).unwrap());
        }
        for actor in [None, Some(""), Some("other")] {
            let mut req = request("coordination.status", json!({}));
            req.actor = actor.map(str::to_owned);
            assert_eq!(
                peer.constrain(&mut req).unwrap_err().code(),
                Code::ApiActorNotAllowed
            );
        }
        assert_eq!(
            peer.constrain(&mut request("lease.claim", json!({})))
                .unwrap_err()
                .code(),
            Code::RemoteUnsupported
        );
    }
}

//! Input manifest and durable recovery receipt. The journal records stable node
//! and message request keys before the first checkpoint is created.
use super::*;
use mdkg_lock::TestLock;
use serde::de::DeserializeOwned;
use std::collections::BTreeSet;
use std::io::ErrorKind;

#[derive(Serialize)]
pub(super) struct Summary {
    pub title: String,
    pub body: String,
}

pub(super) struct Plan {
    pub destinations: Vec<Destination>,
    pub summaries: Vec<Summary>,
    pub recipient: String,
    pub limit: usize,
    actor: String,
    roleless: bool,
    fingerprint: String,
    first_jobs: String,
    notes: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Pin {
    pub checkpoint: String,
    pub request_id: String,
    pub recipient: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Row {
    pub result: RepositoryResult,
    pub node_key: String,
    pub mail_key: String,
    pub released: bool,
}

impl Row {
    pub fn checkpoint(&self) -> Result<&str, GraphError> {
        self.result
            .checkpoint
            .as_deref()
            .ok_or_else(|| invalid("incomplete checkpoint receipt"))
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    pub id: String,
    fingerprint: String,
    recipient: String,
    pub rows: Vec<Row>,
    pub note: PathBuf,
    // Retries compare the start note byte for byte. Older notes used the
    // published program name regardless of the executable that wrote them.
    program: Option<String>,
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, GraphError> {
    match fs::read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // An absent path and an existing dangling symlink both return
            // NotFound. Check the closest existing entry, including parents.
            for entry in path.ancestors() {
                match fs::symlink_metadata(entry) {
                    Ok(metadata) => {
                        if metadata.is_symlink() {
                            fs::metadata(entry).map_err(|e| read_error(path, e))?;
                        }
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(read_error(path, e)),
                }
            }
            Ok(None)
        }
        Err(e) => Err(read_error(path, e)),
        Ok(data) => serde_json::from_slice(&data)
            .map(Some)
            .map_err(|e| read_error(path, e)),
    }
}

pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<(), GraphError> {
    crate::record::edits::atomic_write(path, bytes).map_err(|e| io(path, e))
}

pub(super) fn sync_directory(path: &Path) -> Result<(), GraphError> {
    mdkg_format::fs::sync_dir_on_unix(path).map_err(|e| io(path, e))
}

pub(super) fn same_or_new(path: &Path, bytes: &[u8]) -> Result<(), GraphError> {
    match fs::read(path) {
        Ok(found) if found == bytes => Ok(()),
        Ok(_) => Err(io(path, "saved handover content differs")),
        Err(e) if e.kind() == ErrorKind::NotFound => write(path, bytes),
        Err(e) => Err(io(path, e)),
    }
}

pub(super) fn check_id(id: &str) -> Result<(), GraphError> {
    if id.len() > 128
        || !id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b':'))
    {
        return Err(invalid("invalid handover request ID"));
    }
    Ok(())
}

fn directory(path: PathBuf) -> Result<PathBuf, GraphError> {
    let path = fs::canonicalize(&path).map_err(|e| read_error(&path, e))?;
    if !path.is_dir() {
        return Err(io(&path, "expected a directory"));
    }
    Ok(path)
}

fn placeholder(text: &str) -> bool {
    text.split('{')
        .skip(1)
        .filter_map(|s| s.split_once('}'))
        .any(|(key, _)| {
            key.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
}

impl Plan {
    pub fn read(
        call: &Call,
        req: &HandoverRequest,
        actor: &str,
        limit: usize,
    ) -> Result<Self, GraphError> {
        let notes = directory(call.caller_path(&req.notes)?)?;
        rustix::fs::accessat(
            rustix::fs::CWD,
            &notes,
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
            rustix::fs::AtFlags::EACCESS,
        )
        .map_err(|e| io(&notes, e))?;
        let source = directory(call.caller_path(&req.summary_dir)?)?;
        let jobs = source.join("next.md");
        let first_jobs = match fs::read_to_string(&jobs) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => return Err(read_error(&jobs, e)),
        };
        if placeholder(&first_jobs) {
            return Err(io(&jobs, "unresolved {KEY} placeholder"));
        }
        let mut paths: Vec<PathBuf> = req
            .repo
            .iter()
            .map(|p| call.caller_path(p))
            .collect::<Result<_, _>>()?;
        if paths.is_empty() {
            paths.push(call.top().into());
        }
        let mut names = BTreeSet::new();
        let mut destinations = Vec::new();
        let mut summaries = Vec::new();
        for path in paths {
            let d = Destination::open(&path)?;
            if !names.insert(d.name.clone()) {
                return Err(io(
                    &path,
                    format!("ambiguous repository basename {}", d.name),
                ));
            }
            let file = source.join(format!("{}.md", d.name));
            let text = fs::read_to_string(&file).map_err(|e| read_error(&file, e))?;
            let (first, body) = text.split_once('\n').unwrap_or((&text, ""));
            let title = first
                .strip_prefix("# ")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| io(&file, "summary must start with # <title>"))?;
            if placeholder(&text) {
                return Err(io(&file, "unresolved {KEY} placeholder"));
            }
            if crate::credentials::looks_secret(&text) {
                return Err(io(&file, "summary contains a credential"));
            }
            summaries.push(Summary {
                title: title.into(),
                body: body.into(),
            });
            destinations.push(d);
        }
        let roots: Vec<_> = destinations.iter().map(|d| &d.repo).collect();
        let inputs = serde_json::to_vec(&(
            actor,
            &req.to,
            req.roleless,
            limit,
            &source,
            &notes,
            &roots,
            &summaries,
            &first_jobs,
        ))
        .map_err(|e| io(&source, e))?;
        Ok(Self {
            destinations,
            summaries,
            recipient: req.to.clone(),
            actor: actor.into(),
            limit,
            notes,
            first_jobs,
            roleless: req.roleless,
            fingerprint: digest(&inputs),
        })
    }

    pub fn preflight(
        &self,
        call: &Call,
        ledger: &Path,
        id: &str,
        progress: &mut Option<HandoverData>,
    ) -> Result<Journal, GraphError> {
        let mut saved: Option<Journal> = read(ledger)?;
        if let Some(j) = &saved
            && (j.fingerprint != self.fingerprint || j.rows.len() != self.destinations.len())
        {
            return Err(invalid(format!("changed inputs for handover request {id}")));
        }
        if let Some(saved) = &saved {
            *progress = Some(saved.report(false));
        }
        // The request ID belongs to the originating coordinator. Distinct
        // origins can use the same ID concurrently in a shared notes folder.
        let origin = ledger
            .parent()
            .ok_or_else(|| invalid("invalid journal path"))?;
        let origin_key = Digest::of_bytes(origin.as_os_str().as_encoded_bytes());
        let note = self
            .notes
            .join(format!("handover-{id}-{}", &origin_key.hex()[..16]))
            .join("start.md");
        if saved.is_none() && note.parent().is_some_and(Path::exists) {
            return Err(io(&note, "handover output directory already exists"));
        }
        let mut rows = Vec::new();
        for (i, d) in self.destinations.iter().enumerate() {
            if let Some(row) = saved.as_mut().map(|j| &mut j.rows[i]) {
                if row.released || row.result.message_id.is_some() {
                    continue;
                }
                // Mail and the journal have separate durability boundaries.
                if row.result.pin.is_some()
                    && d.with_call(call, Access::Read, |c| {
                        d.delivery_exists(c, &self.recipient, row)
                    })?
                {
                    row.result.message_id = Some(row.mail_key.clone());
                    continue;
                }
            }
            let prev = d.pin()?;
            let prior = prev.as_ref().map(|p| p.checkpoint.clone());
            let old = saved.as_ref().map(|j| &j.rows[i]);
            let lease = d
                .with_call(call, Access::Read, |c| {
                    d.validate_checkout()?;
                    if let Some(pin) = &prev {
                        render::check_pin(c, &pin.checkpoint)?;
                        d.read_snapshot(&pin.checkpoint)?;
                    }
                    let lease = d.validate(c, &self.recipient, self.roleless, old)?;
                    let config = c.graph_config()?;
                    if config.format != mdkg_format::node::FormatVersion::V07 {
                        return Err(invalid(
                            "recoverable handover checkpoints require a format 0.7 graph",
                        ));
                    }
                    crate::record::create::check_body(&config, &self.summaries[i].body)?;
                    // Every repository's commit must be possible before the
                    // first checkpoint or pin of the batch is written.
                    if old.is_none_or(|row| row.result.checkpoint.is_none()) {
                        d.check_committer(c, &config)?;
                    }
                    Ok(lease)
                })
                .map_err(|mut e| {
                    e.diagnostic.path = Some(d.repo.display().to_string());
                    e
                })?;
            if let Some(row) = old {
                if prior != row.result.prior_pin && prior != row.result.checkpoint {
                    return Err(io(&d.repo, "another handover replaced the pin"));
                }
            } else {
                rows.push(Row {
                    result: RepositoryResult {
                        repo: d.repo.clone(),
                        title: self.summaries[i].title.clone(),
                        prior_pin: prior,
                        role_lease: lease,
                        checkpoint: None,
                        pin: None,
                        message_id: None,
                        release: if self.roleless {
                            "not applicable"
                        } else {
                            "pending"
                        }
                        .into(),
                    },
                    node_key: mdkg_format::Uuid7::now().to_string(),
                    mail_key: crate::mail::mint_id(call.now_ms()),
                    released: false,
                });
            }
        }
        Ok(saved.unwrap_or_else(|| Journal {
            id: id.into(),
            rows,
            recipient: self.recipient.clone(),
            note,
            program: Some(mdkg_format::program::name().to_owned()),
            fingerprint: self.fingerprint.clone(),
        }))
    }

    pub fn check_live(&self, call: &Call, d: &Destination, row: &Row) -> Result<(), GraphError> {
        d.with_call(call, Access::Read, |c| {
            d.validate(c, &self.recipient, self.roleless, Some(row))
                .map(drop)
        })
    }

    pub fn start_note(&self, j: &Journal) -> Result<String, GraphError> {
        let program = j
            .program
            .as_deref()
            .unwrap_or(mdkg_format::program::DEFAULT);
        let mut note = format!(
            "# Orchestrator handover {}\n\nFrom {} to {}\n",
            j.id, self.actor, self.recipient
        );
        for r in &j.rows {
            let path = r.result.repo.display();
            let shell = mdkg_format::shell::quote_posix(&path.to_string());
            note.push_str(&format!(
                "\n- {path} — {} ({})\n  `{program} --root {shell} orient --as={}`\n",
                r.result.title,
                r.checkpoint()?,
                self.recipient
            ));
            if !self.roleless {
                note.push_str(&format!(
                    "  `{program} --root {shell} claim role:orchestrator --as={}`\n",
                    self.recipient
                ));
            }
        }
        if !self.first_jobs.is_empty() {
            note.push_str("\n## First jobs\n\n");
            note.push_str(&self.first_jobs);
        }
        Ok(note)
    }
}

impl Journal {
    pub fn save(&self, path: &Path) -> Result<(), GraphError> {
        write(path, &serde_json::to_vec(self).map_err(|e| io(path, e))?)
    }
    pub fn report(&self, dry_run: bool) -> HandoverData {
        HandoverData {
            request_id: self.id.clone(),
            recipient: self.recipient.clone(),
            note: self.note.clone(),
            dry_run,
            repositories: self.rows.iter().map(|r| r.result.clone()).collect(),
        }
    }
}

// Acquire per-coordinator locks in a stable order for overlapping batches.
pub(super) fn lock_all(
    origin: &Destination,
    dests: &[Destination],
) -> Result<Vec<TestLock>, GraphError> {
    let dirs: BTreeSet<_> = std::iter::once(&origin.state)
        .chain(dests.iter().map(|d| &d.state))
        .collect();
    dirs.into_iter()
        .map(|dir| {
            let path = dir.join("handover.lock");
            mdkg_lock::take(&path, std::time::Duration::from_secs(5)).map_err(|e| io(&path, e))
        })
        .collect()
}

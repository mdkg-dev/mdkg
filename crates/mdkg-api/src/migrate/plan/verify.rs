use mdkg_format::Digest;
use serde_json::{Value, json};

use super::{Action, FileChange, Plan};

impl FileChange {
    /// Verifies that the in-memory payload bytes match the recorded `after`
    /// digest for writes, and that both `after` and `content` are absent for
    /// deletes.
    pub fn verify_content(&self) -> Result<Option<&[u8]>, String> {
        match self.action {
            Action::Write => {
                let expected = self
                    .after
                    .as_deref()
                    .ok_or_else(|| format!("is missing after digest for {}", self.path))?;
                let content = self
                    .content
                    .as_deref()
                    .ok_or_else(|| format!("is missing content for {}", self.path))?;
                let actual = Digest::of_bytes(content.as_bytes()).to_string();
                if actual != expected {
                    return Err(format!("has mismatched content digest for {}", self.path));
                }
                Ok(Some(content.as_bytes()))
            }
            Action::Delete => {
                if self.after.is_some() {
                    return Err(format!(
                        "has unexpected after digest for deleted {}",
                        self.path
                    ));
                }
                if self.content.is_some() {
                    return Err(format!("has unexpected content for deleted {}", self.path));
                }
                Ok(None)
            }
        }
    }
}

impl Plan {
    /// Verifies that every file change in `files` and `patch` has payload
    /// bytes whose recomputed SHA-256 digest matches its recorded `after`
    /// digest (and no payload or `after` digest on deletes).
    pub fn verify_contents(&self) -> Result<(), String> {
        for f in self.files.iter().chain(&self.patch) {
            f.verify_content()?;
        }
        Ok(())
    }

    /// The plan's hash: sha256 of its canonical JSON, with each file's new
    /// content included (recomputing `after` from payload bytes whenever
    /// content is present).
    pub fn hash(&self) -> String {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        // The summary omits contents; recompute `after` from loaded payload
        // bytes so the hash never trusts recorded digest metadata alone.
        if let Some(obj) = value.as_object_mut() {
            for (field, changes) in [("files", &self.files), ("patch", &self.patch)] {
                if let Some(items) = obj.get_mut(field).and_then(Value::as_array_mut) {
                    for (item, change) in items.iter_mut().zip(changes) {
                        if let (Some(map), Some(content)) =
                            (item.as_object_mut(), change.content.as_deref())
                        {
                            map.insert(
                                "after".into(),
                                Value::String(Digest::of_bytes(content.as_bytes()).to_string()),
                            );
                        }
                    }
                }
            }
            obj.insert("hash_of".into(), json!("mdkg-migrate-plan"));
        }
        Digest::of_record(&value)
            .unwrap_or_else(|_| Digest::of_bytes(value.to_string().as_bytes()))
            .to_string()
    }
}

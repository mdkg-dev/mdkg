//! Completed work templates for fixtures that create claimable nodes.

use std::fs;
use std::path::{Path, PathBuf};

/// Valid task prose for lifecycle fixtures that require an empty completion gate.
pub fn retired_task_body() -> String {
    include_str!("active-task.md").replacen("R7:", "R7 (retired):", 1)
}

/// Give work items created in this scratch graph a real body while keeping
/// the template's front matter and the fixture's normal `new` command.
/// The fixture keeps the example template's empty set of gated requirements.
pub fn claimable_work_template(root: &Path, kind: &str) -> PathBuf {
    let dir = root.join(".mdkg/templates/default");
    let path = dir.join(format!("{kind}.md"));
    let template = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => mdkg_graph::bundled::BUNDLED_DEFAULT
            .iter()
            .find(|(name, _)| *name == kind)
            .expect("bundled work template")
            .1
            .to_owned(),
        Err(e) => panic!("read {}: {e}", path.display()),
    };
    let (front, _) = template
        .split_once("\n---\n")
        .expect("template front matter");
    fs::create_dir_all(dir).expect("template directory");
    // These lifecycle fixtures exercise completion without an open entry gate.
    let task_sections = if kind == "task" {
        retired_task_body()
    } else {
        String::new()
    };
    fs::write(
        &path,
        format!("{front}\n---\n\n# Overview\n\nExercise a work item through the graph workflow.\n{task_sections}"),
    )
    .expect("write completed work template");
    path
}

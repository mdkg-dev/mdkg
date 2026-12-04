//! R7 (CREDTREE, xcheck.md §4.1): a consumer modeled on the public export
//! scanner calls only mdkg-api's public tree read on an export folder that
//! is no git checkout: the export's own exception list excuses its
//! detector file, a `.gitignore` hides nothing, a link is read as its own
//! text, and the limits are the consumer's own, sized to its exports.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use mdkg_api::credentials::exceptions;
use mdkg_api::credentials::tree::{Input, Limits, Root, scan};

/// A GitHub token, assembled so this file holds none.
fn token() -> String {
    concat!("gh", "p_").to_owned() + &"a1B2".repeat(9)
}

struct Export(PathBuf);

impl Export {
    fn new() -> Export {
        let base = std::env::temp_dir().join(format!("credtree-consumer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("export")).expect("the export folder");
        Export(base.canonicalize().expect("a real path").join("export"))
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        let parent = path.parent().expect("a parent folder");
        std::fs::create_dir_all(parent).expect("the parent folder");
        std::fs::write(&path, text).expect("the file");
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        if let Some(base) = self.0.parent() {
            let _ = std::fs::remove_dir_all(base);
        }
    }
}

/// The consumer's own scan: its export's root, named by the identity it
/// recorded, read whole within the limits it sizes for exports.
fn export_scan(export: &Path, id: (u64, u64)) -> Result<Vec<String>, String> {
    let limits = Limits {
        entries: 200_000,
        files: 200_000,
        total_bytes: 2 << 30,
        ..Limits::DEFAULT
    };
    let scanned = scan(Root { folder: export, id }, Input::Tree, &limits)
        .map_err(|refused| refused.to_string())?;
    let mut problems = scanned.problems;
    problems.sort();
    Ok(problems)
}

#[test]
fn an_export_scan_calls_only_the_public_tree_read() {
    let export = Export::new();
    export.write(
        exceptions::FILE,
        "[[exception]]\npath = \"src/detector.rs\"\npermanent = \"the detector's own patterns\"\n",
    );
    export.write(
        "src/detector.rs",
        &format!("const T: &str = \"{}\";\n", token()),
    );
    export.write(".gitignore", "*.log\n");
    export.write("logs/run.log", &format!("run {}\n", token()));
    export.write("README.md", "plain\n");
    std::os::unix::fs::symlink("README.md", export.0.join("readme-link")).unwrap();
    let meta = std::fs::symlink_metadata(&export.0).unwrap();
    let id = (meta.dev(), meta.ino());
    assert_eq!(
        export_scan(&export.0, id),
        Ok(vec!["logs/run.log:1: GitHub token".to_owned()])
    );

    // The detector's credential gone: its exception now excuses nothing.
    export.write("src/detector.rs", "const T: &str = \"\";\n");
    std::fs::remove_file(export.0.join("logs/run.log")).unwrap();
    assert_eq!(
        export_scan(&export.0, id),
        Ok(vec![format!(
            "{}: a stale exception, which excuses nothing: exception 1",
            exceptions::FILE
        )])
    );

    // A folder that isn't the export the consumer named is refused.
    let other = std::fs::symlink_metadata(export.0.parent().unwrap()).unwrap();
    let refused = export_scan(&export.0, (other.dev(), other.ino())).unwrap_err();
    assert!(refused.contains("the root moved"), "{refused}");
}

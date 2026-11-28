//! Checks that operations use the host's environment and clock inputs.

#[cfg(test)]
mod tests {
    /// The kernel reads no environment variable: a linked host's
    /// environment isn't the operation's input, so a pinned clock or a
    /// lease length comes from the caller. The two listed files predate
    /// this check and are the agents family's to remove.
    #[test]
    fn the_kernel_reads_no_environment_variables() {
        const PREDATING: &[&str] = &["agents/logs.rs", "agents/stop.rs"];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src.clone()];
        let mut found = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read src") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let rel = path.strip_prefix(&src).expect("under src");
                let rel = rel.to_string_lossy().replace('\\', "/");
                if PREDATING.contains(&rel.as_str()) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("read file");
                // Assembled, so this test doesn't find itself.
                let needles = [
                    concat!("env::", "var("),
                    concat!("env::", "var_os("),
                    concat!("env::", "vars("),
                ];
                for needle in needles {
                    if text.contains(needle) {
                        found.push(format!("{rel}: {needle}"));
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "environment reads in the kernel: {found:?}"
        );
    }
}

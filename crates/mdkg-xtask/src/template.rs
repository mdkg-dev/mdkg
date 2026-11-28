//! The graph's template root must select `mdkg`'s templates test (or
//! every test): a change to a template changes what `mdkg` writes.

use serde_json::Value;

/// Checks `.mdkg/config.json`'s affected rules for the template root's
/// coverage. A config with no `affected` section (a public tree) has
/// nothing to check.
pub fn coverage(config: &Value) -> Result<(), String> {
    let Some(affected) = config.get("affected") else {
        return Ok(());
    };
    let root = config
        .get("templates")
        .and_then(|t| t.get("root_path"))
        .and_then(Value::as_str)
        .unwrap_or(".mdkg/templates");
    let root = normal(root);
    let pattern = if root == "." {
        "**".to_owned()
    } else {
        format!("{root}/**")
    };
    let rules = affected
        .get("rules")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for rule in rules {
        let paths = rule
            .get("paths")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if !paths
            .iter()
            .any(|p| p.as_str() == Some(pattern.as_str()) || p.as_str() == Some("**"))
        {
            continue;
        }
        let select = rule.get("select");
        if select.and_then(Value::as_str) == Some("all") {
            return Ok(());
        }
        let Some(select) = select.filter(|s| s.is_object()) else {
            continue;
        };
        let whole = select
            .get("rust")
            .and_then(Value::as_array)
            .is_some_and(|r| r.iter().any(|p| p.as_str() == Some("mdkg")));
        let target = select
            .get("rust_targets")
            .and_then(Value::as_array)
            .is_some_and(|ts| {
                ts.iter().any(|t| {
                    t.get("package").and_then(Value::as_str) == Some("mdkg")
                        && t.get("test").and_then(Value::as_str) == Some("templates")
                })
            });
        if whole || target {
            return Ok(());
        }
    }
    Err("configured template root needs an explicit templates-test or full-coverage rule".into())
}

/// A relative path as a path normalizes it: no empty or `.` parts, `.`
/// when nothing is left.
fn normal(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_template_root_must_select_the_templates_test() {
        let mut config = json!({"templates": {"root_path": "docs/templates"}, "affected": {"rules": [
            {"paths": ["docs/templates/**"], "select": {"rust_targets": [{"package": "mdkg", "test": "templates"}]}}]}});
        coverage(&config).unwrap();
        config["templates"]["root_path"] = json!("other/templates");
        assert!(coverage(&config).is_err());
        // A whole-package selection of mdkg covers it too.
        config["affected"]["rules"][0] =
            json!({"paths": ["other/templates/**"], "select": {"rust": ["mdkg"]}});
        coverage(&config).unwrap();
        // No affected section: nothing to check.
        coverage(&json!({"templates": {"root_path": "x"}})).unwrap();
    }

    #[test]
    fn the_root_is_normalized_and_defaulted() {
        for (templates, pattern) in [
            (json!({"root_path": "."}), "**"),
            (json!({"root_path": "./"}), "**"),
            (json!({"root_path": null}), ".mdkg/templates/**"),
            (Value::Null, ".mdkg/templates/**"),
            (json!({"root_path": "docs/templates"}), "**"),
        ] {
            let config = json!({"templates": templates, "affected": {"rules": [
                {"paths": [pattern], "select": "all"}]}});
            coverage(&config).unwrap_or_else(|e| panic!("{templates}: {e}"));
        }
    }
}

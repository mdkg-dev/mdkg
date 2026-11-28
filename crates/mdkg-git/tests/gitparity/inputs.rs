//! Object names Git read from each recorded repository.

use super::corpus::Repo;

#[derive(Debug)]
pub struct Facts {
    pub head: Option<String>,
    pub parent: Option<String>,
    pub side: Option<String>,
    pub tree: Option<String>,
    pub blob: Option<String>,
    pub tag: Option<String>,
}

impl Facts {
    pub fn input(repo: &Repo, spec: &str) -> Option<String> {
        super::fixtures::input(repo.name, spec).map(str::to_owned)
    }

    pub fn of(repo: &Repo) -> Self {
        Self {
            head: Self::input(repo, "HEAD^{commit}"),
            parent: Self::input(repo, "HEAD~1^{commit}"),
            side: Self::input(repo, "refs/heads/side^{commit}"),
            tree: Self::input(repo, "HEAD^{tree}"),
            blob: Self::input(repo, "HEAD:a.md"),
            tag: Self::input(repo, "refs/tags/v1"),
        }
    }

    pub fn head_or_missing(&self, repo: &Repo) -> String {
        self.head.clone().unwrap_or_else(|| repo.missing_oid())
    }
}

pub fn hex_bytes(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0, "an even number of hex digits");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("a fixture byte"))
        .collect()
}

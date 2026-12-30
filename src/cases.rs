//! The test cases that come with the program.

use anyhow::{Context, Result};
use tempfile::TempDir;

/// The files below `cases/`: where each lies there, and what is in it.
const FILES: &[(&str, &str)] = &[
    (
        "decide-mail-20/case.toml",
        include_str!("../cases/decide-mail-20/case.toml"),
    ),
    (
        "decide-mail-20/prompt.md",
        include_str!("../cases/decide-mail-20/prompt.md"),
    ),
    (
        "rote-fix-duration/case.toml",
        include_str!("../cases/rote-fix-duration/case.toml"),
    ),
    (
        "rote-fix-duration/crate/Cargo.toml",
        include_str!("../cases/rote-fix-duration/crate/Cargo.toml"),
    ),
    (
        "rote-fix-duration/crate/src/lib.rs",
        include_str!("../cases/rote-fix-duration/crate/src/lib.rs"),
    ),
    (
        "rote-fix-duration/crate/tests/duration.rs",
        include_str!("../cases/rote-fix-duration/crate/tests/duration.rs"),
    ),
];

/// All of them in a folder, since a case works on files. The folder goes away with the value.
pub fn unpack() -> Result<TempDir> {
    let dir = tempfile::tempdir().context("no folder for the test cases")?;
    for (name, text) in FILES {
        let path = dir.path().join(name);
        let folder = path.parent().context("a test case without a folder")?;
        std::fs::create_dir_all(folder)
            .and_then(|()| std::fs::write(&path, text))
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    /// Every file below `dir` by its place there.
    fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut folders = vec![dir.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let place = path.strip_prefix(dir).unwrap().display().to_string();
                    found.insert(place, std::fs::read(&path).unwrap());
                }
            }
        }
        found
    }

    /// One left out would be missing from the installed program, and nowhere else.
    #[test]
    fn every_file_of_the_cases_is_built_in() {
        let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("cases");
        let unpacked = super::unpack().unwrap();
        assert_eq!(files(unpacked.path()), files(&kept));
    }
}

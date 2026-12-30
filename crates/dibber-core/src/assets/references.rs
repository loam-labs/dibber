//! Pictures the product manager names as inspiration: any image file in their
//! own words, by its path. The chat model sees them when it writes the looks,
//! so the looks are takes on what they already have in mind.

use std::path::{Path, PathBuf};

use super::picture;

/// More say less: the model starts to average them.
const MAX_REFERENCES: usize = 4;
const KINDS: [&str; 4] = [".png", ".jpg", ".jpeg", ".webp"];

/// The image files named in `conversation` that exist. A path is a word, a
/// line of its own or in quotes, from the project's folder or a full one.
/// Only what the product manager wrote counts: a model names files too.
pub fn named(conversation: &str, repo: &Path) -> Vec<PathBuf> {
    let mut theirs = true; // a note without a speaker is theirs
    let mut found: Vec<PathBuf> = vec![];
    for line in conversation.lines() {
        if line.starts_with("**") {
            theirs = line.starts_with("**You");
        }
        if !theirs {
            continue;
        }
        let line = line.trim_start_matches("**You:**");
        let quoted = line.split(['"', '`', '\'']);
        for word in std::iter::once(line).chain(quoted).chain(line.split_whitespace()) {
            let word = word.trim().trim_matches(['"', '`', '\'', '(', ')', ',', ';', '.', '<', '>']);
            if !KINDS.iter().any(|k| word.to_lowercase().ends_with(k)) {
                continue;
            }
            let path = repo.join(word); // a full path stays as it is
            if !found.contains(&path) && path.is_file() {
                found.push(path);
            }
        }
    }
    found.truncate(MAX_REFERENCES);
    found
}

/// The pictures themselves, small enough for a chat model. One that can't be
/// read is left out.
pub fn load(paths: &[PathBuf]) -> Vec<Vec<u8>> {
    paths.iter().filter_map(|p| picture::for_showing(&std::fs::read(p).ok()?).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_pictures_the_product_manager_names() {
        let dir = std::env::temp_dir().join(format!("dibber-references-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = picture::placeholder("a.png", 32, 32, false).unwrap();
        for name in ["mood.png", "my castle.PNG", "theirs.png"] {
            std::fs::write(dir.join(name), &png).unwrap();
        }
        let full = dir.join("my castle.PNG");
        let said = format!(
            "A game\n\n**You:** Like `mood.png`, please. Not gone.png.\n{}\n\n**Dibber asks:**\n1. Like theirs.png?\n",
            full.display()
        );
        let found = named(&said, &dir);
        assert_eq!(found, [dir.join("mood.png"), full]);
        assert_eq!(load(&found).len(), 2);
        assert_eq!(named("closer to mood.png.", &dir).len(), 1, "a note on the card");
        std::fs::write(dir.join("mood.png"), "not a picture").unwrap();
        assert_eq!(load(&found).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

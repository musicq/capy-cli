//! The contents that the records name. What the file tools changed is kept in a folder of its own, a file for each
//! content, named like git names it. It goes with the thread

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use super::sha1::blob_id;
use crate::paths;

/// What a content is made of, for the question whether something would vanish. A line, or the whole if it isn't text
pub type Piece = u128;

pub struct Contents {
    /// `threads/<id>/undo/files`
    dir: PathBuf,
}

impl Contents {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Keep this content, and give back its name. After a power cut it may be missing or damaged, which `get` notices
    pub fn keep(&self, content: &[u8]) -> io::Result<String> {
        let id = blob_id(content);
        let path = self.dir.join(&id);
        // It is there already, and whole
        if path
            .metadata()
            .is_ok_and(|meta| meta.len() == content.len() as u64)
        {
            return Ok(id);
        }
        paths::create_private_dir_all(&self.dir)?;
        paths::replace_private(&path, content)?;
        Ok(id)
    }

    /// Make sure of a content whose file is about to go: whatever happens now, it is here
    pub fn keep_safe(&self, id: &str, content: &[u8]) -> io::Result<()> {
        let path = self.dir.join(id);
        if self.get(id).is_err() {
            paths::create_private_dir_all(&self.dir)?;
            return paths::write_private_atomic(&path, content);
        }
        std::fs::File::open(&path)?.sync_data()
    }

    /// The content of this name. An error if it isn't there or not what it was
    pub fn get(&self, id: &str) -> io::Result<Vec<u8>> {
        let gone = |why| io::Error::new(io::ErrorKind::InvalidData, why);
        // It comes from the journal
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(gone("not a name"));
        }
        let content = std::fs::read(self.dir.join(id))?;
        if blob_id(&content) != id {
            return Err(gone("the content is damaged"));
        }
        Ok(content)
    }
}

/// The lines that say something. Of something that isn't text, the whole
pub fn pieces(content: &[u8]) -> HashSet<Piece> {
    if content.contains(&0) {
        return HashSet::from([piece(content)]);
    }
    let lines = content.split(|b| *b == b'\n');
    let lines = lines.map(|line| line.trim_ascii());
    // `}` and `---` are everywhere
    let says = |line: &&[u8]| {
        line.iter()
            .any(|b| b.is_ascii_alphanumeric() || !b.is_ascii())
    };
    lines.filter(says).map(piece).collect()
}

fn piece(bytes: &[u8]) -> Piece {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let half = |seed: u8| {
        let mut hasher = DefaultHasher::new();
        seed.hash(&mut hasher);
        bytes.hash(&mut hasher);
        u128::from(hasher.finish())
    };
    half(0) << 64 | half(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_is_there_again_or_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let contents = Contents::new(dir.path().join("files"));
        let id = contents.keep(b"one\ntwo\n").unwrap();
        assert_eq!(contents.keep(b"one\ntwo\n").unwrap(), id);
        assert_eq!(contents.get(&id).unwrap(), b"one\ntwo\n");
        assert!(contents.get("../../secret").is_err() && contents.get("").is_err());
        // A disk that was full, or somebody who changed it
        std::fs::write(dir.path().join("files").join(&id), "one\ntw0\n").unwrap();
        assert!(contents.get(&id).is_err());
        std::fs::write(dir.path().join("files").join(&id), "one").unwrap();
        assert!(contents.get(&id).is_err());
        contents.keep(b"one\ntwo\n").unwrap();
        assert!(contents.get(&id).is_ok());
    }

    #[test]
    fn lines_count_wherever_they_are() {
        let a = pieces(b"fn a() {\n    call();\n}\n\n");
        let b = pieces("call();\r\n  }\n// \u{e4}\n".as_bytes());
        assert_eq!((a.len(), b.len()), (2, 2));
        assert_eq!(a.intersection(&b).count(), 1);
        assert_eq!(pieces(b"\0one\ntwo").len(), 1);
    }
}

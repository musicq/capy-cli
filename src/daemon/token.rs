//! What a client on a socket shows where the sandbox can't keep commands from connecting: Linux before 7.1 without
//! bubblewrap (docs/design/sandbox.md). It is in a file that commands can't read, so one that connects to a thread's
//! socket, its own or another's, gets no further than the handshake.

use std::io;

use crate::paths::{self, Home};

/// Characters of a token: 32 random bytes
const LENGTH: usize = 64;

/// The token of this home, if a process that needs one made it
pub fn read(home: &Home) -> Option<String> {
    let text = std::fs::read_to_string(home.token_file()).ok()?;
    let is_whole = text.len() == LENGTH && text.bytes().all(|b| b.is_ascii_hexdigit());
    is_whole.then_some(text)
}

/// The token that clients have to show, made now if there is none. None: this system needs none
pub fn required(home: &Home) -> io::Result<Option<String>> {
    match crate::sandbox::needs_token() {
        true => ours(home).map(Some),
        false => Ok(None),
    }
}

fn ours(home: &Home) -> io::Result<String> {
    if let Some(token) = read(home) {
        return Ok(token);
    }
    let mut random = [0; LENGTH / 2];
    io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut random)?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let file = home.token_file();
    home.ensure_private_dir(&home.run_dir())?;
    // Whole before it has its name, and never over one that another process just made
    let own = file.with_file_name(format!(".token-{}", uuid::Uuid::now_v7()));
    paths::replace_private(&own, token.as_bytes())?;
    let mut made = std::fs::hard_link(&own, &file);
    if made.is_err() && read(home).is_none() {
        // Damaged, or a file system without links
        made = std::fs::rename(&own, &file);
    }
    let _ = std::fs::remove_file(&own);
    read(home).ok_or_else(|| {
        let problem = made
            .err()
            .map_or("it changed".to_string(), |e| e.to_string());
        io::Error::other(format!("couldn't write {}: {problem}", file.display()))
    })
}

/// Whether a client showed the right one. Takes as long for any wrong one
pub fn is_right(wanted: &str, shown: Option<&str>) -> bool {
    let shown = shown.unwrap_or_default().as_bytes();
    let differs = |(a, b): (u8, &u8)| a ^ b;
    shown.len() == wanted.len()
        && wanted
            .bytes()
            .zip(shown)
            .map(differs)
            .fold(0, |all, d| all | d)
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everyone_gets_the_same_token_and_nobody_else_can_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().join("h"));
        assert_eq!(read(&home), None);
        let made: Vec<String> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| ours(&home).unwrap()))
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(made.iter().all(|token| *token == made[0]));
        assert_eq!(read(&home).as_ref(), Some(&made[0]));
        assert_eq!(paths::tests::mode(&home.token_file()), 0o600);
        assert_eq!(std::fs::read_dir(home.run_dir()).unwrap().count(), 1);
        // A damaged one is replaced
        std::fs::write(home.token_file(), "half").unwrap();
        assert_eq!(read(&home), None);
        assert_ne!(ours(&home).unwrap(), made[0]);
        assert_eq!(std::fs::read_dir(home.run_dir()).unwrap().count(), 1);
    }

    #[test]
    fn only_the_right_one_is_right() {
        assert!(is_right("abcd", Some("abcd")));
        for wrong in [None, Some(""), Some("abc"), Some("abcde"), Some("abce")] {
            assert!(!is_right("abcd", wrong), "{wrong:?}");
        }
    }
}

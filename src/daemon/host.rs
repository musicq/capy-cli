//! `capy -p` as the daemon of its own thread (section 8.1): it serves the thread's socket while it runs, so a TUI can
//! attach and watch, and it shows up in `capy threads` with its state. Nothing is left when it ends.
//!
//! Unlike a real daemon it has no lifetime of its own: the run decides when the session ends, and that ends this too.

use std::io;
use std::sync::Arc;

use tokio::net::UnixListener;
use tokio::task::{JoinHandle, JoinSet};

use super::files::RunFiles;
use super::{FLUSH, Times, conn, is_ours, token};
use crate::paths::Home;
use crate::session::Handle;
use crate::thread::ThreadLock;

/// The thread of a session in this process, open to other clients until the session ends
pub struct Hosted(JoinHandle<()>);

/// Listen for clients of `session`, whose thread this process has locked. Inside a runtime only
pub fn host(home: &Home, lock: Arc<ThreadLock>, session: Handle) -> io::Result<Hosted> {
    let token = token::required(home)?;
    let mut files = RunFiles::claim(home, lock.id())?;
    let listener = files.listen()?;
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;
    let write = Times::from_env(false).write;
    Ok(Hosted(tokio::spawn(async move {
        let mut connections = JoinSet::new();
        let mut changes = session.status();
        loop {
            let (state, tasks) = {
                let status = changes.borrow_and_update();
                (status.state, status.tasks)
            };
            files.set_state(state, tasks).await;
            tokio::select! {
                () = session.ended() => break,
                Ok(()) = changes.changed() => {}
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) if is_ours(&stream) => {
                        let options = conn::Options::socket(write, None, token.clone());
                        connections.spawn(conn::serve(stream, session.clone(), options));
                    }
                    Ok(_) => {}
                    // Out of file descriptors, most likely: don't spin
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                },
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        // As in a daemon: the files go while the thread is still locked, then the last events go out
        files.remove();
        drop(lock);
        let _ = tokio::time::timeout(FLUSH, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
    })))
}

impl Hosted {
    /// Once the session was closed: wait until the files are gone, the thread is free and the clients were told
    pub async fn finish(self) {
        let _ = self.0.await;
    }
}

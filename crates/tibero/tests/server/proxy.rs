//! A connection to the real server that can be lost at a chosen moment.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// Set beside the kind of a request: the server never gets it.
const UNSENT: u32 = 1 << 31;

#[derive(Default)]
struct State {
    /// Kind of the request that loses the connection, or 0.
    trap: AtomicU32,
    cut: Notify,
}

pub struct Proxy {
    pub port: u16,
    state: Arc<State>,
}
impl Proxy {
    pub async fn start((host, port): (String, u16)) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let own = listener.local_addr().unwrap().port();
        let state = Arc::new(State::default());
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (host, state) = (host.clone(), shared.clone());
                tokio::spawn(async move {
                    let Ok(server) = TcpStream::connect((host.as_str(), port)).await else { return };
                    tokio::select! {
                        _ = relay(client, server, &state) => {}
                        () = state.cut.notified() => {}
                    }
                });
            }
        });
        Self { port: own, state }
    }
    /// Loses all connections now.
    pub fn cut(&self) {
        self.state.cut.notify_waiters();
    }
    /// The server gets the next request of this kind and answers, but the answer is lost.
    pub fn lose_answer(&self, kind: u32) {
        self.state.trap.store(kind, Ordering::SeqCst);
    }
    /// The next request of this kind is lost.
    pub fn lose_request(&self, kind: u32) {
        self.state.trap.store(kind | UNSENT, Ordering::SeqCst);
    }
}

async fn relay(client: TcpStream, server: TcpStream, state: &State) -> std::io::Result<()> {
    let ((mut from_client, mut to_client), (mut from_server, mut to_server)) =
        (client.into_split(), server.into_split());
    let answers =
        tokio::spawn(async move { tokio::io::copy(&mut from_server, &mut to_client).await.map(|_| from_server) });
    loop {
        let mut request = vec![0; 16];
        from_client.read_exact(&mut request).await?;
        let number = |at: usize| u32::from_be_bytes(request[at..at + 4].try_into().unwrap());
        let (kind, length) = (number(0), number(4) as usize);
        request.resize(16 + length, 0);
        from_client.read_exact(&mut request[16..]).await?;
        let trap = state.trap.load(Ordering::SeqCst);
        if trap & !UNSENT == kind && trap != 0 {
            state.trap.store(0, Ordering::SeqCst);
            // Nothing passes from the server to the client any more.
            answers.abort();
            let _ = answers.await;
            if trap & UNSENT == 0 {
                to_server.write_all(&request).await?;
                // Long enough for the server to finish. The answer itself is never seen.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            return Ok(());
        }
        to_server.write_all(&request).await?;
    }
}

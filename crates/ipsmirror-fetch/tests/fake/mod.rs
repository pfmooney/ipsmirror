// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An HTTP/1.1 server on localhost that misbehaves on demand

use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::yield_now;
use tokio::time;

pub struct Reply {
    status: u16,
    headers: String,
    sends_length: bool,
    body: Vec<u8>,
    /// How long to take for the headers, and for each of `pieces`.
    latency: u64,
    pause: u64,
    pieces: usize,
    /// How much of the body to send before doing `then`.
    sent: usize,
    then: Then,
}

#[derive(Clone, Copy)]
enum Then {
    NextRequest,
    Close,
    Stall,
}

impl Reply {
    pub fn status(status: u16) -> Self {
        Self {
            status,
            headers: String::new(),
            sends_length: true,
            body: Vec::new(),
            latency: 0,
            pause: 0,
            pieces: 1,
            sent: 0,
            then: Then::NextRequest,
        }
    }

    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        let body = body.into();
        Self {
            sent: body.len(),
            body,
            ..Self::status(200)
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers += &format!("{name}: {value}\r\n");
        self
    }

    /// Marks the end of the body only by closing the connection.
    pub fn without_length(mut self) -> Self {
        self.sends_length = false;
        self.then = Then::Close;
        self
    }

    /// Takes `latency` seconds for the headers, and `pause` seconds before each
    /// quarter of the body. A paused server also needs a permit for each.
    pub fn slow(mut self, latency: u64, pause: u64) -> Self {
        self.latency = latency;
        self.pause = pause;
        self.pieces = 4;
        self
    }

    /// Closes the connection after half of the body.
    pub fn truncated(mut self) -> Self {
        self.sent /= 2;
        self.then = Then::Close;
        self
    }

    /// Keeps the connection open after half of the body, but sends no more.
    pub fn stalled(mut self) -> Self {
        self.sent /= 2;
        self.then = Then::Stall;
        self
    }
}

/// Moves the clock forward, once all data on its way has been received. It is
/// not paused for whole tests, as tokio would then skip timeouts meanwhile.
pub async fn skip(seconds: u64) {
    if seconds > 0 {
        for _ in 0..100 {
            yield_now().await;
        }
        time::pause();
        time::advance(Duration::from_secs(seconds)).await;
        time::resume();
    }
}

pub struct FakeServer {
    pub url: String,
    state: Arc<State>,
}

struct State {
    handler: Box<dyn Fn(&str) -> Reply + Send + Sync>,
    /// Each reply, or piece of a slow one, needs a permit, which is used up.
    replies: Semaphore,
    log: Mutex<Log>,
}

#[derive(Default)]
struct Log {
    connections: usize,
    requests: Vec<String>,
}

impl FakeServer {
    /// Starts a server which gets its replies from `handler`, given the path.
    /// It runs until the end of the test's runtime.
    pub async fn start(handler: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
        let server = Self::start_paused(handler).await;
        server.reply(Semaphore::MAX_PERMITS);
        server
    }

    /// Starts a server that accepts requests, but only replies when told to.
    pub async fn start_paused(handler: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::listen(listener, handler)
    }

    /// Like `start_paused`, with an existing listener.
    pub fn listen(
        listener: TcpListener,
        handler: impl Fn(&str) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let url = format!("http://{}/repo", listener.local_addr().unwrap());
        let state = Arc::new(State {
            handler: Box::new(handler),
            replies: Semaphore::new(0),
            log: Mutex::default(),
        });
        tokio::spawn({
            let state = state.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    state.log.lock().unwrap().connections += 1;
                    let state = state.clone();
                    // Errors are normal: clients may hang up at any time.
                    tokio::spawn(async move { state.serve(stream).await.ok() });
                }
            }
        });
        Self { url, state }
    }

    /// Lets a paused server send this many replies, or pieces of a slow one.
    pub fn reply(&self, count: usize) {
        self.state.replies.add_permits(count);
    }

    pub fn connections(&self) -> usize {
        self.state.log.lock().unwrap().connections
    }

    /// The head of every request so far, in lower case.
    pub fn requests(&self) -> Vec<String> {
        self.state.log.lock().unwrap().requests.clone()
    }
}

impl State {
    async fn serve(&self, stream: TcpStream) -> std::io::Result<()> {
        // Pieces must not wait for the former ones to be acknowledged.
        stream.set_nodelay(true)?;
        let mut stream = BufReader::new(stream);
        loop {
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                if stream.read_line(&mut head).await? == 0 {
                    return Ok(());
                }
            }
            self.log.lock().unwrap().requests.push(head.to_lowercase());
            self.replies.acquire().await.unwrap().forget();

            let path = head.split(' ').nth(1).unwrap_or_default();
            let reply = (self.handler)(path);
            skip(reply.latency).await;
            let mut head = format!("HTTP/1.1 {} Reply\r\n{}", reply.status, reply.headers);
            if reply.sends_length {
                head += &format!("Content-Length: {}\r\n", reply.body.len());
            }
            head += "\r\n";
            stream.write_all(head.as_bytes()).await?;
            for piece in reply.body[..reply.sent].chunks(reply.sent.div_ceil(reply.pieces).max(1)) {
                if reply.pieces > 1 {
                    self.replies.acquire().await.unwrap().forget();
                    skip(reply.pause).await;
                }
                stream.write_all(piece).await?;
            }
            match reply.then {
                Then::NextRequest => {}
                Then::Close => return Ok(()),
                Then::Stall => pending().await,
            }
        }
    }
}

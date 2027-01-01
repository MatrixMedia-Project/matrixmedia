//! A mail server that takes every mail, or none.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
pub struct StubMailServer {
    /// Receiver and the mail as it came over the line.
    taken: Mutex<Vec<(String, String)>>,
    refuses: AtomicBool,
    visits: AtomicUsize,
}

impl StubMailServer {
    pub fn taken(&self) -> Vec<(String, String)> {
        self.taken.lock().unwrap().clone()
    }

    pub fn refuse(&self, refuses: bool) {
        self.refuses.store(refuses, Ordering::SeqCst);
    }

    pub fn visits(&self) -> usize {
        self.visits.load(Ordering::SeqCst)
    }

    async fn talk(&self, line: TcpStream) -> std::io::Result<()> {
        self.visits.fetch_add(1, Ordering::SeqCst);
        let (from, mut to) = line.into_split();
        let mut from = BufReader::new(from).lines();
        let mut receiver = String::new();
        to.write_all(b"220 stub\r\n").await?;
        while let Some(said) = from.next_line().await? {
            let answer = match said.split([' ', ':']).next().unwrap_or_default() {
                "EHLO" => "250 stub",
                "RCPT" if self.refuses.load(Ordering::SeqCst) => "550 no such person",
                "RCPT" => {
                    receiver = said.trim_start_matches("RCPT TO:").trim_matches(['<', '>']).into();
                    "250 ok"
                }
                "DATA" => {
                    to.write_all(b"354 go on\r\n").await?;
                    let mut mail = String::new();
                    while let Some(text) = from.next_line().await?.filter(|text| text != ".") {
                        mail += &(text + "\n");
                    }
                    self.taken.lock().unwrap().push((receiver.clone(), mail));
                    "250 taken"
                }
                "QUIT" => return to.write_all(b"221 bye\r\n").await,
                _ => "250 ok",
            };
            to.write_all(format!("{answer}\r\n").as_bytes()).await?;
        }
        Ok(())
    }
}

/// Starts one; returns it and its address for `email.smtp_url`.
pub async fn spawn() -> (Arc<StubMailServer>, String) {
    let stub = Arc::new(StubMailServer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the mail server");
    let address = listener.local_addr().expect("its address");
    let server = stub.clone();
    tokio::spawn(async move {
        while let Ok((line, _)) = listener.accept().await {
            let server = server.clone();
            tokio::spawn(async move { server.talk(line).await });
        }
    });
    (stub, format!("smtp://{address}"))
}

//! A tiny HTTP server on 127.0.0.1 for tests of feeds and indexers: nothing leaves the computer.

use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

pub enum Reply {
    Ok(String),
    Status(u16),
    Slow(Duration),
    /// The status, more header lines (each with its line end) and the body.
    Full(u16, String, Vec<u8>),
}

impl Reply {
    pub fn ok(body: &str) -> Self {
        Self::Ok(body.to_owned())
    }
    pub fn status(code: u16) -> Self {
        Self::Status(code)
    }
    pub fn slow(d: Duration) -> Self {
        Self::Slow(d)
    }
}

/// The services' state over an engine without network, its data in `dir`.
pub fn offline_state(dir: &std::path::Path) -> Arc<crate::state::AppState> {
    use bolttorrent_core::{Config, Engine, SystemProbe};
    let config = Config {
        data_dir: Some(dir.join("data")),
        ..Config::default()
    };
    let rt = tokio::runtime::Handle::current();
    let probe = Arc::new(SystemProbe::new(config.interface.clone()));
    let engine = Arc::new(Engine::start_offline(config, probe, rt.clone()).unwrap());
    let logging = crate::logs::Logging::install("info");
    let config_path = dir.join("config.toml");
    Arc::new(crate::state::AppState::new(engine, rt, &config_path, true, logging))
}

/// Serves until the test ends; `handler` gets the path with its query. Returns the base address.
pub async fn serve(handler: impl Fn(&str) -> Reply + Send + Sync + 'static) -> String {
    serve_heads(move |head| handler(head.split_whitespace().nth(1).unwrap_or("/"))).await
}

/// The same; `handler` gets the request's whole head.
pub async fn serve_heads(handler: impl Fn(&str) -> Reply + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let (code, more, body) = match handler(&text) {
                    Reply::Ok(b) => (200, String::new(), b.into_bytes()),
                    Reply::Status(c) => (c, String::new(), Vec::new()),
                    Reply::Slow(d) => {
                        tokio::time::sleep(d).await;
                        (200, String::new(), Vec::new())
                    }
                    Reply::Full(code, more, body) => (code, more, body),
                };
                let resp = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n{more}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    base
}

//! E-mail on download completion (qBittorrent's Options → Downloads → "Email notification upon
//! download completion"): plain text over SMTP with lettre and rustls. The mail goes over the
//! regular network like RSS feeds do, never through Air's adapter: lettre opens its own
//! connection and binds nothing.

use std::time::Duration;

use anyhow::{Context, bail};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, header::ContentType},
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters},
        extension::ClientId,
    },
};
use serde::{Deserialize, Serialize};

/// How the connection to the SMTP server is secured.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MailSecurity {
    /// Plain text (a server on this computer or a trusted network).
    #[default]
    None,
    /// Plain first, then STARTTLS, required (port 587 or 25).
    StartTls,
    /// TLS from the start ("SSL/TLS", port 465).
    Tls,
}

impl MailSecurity {
    pub fn default_port(self) -> u16 {
        match self {
            MailSecurity::None => 25,
            MailSecurity::StartTls => 587,
            MailSecurity::Tls => 465,
        }
    }
}

/// One message to send, with everything needed to send it.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub from: String,
    pub to: Vec<String>,
    pub host: String,
    pub port: u16,
    pub security: MailSecurity,
    pub login: Option<(String, String)>,
    /// Tests only: the fake server's certificate is its own.
    pub accept_invalid_certs: bool,
}

/// The addresses of a "To" box: separated by commas, semicolons or spaces.
pub fn recipients(text: &str) -> Vec<String> {
    text.split([',', ';', ' ', '\n', '\t'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// "smtp.example.org", "smtp.example.org:2525" or "[::1]:25" → host and port.
pub fn server_and_port(text: &str, security: MailSecurity) -> anyhow::Result<(String, u16)> {
    let t = text.trim();
    if t.is_empty() {
        bail!("Write the SMTP server, for example smtp.gmail.com");
    }
    if let Some(rest) = t.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .context("The server address is not valid")?;
        let port = match after.strip_prefix(':') {
            Some(p) => p
                .parse()
                .context("The port is not a number from 1 to 65535")?,
            None => security.default_port(),
        };
        return Ok((host.to_owned(), port));
    }
    match t.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            let port: u16 = port
                .parse()
                .ok()
                .filter(|p| *p > 0)
                .context("The port is not a number from 1 to 65535")?;
            Ok((host.to_owned(), port))
        }
        _ => Ok((t.to_owned(), security.default_port())),
    }
}

fn mailbox(addr: &str, what: &str) -> anyhow::Result<Mailbox> {
    addr.trim()
        .parse::<Mailbox>()
        .with_context(|| format!("\"{addr}\" is not a valid {what} address"))
}

/// How we greet the server: this computer's name, or its address when the name has letters that
/// SMTP does not know (Cyrillic ones): some servers end the talk at them.
fn greeting(own: ClientId) -> ClientId {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
    match own {
        ClientId::Domain(name) if name.is_empty() || !name.chars().all(plain) => {
            ClientId::Ipv4(std::net::Ipv4Addr::LOCALHOST)
        }
        own => own,
    }
}

/// An id no other message has. Spam filters distrust mail without one.
fn message_id(from: &Mailbox) -> String {
    let unique = [crate::files::new_id("mail"), crate::files::new_id("id")].join(".");
    let domain = Some(from.email.domain()).filter(|d| d.is_ascii());
    format!("<{unique}@{}>", domain.unwrap_or("localhost"))
}

/// Sends a plain text message; the error says what went wrong in plain words.
pub async fn send(o: &Outgoing, subject: &str, body: &str) -> anyhow::Result<()> {
    if o.to.is_empty() {
        bail!("Write at least one address to send to");
    }
    let from = mailbox(&o.from, "sender")?;
    let mut b = Message::builder()
        .message_id(Some(message_id(&from)))
        .from(from)
        .subject(subject)
        .header(ContentType::TEXT_PLAIN);
    for t in &o.to {
        b = b.to(mailbox(t, "recipient")?);
    }
    let msg = b
        .body(body.to_owned())
        .context("Could not build the message")?;
    let tls = || -> anyhow::Result<TlsParameters> {
        TlsParameters::builder(o.host.clone())
            .dangerous_accept_invalid_certs(o.accept_invalid_certs)
            .dangerous_accept_invalid_hostnames(o.accept_invalid_certs)
            .build_rustls()
            .context("Could not set up TLS")
    };
    let tls = match o.security {
        MailSecurity::None => Tls::None,
        MailSecurity::StartTls => Tls::Required(tls()?),
        MailSecurity::Tls => Tls::Wrapper(tls()?),
    };
    let mut t = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(o.host.as_str())
        .port(o.port)
        .hello_name(greeting(ClientId::default()))
        .tls(tls)
        .timeout(Some(Duration::from_secs(30)));
    if let Some((user, pass)) = &o.login {
        t = t.credentials(Credentials::new(user.clone(), pass.clone()));
    }
    t.build()
        .send(msg)
        .await
        .map_err(|e| anyhow::anyhow!("{}", plain_error(&e)))?;
    Ok(())
}

/// lettre's error with its causes, on one line.
fn plain_error(e: &lettre::transport::smtp::Error) -> String {
    let mut s = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(c) = src {
        let t = c.to_string();
        if !s.contains(&t) {
            s.push_str(": ");
            s.push_str(&t);
        }
        src = c.source();
    }
    s
}

#[cfg(test)]
pub(crate) mod fake {
    //! A tiny SMTP server on 127.0.0.1 for tests: it answers EHLO, STARTTLS (when given a
    //! certificate), AUTH, MAIL, RCPT and DATA, and keeps what it was told.

    use std::sync::Arc;

    use parking_lot::Mutex;
    use tokio::{
        io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[derive(Default, Debug, Clone)]
    pub struct Got {
        pub from: String,
        pub rcpt: Vec<String>,
        pub data: String,
        pub auth: Option<String>,
        pub tls: bool,
    }

    pub struct Fake {
        pub port: u16,
        pub got: Arc<Mutex<Option<Got>>>,
    }

    /// Serves one message. `tls`: offer STARTTLS with this server config.
    pub async fn serve(tls: Option<Arc<rustls::ServerConfig>>) -> Fake {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let got = Arc::new(Mutex::new(None));
        let g2 = got.clone();
        tokio::spawn(async move {
            let (sock, _) = l.accept().await.unwrap();
            let mut got = Got::default();
            let mut r = BufReader::new(sock);
            r.get_mut().write_all(b"220 fake ESMTP\r\n").await.unwrap();
            // the plain part; after STARTTLS the conversation starts again inside TLS
            if talk(&mut r, &mut got, tls.is_some()).await
                && let Some(cfg) = tls
            {
                let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
                let stream = acceptor.accept(r.into_inner()).await.unwrap();
                got.tls = true;
                let mut r = BufReader::new(stream);
                talk(&mut r, &mut got, false).await;
            }
            *g2.lock() = Some(got);
        });
        Fake { port, got }
    }

    /// One conversation; true when the client asked for STARTTLS.
    async fn talk<S: AsyncRead + AsyncWrite + Unpin>(
        r: &mut BufReader<S>,
        got: &mut Got,
        offer_tls: bool,
    ) -> bool {
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                return false;
            }
            let cmd = line.trim_end().to_owned();
            let upper = cmd.to_ascii_uppercase();
            let w = r.get_mut();
            if upper.starts_with("EHLO") {
                let mut ans = String::from("250-fake\r\n250-AUTH PLAIN LOGIN\r\n");
                if offer_tls {
                    ans.push_str("250-STARTTLS\r\n");
                }
                ans.push_str("250 8BITMIME\r\n");
                w.write_all(ans.as_bytes()).await.unwrap();
            } else if upper == "STARTTLS" {
                w.write_all(b"220 go ahead\r\n").await.unwrap();
                w.flush().await.unwrap();
                return true;
            } else if upper.starts_with("AUTH") {
                got.auth = Some(cmd.clone());
                w.write_all(b"235 ok\r\n").await.unwrap();
            } else if upper.starts_with("MAIL FROM:") {
                got.from = cmd[10..].trim().to_owned();
                w.write_all(b"250 ok\r\n").await.unwrap();
            } else if upper.starts_with("RCPT TO:") {
                got.rcpt.push(cmd[8..].trim().to_owned());
                w.write_all(b"250 ok\r\n").await.unwrap();
            } else if upper == "DATA" {
                w.write_all(b"354 go\r\n").await.unwrap();
                let mut data = String::new();
                loop {
                    line.clear();
                    r.read_line(&mut line).await.unwrap();
                    if line == ".\r\n" {
                        break;
                    }
                    data.push_str(&line);
                }
                got.data = data;
                r.get_mut().write_all(b"250 queued\r\n").await.unwrap();
            } else if upper == "QUIT" {
                w.write_all(b"221 bye\r\n").await.unwrap();
                return false;
            } else {
                w.write_all(b"250 ok\r\n").await.unwrap();
            }
            r.get_mut().flush().await.unwrap();
        }
    }

    /// A self-signed certificate for localhost.
    pub fn tls_config() -> Arc<rustls::ServerConfig> {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert = ck.cert.der().clone();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(ck.key_pair.serialize_der().into());
        let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
        Arc::new(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_greeting_is_plain_and_every_message_has_an_id() {
        let own = |s: &str| greeting(ClientId::Domain(s.into())).to_string();
        assert_eq!(own("DESKTOP-1.lan"), "DESKTOP-1.lan");
        assert_eq!(own("ПК-Анны"), "[127.0.0.1]");
        assert_eq!(own("my pc"), "[127.0.0.1]");
        let from = mailbox("Bolt <a@example.org>", "sender").unwrap();
        let id = message_id(&from);
        assert!(id.starts_with('<') && id.ends_with("@example.org>"), "{id}");
        assert_ne!(id, message_id(&from));
    }

    fn outgoing(port: u16, security: MailSecurity) -> Outgoing {
        Outgoing {
            from: "BoltTorrent <bolttorrent@example.org>".into(),
            to: recipients("me@example.org; you@example.org"),
            host: "localhost".into(),
            port,
            security,
            login: Some(("me".into(), "secret".into())),
            accept_invalid_certs: true,
        }
    }

    async fn wait(f: &fake::Fake) -> fake::Got {
        for _ in 0..200 {
            if let Some(g) = f.got.lock().clone() {
                return g;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the fake server got nothing");
    }

    #[tokio::test]
    async fn plain_smtp_with_two_recipients() {
        let f = fake::serve(None).await;
        let mut o = outgoing(f.port, MailSecurity::None);
        o.host = "127.0.0.1".into();
        send(&o, "[BoltTorrent] Done", "Torrent name: Ubuntu\nSize: 5 GB\n")
            .await
            .unwrap();
        let g = wait(&f).await;
        assert_eq!(g.from, "<bolttorrent@example.org>");
        assert_eq!(g.rcpt, ["<me@example.org>", "<you@example.org>"]);
        assert!(g.data.contains("Subject: [BoltTorrent] Done"), "{}", g.data);
        assert!(
            g.data.contains("To: me@example.org, you@example.org"),
            "{}",
            g.data
        );
        assert!(g.data.contains("Torrent name: Ubuntu"), "{}", g.data);
        let auth = g.auth.unwrap();
        assert!(auth.starts_with("AUTH PLAIN"), "{auth}");
        assert!(!g.tls);
    }

    #[tokio::test]
    async fn starttls_is_required_and_used() {
        let f = fake::serve(Some(fake::tls_config())).await;
        send(&outgoing(f.port, MailSecurity::StartTls), "Test", "Hello")
            .await
            .unwrap();
        let g = wait(&f).await;
        assert!(g.tls, "the message went inside TLS");
        assert_eq!(g.rcpt.len(), 2);
        assert!(g.data.contains("Hello"));

        // a server without STARTTLS is refused when it is required
        let f = fake::serve(None).await;
        let err = send(&outgoing(f.port, MailSecurity::StartTls), "Test", "Hello")
            .await
            .unwrap_err();
        assert!(!format!("{err:#}").is_empty());
    }

    #[tokio::test]
    async fn bad_addresses_are_refused_before_connecting() {
        let mut o = outgoing(1, MailSecurity::None);
        o.to = vec!["not an address".into()];
        let e = send(&o, "s", "b").await.unwrap_err().to_string();
        assert!(e.contains("not a valid recipient"), "{e}");
        o.to.clear();
        assert!(send(&o, "s", "b").await.is_err());
    }

    #[test]
    fn servers_ports_and_recipients() {
        assert_eq!(
            server_and_port("smtp.example.org", MailSecurity::Tls).unwrap(),
            ("smtp.example.org".into(), 465)
        );
        assert_eq!(
            server_and_port(" smtp.example.org:2525 ", MailSecurity::None).unwrap(),
            ("smtp.example.org".into(), 2525)
        );
        assert_eq!(
            server_and_port("[::1]:25", MailSecurity::StartTls).unwrap(),
            ("::1".into(), 25)
        );
        assert_eq!(
            server_and_port("[::1]", MailSecurity::StartTls).unwrap(),
            ("::1".into(), 587)
        );
        assert!(server_and_port("", MailSecurity::None).is_err());
        assert!(server_and_port("x:0", MailSecurity::None).is_err());
        assert!(server_and_port("x:http", MailSecurity::None).is_err());
        assert_eq!(recipients("a@x, b@y;c@z\n"), ["a@x", "b@y", "c@z"]);
    }
}

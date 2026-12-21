//! The Web UI end to end: a real listener on 127.0.0.1 over an engine without network (so
//! nothing leaves the computer), driven with plain HTTP like a qBittorrent client.

use std::{sync::Arc, time::Duration};

use reqwest::header::{HeaderMap, HeaderValue};
use bolttorrent_core::{Config, Engine, SystemProbe};
use serde_json::Value;

use super::{bencode::Value as B, password, search::SearchProvider as _, settings::WebUiSettings};
use crate::{logs::Logging, state::AppState};

const PASS: &str = "testpass1";

struct T {
    state: Arc<AppState>,
    base: String,
    port: u16,
    http: reqwest::Client,
    sid: Option<String>,
    dir: tempfile::TempDir,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start(edit: impl FnOnce(&mut WebUiSettings)) -> T {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: Some(dir.path().join("data")),
        ..Config::default()
    };
    let rt = tokio::runtime::Handle::current();
    let probe = Arc::new(SystemProbe::new(config.interface.clone()));
    let engine = Arc::new(Engine::start_offline(config, probe, rt.clone()).unwrap());
    let state = Arc::new(AppState::new(
        engine,
        rt,
        &dir.path().join("config.toml"),
        true,
        Logging::install("info"),
    ));
    let downloads = dir.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    state.settings.lock().download_dir = downloads.display().to_string();
    let port = free_port();
    let mut s = WebUiSettings {
        enabled: true,
        address: "127.0.0.1".into(),
        port,
        password_hash: password::hash(PASS),
        ..Default::default()
    };
    edit(&mut s);
    let port = s.port;
    state.webui.store_settings(s).unwrap();
    super::sync(&state).await;
    assert!(
        state.webui.status.lock().error.is_none(),
        "{:?}",
        state.webui.status.lock().error
    );
    T {
        state,
        base: format!("http://127.0.0.1:{port}"),
        port,
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        sid: None,
        dir,
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

impl T {
    fn headers(&self, extra: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(sid) = &self.sid {
            h.insert(
                "cookie",
                HeaderValue::from_str(&format!("SID={sid}")).unwrap(),
            );
        }
        for (k, v) in extra {
            h.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    async fn post_with(
        &self,
        path: &str,
        pairs: &[(&str, &str)],
        extra: &[(&str, &str)],
    ) -> (u16, String, HeaderMap) {
        let r = self
            .http
            .post(format!("{}/api/v2/{path}", self.base))
            .headers(self.headers(extra))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form(pairs))
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        let headers = r.headers().clone();
        (status, r.text().await.unwrap(), headers)
    }

    async fn post(&self, path: &str, pairs: &[(&str, &str)]) -> (u16, String) {
        let (s, b, _) = self.post_with(path, pairs, &[]).await;
        (s, b)
    }

    async fn get(&self, path_and_query: &str) -> (u16, String) {
        let r = self
            .http
            .get(format!("{}/api/v2/{path_and_query}", self.base))
            .headers(self.headers(&[]))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    async fn get_with(&self, path_and_query: &str, extra: &[(&str, &str)]) -> (u16, String) {
        let r = self
            .http
            .get(format!("{}/api/v2/{path_and_query}", self.base))
            .headers(self.headers(extra))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    async fn json(&self, path_and_query: &str) -> Value {
        let (s, b) = self.get(path_and_query).await;
        assert_eq!(s, 200, "{path_and_query}: {b}");
        serde_json::from_str(&b).unwrap()
    }

    async fn login(&mut self) {
        let (status, body, headers) = self
            .post_with(
                "auth/login",
                &[("username", "admin"), ("password", PASS)],
                &[],
            )
            .await;
        assert_eq!((status, body.as_str()), (200, "Ok."));
        let cookie = headers
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
        let sid = cookie
            .split(';')
            .next()
            .unwrap()
            .strip_prefix("SID=")
            .unwrap()
            .to_owned();
        self.sid = Some(sid);
    }

    /// Sends .torrent files as a multipart body, like the qBittorrent Web UI.
    async fn add_files(&self, files: &[(&str, Vec<u8>)], fields: &[(&str, &str)]) -> (u16, String) {
        let boundary = "----bolttorrenttestboundary";
        let mut body = Vec::new();
        for (k, v) in fields {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        for (name, data) in files {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"{name}\"\r\nContent-Type: application/x-bittorrent\r\n\r\n").as_bytes(),
            );
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let r = self
            .http
            .post(format!("{}/api/v2/torrents/add", self.base))
            .headers(self.headers(&[]))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
}

/// A single-file .torrent for `content` (right piece hashes) and its info hash.
fn make_torrent(name: &str, content: &[u8], tracker: &str) -> (Vec<u8>, String) {
    let piece_len = 16 * 1024;
    let mut pieces = Vec::new();
    for chunk in content.chunks(piece_len) {
        pieces.extend_from_slice(
            aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, chunk).as_ref(),
        );
    }
    let info = B::Dict(vec![
        (b"length".to_vec(), B::Int(content.len() as i64)),
        (b"name".to_vec(), B::Bytes(name.as_bytes().to_vec())),
        (b"piece length".to_vec(), B::Int(piece_len as i64)),
        (b"pieces".to_vec(), B::Bytes(pieces)),
    ]);
    let mut info_bytes = Vec::new();
    info.encode(&mut info_bytes);
    let hash: String =
        aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, &info_bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
    let root = B::Dict(vec![
        (b"announce".to_vec(), B::Bytes(tracker.as_bytes().to_vec())),
        (b"info".to_vec(), info),
    ]);
    let mut bytes = Vec::new();
    root.encode(&mut bytes);
    (bytes, hash)
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_sessions_and_bans() {
    let mut t = start(|s| {
        s.max_auth_fail = 3;
        s.session_timeout_secs = 2;
    })
    .await;
    // nothing without signing in
    assert_eq!(t.get("app/version").await.0, 403);
    // wrong password: 401 "Fails."
    assert_eq!(
        t.post("auth/login", &[("username", "admin"), ("password", "nope")])
            .await,
        (401, "Fails.".to_owned())
    );
    t.login().await;
    assert_eq!(t.get("app/version").await, (200, "v5.3.1".to_owned()));
    assert_eq!(t.get("app/webapiVersion").await.1, "2.16.2");
    // a changing call refuses GET
    assert_eq!(t.get("torrents/stop?hashes=all").await.0, 405);
    for setter in [
        "transfer/setSpeedLimitsMode?mode=1",
        "torrents/setSequentialDownload?hashes=all&value=true",
        "torrents/setFirstLastPiecePrio?hashes=all&value=true",
    ] {
        assert_eq!(t.get(setter).await.0, 405, "{setter}");
    }
    assert_eq!(t.get("transfer/speedLimitsMode").await.0, 200);
    // the session expires after its timeout
    tokio::time::sleep(Duration::from_millis(2300)).await;
    assert_eq!(t.get("app/version").await.0, 403);
    t.login().await;
    assert_eq!(t.post("auth/logout", &[]).await.0, 200);
    assert_eq!(t.get("app/version").await.0, 403);
    // three failures ban the address; then even the right password is refused
    for _ in 0..2 {
        assert_eq!(
            t.post("auth/login", &[("username", "admin"), ("password", "x")])
                .await
                .0,
            401
        );
    }
    assert_eq!(
        t.post("auth/login", &[("username", "admin"), ("password", "x")])
            .await
            .0,
        403
    );
    let (status, _) = t
        .post("auth/login", &[("username", "admin"), ("password", PASS)])
        .await;
    assert_eq!(status, 403);
    assert_eq!(t.get("app/version").await.0, 403);
    // the password is never in the settings file
    let file = std::fs::read_to_string(t.dir.path().join("data").join("webui.json")).unwrap();
    assert!(!file.contains(PASS));
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_site_requests_and_host_header_are_refused() {
    let mut t = start(|s| s.domains = "bolttorrent.example".into()).await;
    t.login().await;
    let host = format!("127.0.0.1:{}", t.port);
    let same = format!("http://{host}");
    let ok = t
        .post_with("app/version", &[], &[("origin", &same), ("referer", &same)])
        .await;
    assert_eq!(ok.0, 200);
    let evil = t
        .post_with("app/version", &[], &[("origin", "http://evil.example")])
        .await;
    assert_eq!(evil.0, 401);
    let evil = t
        .post_with(
            "app/version",
            &[],
            &[("referer", "http://evil.example/page")],
        )
        .await;
    assert_eq!(evil.0, 401);
    let evil = t
        .post_with("app/version", &[], &[("sec-fetch-site", "cross-site")])
        .await;
    assert_eq!(evil.0, 401);
    // Host header: our address and the listed domain only, matched whole
    let bad_host = t
        .post_with("app/version", &[], &[("host", "evil.example")])
        .await;
    assert_eq!(bad_host.0, 401);
    let longer = t
        .post_with("app/version", &[], &[("host", "bolttorrent.example.evil.com")])
        .await;
    assert_eq!(longer.0, 401);
    let listed = t
        .post_with("app/version", &[], &[("host", "bolttorrent.example")])
        .await;
    assert_eq!(listed.0, 200);
    // the built-in page has the security headers
    let r = t.http.get(format!("{}/", t.base)).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-frame-options"], "SAMEORIGIN");
    assert!(
        r.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'self'")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn forwarded_for_is_trusted_only_from_listed_proxies() {
    // the whitelist would let 10.9.9.x in without a password
    let t = start(|s| {
        s.bypass_whitelist_enabled = true;
        s.bypass_whitelist = "10.9.9.0/24".into();
    })
    .await;
    let spoof = [("x-forwarded-for", "10.9.9.5")];
    assert_eq!(t.post_with("app/version", &[], &spoof).await.0, 403);
    // reverse proxy support on, but 127.0.0.1 is not a trusted proxy: still ignored
    let mut s = t.state.webui.settings.lock().clone();
    s.reverse_proxy = true;
    s.trusted_proxies = "192.0.2.1".into();
    t.state.webui.store_settings(s.clone()).unwrap();
    assert_eq!(t.post_with("app/version", &[], &spoof).await.0, 403);
    // from a trusted proxy the forwarded address counts
    s.trusted_proxies = "127.0.0.1".into();
    t.state.webui.store_settings(s).unwrap();
    assert_eq!(t.post_with("app/version", &[], &spoof).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forged_bypass_cookie_is_no_session() {
    // 10.9.9.x needs no password; the test reaches it through a trusted proxy on 127.0.0.1
    let t = start(|s| {
        s.bypass_whitelist_enabled = true;
        s.bypass_whitelist = "10.9.9.0/24".into();
        s.reverse_proxy = true;
        s.trusted_proxies = "127.0.0.1".into();
    })
    .await;
    let bypassed = [("x-forwarded-for", "10.9.9.5")];
    assert_eq!(t.post_with("app/version", &[], &bypassed).await.0, 200);
    assert_eq!(t.get_with("sync/maindata?rid=0", &bypassed).await.0, 200);
    // another client names the bypassed one's entry in its cookie: nothing
    for forged in ["bypass:10.9.9.5", "10.9.9.5", "bypass:127.0.0.1"] {
        let cookie = format!("SID={forged}");
        let other = [("x-forwarded-for", "203.0.113.7"), ("cookie", cookie.as_str())];
        assert_eq!(t.post_with("app/version", &[], &other).await.0, 403, "{forged}");
        assert_eq!(t.get_with("sync/maindata?rid=0", &other).await.0, 403, "{forged}");
    }
}

#[test]
fn settings_and_tags_share_a_single_writer() {
    let dir = tempfile::tempdir().unwrap();
    let web = super::WebUi::load(dir.path());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for n in 0..12 {
                web.tags.lock().push(format!("tag-{n}"));
                web.save_tags();
            }
        });
        for n in 0..12 {
            let mut next = web.settings.lock().clone();
            next.dyndns_domain = format!("host-{n}.example");
            web.store_settings(next).unwrap();
        }
    });
    let reloaded = super::WebUi::load(dir.path());
    assert_eq!(reloaded.tags.lock().len(), 12);
    assert_eq!(reloaded.settings.lock().dyndns_domain, "host-11.example");
}

#[test]
fn an_old_dyndns_password_survives_when_dpapi_fails() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("webui.json");
    std::fs::write(
        &file,
        r#"{"settings": {"dyndns_username": "me", "dyndns_password": "old secret"}, "tags": ["a"]}"#,
    )
    .unwrap();
    super::settings::tests_dpapi::FAILS.set(true);
    let web = super::WebUi::load(dir.path());
    // not rewritten without it, and still usable
    assert!(std::fs::read_to_string(&file).unwrap().contains("old secret"));
    assert_eq!(
        web.settings.lock().dyndns_password_plain().unwrap(),
        "old secret"
    );
    // other settings saved while DPAPI still fails: the password is written back as it was
    let mut next = web.settings.lock().clone();
    next.dyndns_password.clear();
    next.dyndns_domain = "me.example".into();
    web.store_settings(next).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("old secret") && text.contains("me.example"), "{text}");
    web.save_tags();
    assert!(std::fs::read_to_string(&file).unwrap().contains("old secret"));
    // DPAPI works again: the next save encrypts it and the plain text leaves the file
    super::settings::tests_dpapi::FAILS.set(false);
    let next = web.settings.lock().clone();
    web.store_settings(next).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains("old secret"), "{text}");
    let backup = std::fs::read_to_string(file.with_extension("json.bak")).unwrap();
    assert!(!backup.contains("old secret"), "{backup}");
    let s = web.settings.lock().clone();
    assert!(!s.dyndns_password_dpapi.is_empty());
    assert_eq!(s.dyndns_password_plain().unwrap(), "old secret");
    // and a later load reads the encrypted one
    let again = super::WebUi::load(dir.path());
    assert_eq!(
        again.settings.lock().dyndns_password_plain().unwrap(),
        "old secret"
    );
}

#[test]
fn air_adapter_list_is_read_again_after_a_second_or_a_link_change() {
    use std::{net::Ipv4Addr, time::Instant};

    use super::{AirLinkCache, AirLinkKey};
    let key = AirLinkKey {
        interface: "TorrentVPN".into(),
        up: Some(("TorrentVPN".into(), 7, Some(Ipv4Addr::new(10, 8, 0, 6)), None)),
    };
    let t0 = Instant::now();
    let c = AirLinkCache {
        at: t0,
        key: key.clone(),
        addrs: None,
    };
    assert!(c.fresh(&key, t0 + Duration::from_millis(500)));
    assert!(!c.fresh(&key, t0 + Duration::from_millis(1001)));
    // the link moved to another address, went down, or another adapter was picked: at once
    let mut moved = key.clone();
    moved.up = Some(("TorrentVPN".into(), 7, Some(Ipv4Addr::new(10, 8, 0, 7)), None));
    assert!(!c.fresh(&moved, t0));
    let down = AirLinkKey {
        up: None,
        ..key.clone()
    };
    assert!(!c.fresh(&down, t0));
    let other = AirLinkKey {
        interface: "Wi-Fi".into(),
        ..key
    };
    assert!(!c.fresh(&other, t0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_whitelisted_subnet_uses_local_names_and_empty_sign_ins_never_ban() {
    // 10.9.9.x needs no password; the test reaches it through a trusted proxy on 127.0.0.1
    let t = start(|s| {
        s.bypass_whitelist_enabled = true;
        s.bypass_whitelist = "10.9.9.0/24".into();
        s.reverse_proxy = true;
        s.trusted_proxies = "127.0.0.1".into();
        s.max_auth_fail = 2;
    })
    .await;
    let port = t.port;
    for host in ["nas", "sonarr", "nas.local", "pc.lan", "host.docker.internal", "10.0.0.2"] {
        let h = format!("{host}:{port}");
        let from = [("x-forwarded-for", "10.9.9.5"), ("host", h.as_str())];
        assert_eq!(t.post_with("app/version", &[], &from).await.0, 200, "{host}");
    }
    // a public name pointed here gets no bypass
    let rebound = format!("evil.example:{port}");
    let from = [("x-forwarded-for", "10.9.9.5"), ("host", rebound.as_str())];
    assert_eq!(t.post_with("app/version", &[], &from).await.0, 403);
    // a *arr app signing in with empty credentials: "Ok." every time, never a ban
    for host in ["sonarr", "evil.example"] {
        let h = format!("{host}:{port}");
        let from = [("x-forwarded-for", "10.9.9.5"), ("host", h.as_str())];
        for _ in 0..4 {
            let (status, body, _) = t
                .post_with("auth/login", &[("username", ""), ("password", "")], &from)
                .await;
            assert_eq!((status, body.as_str()), (200, "Ok."), "{host}");
        }
        // even with credentials that are wrong, a bypassed client is never counted
        if host == "sonarr" {
            for _ in 0..4 {
                let (status, body, _) = t
                    .post_with("auth/login", &[("username", "admin"), ("password", "old")], &from)
                    .await;
                assert_eq!((status, body.as_str()), (200, "Ok."));
            }
        }
    }
    assert!(!t.state.webui.auth.is_banned("10.9.9.5".parse().unwrap()));
    let h = format!("sonarr:{port}");
    let from = [("x-forwarded-for", "10.9.9.5"), ("host", h.as_str())];
    assert_eq!(t.post_with("app/version", &[], &from).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_localhost_bypass_refuses_a_rebound_name() {
    // the default server domains ("*") let any Host in for a signed-in client
    let t = start(|s| s.bypass_local_auth = true).await;
    let own = format!("127.0.0.1:{}", t.port);
    assert_eq!(t.post_with("app/version", &[], &[("host", &own)]).await.0, 200);
    let local = format!("localhost:{}", t.port);
    assert_eq!(t.post_with("app/version", &[], &[("host", &local)]).await.0, 200);
    // this computer's own names
    for name in super::auth::own_host_names() {
        let own = format!("{name}:{}", t.port);
        assert_eq!(t.post_with("app/version", &[], &[("host", &own)]).await.0, 200, "{name}");
    }
    // the localhost bypass stays strict: a LAN-style name is not this computer
    let lan = format!("printer.lan:{}", t.port);
    assert_eq!(t.post_with("app/version", &[], &[("host", &lan)]).await.0, 403);
    // a page on evil.example whose name now points at 127.0.0.1 (DNS rebinding)
    let rebound = format!("evil.example:{}", t.port);
    assert_eq!(t.post_with("app/version", &[], &[("host", &rebound)]).await.0, 403);
    // a real sign-in still works under any listed name, as in qBittorrent
    let (status, _, headers) = t
        .post_with(
            "auth/login",
            &[("username", "admin"), ("password", PASS)],
            &[("host", &rebound)],
        )
        .await;
    assert_eq!(status, 200);
    let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let signed_in = [("host", rebound.as_str()), ("cookie", cookie.as_str())];
    assert_eq!(t.post_with("app/version", &[], &signed_in).await.0, 200);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn the_dyndns_password_is_write_only_and_encrypted() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let secret = "dyn-secret-7731";
    let (status, body) = t
        .post(
            "app/setPreferences",
            &[("json", &format!(r#"{{"dyndns_username": "me", "dyndns_password": "{secret}"}}"#))],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let p = t.json("app/preferences").await;
    assert_eq!(p["dyndns_username"], "me");
    assert_eq!(p["dyndns_password"], "");
    let file = std::fs::read_to_string(t.dir.path().join("data").join("webui.json")).unwrap();
    assert!(!file.contains(secret));
    let s = t.state.webui.settings.lock().clone();
    assert_eq!(s.dyndns_password_plain().unwrap(), secret);
    // sending the blank value back (as clients do) keeps it
    let (status, _) = t
        .post("app/setPreferences", &[("json", r#"{"dyndns_password": ""}"#)])
        .await;
    assert_eq!(status, 200);
    let s = t.state.webui.settings.lock().clone();
    assert_eq!(s.dyndns_password_plain().unwrap(), secret);
    // an older file with the password in plain text is encrypted when it is read
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("webui.json"),
        format!(r#"{{"settings": {{"dyndns_password": "{secret}"}}}}"#),
    )
    .unwrap();
    let web = super::WebUi::load(dir.path());
    assert_eq!(web.settings.lock().dyndns_password_plain().unwrap(), secret);
    for name in ["webui.json", "webui.json.bak"] {
        let file = std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert!(!file.contains(secret), "{name}: {file}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_body_is_read_before_signing_in() {
    let mut t = start(|_| {}).await;
    // a large body to a call that needs a session: refused without reading it
    let big = vec![b'a'; 2 * 1024 * 1024];
    let r = t
        .http
        .post(format!("{}/api/v2/torrents/add", t.base))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(big.clone())
        .send()
        .await;
    if let Ok(r) = r {
        assert_eq!(r.status().as_u16(), 403);
    }
    // the sign-in itself takes only a small body
    let r = t
        .http
        .post(format!("{}/api/v2/auth/login", t.base))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(big)
        .send()
        .await;
    if let Ok(r) = r {
        assert_eq!(r.status().as_u16(), 413);
    }
    // and a normal sign-in still works, on a connection of its own (the ones above are closed
    // with their bodies unread)
    t.http = reqwest::Client::builder().no_proxy().build().unwrap();
    let (status, body) = t
        .post("auth/login", &[("username", "admin"), ("password", PASS)])
        .await;
    assert_eq!((status, body.as_str()), (200, "Ok."));
}

#[tokio::test(flavor = "multi_thread")]
async fn add_list_filter_sync_and_change_torrents() {
    let mut t = start(|_| {}).await;
    t.login().await;
    // maindata starts with a full update
    let first = t.json("sync/maindata?rid=0").await;
    assert_eq!(first["full_update"], true);
    assert_eq!(first["rid"], 1);
    assert!(first["torrents"].as_object().unwrap().is_empty());
    assert!(first["server_state"]["dl_info_speed"].is_number());

    let save = t.dir.path().join("downloads").display().to_string();
    let (a, hash_a) = make_torrent(
        "alpha.bin",
        &[1u8; 40_000],
        "http://tracker.example/announce",
    );
    let (b, hash_b) = make_torrent(
        "beta.bin",
        &[2u8; 20_000],
        "http://tracker.example/announce",
    );
    assert_eq!(
        t.post(
            "torrents/createCategory",
            &[("category", "films"), ("savePath", "")]
        )
        .await
        .0,
        200
    );
    let (status, body) = t
        .add_files(
            &[("a.torrent", a)],
            &[("savepath", &save), ("category", "films"), ("tags", "x,y")],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let added: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(added["success_count"], 1);
    assert_eq!(added["added_torrent_ids"][0], hash_a);
    let (status, body) = t
        .add_files(
            &[("b.torrent", b)],
            &[("savepath", &save), ("stopped", "true")],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    // a broken file is refused as qBittorrent does
    assert_eq!(
        t.add_files(&[("bad.torrent", b"not a torrent".to_vec())], &[])
            .await
            .0,
        415
    );

    // delta: only what changed since rid 1
    let second = t.json("sync/maindata?rid=1").await;
    assert!(second.get("full_update").is_none());
    assert_eq!(second["rid"], 2);
    let torrents = second["torrents"].as_object().unwrap();
    assert!(torrents.contains_key(&hash_a) && torrents.contains_key(&hash_b));
    assert_eq!(second["categories"]["films"]["name"], "films");
    let third = t.json("sync/maindata?rid=2").await;
    assert!(third.get("categories").is_none(), "{third}");
    assert!(third.get("torrents_removed").is_none());
    // an unknown rid gets everything again
    let again = t.json("sync/maindata?rid=77").await;
    assert_eq!(again["full_update"], true);

    // the list and its filters
    let all = t.json("torrents/info").await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    let a_row = all
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["hash"] == hash_a)
        .unwrap();
    assert_eq!(a_row["name"], "alpha.bin");
    assert_eq!(a_row["category"], "films");
    assert_eq!(a_row["tags"], "x, y");
    assert_eq!(a_row["total_size"], 40_000);
    assert_eq!(a_row["save_path"], save);
    let stopped = t.json("torrents/info?filter=stopped").await;
    assert_eq!(stopped.as_array().unwrap().len(), 1);
    assert_eq!(stopped[0]["hash"], hash_b);
    assert_eq!(stopped[0]["state"], "stoppedDL");
    let running = t.json("torrents/info?filter=running").await;
    assert_eq!(running.as_array().unwrap().len(), 1);
    assert_eq!(running[0]["hash"], hash_a);
    assert_eq!(
        t.json("torrents/info?category=films")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        t.json("torrents/info?category=")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(t.json("torrents/info?tag=y").await[0]["hash"], hash_a);
    let sorted = t.json("torrents/info?sort=name&reverse=true").await;
    assert_eq!(sorted[0]["name"], "beta.bin");
    let page = t.json("torrents/info?sort=name&limit=1&offset=1").await;
    assert_eq!(page.as_array().unwrap().len(), 1);
    assert_eq!(page[0]["name"], "beta.bin");
    // stopping and starting them all, or the ones named; a hash nobody has is left out
    for (call, hashes, running) in [
        ("torrents/stop", "all".to_owned(), 0),
        ("torrents/start", format!("{hash_b}|{}", "0".repeat(40)), 1),
        ("torrents/start", "all".to_owned(), 2),
        ("torrents/stop", hash_b.clone(), 1),
    ] {
        assert_eq!(t.post(call, &[("hashes", &hashes)]).await.0, 200);
        let now = t.json("torrents/info?filter=running").await;
        assert_eq!(now.as_array().unwrap().len(), running, "{call} {hashes}");
    }
    let by_hash = t.json(&format!("torrents/info?hashes={hash_b}")).await;
    assert_eq!(by_hash.as_array().unwrap().len(), 1);

    // setters, each through the engine
    assert_eq!(
        t.post("torrents/rename", &[("hash", &hash_a), ("name", "Alpha")])
            .await
            .0,
        200
    );
    assert_eq!(
        t.post(
            "torrents/setCategory",
            &[("hashes", &hash_b), ("category", "nope")]
        )
        .await
        .0,
        409
    );
    assert_eq!(
        t.post(
            "torrents/setCategory",
            &[("hashes", &hash_b), ("category", "films")]
        )
        .await
        .0,
        200
    );
    assert_eq!(
        t.post("torrents/removeTags", &[("hashes", &hash_a), ("tags", "x")])
            .await
            .0,
        200
    );
    assert_eq!(
        t.post(
            "torrents/setDownloadLimit",
            &[("hashes", &hash_a), ("limit", "102400")]
        )
        .await
        .0,
        200
    );
    assert_eq!(
        t.post("torrents/toggleSequentialDownload", &[("hashes", &hash_a)])
            .await
            .0,
        200
    );
    assert_eq!(
        t.post(
            "torrents/setShareLimits",
            &[
                ("hashes", &hash_a),
                ("ratioLimit", "1.5"),
                ("seedingTimeLimit", "-1"),
                ("inactiveSeedingTimeLimit", "-2"),
                ("shareLimitAction", "Stop"),
            ]
        )
        .await
        .0,
        200
    );
    let a = t.json(&format!("torrents/info?hashes={hash_a}")).await;
    let a = &a[0];
    assert_eq!(a["name"], "Alpha");
    assert_eq!(a["tags"], "y");
    assert_eq!(a["dl_limit"], 102_400);
    assert_eq!(a["seq_dl"], true);
    assert_eq!(a["ratio_limit"], 1.5);
    assert_eq!(a["seeding_time_limit"], -1);
    assert_eq!(a["inactive_seeding_time_limit"], -2);
    assert_eq!(a["share_limit_action"], "Stop");
    assert_eq!(
        t.json(&format!("torrents/info?hashes={hash_b}")).await[0]["category"],
        "films"
    );
    // details
    let props = t.json(&format!("torrents/properties?hash={hash_a}")).await;
    assert_eq!(props["pieces_num"], 3);
    assert_eq!(props["piece_size"], 16384);
    let files = t.json(&format!("torrents/files?hash={hash_a}")).await;
    assert_eq!(files[0]["name"], "alpha.bin");
    assert_eq!(files[0]["piece_range"], serde_json::json!([0, 2]));
    let hashes = t.json(&format!("torrents/pieceHashes?hash={hash_a}")).await;
    assert_eq!(hashes.as_array().unwrap().len(), 3);
    let trackers = t.json(&format!("torrents/trackers?hash={hash_a}")).await;
    assert_eq!(trackers[3]["url"], "http://tracker.example/announce");
    assert_eq!(t.get("torrents/properties?hash=00").await.0, 404);
    let tags = t.json("torrents/tags").await;
    assert!(tags.as_array().unwrap().contains(&serde_json::json!("x")));
    // preferences come from the real settings; unknown keys are fine
    let prefs = t.json("app/preferences").await;
    assert_eq!(prefs["web_ui_port"], t.port);
    assert!(prefs.get("web_ui_password").is_none());
    assert_eq!(
        t.post(
            "app/setPreferences",
            &[(
                "json",
                r#"{"max_active_downloads": 7, "no_such_key": 1, "dl_limit": 2048000}"#
            )]
        )
        .await
        .0,
        200
    );
    let s = t.state.engine.snapshot().settings.clone();
    assert_eq!(s.max_active_downloads, 7);
    assert_eq!(s.download_limit_kib, Some(2000));
    assert_eq!(t.get("transfer/downloadLimit").await.1, "2048000");

    // removed torrents show up as removed in the next delta
    let before = t.json("sync/maindata?rid=0").await["rid"].as_u64().unwrap();
    assert_eq!(
        t.post(
            "torrents/delete",
            &[("hashes", &hash_b), ("deleteFiles", "false")]
        )
        .await
        .0,
        200
    );
    let delta = t.json(&format!("sync/maindata?rid={before}")).await;
    assert_eq!(delta["torrents_removed"], serde_json::json!([hash_b]));
}

#[tokio::test(flavor = "multi_thread")]
async fn air_refusals_keep_their_status_and_words() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let content = vec![7u8; 30_000];
    let folder = t.dir.path().join("mine");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("own.bin"), &content).unwrap();
    let (torrent, hash) = make_torrent("own.bin", &content, "http://tracker.example/announce");
    let file = t.dir.path().join("own.torrent");
    std::fs::write(&file, torrent).unwrap();
    t.state.engine.add(&file, &folder).await.unwrap();
    let list = t.json("torrents/info").await;
    assert_eq!(list[0]["hash"], hash);
    assert_eq!(list[0]["bolttorrent_kind"], "air");
    // Air never deletes, renames or moves the owner's files
    let (status, body) = t
        .post(
            "torrents/delete",
            &[("hashes", &hash), ("deleteFiles", "true")],
        )
        .await;
    assert_eq!(status, 409);
    assert!(body.contains("Air"), "{body}");
    let (status, body) = t
        .post(
            "torrents/renameFile",
            &[
                ("hash", &hash),
                ("oldPath", "own.bin"),
                ("newPath", "other.bin"),
            ],
        )
        .await;
    assert_eq!(status, 409);
    assert!(body.contains("Air"), "{body}");
    assert!(folder.join("own.bin").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn search_over_torznab_and_plugins() {
    let mut t = start(|_| {}).await;
    t.login().await;
    // nothing to search with yet
    assert_eq!(t.json("search/plugins").await, serde_json::json!([]));
    let (status, body) = t.post("search/start", &[("pattern", "ubuntu")]).await;
    assert_eq!(status, 409, "{body}");
    // one Torznab indexer on this computer
    let answer = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
<item><title>Ubuntu ISO</title><link>http://127.0.0.1/dl/1</link><size>100</size>
<torznab:attr name="seeders" value="7"/><torznab:attr name="peers" value="9"/></item>
<item><title>Ubuntu server</title><link>http://127.0.0.1/dl/2</link>
<torznab:attr name="magneturl" value="magnet:?xt=urn:btih:ee"/>
<torznab:attr name="seeders" value="50"/></item>
</channel></rss>"#;
    let base = crate::testserver::serve(move |_| crate::testserver::Reply::ok(answer)).await;
    t.state
        .indexers
        .set(vec![crate::search::Indexer {
            name: "local".into(),
            url: format!("{base}/api"),
            api_key: "k".into(),
            enabled: true,
        }])
        .unwrap();
    let plugins = t.json("search/plugins").await;
    assert_eq!(plugins[0]["name"], "torznab:local");
    assert_eq!(plugins[0]["enabled"], true);
    assert_eq!(plugins[0]["supportedCategories"][0]["id"], "all");
    // a plugin that isn't installed is refused
    let (status, _) = t
        .post("search/start", &[("pattern", "ubuntu"), ("plugins", "nope")])
        .await;
    assert_eq!(status, 409);
    let (status, body) = t
        .post(
            "search/start",
            &[
                ("pattern", "ubuntu"),
                ("plugins", "torznab:local"),
                ("category", "all"),
            ],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_u64()
        .unwrap();
    let mut results = Value::Null;
    for _ in 0..100 {
        results = t.json(&format!("search/results?id={id}")).await;
        if results["status"] == "Stopped" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(results["status"], "Stopped");
    assert_eq!(results["total"], 2, "{results}");
    let names: Vec<&str> = results["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["fileName"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"Ubuntu ISO") && names.contains(&"Ubuntu server"));
    assert_eq!(results["results"][0]["engineName"], "local");
    let one = t.json(&format!("search/results?id={id}&limit=1&offset=1")).await;
    assert_eq!(one["results"].as_array().unwrap().len(), 1);
    let status_list = t.json("search/status").await;
    assert_eq!(status_list[0]["id"], id);
    assert_eq!(status_list[0]["total"], 2);
    assert_eq!(status_list[0]["plugins"], "torznab:local");
    // indexers are set in Settings, not through the plugin endpoints
    let (status, _) = t
        .post(
            "search/enablePlugin",
            &[("names", "torznab:local"), ("enable", "false")],
        )
        .await;
    assert_eq!(status, 409);
    let (status, _) = t.post("search/delete", &[("id", &id.to_string())]).await;
    assert_eq!(status, 200);
    let (status, _) = t.get(&format!("search/results?id={id}")).await;
    assert_eq!(status, 404);
}

/// The Python plugins through `search/*` (skipped with a note when this computer has no
/// Python, like the plugins' own tests).
#[tokio::test(flavor = "multi_thread")]
async fn search_plugins_install_search_and_uninstall() {
    if !matches!(
        crate::plugins::python::detect(""),
        crate::plugins::python::Detected::Ok(_)
    ) {
        eprintln!("No usable Python on this computer: the plugin search is skipped");
        return;
    }
    let mut t = start(|_| {}).await;
    t.login().await;
    let file = t.dir.path().join("webfake.py");
    std::fs::write(
        &file,
        r#"#VERSION: 1.0
from novaprinter import prettyPrinter

class webfake(object):
    url = 'https://fake.example'
    name = 'Web Fake'
    supported_categories = {'all': '', 'movies': '6'}

    def search(self, what, cat='all'):
        prettyPrinter({'link': 'magnet:?xt=urn:btih:aa', 'name': 'found ' + what, 'size': '1 GB',
                       'seeds': 5, 'leech': 1, 'engine_url': self.url,
                       'desc_link': self.url + '/x'})

    def download_torrent(self, info):
        print('magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567 ' + info)
"#,
    )
    .unwrap();
    let (status, body) = t
        .post(
            "search/installPlugin",
            &[("sources", &file.display().to_string())],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let plugins = t.json("search/plugins").await;
    assert_eq!(plugins[0]["name"], "webfake");
    assert_eq!(plugins[0]["fullName"], "Web Fake");
    assert_eq!(plugins[0]["version"], "1.0");
    assert_eq!(plugins[0]["supportedCategories"][1]["id"], "movies");
    let (status, body) = t
        .post(
            "search/start",
            &[("pattern", "sintel"), ("plugins", "enabled"), ("category", "movies")],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_u64()
        .unwrap();
    let mut results = Value::Null;
    for _ in 0..600 {
        results = t.json(&format!("search/results?id={id}")).await;
        if results["status"] == "Stopped" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(results["total"], 1, "{results}");
    let r = &results["results"][0];
    assert_eq!(r["fileName"], "found sintel");
    assert_eq!(r["engineName"], "Web Fake");
    assert_eq!(r["siteUrl"], "https://fake.example");
    assert_eq!(r["nbSeeders"], 5);
    // its own download may answer with a magnet
    let link = "https://fake.example/1".to_owned();
    let got = super::search::BoltTorrent
        .download(t.state.clone(), "webfake".into(), link)
        .await
        .unwrap();
    assert!(matches!(got, Some(bolttorrent_core::Source::Magnet(m)) if m.ends_with("4567")));
    // switched off, then removed
    let (status, _) = t
        .post(
            "search/enablePlugin",
            &[("names", "webfake"), ("enable", "false")],
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(t.json("search/plugins").await[0]["enabled"], false);
    let (status, _) = t
        .post("search/uninstallPlugin", &[("names", "webfake")])
        .await;
    assert_eq!(status, 200);
    assert_eq!(t.json("search/plugins").await, serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn rss_folders_feeds_and_rules() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let ok = |r: (u16, String)| assert_eq!(r.0, 200, "{}", r.1);
    ok(t.post("rss/addFolder", &[("path", "TV")]).await);
    ok(t.post("rss/addFolder", &[("path", "TV\\Shows")]).await);
    ok(t.post(
        "rss/addFeed",
        &[("url", "https://feeds.example/a.xml"), ("path", "TV\\Shows\\Alpha")],
    )
    .await);
    ok(t.post("rss/addFeed", &[("url", "https://feeds.example/b.xml"), ("path", "Beta")])
        .await);
    // a feed in a folder that isn't there
    let (status, _) = t
        .post(
            "rss/addFeed",
            &[("url", "https://feeds.example/c.xml"), ("path", "Nope\\Gamma")],
        )
        .await;
    assert_eq!(status, 409);
    let items = t.json("rss/items").await;
    assert_eq!(items["TV"]["Shows"]["Alpha"]["url"], "https://feeds.example/a.xml");
    assert_eq!(items["Beta"]["url"], "https://feeds.example/b.xml");
    let alpha_uid = items["TV"]["Shows"]["Alpha"]["uid"].as_str().unwrap().to_owned();
    // rename and move a feed, rename a folder
    ok(t.post(
        "rss/moveItem",
        &[("itemPath", "Beta"), ("destPath", "TV\\Bravo")],
    )
    .await);
    ok(t.post(
        "rss/moveItem",
        &[("itemPath", "TV\\Shows"), ("destPath", "TV\\Series")],
    )
    .await);
    let items = t.json("rss/items?withData=true").await;
    assert_eq!(items["TV"]["Bravo"]["url"], "https://feeds.example/b.xml");
    assert_eq!(items["TV"]["Series"]["Alpha"]["articles"], serde_json::json!([]));
    ok(t.post("rss/markAsRead", &[("itemPath", "TV")]).await);
    // a rule with qBittorrent 5's fields, kept through the round trip
    let def = serde_json::json!({
        "enabled": true,
        "mustContain": "alpha",
        "mustNotContain": "cam|ts",
        "useRegex": false,
        "episodeFilter": "1x2;8-15;",
        "smartFilter": true,
        "ignoreDays": 3,
        "affectedFeeds": ["https://feeds.example/a.xml"],
        "torrentParams": {
            "category": "",
            "tags": ["tv", "hd"],
            "content_layout": "Subfolder",
            "stopped": true,
        },
    });
    ok(t.post(
        "rss/setRule",
        &[("ruleName", "Alpha rule"), ("ruleDef", &def.to_string())],
    )
    .await);
    let rules = t.json("rss/rules").await;
    let r = &rules["Alpha rule"];
    assert_eq!(r["episodeFilter"], "1x2;8-15;", "{rules}");
    assert_eq!(r["smartFilter"], true);
    assert_eq!(r["ignoreDays"], 3);
    assert_eq!(r["mustNotContain"], "cam|ts");
    assert_eq!(r["affectedFeeds"], serde_json::json!(["https://feeds.example/a.xml"]));
    assert_eq!(r["torrentParams"]["tags"], serde_json::json!(["tv", "hd"]));
    assert_eq!(r["torrentParams"]["content_layout"], "Subfolder");
    // a new address for the feed keeps the rule pointing at it
    ok(t.post(
        "rss/setFeedURL",
        &[("path", "TV\\Series\\Alpha"), ("url", "https://feeds.example/a2.xml")],
    )
    .await);
    let items = t.json("rss/items").await;
    assert_eq!(items["TV"]["Series"]["Alpha"]["url"], "https://feeds.example/a2.xml");
    assert_eq!(
        items["TV"]["Series"]["Alpha"]["uid"],
        alpha_uid.as_str(),
        "the same feed, with its articles and what was downloaded from it"
    );
    let rules = t.json("rss/rules").await;
    assert_eq!(
        rules["Alpha rule"]["affectedFeeds"],
        serde_json::json!(["https://feeds.example/a2.xml"])
    );
    let (status, _) = t
        .post(
            "rss/setFeedRefreshInterval",
            &[("path", "TV\\Bravo"), ("refreshInterval", "600")],
        )
        .await;
    assert_eq!(status, 409);
    // a new rule as qBittorrent's own page makes it, empty at first: it takes nothing
    ok(t.post("rss/setRule", &[("ruleName", "New"), ("ruleDef", "{}")]).await);
    assert!(t.state.rss.rules().last().unwrap().has_no_feeds());
    let rules = t.json("rss/rules").await;
    assert_eq!(rules["New"]["affectedFeeds"], serde_json::json!([]));
    // a folder goes with what is in it
    ok(t.post("rss/removeItem", &[("path", "TV")]).await);
    assert_eq!(t.json("rss/items").await, serde_json::json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_and_rss_preferences() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let prefs = serde_json::json!({
        "mail_notification_enabled": true,
        "mail_notification_sender": "bolttorrent@example.org",
        "mail_notification_email": "me@example.org",
        "mail_notification_smtp": "127.0.0.1:1",
        "mail_notification_ssl_enabled": false,
        "mail_notification_auth_enabled": false,
        "autorun_on_torrent_added_enabled": true,
        "autorun_on_torrent_added_program": "notepad.exe \"%F\"",
        "rss_processing_enabled": false,
        "rss_max_articles_per_feed": 120,
        "rss_download_repack_proper_episodes": false,
        "rss_smart_episode_filters": "s(\\d+)e(\\d+)\n(\\d+)x(\\d+)",
    });
    let (status, body) = t
        .post("app/setPreferences", &[("json", &prefs.to_string())])
        .await;
    assert_eq!(status, 200, "{body}");
    let p = t.json("app/preferences").await;
    assert_eq!(p["mail_notification_enabled"], true);
    assert_eq!(p["mail_notification_email"], "me@example.org");
    assert_eq!(p["mail_notification_smtp"], "127.0.0.1:1");
    assert_eq!(p["mail_notification_password"], "");
    assert_eq!(p["autorun_on_torrent_added_enabled"], true);
    assert_eq!(p["autorun_on_torrent_added_program"], "notepad.exe \"%F\"");
    assert_eq!(p["rss_processing_enabled"], false);
    assert_eq!(p["rss_max_articles_per_feed"], 120);
    assert_eq!(p["rss_download_repack_proper_episodes"], false);
    assert_eq!(
        p["rss_smart_episode_filters"],
        "s(\\d+)e(\\d+)\n(\\d+)x(\\d+)"
    );
    // nothing listens on port 1: the test message fails with the mailer's words
    let (status, body) = t.post("app/sendTestEmail", &[]).await;
    assert_eq!(status, 409, "{body}");
    assert!(!body.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn creator_makes_hybrid_and_v2_and_the_session_pauses() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let folder = t.dir.path().join("made");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.bin"), vec![5u8; 50_000]).unwrap();
    std::fs::write(folder.join(".hidden"), b"x").unwrap();
    let make = |format: &'static str| {
        let folder = folder.display().to_string();
        (format, folder)
    };
    for (format, folder) in [make("v2"), make("hybrid")] {
        let (status, body) = t
            .post(
                "torrentcreator/addTask",
                &[
                    ("sourcePath", &folder),
                    ("format", format),
                    ("trackers", "http://a.example/announce||http://b.example/announce"),
                    ("urlSeeds", "http://ws.example/files/"),
                    ("source", "TRACKERX"),
                    ("private", "true"),
                ],
            )
            .await;
        assert_eq!(status, 200, "{body}");
        let id = serde_json::from_str::<Value>(&body).unwrap()["taskID"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut st = Value::Null;
        for _ in 0..200 {
            st = t.json(&format!("torrentcreator/status?taskID={id}")).await;
            if st[0]["status"] == "Finished" || st[0]["status"] == "Failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(st[0]["status"], "Finished", "{st}");
        assert_eq!(st[0]["format"], format);
        assert_eq!(st[0]["source"], "TRACKERX");
        assert_eq!(st[0]["urlSeeds"], serde_json::json!(["http://ws.example/files/"]));
        assert_eq!(st[0]["ignoreDotfiles"], true);
        let r = t
            .http
            .get(format!("{}/api/v2/torrentcreator/torrentFile?taskID={id}", t.base))
            .headers(t.headers(&[]))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let bytes = r.bytes().await.unwrap();
        let root = super::bencode::parse(&bytes).unwrap();
        let info = root.get("info").unwrap();
        assert!(matches!(info.get("meta version"), Some(B::Int(2))));
        assert_eq!(info.get("pieces").is_some(), format == "hybrid");
        assert!(matches!(info.get("source"), Some(B::Bytes(s)) if s == b"TRACKERX"));
        assert!(matches!(info.get("private"), Some(B::Int(1))));
        assert!(root.get("url-list").is_some());
        // two tiers
        assert!(matches!(root.get("announce-list"), Some(B::List(l)) if l.len() == 2));
    }
    // the Web UI never adds to Air: seeding the new torrent is refused, nothing is made
    let src = folder.display().to_string();
    let (status, body) = t
        .post("torrentcreator/addTask", &[("sourcePath", &src), ("startSeeding", "true")])
        .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("startSeeding"), "{body}");
    assert!(t.state.engine.snapshot().torrents.is_empty());
    // an existing file is never overwritten
    let taken = t.dir.path().join("taken.torrent");
    std::fs::write(&taken, b"keep me").unwrap();
    let taken_s = taken.display().to_string();
    let (status, body) = t
        .post(
            "torrentcreator/addTask",
            &[("sourcePath", &src), ("torrentFilePath", &taken_s)],
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
    let (status, _) = t
        .post(
            "torrentcreator/addTask",
            &[("sourcePath", &src), ("torrentFilePath", "relative.torrent")],
        )
        .await;
    assert_eq!(status, 400);
    // a new name is written
    let fresh = t.dir.path().join("out").join("fresh.torrent");
    let fresh_s = fresh.display().to_string();
    let (status, body) = t
        .post(
            "torrentcreator/addTask",
            &[("sourcePath", &src), ("torrentFilePath", &fresh_s)],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    for _ in 0..200 {
        if std::fs::metadata(&fresh).is_ok_and(|m| m.len() > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(super::bencode::parse(&std::fs::read(&fresh).unwrap()).is_some());
    // the whole session, as qBittorrent 5.3
    let (status, _) = t.post("transfer/pauseSession", &[]).await;
    assert_eq!(status, 204);
    let main = t.json("sync/maindata?rid=0").await;
    assert!(main["server_state"]["session_state"].is_boolean());
    let (status, _) = t.post("transfer/resumeSession", &[]).await;
    assert_eq!(status, 204);
    let (status, _) = t.get("transfer/pauseSession").await;
    assert_eq!(status, 405);
}

#[tokio::test(flavor = "multi_thread")]
async fn web_seeds_and_availability() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let (torrent, hash) = make_torrent(
        "ws.bin",
        &[3u8; 40_000],
        "http://tracker.example/announce",
    );
    let save = t.dir.path().join("downloads").display().to_string();
    let (status, body) = t
        .add_files(&[("ws.torrent", torrent)], &[("savepath", &save), ("stopped", "true")])
        .await;
    assert_eq!(status, 200, "{body}");
    let seeds = |v: Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s["url"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(seeds(t.json(&format!("torrents/webseeds?hash={hash}")).await).is_empty());
    let (status, body) = t
        .post(
            "torrents/addWebSeeds",
            &[
                ("hash", &hash),
                ("urls", "http://ws.example/a/|http://ws.example/b/"),
            ],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        seeds(t.json(&format!("torrents/webseeds?hash={hash}")).await),
        ["http://ws.example/a/", "http://ws.example/b/"]
    );
    let (status, _) = t
        .post(
            "torrents/editWebSeed",
            &[
                ("hash", &hash),
                ("origUrl", "http://ws.example/a/"),
                ("newUrl", "https://ws.example/c/"),
            ],
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = t
        .post(
            "torrents/removeWebSeeds",
            &[("hash", &hash), ("urls", "http://ws.example/b/")],
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        seeds(t.json(&format!("torrents/webseeds?hash={hash}")).await),
        ["https://ws.example/c/"]
    );
    // a bad address is 400, a missing one 409, as in qBittorrent
    let (status, _) = t
        .post(
            "torrents/addWebSeeds",
            &[("hash", &hash), ("urls", "ftp://ws.example/")],
        )
        .await;
    assert_eq!(status, 400);
    let (status, _) = t
        .post(
            "torrents/editWebSeed",
            &[
                ("hash", &hash),
                ("origUrl", "http://nowhere/"),
                ("newUrl", "http://ws.example/d/"),
            ],
        )
        .await;
    assert_eq!(status, 409);
    // a stopped torrent has no availability: -1, as qBittorrent shows it
    let info = t.json(&format!("torrents/info?hashes={hash}")).await;
    assert_eq!(info[0]["availability"], -1.0);
    let files = t.json(&format!("torrents/files?hash={hash}")).await;
    assert_eq!(files[0]["availability"], -1.0);
    // peers come with qBittorrent's fields even when there are none
    let peers = t.json(&format!("sync/torrentPeers?hash={hash}&rid=0")).await;
    assert_eq!(peers["show_flags"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_behind_an_https_proxy_is_not_another_site() {
    let t = start(|s| {
        s.reverse_proxy = true;
        s.trusted_proxies = "127.0.0.1".into();
    })
    .await;
    let login = [("username", "admin"), ("password", PASS)];
    let page = ("referer", "https://qb.example.com/");
    let origin = ("origin", "https://qb.example.com");
    let https = ("x-forwarded-proto", "https");
    // Caddy, Traefik: the name is passed on, HTTPS ends at the proxy
    let (status, body, headers) = t
        .post_with("auth/login", &login, &[("host", "qb.example.com"), origin, page, https])
        .await;
    assert_eq!(status, 200, "{body}");
    // the browser talks HTTPS, so the cookie is for HTTPS only
    assert!(headers["set-cookie"].to_str().unwrap().ends_with("; Secure"));
    // qBittorrent's nginx example: the name comes in X-Forwarded-Host
    let host = format!("127.0.0.1:{}", t.port);
    let nginx = [("host", host.as_str()), ("x-forwarded-host", "qb.example.com"), origin, page];
    let (status, body, headers) = t.post_with("auth/login", &login, &nginx).await;
    assert_eq!(status, 200, "{body}");
    assert!(!headers["set-cookie"].to_str().unwrap().contains("Secure"));
    // another site stays another site
    let evil = [("host", "qb.example.com"), ("origin", "https://evil.example"), https];
    assert_eq!(t.post_with("auth/login", &login, &evil).await.0, 401);
    // and nobody but the listed proxy is believed
    let mut s = t.state.webui.settings.lock().clone();
    s.trusted_proxies = "192.0.2.1".into();
    t.state.webui.store_settings(s).unwrap();
    assert_eq!(t.post_with("auth/login", &login, &nginx).await.0, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_gets_a_cookie_of_this_port() {
    let t = start(|_| {}).await;
    let login = [("username", "admin"), ("password", PASS)];
    let browser = ("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)");
    let (_, _, headers) = t.post_with("auth/login", &login, &[browser]).await;
    let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let (name, sid) = cookie.split_once('=').unwrap();
    assert_eq!(name, format!("QBT_SID_{}", t.port));
    // the SID of a qBittorrent on another port of this computer does not get in its way
    let both = format!("SID={}; {cookie}", "n".repeat(32));
    assert_eq!(t.post_with("app/version", &[], &[browser, ("cookie", &both)]).await.0, 200);
    // the older name is read as well
    let old = format!("SID={sid}");
    assert_eq!(t.post_with("app/version", &[], &[("cookie", &old)]).await.0, 200);
    let (_, _, headers) = t.post_with("auth/logout", &[], &[browser, ("cookie", &both)]).await;
    let gone = headers["set-cookie"].to_str().unwrap();
    assert!(gone.starts_with(&format!("{name}=; Max-Age=0")), "{gone}");
    assert_eq!(t.post_with("app/version", &[], &[("cookie", &cookie)]).await.0, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_clients_without_a_sign_in_each_get_their_own_changes() {
    let t = start(|s| s.bypass_local_auth = true).await;
    let mut cookies = Vec::new();
    for _ in 0..2 {
        let r = t.http.get(format!("{}/api/v2/app/version", t.base)).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let cookie = r.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        cookies.push(cookie.to_owned());
    }
    assert_ne!(cookies[0], cookies[1]);
    let poll = async |cookie: &str, rid: u64| -> Value {
        let (status, body) = t
            .get_with(&format!("sync/maindata?rid={rid}"), &[("cookie", cookie)])
            .await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };
    for c in &cookies {
        assert_eq!(poll(c, 0).await["full_update"], true);
    }
    for rid in 1..4 {
        for c in &cookies {
            let d = poll(c, rid).await;
            assert!(d.get("full_update").is_none(), "{d}");
            assert_eq!(d["rid"], rid + 1);
        }
    }
    // the cookie alone opens nothing: without the bypass it is no session
    let mut s = t.state.webui.settings.lock().clone();
    s.bypass_local_auth = false;
    t.state.webui.store_settings(s).unwrap();
    assert_eq!(t.get_with("app/version", &[("cookie", &cookies[0])]).await.0, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_made_in_the_window_reach_the_web_ui() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let save = t.dir.path().join("downloads").display().to_string();
    let (torrent, hash) = make_torrent("old.bin", &[4u8; 30_000], "http://one.example/announce");
    let (status, body) = t
        .add_files(&[("a.torrent", torrent)], &[("savepath", &save), ("stopped", "true")])
        .await;
    assert_eq!(status, 200, "{body}");
    let first = t.json("sync/maindata?rid=0").await;
    let row = &first["torrents"][&hash];
    assert!(row["content_path"].as_str().unwrap().ends_with("old.bin"));
    assert_eq!(row["trackers_count"], 1);
    // behind the Web UI's back, as the window does it
    let engine = t.state.engine.clone();
    engine
        .add_trackers(&hash, vec!["http://two.example/announce".into()])
        .await
        .unwrap();
    engine
        .rename_path(&hash, vec!["old.bin".into()], "new.bin".into())
        .await
        .unwrap();
    let d = t.json("sync/maindata?rid=1").await;
    let row = &d["torrents"][&hash];
    assert!(row["content_path"].as_str().unwrap().ends_with("new.bin"), "{d}");
    assert_eq!(row["trackers_count"], 2);
    assert!(row["magnet_uri"].as_str().unwrap().contains("two.example"));
    assert!(d["trackers"].as_object().unwrap().contains_key("http://two.example/announce"));
    // a torrent that is gone leaves nothing behind
    assert_eq!(t.state.webui.info.lock().len(), 1);
    engine.remove(&hash, false).await.unwrap();
    t.json("sync/maindata?rid=2").await;
    assert!(t.state.webui.info.lock().is_empty());
    assert!(t.state.webui.activity.lock().is_empty());
}

/// Waits until `f` says yes; panics after ten seconds.
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}");
}

/// Sends a POST and hangs up without waiting for the answer, like a closed browser tab.
async fn post_and_leave(t: &T, path: &str, pairs: &[(&str, &str)]) {
    use tokio::io::AsyncWriteExt as _;
    let body = form(pairs);
    let head = format!(
        "POST /api/v2/{path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nCookie: SID={}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        t.port,
        t.sid.as_ref().unwrap(),
        body.len()
    );
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", t.port)).await.unwrap();
    s.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(s);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_is_finished_when_its_client_leaves() {
    let mut t = start(|_| {}).await;
    t.login().await;
    // the password is hashed first, which takes a while: the client is gone by then
    let before = t.state.webui.settings.lock().password_hash.clone();
    post_and_leave(
        &t,
        "app/setPreferences",
        &[("json", r#"{"web_ui_password": "another one", "dl_limit": 1024000}"#)],
    )
    .await;
    until("the new password is kept", || {
        t.state.webui.settings.lock().password_hash != before
    })
    .await;
    assert_eq!(t.state.engine.snapshot().settings.download_limit_kib, Some(1000));
}

#[tokio::test(flavor = "multi_thread")]
async fn set_location_answers_at_once_and_moves_them_all() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let save = t.dir.path().join("downloads").display().to_string();
    let mut hashes = Vec::new();
    for n in 0..3u8 {
        let (torrent, hash) =
            make_torrent(&format!("f{n}.bin"), &[n; 30_000], "http://tracker.example/announce");
        let (status, body) = t
            .add_files(&[("a.torrent", torrent)], &[("savepath", &save), ("stopped", "true")])
            .await;
        assert_eq!(status, 200, "{body}");
        hashes.push(hash);
    }
    let other = t.dir.path().join("other disk");
    let target = other.display().to_string();
    post_and_leave(
        &t,
        "torrents/setLocation",
        &[("hashes", &hashes.join("|")), ("location", &target)],
    )
    .await;
    until("all three are moved", || {
        let snap = t.state.engine.snapshot();
        hashes
            .iter()
            .all(|h| snap.torrents.iter().any(|x| &x.info_hash == h && x.folder == other))
    })
    .await;
    // there already: nothing to do and nothing to complain about; a move that fails is told in
    // the journal, for the answer was given before it began
    let events = t.state.engine.events().len();
    let place = [("hashes", hashes[0].as_str()), ("location", target.as_str())];
    assert_eq!(t.post("torrents/setLocation", &place).await.0, 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(t.state.engine.events().len(), events);
    let taken = t.dir.path().join("taken");
    std::fs::create_dir_all(&taken).unwrap();
    std::fs::write(taken.join("f0.bin"), b"someone else's").unwrap();
    let taken = taken.display().to_string();
    let place = [("hashes", hashes[0].as_str()), ("location", taken.as_str())];
    assert_eq!(t.post("torrents/setLocation", &place).await.0, 200);
    until("the failure is in the journal", || {
        t.state.engine.events().iter().any(|e| e.text.starts_with("The files were not moved: "))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_port_or_certificate_that_does_not_work_is_refused() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let set = async |t: &T, json: String| t.post("app/setPreferences", &[("json", &json)]).await;
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = busy.local_addr().unwrap().port();
    let before = t.state.webui.settings.lock().clone();
    let nowhere = t.dir.path().join("none.pem").display().to_string().replace('\\', "\\\\");
    for json in [
        format!(r#"{{"web_ui_port": {taken}}}"#),
        format!(
            r#"{{"use_https": true, "web_ui_https_cert_path": "{nowhere}", "web_ui_https_key_path": "{nowhere}"}}"#
        ),
        // an address no adapter of this computer has
        r#"{"web_ui_address": "192.0.2.77"}"#.to_owned(),
    ] {
        let (status, body) = set(&t, json.clone()).await;
        assert_eq!(status, 400, "{json}: {body}");
        assert!(!body.is_empty());
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(*t.state.webui.settings.lock(), before, "nothing is kept");
    assert_eq!(t.get("app/version").await.0, 200, "the old address still answers");
    // the window's own way in refuses the same
    let services = crate::Services { state: t.state.clone() };
    let mut wrong = before.clone();
    wrong.port = taken;
    assert!(services.set_webui(wrong, None).await.is_err());
    assert_eq!(t.get("app/version").await.0, 200);
    // a free port: the answer comes first, then the Web UI is there and nowhere else
    let next = free_port();
    let (status, body) = set(&t, format!(r#"{{"web_ui_port": {next}}}"#)).await;
    assert_eq!(status, 200, "{body}");
    until("the new port answers", || {
        let st = t.state.webui.status.lock();
        st.listening.iter().any(|a| a.port() == next)
    })
    .await;
    assert!(t.http.get(format!("{}/", t.base)).send().await.is_err());
    t.base = format!("http://127.0.0.1:{next}");
    t.port = next;
    assert_eq!(t.get("app/version").await.0, 403, "everybody signs in again");
    t.login().await;
    // another name on the same port: no new listener, but everybody signs in again
    let (status, _) = set(&t, r#"{"web_ui_username": "owner"}"#.to_owned()).await;
    assert_eq!(status, 200);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(t.get("app/version").await.0, 403);
    let login = [("username", "owner"), ("password", PASS)];
    assert_eq!(t.post("auth/login", &login).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_web_ui_that_could_not_start_tries_again() {
    let t = start(|_| {}).await;
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    // as it is after a start of BoltTorrent while another program has the port
    let running = t.state.webui.running.lock().take().unwrap();
    running.stop().await;
    t.state.webui.settings.lock().port = port;
    super::upkeep(&t.state).await;
    {
        let st = t.state.webui.status.lock();
        assert!(st.listening.is_empty() && st.error.is_some());
    }
    // it does not work now anyway: other settings are taken, not refused
    let services = crate::Services { state: t.state.clone() };
    let mut other = t.state.webui.settings.lock().clone();
    other.username = "owner".into();
    services.set_webui(other, None).await.unwrap();
    assert_eq!(t.state.webui.settings.lock().username, "owner");
    drop(busy);
    super::upkeep(&t.state).await;
    let st = t.state.webui.status.lock().clone();
    assert_eq!(st.listening.len(), 1);
    assert_eq!((st.listening[0].port(), st.error), (port, None));
    let r = t.http.get(format!("http://127.0.0.1:{port}/")).send().await.unwrap();
    assert_eq!(r.status(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewed_certificate_is_taken_without_a_restart() {
    use tokio_rustls::rustls::{self, pki_types::ServerName};
    let dir = tempfile::tempdir().unwrap();
    let (cert_file, key_file) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    let make = || rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (first, second) = (make(), make());
    std::fs::write(&cert_file, first.cert.pem()).unwrap();
    std::fs::write(&key_file, first.key_pair.serialize_pem()).unwrap();
    let t = start(|s| {
        s.https = true;
        s.cert_path = cert_file.display().to_string();
        s.key_path = key_file.display().to_string();
    })
    .await;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(first.cert.der().clone()).unwrap();
    roots.add(second.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
    let port = t.port;
    let shown = async || {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        tls.get_ref().1.peer_certificates().unwrap()[0].clone()
    };
    assert_eq!(&shown().await, first.cert.der());
    // half way through a renewal the two files do not fit: the old one stays
    std::fs::write(&cert_file, second.cert.pem() + "\n").unwrap();
    super::upkeep(&t.state).await;
    assert_eq!(&shown().await, first.cert.der());
    assert!(t.state.webui.status.lock().error.is_some(), "Settings say so");
    std::fs::write(&key_file, second.key_pair.serialize_pem() + "\n").unwrap();
    super::upkeep(&t.state).await;
    assert_eq!(&shown().await, second.cert.der());
    assert_eq!(t.state.webui.status.lock().error, None);

    // other files, chosen in the window one after the other: the old certificate goes on until
    // the two fit
    let (cert2, key2) = (dir.path().join("cert2.pem"), dir.path().join("key2.pem"));
    std::fs::write(&cert2, first.cert.pem()).unwrap();
    std::fs::write(&key2, first.key_pair.serialize_pem()).unwrap();
    let services = crate::Services { state: t.state.clone() };
    let mut s = t.state.webui.settings.lock().clone();
    s.cert_path = cert2.display().to_string();
    services.set_webui(s.clone(), None).await.unwrap();
    assert_eq!(&shown().await, second.cert.der());
    {
        let st = t.state.webui.status.lock();
        assert!(st.error.is_some() && !st.listening.is_empty());
    }
    s.key_path = key2.display().to_string();
    services.set_webui(s, None).await.unwrap();
    assert_eq!(&shown().await, first.cert.der());
    assert_eq!(t.state.webui.status.lock().error, None);
}

/// A client that shows the whole page of settings sends all of it back to change one thing.
#[tokio::test(flavor = "multi_thread")]
async fn preferences_sent_back_as_they_came_change_nothing() {
    let mut t = start(|s| {
        s.custom_headers = "X-One: 1\r\nX-Two:  2 ".into();
        s.trusted_proxies = "10.0.0.1 ; 10.0.0.2".into();
    })
    .await;
    t.login().await;
    let services = crate::Services { state: t.state.clone() };
    let engine = t.state.engine.clone();
    // what qBittorrent's names cannot say exactly
    let mut app = services.app_settings();
    app.schedule.enabled = true;
    app.schedule.days = vec![1, 3, 5];
    app.run_on_done = Some("notepad.exe \"%F\"".into());
    app.rss_refresh_mins = 45;
    app.resolve_peer_hosts = true;
    app.behaviour.log_file.keep = 3;
    services.set_app_settings(app).await.unwrap();
    let mut o = bolttorrent_core::EngineOptions {
        peer_limit_global: Some(300),
        peer_limit_default: None,
        max_active_seeds: Some(4),
        default_seed_time_mins: Some(90),
        move_completed_to: None,
        blocklist: None,
        intake_proxy: Some("socks5h://us%3Aer:p%40s%20s%2B@127.0.0.1:9050".into()),
    };
    engine.set_engine_options(o.clone()).await.unwrap();
    engine.set_default_ratio(Some(1.1)).await.unwrap();
    engine
        .set_encryption(bolttorrent_core::Kind::Intake, bolttorrent_core::EncryptionMode::Allow)
        .await
        .unwrap();
    let mut ad = engine.snapshot().settings.adding.clone();
    ad.excluded_names = vec!["*.exe".into(), "sample*".into()];
    ad.copy_torrents_to = Some(t.dir.path().join("kept"));
    engine.set_adding(ad).await.unwrap();
    let all = || {
        let s = engine.snapshot();
        (
            serde_json::to_value(&s.settings).unwrap(),
            serde_json::to_value(services.app_settings()).unwrap(),
            t.state.webui.settings.lock().clone(),
            (t.state.alerts.get(), services.rss_options(), engine.i2p().settings),
        )
    };
    let before = all();
    let prefs = t.json("app/preferences").await;
    assert_eq!(prefs["max_ratio"], 1.1);
    assert_eq!(prefs["proxy_password"], "p@s s+");
    assert_eq!(prefs["proxy_hostname_lookup"], true);
    assert_eq!(prefs["file_log_enabled"], false);
    assert_eq!(prefs["resolve_peer_host_names"], true);
    // Quiet mode holds the upload though nobody set a limit for it
    assert_ne!(prefs["alt_up_limit"], 0);
    let send = async |v: &Value| t.post("app/setPreferences", &[("json", &v.to_string())]).await;
    let (status, body) = send(&prefs).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(all(), before);
    // numbers and switches as text, as a form sends them
    let mut text = prefs.clone();
    for v in text.as_object_mut().unwrap().values_mut() {
        if v.is_number() || v.is_boolean() {
            *v = Value::String(v.to_string());
        }
    }
    let (status, body) = send(&text).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(all(), before);
    // one thing changed on the page: that one alone, in each group with something inexact in it
    let mut one = prefs.clone();
    one["scheduler_enabled"] = false.into();
    one["max_connec"] = 200.into();
    one["alt_dl_limit"] = 512_000.into();
    let (status, body) = send(&one).await;
    assert_eq!(status, 200, "{body}");
    let s = engine.snapshot().settings.clone();
    o.peer_limit_global = Some(200);
    assert_eq!((s.peer_limit_global, s.intake_proxy), (Some(200), o.intake_proxy));
    assert_eq!((s.alt.up_kib, s.alt.down_kib), (None, Some(500)));
    let app = services.app_settings();
    assert!(!app.schedule.enabled);
    assert_eq!(app.schedule.days, [1, 3, 5]);
}

#[tokio::test(flavor = "multi_thread")]
async fn preferences_that_were_only_for_show_act() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let logs = t.dir.path().join("my logs").display().to_string();
    let json = serde_json::json!({
        "resolve_peer_countries": false,
        "resolve_peer_host_names": true,
        "file_log_enabled": true,
        "file_log_path": logs,
        "file_log_age": 2,
        "file_log_age_type": 0,
        "i2p_mixed_mode": true,
        "i2p_port": 7657,
        "proxy_type": "SOCKS5",
        "proxy_ip": "127.0.0.1",
        "proxy_port": 1080,
        "proxy_auth_enabled": true,
        "proxy_username": "me",
        "proxy_password": "a b@c",
        "proxy_hostname_lookup": false,
        "max_active_downloads": -1,
        "scan_dirs": {},
    });
    let (status, body) = t.post("app/setPreferences", &[("json", &json.to_string())]).await;
    assert_eq!(status, 200, "{body}");
    let p = t.json("app/preferences").await;
    for (k, v) in json.as_object().unwrap() {
        assert_eq!(&p[k], v, "{k}");
    }
    let s = t.state.engine.snapshot().settings.clone();
    assert_eq!(s.intake_proxy.as_deref(), Some("socks5://me:a%20b%40c@127.0.0.1:1080"));
    assert!(s.max_active_downloads > 1000);
    assert!(std::path::Path::new(&logs).join("bolttorrent.log").exists());
    // none at once would stop every download: refused, with nothing else changed either
    let (status, body) = t
        .post("app/setPreferences", &[("json", r#"{"max_active_downloads": 0, "dht": false}"#)])
        .await;
    assert_eq!(status, 400);
    assert!(body.contains("at least 1"), "{body}");
    assert!(t.state.engine.snapshot().settings.intake_dht);
    // let go of the file before the folder is deleted
    let off = r#"{"file_log_enabled": false}"#;
    assert_eq!(t.post("app/setPreferences", &[("json", off)]).await.0, 200);
}

#[test]
fn a_damaged_file_gives_way_to_the_one_before() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("webui.json");
    let web = super::WebUi::load(dir.path());
    let mut s = web.settings.lock().clone();
    s.username = "owner".into();
    web.store_settings(s).unwrap();
    web.tags.lock().push("linux".into());
    web.save_tags();
    // an unclean shutdown
    let len = std::fs::metadata(&file).unwrap().len();
    std::fs::write(&file, vec![0u8; len as usize]).unwrap();
    let web = super::WebUi::load(dir.path());
    assert_eq!(web.settings.lock().username, "owner");
    let aside = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with("webui.json.bad-"));
    assert!(aside, "the damaged one is kept");
    web.tags.lock().push("iso".into());
    web.save_tags();
    assert!(super::WebUi::load(dir.path()).tags.lock().contains(&"iso".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_category_in_other_letters_is_the_same_one() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let save = t.dir.path().join("downloads").display().to_string();
    let new = [("category", "tv"), ("savePath", "")];
    assert_eq!(t.post("torrents/createCategory", &new).await.0, 200);
    let (torrent, hash) = make_torrent("Серия 1.mkv", &[6u8; 20_000], "http://t.example/announce");
    let (status, body) = t
        .add_files(
            &[("a.torrent", torrent)],
            &[("savepath", &save), ("category", "TV"), ("stopped", "true")],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    // Sonarr asks for its own spelling
    let list = t.json("torrents/info?category=TV").await;
    assert_eq!((&list[0]["hash"], &list[0]["category"]), (&hash.as_str().into(), &"tv".into()));
    let (status, body) = t
        .post("torrents/createCategory", &[("category", "Tv"), ("savePath", "")])
        .await;
    assert_eq!(status, 409);
    assert!(body.contains("\"tv\""), "{body}");
    let set = [("hashes", hash.as_str()), ("category", "TV")];
    assert_eq!(t.post("torrents/setCategory", &set).await.0, 200);
    assert_eq!(t.json("torrents/categories").await.as_object().unwrap().len(), 1);
    // the exported file has its Russian name
    let r = t
        .http
        .get(format!("{}/api/v2/torrents/export?hash={hash}", t.base))
        .headers(t.headers(&[]))
        .send()
        .await
        .unwrap();
    let name = r.headers()["content-disposition"].to_str().unwrap();
    assert!(name.contains("filename*=UTF-8''%D0%A1"), "{name}");
    assert_eq!(t.post("torrents/removeCategories", &[("categories", "TV")]).await.0, 200);
    assert!(t.json("torrents/categories").await.as_object().unwrap().is_empty());
}

/// The local API (no token) answers an error with a status and the reason, and keeps the
/// proxy's login to itself.
#[tokio::test(flavor = "multi_thread")]
async fn the_local_api_says_what_is_wrong() {
    let t = start(|_| {}).await;
    let listener = crate::server::bind_api(0).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let api = crate::server::start_api(t.state.clone(), listener, "token".into());
    let get = async |path: &str| {
        let r = t.http.get(format!("{base}{path}")).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    let add = async |body: String| {
        let r = t.http.post(format!("{base}/torrents")).body(body).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    let unknown = "0".repeat(40);
    let (status, body) = get(&format!("/torrents/{unknown}")).await;
    assert_eq!((status, body.as_str()), (404, "Torrent not found"));
    assert_eq!(get(&format!("/torrents/{unknown}/playlist")).await.0, 404);
    assert_eq!(get(&format!("/torrents/{unknown}/stream/0")).await.0, 404);
    assert_eq!(get(&format!("/torrents/{unknown}/stream/x")).await.0, 400);
    let (torrent, hash) = make_torrent("one.bin", &[1u8; 20_000], "http://t.example/announce");
    let file = t.dir.path().join("one.torrent");
    std::fs::write(&file, torrent).unwrap();
    let (status, body) = add(t.dir.path().join("none.torrent").display().to_string()).await;
    assert_eq!(status, 400, "{body}");
    assert!(!body.is_empty());
    assert_eq!(add(file.display().to_string()).await.0, 200);
    let (status, body) = add(file.display().to_string()).await;
    assert_eq!(status, 409, "{body}");
    assert!(!body.is_empty());
    // there, but without a session nothing can be read of it
    assert_eq!(get(&format!("/torrents/{hash}/stream/0")).await.0, 409);
    assert_eq!(get(&format!("/torrents/{hash}/stream/7")).await.0, 404);
    let o = bolttorrent_core::EngineOptions {
        intake_proxy: Some("socks5h://me:secret@127.0.0.1:9050".into()),
        ..Default::default()
    };
    t.state.engine.set_engine_options(o).await.unwrap();
    let (status, body) = get("/torrents").await;
    assert_eq!(status, 200);
    assert!(body.contains("socks5h://127.0.0.1:9050") && !body.contains("secret"), "{body}");
    api.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_are_packed_and_files_are_kept() {
    use std::io::Read as _;
    let mut t = start(|_| {}).await;
    t.login().await;
    let ask = async |t: &T, path: &str, extra: &[(&str, &str)]| {
        t.http
            .get(format!("{}/{path}", t.base))
            .headers(t.headers(extra))
            .send()
            .await
            .unwrap()
    };
    let unpack = |b: &[u8]| {
        let mut text = String::new();
        flate2::read::GzDecoder::new(b).read_to_string(&mut text).unwrap();
        text
    };
    let gzip = ("accept-encoding", "br;q=1.0, gzip;q=0.8");
    let plain = ask(&t, "api/v2/app/preferences", &[("accept-encoding", "identity")]).await;
    assert!(plain.headers().get("content-encoding").is_none());
    assert_eq!(plain.headers()["vary"], "Accept-Encoding");
    let plain = plain.text().await.unwrap();
    let packed = ask(&t, "api/v2/app/preferences", &[gzip]).await;
    assert_eq!(packed.headers()["content-encoding"], "gzip");
    assert_eq!(packed.headers()["cache-control"], "no-store");
    let packed = packed.bytes().await.unwrap();
    assert!(packed.len() * 2 < plain.len(), "{} of {}", packed.len(), plain.len());
    assert_eq!(unpack(&packed), plain);
    // gzip refused, and a short answer
    let r = ask(&t, "api/v2/app/preferences", &[("accept-encoding", "gzip;q=0")]).await;
    assert!(r.headers().get("content-encoding").is_none());
    let r = ask(&t, "api/v2/app/version", &[gzip]).await;
    assert!(r.headers().get("content-encoding").is_none());

    // the built-in page: once in full, then "the same"
    let first = ask(&t, "app.js", &[gzip]).await;
    let tag = first.headers()["etag"].to_str().unwrap().to_owned();
    assert_eq!(first.headers()["cache-control"], "no-cache");
    assert!(unpack(&first.bytes().await.unwrap()).contains("use strict"));
    let strong = tag.trim_start_matches("W/").to_owned();
    for known in [tag.clone(), format!("\"other\", {strong}")] {
        let again = ask(&t, "app.js", &[gzip, ("if-none-match", &known)]).await;
        assert_eq!(again.status(), 304, "{known}");
        assert!(again.bytes().await.unwrap().is_empty());
    }
    assert_eq!(ask(&t, "app.css", &[("if-none-match", &tag)]).await.status(), 200);

    // an alternative UI: "/" is another page after signing in, and a new version is seen
    let ui = t.dir.path().join("ui");
    std::fs::create_dir_all(ui.join("public")).unwrap();
    std::fs::create_dir_all(ui.join("private")).unwrap();
    std::fs::write(ui.join("public").join("login.html"), "sign in, please").unwrap();
    std::fs::write(ui.join("private").join("index.html"), "the list of all").unwrap();
    let mut s = t.state.webui.settings.lock().clone();
    s.alt_webui_enabled = true;
    s.alt_webui_path = ui.display().to_string();
    t.state.webui.store_settings(s).unwrap();
    let list = ask(&t, "", &[]).await;
    let tag = list.headers()["etag"].to_str().unwrap().to_owned();
    assert_eq!(list.text().await.unwrap(), "the list of all");
    assert_eq!(ask(&t, "", &[("if-none-match", &tag)]).await.status(), 304);
    let sid = t.sid.take();
    let out = ask(&t, "", &[("if-none-match", &tag)]).await;
    assert_eq!(out.status(), 200);
    assert_eq!(out.text().await.unwrap(), "sign in, please");
    t.sid = sid;
    std::fs::write(ui.join("private").join("index.html"), "the list of all, version 2").unwrap();
    assert_eq!(ask(&t, "", &[("if-none-match", &tag)]).await.status(), 200);
}

/// The page's own script over a made-up browser (`app_test.js`); skipped with a note when this
/// computer has no Node.
#[test]
fn the_built_in_page_does_what_it_shows() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/webui/app_test.js");
    let mut node = std::process::Command::new("node");
    node.arg(script);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // no console window
        node.creation_flags(0x0800_0000);
    }
    let Ok(out) = node.output() else {
        eprintln!("No Node on this computer: the built-in page's script is not checked");
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_download_port_leaves_air_alone() {
    let mut t = start(|_| {}).await;
    t.login().await;
    let before = t.state.engine.snapshot().settings.air_port;
    let port = free_port();
    let (status, body) = t
        .post("app/setPreferences", &[("json", &format!(r#"{{"listen_port": {port}}}"#))])
        .await;
    assert_eq!(status, 200, "{body}");
    let s = t.state.engine.snapshot().settings.clone();
    // another test may have taken the port meanwhile: the engine then remembers what was asked
    assert!(s.intake_port == Some(port) || s.intake_port_lost == Some(port));
    assert_eq!(s.air_port, before, "Air's port is not touched");
}

/// Not a test: keeps a Web UI with two downloads on 127.0.0.1:18080 for a look in a browser
/// (`cargo test -p bolttorrent-services --lib keep_running -- --ignored`).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn keep_running_for_a_manual_look() {
    let port = 18080;
    let mut t = start(|s| s.port = port).await;
    t.login().await;
    let save = t.dir.path().join("downloads").display().to_string();
    let (a, _) = make_torrent("Debian netinst.iso", &[1u8; 70_000], "http://tracker.example/announce");
    let (b, _) = make_torrent("Пример фильма.mkv", &[2u8; 20_000], "udp://tracker.example:1337/announce");
    t.post("torrents/createCategory", &[("category", "films"), ("savePath", "")])
        .await;
    t.add_files(&[("a.torrent", a)], &[("savepath", &save), ("tags", "linux")])
        .await;
    t.add_files(
        &[("b.torrent", b)],
        &[("savepath", &save), ("category", "films"), ("stopped", "true")],
    )
    .await;
    eprintln!("Web UI on http://127.0.0.1:{port}/ (admin / {PASS})");
    tokio::time::sleep(Duration::from_secs(20 * 60)).await;
}

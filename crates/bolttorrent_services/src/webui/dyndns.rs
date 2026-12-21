//! Dynamic DNS, as qBittorrent does it: every 30 minutes the public IPv4 address is looked up
//! (checkip.dyndns.org) and, when it changed, sent to DynDNS or No-IP. Over the regular
//! network with the app's HTTP client, never through Air.

use std::{sync::Arc, time::Duration};

use super::settings::{DynDnsService, WebUiSettings};
use crate::state::AppState;

const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);
/// How often the settings are looked at for a change.
const LOOK_EVERY: Duration = Duration::from_secs(5);
const CHECK_URL: &str = "http://checkip.dyndns.org/";

/// The address in checkip's answer: `Current IP Address: 1.2.3.4`.
pub fn parse_checkip(body: &str) -> Option<std::net::Ipv4Addr> {
    let rest = body.split("Current IP Address:").nth(1)?;
    let ip: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    ip.parse().ok()
}

pub fn update_url(settings: &WebUiSettings, ip: &str) -> String {
    let host = match settings.dyndns_service {
        DynDnsService::DynDns => "members.dyndns.org",
        DynDnsService::NoIp => "dynupdate.no-ip.com",
    };
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    format!(
        "https://{host}/nic/update?hostname={}&myip={}",
        enc(&settings.dyndns_domain),
        enc(ip)
    )
}

/// Why an update did not work.
#[derive(Debug, PartialEq)]
pub struct Failure {
    text: String,
    /// Asking again with the same settings will not help. The services block accounts that do.
    until_changed: bool,
}

impl From<String> for Failure {
    fn from(text: String) -> Self {
        Self {
            text,
            until_changed: false,
        }
    }
}

/// What the service's answer means; Ok(()) for `good` and `nochg`.
pub fn check_answer(body: &str) -> Result<(), Failure> {
    let code = body.split_whitespace().next().unwrap_or("");
    let refused = |why: &str| {
        Err(Failure {
            text: format!("{why}; it will not be tried again until these settings change"),
            until_changed: true,
        })
    };
    match code {
        "good" | "nochg" => Ok(()),
        "badauth" => refused("Wrong user name or password"),
        "nohost" | "notfqdn" => refused("The domain is not registered with this account"),
        "!donator" => refused("This option needs a paid account"),
        "abuse" => refused("The account is blocked for abuse"),
        "badagent" => refused("The service refused this client"),
        "911" | "dnserr" => {
            Err("The service has a problem; it will be tried again".to_owned().into())
        }
        other => Err(format!("Unexpected answer: {other}").into()),
    }
}

/// When to ask the service, and what it said last.
#[derive(Default)]
struct Plan {
    /// The settings the rest is about: a change of them starts anew.
    settings: Option<[String; 5]>,
    last_ip: Option<String>,
    next: Option<std::time::Instant>,
    refused: bool,
}

impl Plan {
    fn due(&mut self, s: &WebUiSettings, now: std::time::Instant) -> bool {
        if !s.enabled || !s.dyndns_enabled || s.dyndns_domain.is_empty() {
            // switched on again, it asks at once
            *self = Self::default();
            return false;
        }
        let key = [
            format!("{:?}", s.dyndns_service),
            s.dyndns_domain.clone(),
            s.dyndns_username.clone(),
            s.dyndns_password_dpapi.clone(),
            s.dyndns_password.clone(),
        ];
        if self.settings.as_ref() != Some(&key) {
            *self = Self {
                settings: Some(key),
                ..Self::default()
            };
        }
        !self.refused && self.next.is_none_or(|at| now >= at)
    }

    fn done(&mut self, result: &Result<(), Failure>, now: std::time::Instant) {
        self.next = Some(now + CHECK_EVERY);
        self.refused = result.as_ref().is_err_and(|e| e.until_changed);
    }
}

async fn once(
    state: &Arc<AppState>,
    settings: &WebUiSettings,
    last_ip: &mut Option<String>,
) -> Result<(), Failure> {
    let body = state
        .http
        .get(CHECK_URL)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("Could not look up the public address: {e}"))?
        .text()
        .await
        .map_err(|e| format!("{e}"))?;
    let ip = parse_checkip(&body)
        .ok_or_else(|| "The public address lookup gave no address".to_owned())?
        .to_string();
    if last_ip.as_deref() == Some(ip.as_str()) {
        return Ok(());
    }
    let password = settings
        .dyndns_password_plain()
        .map_err(|e| format!("{e:#}"))?;
    let answer = state
        .http
        .get(update_url(settings, &ip))
        .basic_auth(&settings.dyndns_username, Some(&password))
        .header(
            reqwest::header::USER_AGENT,
            format!("BoltTorrent/{}", env!("CARGO_PKG_VERSION")),
        )
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("Could not reach the service: {e}"))?
        .text()
        .await
        .map_err(|e| format!("{e}"))?;
    check_answer(&answer)?;
    tracing::info!("Dynamic DNS: {} → {ip}", settings.dyndns_domain);
    {
        let mut st = state.webui.status.lock();
        st.dyndns_ip = Some(ip.clone());
        st.dyndns_unix = Some(super::qb::unix_now());
    }
    *last_ip = Some(ip);
    Ok(())
}

pub async fn run(state: Arc<AppState>) {
    let mut plan = Plan::default();
    loop {
        let settings = state.webui.settings.lock().clone();
        if plan.due(&settings, std::time::Instant::now()) {
            let r = once(&state, &settings, &mut plan.last_ip).await;
            plan.done(&r, std::time::Instant::now());
            if let Err(e) = &r {
                tracing::warn!("Dynamic DNS: {}", e.text);
            }
            state.webui.status.lock().dyndns_error = r.err().map(|e| e.text);
        }
        // a corrected password or domain is sent within seconds
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_answers() {
        assert_eq!(
            parse_checkip("<html><body>Current IP Address: 203.0.113.7</body></html>"),
            Some("203.0.113.7".parse().unwrap())
        );
        assert_eq!(parse_checkip("nothing"), None);
        assert!(check_answer("good 203.0.113.7").is_ok());
        assert!(check_answer("nochg 203.0.113.7").is_ok());
        assert!(check_answer("badauth").unwrap_err().until_changed);
        assert!(!check_answer("911").unwrap_err().until_changed);
        let s = WebUiSettings {
            dyndns_domain: "me.example.org".into(),
            dyndns_service: DynDnsService::NoIp,
            ..Default::default()
        };
        assert_eq!(
            update_url(&s, "1.2.3.4"),
            "https://dynupdate.no-ip.com/nic/update?hostname=me.example.org&myip=1.2.3.4"
        );
    }

    #[test]
    fn a_refused_account_is_left_alone_until_the_settings_change() {
        let t0 = std::time::Instant::now();
        let later = |mins: u64| t0 + Duration::from_secs(mins * 60);
        let mut s = WebUiSettings {
            enabled: true,
            dyndns_enabled: true,
            dyndns_domain: "me.example.org".into(),
            dyndns_username: "me".into(),
            dyndns_password_dpapi: "wrong".into(),
            ..Default::default()
        };
        let mut plan = Plan::default();
        assert!(plan.due(&s, t0));
        plan.done(&Ok(()), t0);
        plan.last_ip = Some("1.2.3.4".into());
        assert!(!plan.due(&s, later(29)));
        assert!(plan.due(&s, later(30)));
        plan.done(&check_answer("badauth"), later(30));
        assert!(!plan.due(&s, later(600)), "the same password is not sent again");
        // a corrected password: at once, and the address is sent even if it is the same
        s.dyndns_password_dpapi = "right".into();
        assert!(plan.due(&s, later(601)));
        assert_eq!(plan.last_ip, None);
        // a service that is down is asked again later
        plan.done(&check_answer("911"), later(601));
        assert!(!plan.due(&s, later(602)));
        assert!(plan.due(&s, later(631)));
        s.dyndns_enabled = false;
        assert!(!plan.due(&s, later(700)));
    }
}

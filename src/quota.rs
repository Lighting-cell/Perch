use crate::agents::watcher::WatchEvent;
use crate::config::QuotaProviderConfig;
use crate::diagnostics;
use crate::metrics::{AccountQuota, Balance, MetricsSource};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr;
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE,
    WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

pub fn spawn_quota_worker(
    providers: Vec<QuotaProviderConfig>,
    events: Sender<WatchEvent>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("perch-quota".to_string())
        .stack_size(256 * 1024)
        .spawn(move || run(providers, events))
}

fn run(providers: Vec<QuotaProviderConfig>, events: Sender<WatchEvent>) {
    let mut last_poll: Vec<Instant> = providers
        .iter()
        .map(|provider| {
            Instant::now()
                .checked_sub(Duration::from_secs(provider.interval_secs.clamp(10, 3600)))
                .unwrap_or_else(Instant::now)
        })
        .collect();
    let mut missing_env_logged = vec![false; providers.len()];
    let mut error_logged = vec![false; providers.len()];

    loop {
        for (index, provider) in providers.iter().enumerate() {
            let interval = Duration::from_secs(provider.interval_secs.clamp(10, 3600));
            if last_poll[index].elapsed() < interval {
                continue;
            }
            last_poll[index] = Instant::now();

            let auth = match provider.auth_env.as_deref() {
                Some(env) => match std::env::var(env) {
                    Ok(key) if !key.trim().is_empty() => Some((
                        provider.auth_header.clone(),
                        format!("{}{}", provider.auth_prefix, key),
                    )),
                    _ => {
                        if !missing_env_logged[index] {
                            diagnostics::log(format!(
                                "quota provider {}: auth env {} is missing",
                                provider.id, env
                            ));
                            missing_env_logged[index] = true;
                        }
                        continue;
                    }
                },
                None => None,
            };
            missing_env_logged[index] = false;

            match fetch_quota(
                provider,
                auth.as_ref()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            ) {
                Ok(quota) => {
                    error_logged[index] = false;
                    if let Some(balance) = &quota.balance {
                        diagnostics::log(format!(
                            "quota provider {}: {} {}",
                            provider.id, balance.remaining, balance.currency
                        ));
                    }
                    let _ = events.send(WatchEvent::Metrics {
                        id: 0,
                        metrics: None,
                        quota: Some(quota),
                    });
                }
                Err(err) => {
                    if !error_logged[index] {
                        diagnostics::log(format!("quota provider {} failed: {err:#}", provider.id));
                        error_logged[index] = true;
                    }
                }
            }
        }
        thread::sleep(Duration::from_secs(5));
    }
}

fn fetch_quota(provider: &QuotaProviderConfig, auth: Option<(&str, &str)>) -> Result<AccountQuota> {
    if let Some((name, value)) = auth {
        if name.contains(':') || name.contains('\r') || name.contains('\n') {
            bail!("invalid auth header name");
        }
        if value.contains('\r') || value.contains('\n') {
            bail!("invalid auth header value");
        }
    }
    let value = http_get_json(&provider.url, auth)?;
    quota_from_value(provider, &value)
}

fn quota_from_value(provider: &QuotaProviderConfig, value: &Value) -> Result<AccountQuota> {
    let remaining = value
        .pointer(&provider.remaining)
        .and_then(value_to_f64)
        .with_context(|| format!("missing remaining at {}", provider.remaining))?;
    let currency = match provider.currency.as_deref() {
        Some(spec) if spec.starts_with('/') => value
            .pointer(spec)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(spec) => spec.to_string(),
        None => String::new(),
    };
    let unlimited = provider
        .unlimited
        .as_deref()
        .and_then(|pointer| value.pointer(pointer))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let label = provider
        .label
        .clone()
        .unwrap_or_else(|| provider.id.clone());
    Ok(AccountQuota {
        provider: label,
        account: None,
        windows: Vec::new(),
        balance: Some(Balance {
            remaining,
            currency,
            unlimited,
        }),
        updated_at: Some(SystemTime::now()),
        source: MetricsSource::Network,
    })
}

fn value_to_f64(value: &Value) -> Option<f64> {
    if let Some(number) = value.as_f64() {
        return Some(number);
    }
    let text = value.as_str()?;
    let cleaned: String = text
        .chars()
        .filter(|character| character.is_ascii_digit() || *character == '.' || *character == '-')
        .collect();
    cleaned.parse().ok()
}

struct HttpsUrl {
    host: String,
    path: String,
}

fn parse_https(url: &str) -> Result<HttpsUrl> {
    let rest = url
        .strip_prefix("https://")
        .context("only https:// URLs are supported")?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        bail!("unsupported https host");
    }
    Ok(HttpsUrl {
        host: authority.to_string(),
        path,
    })
}

pub(crate) fn http_get_json(url: &str, auth: Option<(&str, &str)>) -> Result<Value> {
    let url = parse_https(url)?;
    let agent = wide(&format!("Perch/{}", env!("CARGO_PKG_VERSION")));
    let host = wide(&url.host);
    let path = wide(&url.path);
    let verb = wide("GET");
    let mut header_text = String::new();
    if let Some((name, value)) = auth {
        header_text.push_str(&format!("{name}: {value}\r\n"));
    }
    header_text.push_str(&format!(
        "User-Agent: Perch/{}\r\nAccept: application/json\r\n",
        env!("CARGO_PKG_VERSION")
    ));
    let headers = wide(&header_text);

    unsafe {
        let session = HttpHandle::check(
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            ),
            "WinHttpOpen",
        )?;
        let connect = HttpHandle::check(
            WinHttpConnect(session.0, host.as_ptr(), 443, 0),
            "WinHttpConnect",
        )?;
        let request = HttpHandle::check(
            WinHttpOpenRequest(
                connect.0,
                verb.as_ptr(),
                path.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "WinHttpOpenRequest",
        )?;
        if WinHttpAddRequestHeaders(
            request.0,
            headers.as_ptr(),
            (headers.len() - 1) as u32,
            WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
        ) == 0
        {
            bail!(
                "WinHttpAddRequestHeaders failed: {}",
                io::Error::last_os_error()
            );
        }
        if WinHttpSendRequest(request.0, ptr::null(), 0, ptr::null(), 0, 0, 0) == 0 {
            bail!("WinHttpSendRequest failed: {}", io::Error::last_os_error());
        }
        if WinHttpReceiveResponse(request.0, ptr::null_mut()) == 0 {
            bail!(
                "WinHttpReceiveResponse failed: {}",
                io::Error::last_os_error()
            );
        }

        let mut status = 0u32;
        let mut length = size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            &mut status as *mut _ as *mut c_void,
            &mut length,
            ptr::null_mut(),
        ) == 0
        {
            bail!("WinHttpQueryHeaders failed: {}", io::Error::last_os_error());
        }
        if !(200..300).contains(&status) {
            bail!("quota provider returned HTTP {status}");
        }

        let mut body = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let mut read = 0u32;
            if WinHttpReadData(
                request.0,
                buffer.as_mut_ptr() as *mut c_void,
                buffer.len() as u32,
                &mut read,
            ) == 0
            {
                bail!("WinHttpReadData failed: {}", io::Error::last_os_error());
            }
            if read == 0 {
                break;
            }
            body.extend_from_slice(&buffer[..read as usize]);
            if body.len() > 1024 * 1024 {
                bail!("quota provider response too large");
            }
        }
        serde_json::from_slice(&body).context("quota provider returned invalid JSON")
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct HttpHandle(*mut c_void);

impl HttpHandle {
    fn check(handle: *mut c_void, operation: &str) -> Result<Self> {
        if handle.is_null() {
            Err(anyhow!(
                "{operation} failed: {}",
                io::Error::last_os_error()
            ))
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for HttpHandle {
    fn drop(&mut self) {
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider() -> QuotaProviderConfig {
        QuotaProviderConfig {
            id: "deepseek".to_string(),
            label: Some("Qoder · DeepSeek".to_string()),
            url: "https://api.deepseek.com/user/balance".to_string(),
            auth_env: Some("DEEPSEEK_API_KEY".to_string()),
            auth_header: "Authorization".to_string(),
            auth_prefix: "Bearer ".to_string(),
            interval_secs: 60,
            remaining: "/balance_infos/0/total_balance".to_string(),
            currency: Some("/balance_infos/0/currency".to_string()),
            unlimited: None,
        }
    }

    #[test]
    fn parses_deepseek_balance_shape() {
        let value = json!({
            "is_available": true,
            "balance_infos": [
                { "currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00" }
            ]
        });
        let quota = quota_from_value(&provider(), &value).unwrap();
        let balance = quota.balance.unwrap();
        assert_eq!(quota.provider, "Qoder · DeepSeek");
        assert!((balance.remaining - 110.0).abs() < 0.01);
        assert_eq!(balance.currency, "CNY");
    }

    #[test]
    fn parses_https_urls() {
        let url = parse_https("https://api.deepseek.com/user/balance").unwrap();
        assert_eq!(url.host, "api.deepseek.com");
        assert_eq!(url.path, "/user/balance");
        assert!(parse_https("http://example.com").is_err());
    }
}

//! Upstreams other than Anthropic.
//!
//! A model in the catalog can name a `provider`; requests routed to it go to
//! that provider instead of the proxy's upstream. The only kind today is
//! Claude in Amazon Bedrock (`bedrock-mantle`): same Messages API body and
//! SSE stream, at `https://bedrock-mantle.<region>.api.aws/anthropic/v1/...`,
//! with model ids such as `anthropic.claude-opus-5-5`.
//!
//! Credentials are never stored. With `auth: aws_profile` the proxy runs the
//! user's AWS CLI (`aws configure export-credentials`, which handles SSO,
//! assumed roles and static keys alike), keeps the result in memory until it
//! expires, and signs each request with SigV4. With `auth: bearer_env` it
//! reads an Amazon Bedrock API key from an environment variable.
//! The client's own Anthropic credentials are never sent to a provider.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use sha2::{Digest, Sha256};

use crate::router_config::{BetaPolicy, ProviderAuth, ProviderKind, ProviderSpec};

const SERVICE: &str = "bedrock-mantle";
const CLI_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for AwsCredentials {
    // Never print secrets, even in debug logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

struct Cached {
    creds: AwsCredentials,
    valid_until: SystemTime,
}

/// Prepares requests for providers; keeps AWS credentials in memory only.
#[derive(Default)]
pub struct Providers {
    cache: tokio::sync::Mutex<HashMap<String, Cached>>,
}

/// The request to send to a provider.
pub struct Prepared {
    pub url: String,
    pub headers: HeaderMap,
}

impl Providers {
    /// URL and headers for sending `body` to provider `name`. `headers` are
    /// the ones the proxy would forward to Anthropic.
    pub async fn prepare(
        &self,
        name: &str,
        spec: &ProviderSpec,
        method: &str,
        path_and_query: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<Prepared, String> {
        let ProviderKind::BedrockMantle = spec.kind;
        let base = spec
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("https://bedrock-mantle.{}.api.aws", spec.region));
        let url = format!("{base}/anthropic{path_and_query}");
        let mut out = headers.clone();
        // The client's Anthropic credentials stay with Anthropic.
        out.remove(AUTHORIZATION);
        out.remove("x-api-key");
        out.remove("host");
        if spec.anthropic_beta == BetaPolicy::Drop {
            out.remove("anthropic-beta");
        }
        match spec.auth {
            ProviderAuth::BearerEnv => {
                let var = spec.bearer_env.as_deref().unwrap_or_default();
                let token = std::env::var(var)
                    .ok()
                    .filter(|t| !t.trim().is_empty())
                    .ok_or_else(|| {
                        format!("provider '{name}': the environment variable {var} is not set")
                    })?;
                out.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {}", token.trim()))
                        .map_err(|_| format!("provider '{name}': {var} is not a valid token"))?,
                );
            }
            ProviderAuth::AwsProfile => {
                let creds = self.credentials(name, spec.profile.as_deref()).await?;
                let signed = sign(
                    &creds,
                    &spec.region,
                    SERVICE,
                    method,
                    &url,
                    body,
                    SystemTime::now(),
                )?;
                for (k, v) in signed {
                    out.insert(
                        HeaderName::from_static(k),
                        HeaderValue::from_str(&v).map_err(|e| e.to_string())?,
                    );
                }
            }
        }
        Ok(Prepared { url, headers: out })
    }

    /// Forgets cached credentials (e.g. after a 401/403), so the next request
    /// asks the AWS CLI again.
    pub async fn invalidate(&self, name: &str) {
        self.cache.lock().await.remove(name);
    }

    async fn credentials(
        &self,
        name: &str,
        profile: Option<&str>,
    ) -> Result<AwsCredentials, String> {
        let mut cache = self.cache.lock().await;
        if let Some(c) = cache.get(name) {
            if SystemTime::now() < c.valid_until {
                return Ok(c.creds.clone());
            }
        }
        let (creds, expires) = export_credentials(profile)
            .await
            .map_err(|e| format!("provider '{name}': cannot get AWS credentials: {e}"))?;
        // Refresh a little before expiry; static keys are re-read hourly.
        let hour = SystemTime::now() + Duration::from_secs(3600);
        let valid_until = expires
            .map(|e| e - Duration::from_secs(120))
            .map_or(hour, |e| e.min(hour));
        cache.insert(
            name.to_string(),
            Cached {
                creds: creds.clone(),
                valid_until,
            },
        );
        Ok(creds)
    }
}

/// A GUI app on macOS starts with a minimal PATH; the AWS CLI is usually in
/// Homebrew's or the installer's folder.
fn path_env() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    let mut parts: Vec<&str> = current.split(':').filter(|p| !p.is_empty()).collect();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        if !parts.contains(&extra) {
            parts.push(extra);
        }
    }
    parts.join(":")
}

async fn export_credentials(
    profile: Option<&str>,
) -> Result<(AwsCredentials, Option<SystemTime>), String> {
    let mut cmd = tokio::process::Command::new("aws");
    cmd.args(["configure", "export-credentials", "--format", "process"]);
    if let Some(p) = profile {
        cmd.args(["--profile", p]);
    }
    cmd.env("PATH", path_env())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(CLI_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "the AWS CLI did not answer within 30s".to_string())?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "the AWS CLI (v2) is not installed".to_string()
            } else {
                format!("cannot run the AWS CLI: {e}")
            }
        })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        return Err(
            if err.contains("Token has expired") || err.contains("sso") || err.contains("SSO") {
                format!("{err} (run `aws sso login` and retry)")
            } else if err.is_empty() {
                format!("aws configure export-credentials failed ({})", out.status)
            } else {
                err.to_string()
            },
        );
    }
    parse_process_credentials(&out.stdout)
}

fn parse_process_credentials(json: &[u8]) -> Result<(AwsCredentials, Option<SystemTime>), String> {
    let v: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| format!("unexpected AWS CLI output: {e}"))?;
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let creds = AwsCredentials {
        access_key_id: field("AccessKeyId").ok_or("no AccessKeyId in the AWS CLI output")?,
        secret_access_key: field("SecretAccessKey")
            .ok_or("no SecretAccessKey in the AWS CLI output")?,
        session_token: field("SessionToken"),
    };
    Ok((
        creds,
        field("Expiration").as_deref().and_then(parse_rfc3339),
    ))
}

/// `2026-12-23T10:15:00Z` / `2026-12-23T10:15:00.123+00:00` → SystemTime.
fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "Z" | "z" | "" => 0,
        r if r.len() == 6 && (r.starts_with('+') || r.starts_with('-')) => {
            let sign = if r.starts_with('-') { -1 } else { 1 };
            sign * (r[1..3].parse::<i64>().ok()? * 3600 + r[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset;
    u64::try_from(secs)
        .ok()
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// RFC 3986 encoding as SigV4 wants it (unreserved characters kept).
fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// SigV4 headers (`x-amz-date`, optional `x-amz-security-token`,
/// `authorization`) for a request. Signs `host` and `x-amz-date` (and the
/// token), plus the SHA-256 of the body.
pub fn sign(
    creds: &AwsCredentials,
    region: &str,
    service: &str,
    method: &str,
    url: &str,
    body: &[u8],
    now: SystemTime,
) -> Result<Vec<(&'static str, String)>, String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("bad provider URL {url}: {e}"))?;
    let host = match (parsed.host_str(), parsed.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => return Err(format!("no host in {url}")),
    };
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let tod = secs.rem_euclid(86_400);
    let date = format!("{y:04}{mo:02}{d:02}");
    let amz_date = format!(
        "{date}T{:02}{:02}{:02}Z",
        tod / 3600,
        tod % 3600 / 60,
        tod % 60
    );

    // Non-S3 services: each path segment is encoded twice.
    let canonical_uri = {
        let p = parsed.path();
        let enc: Vec<String> = p
            .split('/')
            .map(|seg| uri_encode(&uri_encode(&percent_decode(seg), false), false))
            .collect();
        let joined = enc.join("/");
        if joined.is_empty() {
            "/".to_string()
        } else {
            joined
        }
    };
    let mut query: Vec<(String, String)> = parsed
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (
                uri_encode(&percent_decode(k), false),
                uri_encode(&percent_decode(v), false),
            )
        })
        .collect();
    query.sort();
    let canonical_query = query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let mut signed: Vec<(&str, String)> = vec![("host", host), ("x-amz-date", amz_date.clone())];
    if let Some(t) = &creds.session_token {
        signed.push(("x-amz-security-token", t.clone()));
    }
    signed.sort_by(|a, b| a.0.cmp(b.0));
    let canonical_headers: String = signed
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect();
    let signed_headers = signed.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(";");
    let payload_hash = hex(&Sha256::digest(body));
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let k_date = hmac_sha256(
        format!("AWS4{}", creds.secret_access_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let mut out = vec![("x-amz-date", amz_date)];
    if let Some(t) = &creds.session_token {
        out.push(("x-amz-security-token", t.clone()));
    }
    out.push((
        "authorization",
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            creds.access_key_id
        ),
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_creds() -> AwsCredentials {
        AwsCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }
    }

    fn at(s: &str) -> SystemTime {
        parse_rfc3339(s).unwrap()
    }

    /// AWS SigV4 test suite, "get-vanilla" and "get-vanilla-query-order-key-case".
    #[test]
    fn matches_the_aws_sigv4_test_suite() {
        let h = sign(
            &example_creds(),
            "us-east-1",
            "service",
            "GET",
            "https://example.amazonaws.com/",
            b"",
            at("2015-08-30T12:36:00Z"),
        )
        .unwrap();
        assert_eq!(h[0], ("x-amz-date", "20150830T123600Z".to_string()));
        assert_eq!(
            h[1].1,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        let h = sign(
            &example_creds(),
            "us-east-1",
            "service",
            "GET",
            "https://example.amazonaws.com/?Param2=value2&Param1=value1",
            b"",
            at("2015-08-30T12:36:00Z"),
        )
        .unwrap();
        assert!(
            h[1].1.ends_with(
                "Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"
            ),
            "{}",
            h[1].1
        );
    }

    #[test]
    fn hmac_matches_rfc4231() {
        // RFC 4231, test case 2.
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn parses_cli_output_and_dates() {
        let (c, exp) = parse_process_credentials(
            br#"{"Version":1,"AccessKeyId":"ASIA1","SecretAccessKey":"s","SessionToken":"t","Expiration":"2026-12-23T10:15:00+00:00"}"#,
        )
        .unwrap();
        assert_eq!(c.session_token.as_deref(), Some("t"));
        assert_eq!(exp, Some(at("2026-12-23T10:15:00Z")));
        assert!(
            !format!("{c:?}").contains("\"s\""),
            "secrets are not printed"
        );
        assert_eq!(
            at("1970-01-02T00:00:00.5Z"),
            UNIX_EPOCH + Duration::from_secs(86_400)
        );
        assert_eq!(civil_from_days(days_from_civil(2028, 2, 29)), (2028, 2, 29));
    }

    #[tokio::test]
    async fn bearer_requests_drop_the_client_credentials() {
        std::env::set_var("KRINOLM_TEST_BEDROCK_KEY", "bedrock-key");
        let spec = ProviderSpec {
            kind: ProviderKind::BedrockMantle,
            region: "eu-central-1".into(),
            auth: ProviderAuth::BearerEnv,
            profile: None,
            bearer_env: Some("KRINOLM_TEST_BEDROCK_KEY".into()),
            anthropic_beta: BetaPolicy::Drop,
            endpoint: None,
        };
        let mut h = HeaderMap::new();
        h.insert("x-api-key", HeaderValue::from_static("sk-ant-secret"));
        h.insert("anthropic-beta", HeaderValue::from_static("x"));
        h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let p = Providers::default()
            .prepare(
                "bedrock",
                &spec,
                "POST",
                "/v1/messages?beta=true",
                &h,
                b"{}",
            )
            .await
            .unwrap();
        assert_eq!(
            p.url,
            "https://bedrock-mantle.eu-central-1.api.aws/anthropic/v1/messages?beta=true"
        );
        assert!(p.headers.get("x-api-key").is_none());
        assert!(p.headers.get("anthropic-beta").is_none());
        assert_eq!(p.headers["authorization"], "Bearer bedrock-key");
        assert_eq!(p.headers["anthropic-version"], "2023-06-01");
    }
}

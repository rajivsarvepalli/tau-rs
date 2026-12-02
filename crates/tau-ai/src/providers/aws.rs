//! Just enough AWS for Bedrock: credentials from the standard local sources and Signature
//! Version 4 request signing.
//!
//! Credential order follows the AWS CLI for the sources supported here: environment variables,
//! static keys in the shared credentials file, `credential_process` in the config file, then
//! static keys in the config file. SSO, role assumption and instance metadata are not
//! implemented; profiles that need them get an error that says so.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::convert::hex;
use crate::provider::ProviderError;

/// Credentials are refreshed this long before they expire.
const EXPIRY_MARGIN: Duration = Duration::from_secs(300);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_REGION: &str = "us-east-1";

/// AWS access keys, optionally temporary.
#[derive(Clone, PartialEq, Eq)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub expires_at: Option<SystemTime>,
}

impl fmt::Debug for AwsCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AwsCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("session_token", &self.session_token.as_ref().map(|_| "<redacted>"))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl AwsCredentials {
    fn fresh(&self, now: SystemTime) -> bool {
        self.expires_at.is_none_or(|expires| now + EXPIRY_MARGIN < expires)
    }
}

/// Where credentials come from.
#[derive(Debug, Clone)]
pub enum CredentialSource {
    Fixed(AwsCredentials),
    /// The standard chain. `profile` overrides `AWS_PROFILE`; naming one skips env keys.
    Chain {
        profile: Option<String>,
    },
}

/// Resolves and caches AWS credentials.
#[derive(Debug)]
pub struct AwsCredentialsProvider {
    source: CredentialSource,
    cache: tokio::sync::Mutex<Option<AwsCredentials>>,
}

impl AwsCredentialsProvider {
    pub fn new(source: CredentialSource) -> Self {
        Self { source, cache: tokio::sync::Mutex::new(None) }
    }

    /// Current credentials, resolving again when the cached ones are about to expire.
    pub async fn credentials(&self) -> Result<AwsCredentials, ProviderError> {
        let mut cache = self.cache.lock().await;
        if let Some(credentials) = cache.as_ref()
            && credentials.fresh(SystemTime::now())
        {
            return Ok(credentials.clone());
        }
        let credentials = match &self.source {
            CredentialSource::Fixed(credentials) => credentials.clone(),
            CredentialSource::Chain { profile } => resolve_chain(profile.as_deref()).await?,
        };
        *cache = Some(credentials.clone());
        Ok(credentials)
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

/// The profile to use: explicit, `AWS_PROFILE`, `AWS_DEFAULT_PROFILE`, else `default`.
pub fn profile_name(explicit: Option<&str>) -> String {
    explicit.map(str::to_owned).or_else(|| env("AWS_PROFILE")).or_else(|| env("AWS_DEFAULT_PROFILE")).unwrap_or_else(|| "default".to_owned())
}

fn home_file(override_var: &str, relative: &str) -> Option<PathBuf> {
    if let Some(path) = env(override_var) {
        return Some(PathBuf::from(path));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(relative))
}

/// The sections of an AWS-style INI file. Missing or unreadable files are empty.
pub fn parse_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            let name = name.trim().to_owned();
            sections.entry(name.clone()).or_default();
            current = Some(name);
            continue;
        }
        if let (Some(section), Some((key, value))) = (&current, line.split_once('=')) {
            sections.entry(section.clone()).or_default().insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    sections
}

fn read_ini(path: Option<PathBuf>) -> HashMap<String, HashMap<String, String>> {
    path.and_then(|path| std::fs::read_to_string(path).ok()).map(|text| parse_ini(&text)).unwrap_or_default()
}

fn config_section<'a>(config: &'a HashMap<String, HashMap<String, String>>, profile: &str) -> Option<&'a HashMap<String, String>> {
    config.get(&format!("profile {profile}")).or_else(|| if profile == "default" { config.get("default") } else { None })
}

fn static_keys(section: &HashMap<String, String>) -> Option<AwsCredentials> {
    let access_key_id = section.get("aws_access_key_id").filter(|value| !value.is_empty())?;
    let secret_access_key = section.get("aws_secret_access_key").filter(|value| !value.is_empty())?;
    Some(AwsCredentials {
        access_key_id: access_key_id.clone(),
        secret_access_key: secret_access_key.clone(),
        session_token: section.get("aws_session_token").filter(|value| !value.is_empty()).cloned(),
        expires_at: None,
    })
}

/// The profile the credential chain would use, when the AWS files hold something for it that
/// Tau can resolve: static keys or a `credential_process`. Nothing is run and no secret is
/// returned; this only answers "is there anything to try?".
pub fn configured_profile(explicit: Option<&str>) -> Option<String> {
    let profile = profile_name(explicit);
    let credentials_file = read_ini(home_file("AWS_SHARED_CREDENTIALS_FILE", ".aws/credentials"));
    if credentials_file.get(&profile).and_then(static_keys).is_some() {
        return Some(profile);
    }
    let config = read_ini(home_file("AWS_CONFIG_FILE", ".aws/config"));
    let section = config_section(&config, &profile)?;
    let resolvable = section.get("credential_process").is_some_and(|command| !command.is_empty()) || static_keys(section).is_some();
    resolvable.then_some(profile)
}

/// The region: explicit, `AWS_REGION`, `AWS_DEFAULT_REGION`, the profile's, else us-east-1.
pub fn resolve_region(explicit: Option<&str>, profile: Option<&str>) -> String {
    if let Some(region) = explicit.filter(|region| !region.is_empty()) {
        return region.to_owned();
    }
    if let Some(region) = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")) {
        return region;
    }
    let config = read_ini(home_file("AWS_CONFIG_FILE", ".aws/config"));
    config_section(&config, &profile_name(profile)).and_then(|section| section.get("region").cloned()).unwrap_or_else(|| DEFAULT_REGION.to_owned())
}

async fn resolve_chain(explicit_profile: Option<&str>) -> Result<AwsCredentials, ProviderError> {
    if explicit_profile.is_none()
        && let (Some(access_key_id), Some(secret_access_key)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY"))
    {
        return Ok(AwsCredentials { access_key_id, secret_access_key, session_token: env("AWS_SESSION_TOKEN"), expires_at: None });
    }
    let profile = profile_name(explicit_profile);
    let credentials_file = read_ini(home_file("AWS_SHARED_CREDENTIALS_FILE", ".aws/credentials"));
    if let Some(credentials) = credentials_file.get(&profile).and_then(static_keys) {
        return Ok(credentials);
    }
    let config = read_ini(home_file("AWS_CONFIG_FILE", ".aws/config"));
    if let Some(section) = config_section(&config, &profile) {
        if let Some(command) = section.get("credential_process").filter(|value| !value.is_empty()) {
            return run_credential_process(command).await;
        }
        if let Some(credentials) = static_keys(section) {
            return Ok(credentials);
        }
        let unsupported: Vec<&str> =
            ["sso_session", "sso_start_url", "role_arn", "web_identity_token_file"].into_iter().filter(|key| section.contains_key(*key)).collect();
        if !unsupported.is_empty() {
            return Err(ProviderError::Auth(format!(
                "AWS profile {profile} uses {}, which Tau does not resolve; export its credentials \
                 (for example with `aws configure export-credentials`) or use credential_process",
                unsupported.join(", ")
            )));
        }
    }
    Err(ProviderError::Auth(format!(
        "No AWS credentials found for profile {profile}: set AWS_ACCESS_KEY_ID and \
         AWS_SECRET_ACCESS_KEY, give the profile static keys or credential_process, or set \
         AWS_BEARER_TOKEN_BEDROCK"
    )))
}

/// Split a command line the way a POSIX shell would, without running a shell.
pub fn split_command(command: &str) -> Result<Vec<String>, ProviderError> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => current.push(inner),
                        None => return Err(ProviderError::Config("unterminated quote in credential_process".into())),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(next @ ('"' | '\\' | '$' | '`')) => current.push(next),
                            Some(next) => {
                                current.push('\\');
                                current.push(next);
                            }
                            None => break,
                        },
                        Some(inner) => current.push(inner),
                        None => return Err(ProviderError::Config("unterminated quote in credential_process".into())),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ch if ch.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            ch => {
                in_word = true;
                current.push(ch);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

async fn run_credential_process(command: &str) -> Result<AwsCredentials, ProviderError> {
    let words = split_command(command)?;
    let (program, arguments) = words.split_first().ok_or_else(|| ProviderError::Config("credential_process is empty".into()))?;
    let child = tokio::process::Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(PROCESS_TIMEOUT, child)
        .await
        .map_err(|_| ProviderError::Auth(format!("credential_process {program} timed out")))?
        .map_err(|error| ProviderError::Auth(format!("could not run credential_process {program}: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ProviderError::Auth(format!("credential_process {program} failed ({}): {}", output.status, stderr.trim())));
    }
    parse_process_output(&String::from_utf8_lossy(&output.stdout))
}

/// Parse the JSON a `credential_process` prints (version 1).
pub fn parse_process_output(text: &str) -> Result<AwsCredentials, ProviderError> {
    let invalid = |detail: &str| ProviderError::Auth(format!("credential_process returned {detail}"));
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| invalid("invalid JSON"))?;
    if value.get("Version").and_then(Value::as_u64) != Some(1) {
        return Err(invalid("an unsupported Version"));
    }
    let field = |key: &str| value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_owned);
    Ok(AwsCredentials {
        access_key_id: field("AccessKeyId").ok_or_else(|| invalid("no AccessKeyId"))?,
        secret_access_key: field("SecretAccessKey").ok_or_else(|| invalid("no SecretAccessKey"))?,
        session_token: field("SessionToken"),
        expires_at: field("Expiration").as_deref().and_then(parse_rfc3339),
    })
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `YYYYMMDDTHHMMSSZ`, the timestamp format SigV4 uses.
pub fn amz_date(time: SystemTime) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0) as i64;
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let in_day = seconds.rem_euclid(86_400);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", in_day / 3600, in_day % 3600 / 60, in_day % 60)
}

/// Parse an RFC 3339 timestamp such as `2026-11-30T18:24:01Z` or `…+00:00`.
pub fn parse_rfc3339(text: &str) -> Option<SystemTime> {
    let text = text.trim();
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !matches!(text.as_bytes().get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.chars().take_while(char::is_ascii_digit).count();
        rest = &fraction[digits..];
    }
    let offset_seconds = match rest {
        "Z" | "z" | "" => 0,
        offset => {
            let sign = match offset.as_bytes().first() {
                Some(b'+') => 1,
                Some(b'-') => -1,
                _ => return None,
            };
            let hours: i64 = offset.get(1..3)?.parse().ok()?;
            let minutes: i64 = offset.get(4..6)?.parse().ok()?;
            sign * (hours * 3600 + minutes * 60)
        }
    };
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset_seconds;
    u64::try_from(seconds).ok().map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds))
}

// ---------------------------------------------------------------------------
// Signature Version 4
// ---------------------------------------------------------------------------

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap_or_else(|_| unreachable!("HMAC accepts any key length"));
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// Percent-encode everything except the unreserved characters `A-Z a-z 0-9 - _ . ~`.
pub fn uri_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// What to sign a request for.
#[derive(Debug, Clone, Copy)]
pub struct SigningScope<'a> {
    pub service: &'a str,
    pub region: &'a str,
    pub time: SystemTime,
}

/// Sign one request. `headers` are the headers that will be sent (besides `host` and the
/// `x-amz-*` headers this adds); returns the headers to add, `authorization` last.
pub fn sign(
    method: &str,
    url: &reqwest::Url,
    headers: &[(&str, &str)],
    body: &[u8],
    credentials: &AwsCredentials,
    scope: SigningScope<'_>,
) -> Vec<(String, String)> {
    let amz_date = amz_date(scope.time);
    let date = &amz_date[..8];
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
        None => url.host_str().unwrap_or_default().to_owned(),
    };
    let mut added = vec![("x-amz-date".to_owned(), amz_date.clone())];
    if let Some(token) = &credentials.session_token {
        added.push(("x-amz-security-token".to_owned(), token.clone()));
    }
    let mut signed: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.split_whitespace().collect::<Vec<_>>().join(" ")))
        .chain(std::iter::once(("host".to_owned(), host)))
        .chain(added.iter().cloned())
        .collect();
    signed.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers: String = signed.iter().map(|(name, value)| format!("{name}:{value}\n")).collect();
    let signed_headers = signed.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(";");
    // Non-S3 services expect each path segment encoded twice: once in the URL, once here.
    let canonical_uri = url.path().split('/').map(uri_encode).collect::<Vec<_>>().join("/");
    let mut query: Vec<(String, String)> = url.query_pairs().map(|(key, value)| (uri_encode(&key), uri_encode(&value))).collect();
    query.sort();
    let canonical_query = query.iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>().join("&");
    let payload_hash = hex(&Sha256::digest(body));
    let canonical_request = format!("{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let credential_scope = format!("{date}/{}/{}/aws4_request", scope.region, scope.service);
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}", hex(&Sha256::digest(canonical_request.as_bytes())));
    let key_date = hmac_sha256(format!("AWS4{}", credentials.secret_access_key).as_bytes(), date.as_bytes());
    let key_region = hmac_sha256(&key_date, scope.region.as_bytes());
    let key_service = hmac_sha256(&key_region, scope.service.as_bytes());
    let key_signing = hmac_sha256(&key_service, b"aws4_request");
    let signature = hex(&hmac_sha256(&key_signing, string_to_sign.as_bytes()));
    added.push((
        "authorization".to_owned(),
        format!("AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}", credentials.access_key_id),
    ));
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_credentials() -> AwsCredentials {
        AwsCredentials { access_key_id: "AKIDEXAMPLE".into(), secret_access_key: "sigv4-unit-test-secret".into(), session_token: None, expires_at: None }
    }

    /// The request and timestamp of the AWS SigV4 documentation example, signed with a secret
    /// made up for this test. The expected signature is the one botocore 1.42 computes.
    #[test]
    fn signature_matches_the_specification() {
        let url = reqwest::Url::parse("https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08").unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        let headers = sign(
            "GET",
            &url,
            &[("Content-Type", "application/x-www-form-urlencoded; charset=utf-8")],
            b"",
            &example_credentials(),
            SigningScope { service: "iam", region: "us-east-1", time },
        );
        assert_eq!(headers[0], ("x-amz-date".to_owned(), "20150830T123600Z".to_owned()));
        assert_eq!(
            headers.last().unwrap().1,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date, \
             Signature=0b090e84e2f83464b156d7798e5aa9e23fb0582d59e54a710611edde7118a9d3"
        );
    }

    /// A request shaped like Tau's Bedrock requests: a body, a session token, and a model id
    /// whose colon is encoded in the URL and so encoded twice in what is signed. The expected
    /// signature is the one botocore 1.42 computes for the same request.
    #[test]
    fn a_bedrock_request_is_signed_as_botocore_signs_it() {
        let credentials = AwsCredentials { session_token: Some("TOKEN".into()), ..example_credentials() };
        let url =
            reqwest::Url::parse("https://bedrock-runtime.us-east-1.amazonaws.com/model/global.anthropic.claude-haiku-4-5-20251001-v1%3A0/converse-stream")
                .unwrap();
        let headers = sign(
            "POST",
            &url,
            &[("content-type", "application/json"), ("accept", "application/vnd.amazon.eventstream")],
            br#"{"messages":[{"role":"user","content":[{"text":"hi"}]}]}"#,
            &credentials,
            SigningScope { service: "bedrock", region: "us-east-1", time: UNIX_EPOCH + Duration::from_secs(1_700_000_000) },
        );
        assert_eq!(headers[0], ("x-amz-date".to_owned(), "20231114T221320Z".to_owned()));
        assert_eq!(headers[1], ("x-amz-security-token".to_owned(), "TOKEN".to_owned()));
        assert_eq!(
            headers.last().unwrap().1,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20231114/us-east-1/bedrock/aws4_request, \
             SignedHeaders=accept;content-type;host;x-amz-date;x-amz-security-token, \
             Signature=43e6a8ed9693a2b9e646710ca4546db4f109282331f8493e6d50e38a323c7784"
        );
        assert_eq!(uri_encode("v1%3A0"), "v1%253A0");
    }

    #[test]
    fn timestamps_round_trip() {
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(1_440_938_160)), "20150830T123600Z");
        let parsed = parse_rfc3339("2015-08-30T12:36:00Z").unwrap();
        assert_eq!(parsed, UNIX_EPOCH + Duration::from_secs(1_440_938_160));
        assert_eq!(parse_rfc3339("2015-08-30T14:36:00.123+02:00"), Some(parsed));
        assert_eq!(amz_date(UNIX_EPOCH), "19700101T000000Z");
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(951_782_400)), "20000229T000000Z");
        assert!(parse_rfc3339("yesterday").is_none());
    }

    #[test]
    fn ini_files_and_profiles() {
        let ini =
            parse_ini("# c\n[default]\nregion = us-west-2\n\n[profile dev]\ncredential_process = /bin/ada credentials print --profile=dev\nregion=eu-west-1\n");
        assert_eq!(config_section(&ini, "default").unwrap()["region"], "us-west-2");
        assert_eq!(config_section(&ini, "dev").unwrap()["region"], "eu-west-1");
        assert!(config_section(&ini, "missing").is_none());
    }

    #[test]
    fn command_splitting_and_process_output() {
        assert_eq!(
            split_command(r#"/x/ada credentials print --profile='my dev' "a \"b\"" c\ d"#).unwrap(),
            ["/x/ada", "credentials", "print", "--profile=my dev", "a \"b\"", "c d"]
        );
        assert!(split_command("'open").is_err());
        let credentials =
            parse_process_output(r#"{"Version":1,"AccessKeyId":"AK","SecretAccessKey":"SK","SessionToken":"ST","Expiration":"2030-01-01T00:00:00Z"}"#).unwrap();
        assert_eq!(credentials.session_token.as_deref(), Some("ST"));
        assert!(credentials.fresh(UNIX_EPOCH + Duration::from_secs(1_700_000_000)));
        assert!(!credentials.fresh(parse_rfc3339("2029-12-31T23:58:00Z").unwrap()));
        assert!(parse_process_output(r#"{"Version":2}"#).is_err());
        assert!(format!("{credentials:?}").contains("<redacted>"));
        assert!(!format!("{credentials:?}").contains("SK"));
    }
}

//! Where credentials come from when the caller gives no function: the environment, and
//! else the first source that has some, shared by the whole process and renewed before
//! they expire.

use super::super::http::agent;
use super::{S3Credentials, is_region};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use ureq::RequestBuilder;
use ureq::http::{HeaderValue, Uri};
use ureq::typestate::WithoutBody;

mod cli;

/// Renewing starts this long before the expiry (EC2 has new ones by then).
const RENEW_BEFORE: u64 = 5 * 60;
/// After a renewal that failed, or gave credentials that expire as soon, the ones at hand
/// are used this long before the next: otherwise each read would wait for one more.
const RENEW_PAUSE: u64 = 60;
/// Far more than an answer with credentials has.
const MAX_ANSWER: u64 = 64 << 10;

/// Credentials and what came with them.
#[derive(Clone)]
pub(super) struct Obtained {
    pub credentials: S3Credentials,
    /// The region of the EC2 instance.
    pub region: Option<String>,
    /// Unix time.
    expires: Option<u64>,
}

impl Obtained {
    pub fn lasting(credentials: S3Credentials) -> Obtained {
        Obtained {
            credentials,
            region: None,
            expires: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Cli,
    Container,
    Ec2,
}

const ORDER: [Source; 3] = [Source::Cli, Source::Container, Source::Ec2];

/// What a source answers.
enum Step {
    Found(Obtained),
    /// It is not set up here, so the next one may be asked.
    Absent(String),
    /// It is set up and failed. The next one could have credentials for something else,
    /// which would hide the failure or read with the wrong role.
    Failed(String),
}

/// Reads an environment variable.
type Env = dyn Fn(&str) -> Option<String> + Send + Sync;

pub(super) struct Finder {
    pub var: Box<Env>,
    /// Unix time.
    pub now: Box<dyn Fn() -> u64 + Send + Sync>,
    pub cli_timeout: Duration,
    pub container: String,
    pub container_timeout: Duration,
    pub ec2: String,
    pub ec2_timeout: Duration,
    state: Mutex<State>,
    /// Counts the times that sources were asked.
    asked: AtomicU64,
}

#[derive(Default)]
struct State {
    current: Option<Obtained>,
    /// The first that had credentials; only this one is asked to renew them.
    source: Option<Source>,
    /// No renewal before this time, as long as the current ones are valid.
    pause_until: u64,
    failure: String,
}

/// The one of the process.
pub(super) fn shared() -> Arc<Finder> {
    static SHARED: LazyLock<Arc<Finder>> = LazyLock::new(|| {
        let var = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
        Arc::new(Finder::new(Box::new(var), Box::new(super::unix_time)))
    });
    SHARED.clone()
}

impl Finder {
    pub fn new(var: Box<Env>, now: Box<dyn Fn() -> u64 + Send + Sync>) -> Finder {
        Finder {
            var,
            now,
            cli_timeout: Duration::from_secs(30),
            container: "http://169.254.170.2".into(),
            container_timeout: Duration::from_secs(2),
            ec2: "http://169.254.169.254".into(),
            ec2_timeout: Duration::from_secs(1),
            state: Mutex::default(),
            asked: AtomicU64::new(0),
        }
    }

    /// An environment variable; empty means unset, as for the AWS CLI.
    pub fn var(&self, name: &str) -> Option<String> {
        (self.var)(name).filter(|v| !v.is_empty())
    }

    pub fn get(&self) -> Result<Obtained, String> {
        // Not kept: reading it again costs nothing, and it shows no expiry to go by.
        if let Some(credentials) = self.env_credentials()? {
            return Ok(Obtained::lasting(credentials));
        }
        let asked = self.asked.load(Ordering::SeqCst);
        // Held while asking, so that concurrent reads wait for the one answer.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = (self.now)();
        if let Some(current) = &state.current {
            let renew = current.expires.is_some_and(|e| {
                now >= e || (now >= e.saturating_sub(RENEW_BEFORE) && now >= state.pause_until)
            });
            if !renew {
                return Ok(current.clone());
            }
        }
        // The answer that this thread waited for was a failure.
        if self.asked.load(Ordering::SeqCst) != asked && !state.failure.is_empty() {
            return Err(state.failure.clone());
        }
        let result = match state.source {
            Some(source) => match self.ask(source) {
                Step::Found(found) => Ok((source, found)),
                Step::Absent(why) | Step::Failed(why) => Err(why),
            },
            None => self.search(),
        };
        self.asked.fetch_add(1, Ordering::SeqCst);
        // Asking may have taken long.
        let now = (self.now)();
        state.pause_until = now.saturating_add(RENEW_PAUSE);
        match result {
            Ok((source, found)) => {
                state.source = Some(source);
                state.current = Some(found.clone());
                state.failure.clear();
                Ok(found)
            }
            Err(why) => match &state.current {
                Some(c) if c.expires.is_none_or(|e| now < e) => Ok(c.clone()),
                _ => {
                    state.failure = why.clone();
                    Err(why)
                }
            },
        }
    }

    fn env_credentials(&self) -> Result<Option<S3Credentials>, String> {
        let [id, key] = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"];
        let half = |set, unset| {
            Err(format!(
                "environment variables: {set} is set, but {unset} is not"
            ))
        };
        match (self.var(id), self.var(key)) {
            (Some(access_key_id), Some(secret_access_key)) => Ok(Some(S3Credentials {
                access_key_id,
                secret_access_key,
                session_token: self.var("AWS_SESSION_TOKEN"),
            })),
            (None, None) => Ok(None),
            // A mistake that credentials from elsewhere would hide.
            (Some(_), None) => half(id, key),
            (None, Some(_)) => half(key, id),
        }
    }

    fn search(&self) -> Result<(Source, Obtained), String> {
        let mut tried = vec!["environment variables: AWS_ACCESS_KEY_ID is not set".to_owned()];
        for source in ORDER {
            match self.ask(source) {
                Step::Found(found) => return Ok((source, found)),
                Step::Absent(why) => tried.push(why),
                Step::Failed(why) => {
                    tried.push(why);
                    break;
                }
            }
        }
        Err(tried.join("; "))
    }

    /// The reasons name the source.
    fn ask(&self, source: Source) -> Step {
        let step = match source {
            Source::Cli => self.cli_login(),
            Source::Container => self.container_role(),
            Source::Ec2 => match self.ec2_role() {
                Ok(found) => Step::Found(found),
                Err(why) => Step::Failed(format!("EC2 instance role: {why}")),
            },
        };
        match step {
            Step::Found(o) if o.expires.is_some_and(|e| e <= (self.now)()) => Step::Failed(
                format!("{source:?}: the credentials it gave have expired already"),
            ),
            step => step,
        }
    }

    /// Only where the CLI was set up: a server usually has neither.
    fn cli_login(&self) -> Step {
        let profile = self.var("AWS_PROFILE").is_some();
        let config = self.var("AWS_CONFIG_FILE").or_else(|| {
            let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
            Some(format!("{}/.aws/config", self.var(home)?))
        });
        if !profile && !config.is_some_and(|c| Path::new(&c).is_file()) {
            return Step::Absent("AWS CLI: neither AWS_PROFILE nor ~/.aws/config is there".into());
        }
        // The profile was asked for, so other credentials would be the wrong ones.
        let unusable = |why: &str| match profile {
            true => Step::Failed(format!("AWS CLI: AWS_PROFILE is set, but {why}")),
            false => Step::Absent(format!("AWS CLI: {why}")),
        };
        let Some(aws) = cli::find(&self.var("PATH").unwrap_or_default()) else {
            return unusable("aws is not in PATH");
        };
        match cli::export_credentials(&aws, self.cli_timeout) {
            Ok(json) => match parse(&json) {
                Ok(found) => Step::Found(found),
                Err(why) => Step::Failed(format!("AWS CLI: {why}")),
            },
            Err(cli::Failure::TooOld) => unusable("this version has no export-credentials"),
            // It has looked for the roles of ECS and EC2 too. Going on would only replace
            // its message (an expired login) with that of an endpoint not there.
            Err(cli::Failure::Other(why)) => Step::Failed(format!("AWS CLI: {why}")),
        }
    }

    /// The endpoint of a container's role:
    /// <https://docs.aws.amazon.com/sdkref/latest/guide/feature-container-credentials.html>
    fn container_role(&self) -> Step {
        let (name, url) = match (
            self.var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
            self.var("AWS_CONTAINER_CREDENTIALS_FULL_URI"),
        ) {
            (Some(path), _) => {
                let name = "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI";
                if !path.starts_with('/') {
                    return Step::Failed(format!("{name}: does not start with a slash"));
                }
                (name, format!("{}{path}", self.container))
            }
            (None, Some(url)) => {
                let name = "AWS_CONTAINER_CREDENTIALS_FULL_URI";
                if let Err(why) = check_full_uri(&url) {
                    return Step::Failed(format!("{name}: {why}"));
                }
                (name, url)
            }
            // The next source would be the role of the node, not that of the pod.
            (None, None) if self.var("AWS_WEB_IDENTITY_TOKEN_FILE").is_some() => {
                return Step::Failed(format!("AWS_WEB_IDENTITY_TOKEN_FILE: {EKS}"));
            }
            (None, None) => {
                return Step::Absent(
                    "ECS: AWS_CONTAINER_CREDENTIALS_RELATIVE_URI is not set".into(),
                );
            }
        };
        let answer = self.container_token().and_then(|token| {
            let mut req = agent().get(&url);
            if let Some(token) = token {
                req = req.header("authorization", token);
            }
            text(req, self.container_timeout)
        });
        match answer.and_then(|a| parse(&a)) {
            Ok(found) => Step::Found(found),
            Err(why) => Step::Failed(format!("{name}: {why}")),
        }
    }

    /// The file wins over the variable (same page), and is read each time, since its
    /// token is replaced from time to time.
    fn container_token(&self) -> Result<Option<HeaderValue>, String> {
        let token = match self.var("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
            Some(path) => std::fs::read_to_string(path)
                .map_err(|e| format!("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE: {e}"))?,
            None => match self.var("AWS_CONTAINER_AUTHORIZATION_TOKEN") {
                Some(token) => token,
                None => return Ok(None),
            },
        };
        let mut value = HeaderValue::from_str(&token)
            .map_err(|_| "the authorization token has a character that a header cannot carry")?;
        value.set_sensitive(true);
        Ok(Some(value))
    }

    /// The role of the EC2 instance, by IMDSv2 only:
    /// <https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instance-metadata-security-credentials.html>
    fn ec2_role(&self) -> Result<Obtained, String> {
        let request = agent()
            .put(format!("{}/latest/api/token", self.ec2))
            // Used only for the requests below.
            .header("x-aws-ec2-metadata-token-ttl-seconds", "60")
            .config()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(self.ec2_timeout))
            .build();
        let token = body(request.send_empty())?;
        let mut token =
            HeaderValue::from_str(&token).map_err(|_| "the metadata token is malformed")?;
        token.set_sensitive(true);
        let get = |path: &str| {
            let url = format!("{}/latest/meta-data/{path}", self.ec2);
            let req = agent().get(url);
            text(
                req.header("x-aws-ec2-metadata-token", token.clone()),
                self.ec2_timeout,
            )
        };
        let roles = "iam/security-credentials/";
        let role = get(roles).map_err(|why| match why.as_str() {
            "HTTP 404" => "the instance has no role".to_owned(),
            _ => why,
        })?;
        let role = role.lines().next().unwrap_or_default();
        let mut found = parse(&get(&format!("{roles}{role}"))?)?;
        // Without it S3 is asked instead.
        found.region = get("placement/region").ok().filter(|r| is_region(r));
        Ok(found)
    }
}

const EKS: &str = "credentials of EKS pods are not supported; pass S3Options::credentials";

/// Plain HTTP only within the host: over a network it would show the token and the
/// credentials. As in the AWS SDKs, which allow besides loopback the address of ECS:
/// <https://docs.aws.amazon.com/sdk-for-java/v1/reference/com/amazonaws/auth/ContainerCredentialsProvider.html>
fn check_full_uri(url: &str) -> Result<(), &'static str> {
    let uri: Uri = url.parse().map_err(|_| "not a valid URL")?;
    let host = uri.host().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let ip: Option<std::net::IpAddr> = host.parse().ok();
    // <https://docs.aws.amazon.com/eks/latest/userguide/pod-id-agent-setup.html>
    let eks = ["169.254.170.23", "fd00:ec2::23"];
    if ip.is_some_and(|ip| eks.iter().any(|e| e.parse() == Ok(ip))) {
        return Err(EKS);
    }
    let local = host.eq_ignore_ascii_case("localhost")
        || host == "169.254.170.2"
        || ip.is_some_and(|ip| ip.is_loopback());
    match uri.scheme_str() {
        Some("https") => Ok(()),
        Some("http") if local => Ok(()),
        Some("http") => Err("http:// is allowed only to this host and to 169.254.170.2"),
        _ => Err("only http:// and https:// URLs are supported"),
    }
}

/// The answer to a GET. No proxy: these addresses mean something on this host only, and
/// the answer is a secret. No redirect, for the same reason.
fn text(req: RequestBuilder<WithoutBody>, timeout: Duration) -> Result<String, String> {
    let req = req
        .config()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .build();
    body(req.call())
}

/// The body of a 200. An error never shows any of it.
fn body(resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<String, String> {
    let resp = resp.map_err(|e| e.to_string())?;
    if resp.status() != 200 {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut text = String::new();
    let reader = resp.into_body().into_reader();
    let read = reader.take(MAX_ANSWER).read_to_string(&mut text);
    read.map_err(|e| e.to_string())?;
    Ok(text)
}

/// Credentials as JSON: the endpoints of ECS and EC2 say `Token`, the AWS CLI
/// `SessionToken`. An error never shows any of the text.
fn parse(text: &str) -> Result<Obtained, String> {
    let fields = strings(text).ok_or("the answer is not a JSON object")?;
    let field = |name: &str| {
        let mut found = fields.iter().filter(|(n, _)| n == name);
        found
            .next()
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    let need = |name: &str| field(name).ok_or_else(|| format!("the answer has no {name}"));
    let expires = field("Expiration")
        .map(|t| unix_time(&t).ok_or("the answer has a malformed Expiration"))
        .transpose()?;
    Ok(Obtained {
        credentials: S3Credentials {
            access_key_id: need("AccessKeyId")?,
            secret_access_key: need("SecretAccessKey")?,
            session_token: field("Token").or_else(|| field("SessionToken")),
        },
        region: None,
        expires,
    })
}

/// The members of a JSON object whose values are strings. Others are skipped.
fn strings(text: &str) -> Option<Vec<(String, String)>> {
    let mut json = Json(text.trim());
    let mut out = Vec::new();
    json.object(0, |name, value| out.extend(value.map(|v| (name, v))))?;
    json.0.is_empty().then_some(out)
}

/// The rest of a JSON text.
struct Json<'a>(&'a str);

impl Json<'_> {
    fn eat(&mut self, token: char) -> Option<()> {
        self.0 = self.0.trim_start().strip_prefix(token)?.trim_start();
        Some(())
    }

    fn object(&mut self, depth: u32, mut member: impl FnMut(String, Option<String>)) -> Option<()> {
        self.eat('{')?;
        if self.eat('}').is_some() {
            return Some(());
        }
        loop {
            let name = self.string()?;
            self.eat(':')?;
            member(name, self.value(depth)?);
            if self.eat(',').is_none() {
                return self.eat('}');
            }
        }
    }

    /// `Some(None)` is a value that is not a string.
    fn value(&mut self, depth: u32) -> Option<Option<String>> {
        // Recursion; no answer nests like this.
        if depth > 8 {
            return None;
        }
        match self.0.chars().next()? {
            '"' => return self.string().map(Some),
            '{' => self.object(depth + 1, |_, _| ())?,
            '[' => {
                self.eat('[')?;
                if self.eat(']').is_none() {
                    loop {
                        self.value(depth + 1)?;
                        if self.eat(',').is_none() {
                            break self.eat(']')?;
                        }
                    }
                }
            }
            // A number, true, false or null.
            _ => {
                let plain = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
                let rest = self.0.trim_start_matches(plain);
                if rest.len() == self.0.len() {
                    return None;
                }
                self.0 = rest;
            }
        }
        Some(None)
    }

    fn string(&mut self) -> Option<String> {
        let mut chars = self.0.strip_prefix('"')?.chars();
        // UTF-16, as `\u` escapes are.
        let mut out = Vec::new();
        loop {
            let c = match chars.next()? {
                '"' => break,
                '\\' => match chars.next()? {
                    'u' => {
                        let hex = chars.as_str().get(..4)?;
                        out.push(u16::from_str_radix(hex, 16).ok()?);
                        chars.nth(3)?;
                        continue;
                    }
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    c @ ('"' | '\\' | '/') => c,
                    _ => return None,
                },
                c => c,
            };
            out.extend_from_slice(c.encode_utf16(&mut [0; 2]));
        }
        self.0 = chars.as_str();
        String::from_utf16(&out).ok()
    }
}

/// `2026-01-02T03:04:05Z`, also with a fraction or an offset (`+00:00`, as the AWS CLI
/// writes), as Unix time.
fn unix_time(s: &str) -> Option<u64> {
    let (date, time) = s.split_once('T')?;
    let numbers = |s: &str, separator| -> Option<[u64; 3]> {
        let parts: Option<Vec<u64>> = s
            .split(separator)
            .map(|p| {
                let digits = p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit());
                digits.then(|| p.parse().ok()).flatten()
            })
            .collect();
        parts?.try_into().ok()
    };
    let (time, offset) = time.split_at_checked(time.find(['Z', '+', '-'])?)?;
    let offset = match offset {
        "Z" => 0,
        _ => {
            let [h, m, _] = numbers(&format!("{}:0", offset.get(1..)?), ':')?;
            let seconds = i64::try_from(h * 3600 + m * 60).ok()?;
            if offset.starts_with('-') {
                -seconds
            } else {
                seconds
            }
        }
    };
    let [year, month, day] = numbers(date, '-')?;
    let [h, m, s] = numbers(time.split('.').next()?, ':')?;
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Years from March, so that a leap day ends its year.
    let (y, mp) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (153 * mp + 2) / 5 + day - 1 - 719_468;
    (days * 86_400 + h * 3600 + m * 60 + s).checked_add_signed(-offset)
}

#[cfg(test)]
mod tests;

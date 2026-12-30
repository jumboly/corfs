use super::http::{
    Attempt, CONNECT_TIMEOUT, Failure, Headers, Object, REQUEST_TIMEOUT, agent, call_failure,
    status_failure,
};
use super::{RangeSource, RemoteErrorKind};
use crate::{Error, Result};
use credentials::{Finder, Obtained};
use std::fmt;
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use ureq::RequestBuilder;
use ureq::config::AutoHeaderValue;
use ureq::http::{HeaderValue, Response, Uri};
use ureq::typestate::WithoutBody;

mod credentials;
mod sign;
#[cfg(test)]
mod tests;

/// How much of an error response is read to find its code.
const MAX_ERROR_BODY: u64 = 8 << 10;

/// AWS credentials, as the function in [`S3Options::credentials`] returns them. `Debug`
/// shows neither the secret key nor the token.
#[derive(Clone)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    /// Goes with temporary credentials (a role, SSO).
    pub session_token: Option<String>,
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

/// Called for every request, retries included, so it should keep what it obtained until
/// shortly before that expires. Its error ends the read, as
/// [`Denied`](RemoteErrorKind::Denied) with the error's text.
pub type S3CredentialsFn = dyn Fn() -> std::result::Result<S3Credentials, Box<dyn std::error::Error + Send + Sync>>
    + Send
    + Sync;

/// For [`S3Source::new`].
#[derive(Default)]
pub struct S3Options {
    /// The region of the bucket. By default `AWS_REGION` or `AWS_DEFAULT_REGION`, else that
    /// of the EC2 instance that gave the credentials. With none of them, S3 is asked with
    /// one more request, which finds no bucket in China or GovCloud. A wrong region is corrected in the same way, once.
    pub region: Option<String>,
    /// `https://host` or `http://host:port` of an S3-compatible service, to use instead of
    /// AWS. The bucket then goes into the path, not into the host name.
    pub endpoint: Option<String>,
    /// By default the first of these that is set up, whose failure is an error:
    ///
    /// 1. the environment variables `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and
    ///    `AWS_SESSION_TOKEN` (AWS Lambda);
    /// 2. the AWS CLI, asked with `aws configure export-credentials`, if `AWS_PROFILE` or
    ///    `~/.aws/config` is there: a login (`aws sso login`, `aws login`) or a profile;
    /// 3. the role of the ECS task;
    /// 4. the role of the EC2 instance (IMDSv2).
    ///
    /// All but the first are shared by all sources of the process and renewed from five
    /// minutes before they expire. The role of an EKS pod is not supported; give a function.
    pub credentials: Option<Box<S3CredentialsFn>>,
}

/// A [`RangeSource`] over one object on S3, read with signed requests (Signature
/// Version 4), so the object can be private. Checks, version identity, retries and
/// connections are those of [`HttpSource`](super::HttpSource).
///
/// Reading needs the permission `s3:GetObject` only (with SSE-KMS, also those on the key).
/// Redirects are not followed, so credentials go to no other host.
///
/// Do not log the target `ureq_proto` of the crate `log` at the level `trace`: it shows
/// requests and answers whole, and so the session token and the secret key of a role.
pub struct S3Source {
    bucket: String,
    /// The key as a path: encoded, with a slash before it.
    key_path: String,
    /// `scheme://host[:port]`
    endpoint: Option<String>,
    region: Mutex<Region>,
    credentials: Credentials,
    object: Object,
}

enum Credentials {
    Given(Box<S3CredentialsFn>),
    Found(Arc<Finder>),
}

struct Region {
    name: Option<String>,
    /// S3 gave the name. It is not asked again, so a server that refuses its own answer
    /// cannot keep us asking.
    from_s3: bool,
}

/// Where a bucket is reached.
struct Address {
    origin: String,
    /// The bucket's part of the path: empty if the host name has it.
    path: String,
}

impl S3Source {
    /// `url` is `s3://bucket/key`. As in the AWS CLI, everything after the bucket is the
    /// key as it is: `%`, `+` and spaces are characters of the key, not an encoding, and
    /// `//` or `..` have no meaning. Makes no request.
    pub fn new(url: &str, options: S3Options) -> Result<S3Source> {
        Self::with_finder(url, options, credentials::shared())
    }

    fn with_finder(url: &str, options: S3Options, finder: Arc<Finder>) -> Result<S3Source> {
        let bad = |why: &str| Error::InvalidInput(format!("{url}: {why}"));
        let (bucket, key) = url
            .split_once("://")
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("s3"))
            .and_then(|(_, rest)| rest.split_once('/'))
            .filter(|(_, key)| !key.is_empty())
            .ok_or_else(|| bad("expected s3://bucket/key"))?;
        // It goes into a host name or a path unencoded. This also refuses an ARN.
        if bucket.is_empty()
            || !bucket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            return Err(bad("not a bucket name"));
        }
        let endpoint = options.endpoint.as_deref().map(origin).transpose()?;
        let region = options
            .region
            .or_else(|| finder.var("AWS_REGION"))
            .or_else(|| finder.var("AWS_DEFAULT_REGION"));
        if let Some(name) = region.as_deref().filter(|r| !is_region(r)) {
            return Err(Error::InvalidInput(format!("{name:?}: not a region name")));
        }
        let credentials = options
            .credentials
            .map_or(Credentials::Found(finder), Credentials::Given);
        Ok(S3Source {
            bucket: bucket.to_owned(),
            key_path: format!("/{}", sign::encode_key(key)),
            endpoint,
            region: Mutex::new(Region {
                name: region,
                from_s3: false,
            }),
            credentials,
            object: Object::default(),
        })
    }

    /// `None` is the global address, which knows the buckets of the ordinary regions.
    fn address(&self, region: Option<&str>) -> Address {
        let path = format!("/{}", self.bucket);
        if let Some(endpoint) = &self.endpoint {
            return Address {
                origin: endpoint.clone(),
                path,
            };
        }
        let host = match region {
            Some(r) if r.starts_with("cn-") => format!("s3.{r}.amazonaws.com.cn"),
            Some(r) => format!("s3.{r}.amazonaws.com"),
            None => "s3.amazonaws.com".to_owned(),
        };
        // The certificate is for one label before `s3`, so a name with a dot needs the
        // path; so do old names that are not a host name.
        let label = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if self.bucket.bytes().all(label) {
            Address {
                origin: format!("https://{}.{host}", self.bucket),
                path: String::new(),
            }
        } else {
            Address {
                origin: format!("https://{host}"),
                path,
            }
        }
    }

    fn credentials(&self) -> Attempt<Obtained> {
        let obtained = match &self.credentials {
            Credentials::Given(f) => f().map(Obtained::lasting).map_err(|e| e.to_string()),
            Credentials::Found(finder) => finder.get(),
        };
        obtained.map_err(|e| {
            Failure::Fatal(
                RemoteErrorKind::Denied,
                format!("cannot get AWS credentials: {e}"),
            )
        })
    }

    /// The region to sign for. Finds it out if there is none yet, or if `refused` is the
    /// one that S3 just refused; `None` if there is nothing better than that. `hint` is
    /// tried before asking S3.
    fn region(&self, refused: Option<&str>, hint: Option<String>) -> Attempt<Option<String>> {
        // Held while asking, so that concurrent reads wait for the one answer.
        let mut region = self.region.lock().unwrap_or_else(PoisonError::into_inner);
        if region.name.is_none() {
            region.name = hint;
        }
        if region.name.as_deref() == refused {
            if region.from_s3 {
                return Ok(None);
            }
            let name = self.ask_region(refused)?;
            // A refusal that asking did not explain is not asked about again.
            region.from_s3 = name.is_some() || refused.is_some();
            if name.is_none() || name.as_deref() == refused {
                return Ok(None);
            }
            region.name = name;
        }
        Ok(region.name.clone())
    }

    /// `HeadBucket`, unsigned: its answer has the region also when it is a refusal.
    /// `near` is a region in the same partition (China is one of its own), if known.
    fn ask_region(&self, near: Option<&str>) -> Attempt<Option<String>> {
        let Address { origin, path } = self.address(near);
        let resp = with_config(agent().head(format!("{origin}{path}")))
            .call()
            .map_err(call_failure)?;
        let region = resp
            .headers()
            .get("x-amz-bucket-region")
            .and_then(|v| v.to_str().ok())
            .filter(|r| is_region(r));
        match (region, resp.status().as_u16()) {
            (Some(region), _) => Ok(Some(region.to_owned())),
            (None, status @ (404 | 429 | 500..)) => Err(status_failure(
                status,
                format!("HTTP {status} when asking for the region of the bucket"),
            )),
            _ => Ok(None),
        }
    }

    /// One signed GET, or two when the first one shows that the region is wrong. A status
    /// that S3 explains in the body becomes an error here; the others are for [`Object`].
    fn send(&self, headers: Headers) -> Attempt<Response<ureq::Body>> {
        let mut refused: Option<(String, Failure)> = None;
        loop {
            // First, since without them there is no use in asking for the region.
            let Obtained {
                credentials,
                region: hint,
                ..
            } = self.credentials()?;
            let last = refused.as_ref().map(|(r, _)| r.as_str());
            let Some(region) = self.region(last, hint)? else {
                return Err(refused.map_or_else(no_region, |(_, failure)| failure));
            };
            let resp = self.get(headers, &region, &credentials)?;
            let status = resp.status().as_u16();
            if matches!(status, 200 | 206 | 412 | 416) {
                return Ok(resp);
            }
            let code = error_code(resp);
            let failure = s3_failure(status, code.as_deref(), &region);
            if !is_wrong_region(status, code.as_deref()) {
                return Err(failure);
            }
            refused = Some((region, failure));
        }
    }

    fn get(
        &self,
        headers: Headers,
        region: &str,
        credentials: &S3Credentials,
    ) -> Attempt<Response<ureq::Body>> {
        let Address { origin, path } = self.address(Some(region));
        let path = format!("{path}{}", self.key_path);
        let host = origin.split_once("://").map_or("", |(_, host)| host);
        let mut signed: Vec<(&'static str, String)> =
            headers.iter().map(|(n, v)| (*n, (*v).to_owned())).collect();
        signed.push(("host", host.to_owned()));
        // Given here so that it is signed like the rest. Turning ureq's own off by its
        // configuration instead would keep the request out of the connection pool.
        let user_agent = concat!("corfs/", env!("CARGO_PKG_VERSION"));
        signed.push(("user-agent", user_agent.to_owned()));
        sign::sign(&mut signed, &path, region, credentials, unix_time());

        let mut req = with_config(agent().get(format!("{origin}{path}")));
        for (name, value) in signed {
            let mut value = HeaderValue::from_str(&value).map_err(|_| {
                Failure::Fatal(
                    RemoteErrorKind::Denied,
                    "the AWS credentials have a character that a header cannot carry".into(),
                )
            })?;
            value.set_sensitive(matches!(name, "authorization" | "x-amz-security-token"));
            req = req.header(name, value);
        }
        req.call().map_err(call_failure)
    }
}

impl RangeSource for S3Source {
    /// Known after the first response (its `Content-Range` total).
    fn total_len(&self) -> Option<u64> {
        self.object.total_len()
    }

    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.object.read_range(offset, len, &|h| self.send(h))
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        self.object.read_prefix(max_len, &|h| self.send(h))
    }
}

fn with_config(req: RequestBuilder<WithoutBody>) -> RequestBuilder<WithoutBody> {
    req.config()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(REQUEST_TIMEOUT))
        // Followed, a redirect would take the session token to another host.
        .max_redirects(0)
        .accept(AutoHeaderValue::None)
        .accept_encoding(AutoHeaderValue::None)
        .build()
}

fn unix_time() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |d| d.as_secs())
}

/// `endpoint` as `scheme://host[:port]`, checked to be no more than that.
fn origin(endpoint: &str) -> Result<String> {
    endpoint
        .parse::<Uri>()
        .ok()
        .filter(|u| {
            matches!(u.scheme_str(), Some("http" | "https"))
                && u.authority().is_some_and(|a| !a.as_str().contains('@'))
                && u.path() == "/"
                && u.query().is_none()
        })
        .and_then(|u| Some(format!("{}://{}", u.scheme()?, u.authority()?)))
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "{endpoint}: the endpoint must be https://host or http://host[:port]"
            ))
        })
}

/// It becomes a part of the host name that signed requests go to.
fn is_region(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The `<Code>` of an error response, if it can be had.
fn error_code(resp: Response<ureq::Body>) -> Option<String> {
    let mut body = Vec::new();
    let reader = resp.into_body().into_reader();
    // What arrived before a failure may still have the code.
    let _ = reader.take(MAX_ERROR_BODY).read_to_end(&mut body);
    let body = String::from_utf8_lossy(&body);
    let (code, _) = body.split_once("<Code>")?.1.split_once("</Code>")?;
    // Only the code is shown: the rest of the body can repeat parts of the request.
    let plain = !code.is_empty() && code.bytes().all(|b| b.is_ascii_alphanumeric());
    plain.then(|| code.to_owned())
}

fn no_region() -> Failure {
    Failure::Fatal(
        RemoteErrorKind::Other,
        "the server does not tell the region of the bucket; set AWS_REGION or S3Options::region"
            .into(),
    )
}

/// How S3 answers a request that went to, or was signed for, another region.
fn is_wrong_region(status: u16, code: Option<&str>) -> bool {
    matches!(
        (status, code),
        (301 | 307, _) | (400, Some("AuthorizationHeaderMalformed"))
    )
}

fn s3_failure(status: u16, code: Option<&str>, region: &str) -> Failure {
    let mut message = format!("HTTP {status}");
    if let Some(code) = code {
        message += &format!(" ({code})");
    }
    if is_wrong_region(status, code) {
        message += &format!(", signed for region {region}");
    }
    match (status, code) {
        // S3 does not tell these apart for a caller who may not list the bucket. Another
        // code (a wrong signature, a wrong clock) is a reason of its own.
        (403, None | Some("AccessDenied")) => message += ": no permission, or no such object",
        (400, Some("ExpiredToken" | "InvalidToken")) => {
            return Failure::Fatal(RemoteErrorKind::Denied, message);
        }
        _ => {}
    }
    status_failure(status, message)
}

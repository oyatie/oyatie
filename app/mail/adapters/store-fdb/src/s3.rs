use crate::transaction::now;
use aws_lc_rs::hmac::{self, HMAC_SHA256};
use mail_api::ObjectReplica;
use mail_kernel::{Error, MAX_MESSAGE_BYTES};
use reqwest::{
    StatusCode, Url,
    blocking::{Client, Response},
    redirect::Policy,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Read, time::Duration};

const RETIRED: &str = "x-amz-meta-oyatie-retired";

enum Operation<'a> {
    Read,
    Create(&'a [u8]),
    Retire,
}

/// Path-style S3, one credential and one bucket per region.
pub struct S3Region {
    origin: String,
    bucket: String,
    region: String,
    access: String,
    secret: String,
    client: Client,
}

fn sign(key: &[u8], data: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(HMAC_SHA256, key), data.as_bytes())
        .as_ref()
        .to_vec()
}

impl S3Region {
    pub fn new(
        endpoint: &str,
        bucket: &str,
        region: &str,
        access: String,
        secret: String,
        ca_pem: Option<&[u8]>,
    ) -> Result<Self, Error> {
        let url = Url::parse(endpoint).map_err(|_| Error::Invalid)?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || url.path() != "/"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !(3..=63).contains(&bucket.len())
            || bucket.contains("..")
            || bucket.starts_with('.')
            || bucket.ends_with('.')
            || region.is_empty()
            || region.len() > 64
            || ![bucket, region].iter().all(|s| {
                s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-".contains(&c))
            })
            || access.is_empty()
            || !access
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            || secret.is_empty()
        {
            return Err(Error::Invalid);
        }
        let mut client = Client::builder();
        if let Some(pem) = ca_pem {
            let ca = reqwest::Certificate::from_pem(pem).map_err(|_| Error::Invalid)?;
            client = client.tls_certs_only([ca]);
        }
        let client = client
            .https_only(true)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| Error::Unavailable)?;
        Ok(Self {
            origin: url.origin().ascii_serialization(),
            bucket: bucket.into(),
            region: region.into(),
            access,
            secret,
            client,
        })
    }

    fn request(&self, key: &str, operation: Operation<'_>) -> Result<Response, Error> {
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Invalid);
        }
        let clock =
            time::OffsetDateTime::from_unix_timestamp(now()?).map_err(|_| Error::Unavailable)?;
        let day = format!(
            "{:04}{:02}{:02}",
            clock.year(),
            clock.month() as u8,
            clock.day()
        );
        let stamp = format!(
            "{day}T{:02}{:02}{:02}Z",
            clock.hour(),
            clock.minute(),
            clock.second()
        );
        let path = format!("/{}/{key}", self.bucket);
        let body = match operation {
            Operation::Create(bytes) => bytes,
            Operation::Read | Operation::Retire => &[],
        };
        let hash = format!("{:x}", Sha256::digest(body));
        let mut headers = BTreeMap::from([
            ("host", self.origin.trim_start_matches("https://")),
            ("x-amz-content-sha256", &hash),
            ("x-amz-date", &stamp),
        ]);
        let url = format!("{}{path}", self.origin);
        let (method, mut request) = match operation {
            Operation::Read => ("GET", self.client.get(url)),
            Operation::Create(_) | Operation::Retire => {
                if matches!(operation, Operation::Retire) {
                    headers.insert(RETIRED, "1");
                } else {
                    headers.insert("if-none-match", "*");
                }
                headers.insert("x-amz-server-side-encryption", "AES256");
                ("PUT", self.client.put(url).body(body.to_owned()))
            }
        };
        let names = headers.keys().copied().collect::<Vec<_>>().join(";");
        let mut canonical = format!("{method}\n{path}\n\n");
        for (name, value) in headers {
            canonical.push_str(&format!("{name}:{value}\n"));
            request = request.header(name, value);
        }
        canonical.push_str(&format!("\n{names}\n{hash}"));
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let input = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{:x}",
            Sha256::digest(canonical)
        );
        let mut signing_key = format!("AWS4{}", self.secret).into_bytes();
        for component in scope.split('/') {
            signing_key = sign(&signing_key, component);
        }
        let signature = sign(&signing_key, &input)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        request.header("authorization",format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",self.access))
            .send().map_err(|_|Error::Unavailable)
    }
}

impl ObjectReplica for S3Region {
    fn region(&self) -> &str {
        &self.region
    }
    fn endpoint(&self) -> &str {
        &self.origin
    }
    fn create(&self, key: &str, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(Error::OverQuota);
        }
        match self.request(key, Operation::Create(bytes))?.status() {
            StatusCode::OK | StatusCode::PRECONDITION_FAILED => Ok(()),
            _ => Err(Error::Unavailable),
        }
    }
    fn retire(&self, key: &str) -> Result<(), Error> {
        // Queue nonces and per-digest body versions never reuse a retired key.
        // Keeping it occupied makes If-None-Match fail even after a lost reply.
        if self.request(key, Operation::Retire)?.status() != StatusCode::OK {
            return Err(Error::Unavailable);
        }
        let marker = self.request(key, Operation::Read)?;
        if marker.status() == StatusCode::OK
            && marker.content_length() == Some(0)
            && marker.headers().get(RETIRED).is_some_and(|v| v == "1")
            && marker
                .headers()
                .get("x-amz-server-side-encryption")
                .is_some_and(|v| v == "AES256")
        {
            Ok(())
        } else {
            Err(Error::Unavailable)
        }
    }
    fn read(&self, key: &str, size: usize) -> Result<Vec<u8>, Error> {
        if size > MAX_MESSAGE_BYTES {
            return Err(Error::OverQuota);
        }
        let response = self.request(key, Operation::Read)?;
        if response.status() != StatusCode::OK
            || response.headers().contains_key(RETIRED)
            || !response
                .headers()
                .get("x-amz-server-side-encryption")
                .is_some_and(|v| v == "AES256")
        {
            return Err(Error::Unavailable);
        }
        let mut bytes = Vec::new();
        response
            .take(size as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Unavailable)?;
        if bytes.len() != size {
            return Err(Error::Unavailable);
        }
        Ok(bytes)
    }
}

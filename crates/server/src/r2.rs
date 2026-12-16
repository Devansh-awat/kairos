//! Cloudflare R2 (the S3 API) for frames people share: put, delete and short-lived links to read a picture. Requests
//! are signed with AWS Signature Version 4.

use std::time::Duration;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use ring::{digest, hmac};

const REGION: &str = "auto";
const SERVICE: &str = "s3";
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct R2 {
    host: String,
    bucket: String,
    key_id: String,
    secret: String,
    client: reqwest::Client,
}

impl std::fmt::Debug for R2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("R2").field("host", &self.host).field("bucket", &self.bucket).finish_non_exhaustive()
    }
}

/// Where a shared frame lives in the bucket.
pub fn frame_key(user_id: i64, picture: &str) -> String {
    format!("frames/{user_id}/{picture}.jpg")
}

impl R2 {
    /// From R2_ACCOUNT_ID, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY and R2_BUCKET, None until all are set. R2_ENDPOINT
    /// (like `http://127.0.0.1:9000`) takes the place of the account for another S3 server, such as a local one.
    pub fn from_env() -> Option<R2> {
        let get = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let host = match get("R2_ENDPOINT") {
            Some(e) => e.strip_prefix("https://").unwrap_or(&e).trim_end_matches('/').to_string(),
            None => format!("{}.r2.cloudflarestorage.com", get("R2_ACCOUNT_ID")?),
        };
        R2::new(&host, &get("R2_BUCKET")?, &get("R2_ACCESS_KEY_ID")?, &get("R2_SECRET_ACCESS_KEY")?)
    }

    /// `host` may carry `http://` for a local S3 server in tests; otherwise https.
    pub fn new(host: &str, bucket: &str, key_id: &str, secret: &str) -> Option<R2> {
        let client = reqwest::Client::builder().timeout(TIMEOUT).build().ok()?;
        Some(R2 { host: host.to_string(), bucket: bucket.to_string(), key_id: key_id.to_string(), secret: secret.to_string(), client })
    }

    fn base(&self) -> (String, &str) {
        match self.host.strip_prefix("http://") {
            Some(h) => (format!("http://{h}"), h),
            None => (format!("https://{}", self.host), self.host.as_str()),
        }
    }

    fn path(&self, key: &str) -> String {
        format!("/{}/{}", encode(&self.bucket, false), encode(key, true))
    }

    pub async fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> Result<()> {
        let hash = hex(digest::digest(&digest::SHA256, &body).as_ref());
        let res = self.signed(reqwest::Method::PUT, key, &hash, &[("content-type", content_type)], Utc::now())?.body(body).send().await?;
        if !res.status().is_success() {
            bail!("R2 put answered {}: {}", res.status(), res.text().await.unwrap_or_default().chars().take(300).collect::<String>());
        }
        Ok(())
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let hash = hex(digest::digest(&digest::SHA256, b"").as_ref());
        let res = self.signed(reqwest::Method::DELETE, key, &hash, &[], Utc::now())?.send().await?;
        // S3 answers 204 for a key that was never there too.
        if !res.status().is_success() {
            bail!("R2 delete answered {}", res.status());
        }
        Ok(())
    }

    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let hash = hex(digest::digest(&digest::SHA256, b"").as_ref());
        let res = self.signed(reqwest::Method::GET, key, &hash, &[], Utc::now())?.send().await?;
        match res.status() {
            s if s.is_success() => Ok(Some(res.bytes().await?.to_vec())),
            reqwest::StatusCode::NOT_FOUND => Ok(None),
            s => bail!("R2 get answered {s}"),
        }
    }

    fn signed(&self, method: reqwest::Method, key: &str, payload: &str, extra: &[(&str, &str)], at: DateTime<Utc>) -> Result<reqwest::RequestBuilder> {
        let (base, host) = self.base();
        let path = self.path(key);
        let amz = at.format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers: Vec<(String, String)> = vec![("host".into(), host.into()), ("x-amz-content-sha256".into(), payload.into()), ("x-amz-date".into(), amz.clone())];
        headers.extend(extra.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string())));
        headers.sort();
        let auth = authorization(method.as_str(), &path, "", &headers, payload, &self.key_id, &self.secret, REGION, at);
        let mut req = self.client.request(method, format!("{base}{path}")).header("authorization", auth);
        for (k, v) in headers.iter().filter(|(k, _)| k != "host") {
            req = req.header(k.as_str(), v.as_str());
        }
        Ok(req)
    }

    /// A link that reads `key` for `expires` seconds (at most a week), for a reviewer's browser.
    pub fn link(&self, key: &str, expires: u32) -> String {
        let (base, host) = self.base();
        let path = self.path(key);
        format!("{base}{path}?{}", presign_query(host, &path, &self.key_id, &self.secret, REGION, expires.min(604_800), Utc::now()))
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// RFC 3986 encoding as SigV4 wants it, keeping `/` in paths.
fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hmac_sha256(key: &[u8], data: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes()).as_ref().to_vec()
}

fn signing_key(secret: &str, date: &str, region: &str) -> Vec<u8> {
    let k = hmac_sha256(format!("AWS4{secret}").as_bytes(), date);
    let k = hmac_sha256(&k, region);
    let k = hmac_sha256(&k, SERVICE);
    hmac_sha256(&k, "aws4_request")
}

/// The signature of a canonical request (headers lowercased and sorted, the query already canonical).
#[allow(clippy::too_many_arguments)]
fn signature(method: &str, path: &str, query: &str, headers: &[(String, String)], payload: &str, secret: &str, region: &str, at: DateTime<Utc>) -> String {
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    let request = format!("{method}\n{path}\n{query}\n{canonical_headers}\n{}\n{payload}", signed.join(";"));
    let date = at.format("%Y%m%d").to_string();
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{date}/{region}/{SERVICE}/aws4_request\n{}",
        at.format("%Y%m%dT%H%M%SZ"),
        hex(digest::digest(&digest::SHA256, request.as_bytes()).as_ref())
    );
    hex(&hmac_sha256(&signing_key(secret, &date, region), &to_sign))
}

#[allow(clippy::too_many_arguments)]
fn authorization(method: &str, path: &str, query: &str, headers: &[(String, String)], payload: &str, key_id: &str, secret: &str, region: &str, at: DateTime<Utc>) -> String {
    let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    format!(
        "AWS4-HMAC-SHA256 Credential={key_id}/{}/{region}/{SERVICE}/aws4_request, SignedHeaders={}, Signature={}",
        at.format("%Y%m%d"),
        signed.join(";"),
        signature(method, path, query, headers, payload, secret, region, at)
    )
}

fn presign_query(host: &str, path: &str, key_id: &str, secret: &str, region: &str, expires: u32, at: DateTime<Utc>) -> String {
    let credential = format!("{key_id}/{}/{region}/{SERVICE}/aws4_request", at.format("%Y%m%d"));
    let query = format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={}&X-Amz-Expires={expires}&X-Amz-SignedHeaders=host",
        encode(&credential, false),
        at.format("%Y%m%dT%H%M%SZ")
    );
    let sig = signature("GET", path, &query, &[("host".into(), host.into())], "UNSIGNED-PAYLOAD", secret, region, at);
    format!("{query}&X-Amz-Signature={sig}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap()
    }

    #[test]
    fn keys_and_paths_are_encoded_for_signing() {
        assert_eq!(encode("frames/12/ab.jpg", true), "frames/12/ab.jpg");
        assert_eq!(encode("a b/c+d", true), "a%20b/c%2Bd");
        assert_eq!(encode("a/b", false), "a%2Fb");
        assert_eq!(frame_key(7, "ff"), "frames/7/ff.jpg");
    }

    // What botocore 1.40 (S3SigV4QueryAuth, S3SigV4Auth) gives for the same requests; the presigned one is also AWS's own
    // documented example.
    #[test]
    fn a_presigned_link_matches_a_reference_signer() {
        let q = presign_query("examplebucket.s3.amazonaws.com", "/test.txt", KEY_ID, SECRET, "us-east-1", 86400, at());
        assert_eq!(q, PRESIGNED);
    }

    #[test]
    fn a_signed_put_matches_a_reference_signer() {
        let payload = hex(digest::digest(&digest::SHA256, b"Welcome to Amazon S3.").as_ref());
        let headers: Vec<(String, String)> = vec![
            ("content-type".into(), "image/jpeg".into()),
            ("host".into(), "examplebucket.s3.amazonaws.com".into()),
            ("x-amz-content-sha256".into(), payload.clone()),
            ("x-amz-date".into(), "20130524T000000Z".into()),
        ];
        assert_eq!(authorization("PUT", "/frames/7/ab.jpg", "", &headers, &payload, KEY_ID, SECRET, "us-east-1", at()), PUT_AUTH);
    }

    const PRESIGNED: &str = "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host&X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404";
    const PUT_AUTH: &str = "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature=72a5e198ef8500deda17ad9a39ee4a898b16f8cbb4f4520a4c0c6ab1fb931fed";
}

//! A small client for an S3-compatible object store (Cloudflare R2): a signed PUT and GET of one
//! object (AWS Signature Version 4, path style, region `auto`). For the match recordings kept 30
//! days (0.5.6's RP3): each server puts its own with its own key, the coordinator reads them with
//! a read-only one. The keys come from an environment file the operator writes ([`Store::from_env`]).

use hmac::Mac as _;
use sha2::Digest as _;

type HmacSha256 = hmac::Hmac<sha2::Sha256>;

/// Where the objects are and the key to them.
#[derive(Clone)]
pub struct Store {
    /// `https://<account>.r2.cloudflarestorage.com` (no path).
    pub endpoint: String,
    pub bucket: String,
    pub key_id: String,
    secret: String,
    pub region: String,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the secret.
        f.debug_struct("Store")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl Store {
    pub fn new(endpoint: &str, bucket: &str, key_id: &str, secret: &str) -> Result<Self, String> {
        Self::with_scheme(endpoint, bucket, key_id, secret, false)
    }

    /// As [`Store::new`], but `plain_http` also takes an `http://HOST` endpoint: a lab's own
    /// object store (MinIO on a private network) only, never a network's real bucket.
    fn with_scheme(endpoint: &str, bucket: &str, key_id: &str, secret: &str, plain_http: bool) -> Result<Self, String> {
        let endpoint = endpoint.trim_end_matches('/').to_string();
        let host = endpoint.strip_prefix("https://").or_else(|| endpoint.strip_prefix("http://").filter(|_| plain_http));
        if host.is_none_or(|h| h.is_empty() || h.contains('/')) {
            return Err("the endpoint must be https://HOST".into());
        }
        if bucket.is_empty() || !bucket.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.') {
            return Err("not a bucket name".into());
        }
        if key_id.is_empty() || secret.is_empty() {
            return Err("no key".into());
        }
        Ok(Self {
            endpoint,
            bucket: bucket.into(),
            key_id: key_id.into(),
            secret: secret.into(),
            region: "auto".into(),
        })
    }

    /// From `<PREFIX>_ENDPOINT`, `_BUCKET`, `_KEY_ID` and `_SECRET`; None when any is missing
    /// (the feature is then off). `<PREFIX>_LAB_PLAIN_HTTP=1` takes an `http://` endpoint too, for
    /// a lab's MinIO on its private network; a network's real bucket is always https.
    pub fn from_env(prefix: &str) -> Option<Result<Self, String>> {
        let get = |k: &str| std::env::var(format!("{prefix}_{k}")).ok().filter(|v| !v.is_empty());
        let plain_http = get("LAB_PLAIN_HTTP").as_deref() == Some("1");
        Some(Self::with_scheme(&get("ENDPOINT")?, &get("BUCKET")?, &get("KEY_ID")?, &get("SECRET")?, plain_http))
    }

    fn host(&self) -> &str {
        self.endpoint.split_once("://").map_or(&self.endpoint, |(_, h)| h)
    }

    /// The signed headers of a request for `key` (`method`, the payload's SHA-256 in hex) at
    /// `now` (`YYYYMMDDTHHMMSSZ`).
    fn sign(&self, method: &str, key: &str, payload_sha: &str, amz_date: &str) -> Vec<(String, String)> {
        let date = &amz_date[..8];
        let path = format!("/{}/{}", self.bucket, encode_path(key));
        let headers = [
            ("host", self.host().to_string()),
            ("x-amz-content-sha256", payload_sha.to_string()),
            ("x-amz-date", amz_date.to_string()),
        ];
        let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let signed: Vec<&str> = headers.iter().map(|(k, _)| *k).collect();
        let signed = signed.join(";");
        let canonical = format!("{method}\n{path}\n\n{canonical_headers}\n{signed}\n{payload_sha}");
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&sha2::Sha256::digest(canonical.as_bytes())));
        let mut k = mac(format!("AWS4{}", self.secret).as_bytes(), date.as_bytes());
        for part in [self.region.as_str(), "s3", "aws4_request"] {
            k = mac(&k, part.as_bytes());
        }
        let signature = hex(&mac(&k, to_sign.as_bytes()));
        vec![
            ("x-amz-content-sha256".into(), payload_sha.into()),
            ("x-amz-date".into(), amz_date.into()),
            (
                "authorization".into(),
                format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}", self.key_id),
            ),
        ]
    }

    fn url(&self, key: &str) -> String {
        format!("{}/{}/{}", self.endpoint, self.bucket, encode_path(key))
    }

    /// Puts `body` at `key`.
    pub async fn put(&self, client: &reqwest::Client, key: &str, body: Vec<u8>, content_type: &str) -> Result<(), String> {
        let sha = hex(&sha2::Sha256::digest(&body));
        let mut req = client.put(self.url(key)).header("content-type", content_type).body(body);
        for (k, v) in self.sign("PUT", key, &sha, &amz_now()) {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("{} from the store", resp.status()))
        }
    }

    /// Deletes the object at `key` (gone already counts as deleted). The store's key must be
    /// allowed to delete (retention, 0.5.7: an admin deleting a match or a replay).
    pub async fn delete(&self, client: &reqwest::Client, key: &str) -> Result<(), String> {
        let sha = hex(&sha2::Sha256::digest(b""));
        let mut req = client.delete(self.url(key));
        for (k, v) in self.sign("DELETE", key, &sha, &amz_now()) {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(format!("{} from the store", resp.status()))
        }
    }

    /// A link anyone holding it can GET `key` with for `expires` seconds from `now` (Unix seconds),
    /// signed in its query (AWS Signature Version 4, presigned): the 0.5.7 beta's downloads, handed
    /// to one member at a time, so the store's key never leaves the coordinator.
    pub fn presigned_get(&self, key: &str, expires: u32, now: i64) -> String {
        let path = format!("/{}/{}", self.bucket, encode_path(key));
        let query = presign(self.host(), &path, &self.key_id, &self.secret, &self.region, &amz_date(now), expires);
        format!("{}{path}?{query}", self.endpoint)
    }

    /// The object at `key`; None when there's none.
    pub async fn get(&self, client: &reqwest::Client, key: &str) -> Result<Option<Vec<u8>>, String> {
        let sha = hex(&sha2::Sha256::digest(b""));
        let mut req = client.get(self.url(key));
        for (k, v) in self.sign("GET", key, &sha, &amz_now()) {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        match resp.status() {
            s if s.is_success() => Ok(Some(resp.bytes().await.map_err(|e| e.to_string())?.to_vec())),
            reqwest::StatusCode::NOT_FOUND => Ok(None),
            s => Err(format!("{s} from the store")),
        }
    }
}

/// The query of a presigned GET of `path` at `host`: the signing parameters and the signature.
fn presign(host: &str, path: &str, key_id: &str, secret: &str, region: &str, amz_date: &str, expires: u32) -> String {
    let date = &amz_date[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let credential = format!("{key_id}/{scope}");
    // Sorted by name, each value encoded as a query value ('/' too).
    let query = format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={amz_date}&X-Amz-Expires={expires}&X-Amz-SignedHeaders=host",
        encode_value(&credential)
    );
    let canonical = format!("GET\n{path}\n{query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&sha2::Sha256::digest(canonical.as_bytes())));
    let mut k = mac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    for part in [region, "s3", "aws4_request"] {
        k = mac(&k, part.as_bytes());
    }
    format!("{query}&X-Amz-Signature={}", hex(&mac(&k, to_sign.as_bytes())))
}

/// A query value, percent-encoded (all but the unreserved characters).
fn encode_value(v: &str) -> String {
    v.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn mac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = HmacSha256::new_from_slice(key).expect("HMAC takes any key");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A key as a URI path: each segment percent-encoded, the slashes kept.
fn encode_path(key: &str) -> String {
    key.split('/')
        .map(|seg| {
            seg.bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Now as `YYYYMMDDTHHMMSSZ`.
fn amz_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    amz_date(secs)
}

/// Unix seconds as `YYYYMMDDTHHMMSSZ`.
pub fn amz_date(secs: i64) -> String {
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", t / 3600, t / 60 % 60, t % 60)
}

/// A day number (days since 1970-01-01) as year, month, day.
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {

    /// AWS's own example of a presigned URL (the S3 docs, "Authenticating Requests: Using Query
    /// Parameters"): GET test.txt in examplebucket, us-east-1, 24 hours from 20130524T000000Z.
    #[test]
    fn presigned_urls_sign_as_aws_does() {
        let query = presign(
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "20130524T000000Z",
            86400,
        );
        assert!(
            query.starts_with("X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request&"),
            "{query}"
        );
        assert!(
            query.ends_with("&X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"),
            "{query}"
        );
        let store = Store::new("https://acct.r2.cloudflarestorage.com", "5ee-beta", "id", "secret").unwrap();
        let url = store.presigned_get("dedicated/3/src/SYSTEM/uplay_r1_loader.dll", 600, 1_795_600_000);
        assert!(
            url.starts_with("https://acct.r2.cloudflarestorage.com/5ee-beta/dedicated/3/src/SYSTEM/uplay_r1_loader.dll?X-Amz-Algorithm="),
            "{url}"
        );
        assert!(url.contains("&X-Amz-Expires=600&") && !url.contains("secret"), "{url}");
    }
    use super::*;

    #[test]
    fn dates_are_utc() {
        assert_eq!(amz_date(0), "19700101T000000Z");
        assert_eq!(amz_date(1_795_384_123), "20261122T214843Z");
        assert_eq!(civil(20_780), (2026, 11, 23));
        assert_eq!(civil(-1), (1969, 12, 31));
    }

    /// The signing key's chain against AWS's published example (the SigV4 docs' "deriving the
    /// signing key": 20120215, us-east-1, iam).
    #[test]
    fn the_signing_key_is_awss() {
        let mut k = mac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", b"20120215");
        for part in ["us-east-1", "iam", "aws4_request"] {
            k = mac(&k, part.as_bytes());
        }
        assert_eq!(hex(&k), "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d");
        let s = Store::new("https://acct.r2.cloudflarestorage.com", "recordings", "KEY", "SECRET").unwrap();
        let h = s.sign("GET", "recordings/2026/11/x.fer", &hex(&sha2::Sha256::digest(b"")), "20261123T000000Z");
        assert!(
            h[2].1
                .starts_with("AWS4-HMAC-SHA256 Credential=KEY/20261123/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="),
            "{}",
            h[2].1
        );
        assert_eq!(
            h,
            s.sign("GET", "recordings/2026/11/x.fer", &hex(&sha2::Sha256::digest(b"")), "20261123T000000Z"),
            "the same request signs the same"
        );
    }

    #[test]
    fn keys_and_settings_are_checked() {
        assert_eq!(encode_path("recordings/2026/11/ab cd.fer"), "recordings/2026/11/ab%20cd.fer");
        assert!(Store::new("http://x", "b", "k", "s").is_err());
        assert!(Store::new("https://x/y", "b", "k", "s").is_err());
        assert!(Store::new("https://x", "B!", "k", "s").is_err());
        assert!(!format!("{:?}", Store::new("https://x", "b", "k", "secret").unwrap()).contains("secret"));
    }

    /// Plain http only when asked for (a lab's MinIO), and its host is still the host.
    #[test]
    fn a_labs_plain_http_store_is_asked_for() {
        assert!(Store::with_scheme("http://10.78.0.41:9000", "b", "k", "s", false).is_err());
        assert!(Store::with_scheme("http://", "b", "k", "s", true).is_err());
        assert!(Store::with_scheme("http://x/y", "b", "k", "s", true).is_err());
        let s = Store::with_scheme("http://10.78.0.41:9000", "b", "k", "s", true).unwrap();
        assert_eq!(s.host(), "10.78.0.41:9000");
        assert!(s.presigned_get("a/b", 60, 1_700_000_000).starts_with("http://10.78.0.41:9000/b/a/b?"));
        assert_eq!(Store::new("https://x.example", "b", "k", "s").unwrap().host(), "x.example");
    }
}

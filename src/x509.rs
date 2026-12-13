//! Just enough of X.509 to tell when a certificate expires: the validity
//! dates and a name to show, read from the first PEM `CERTIFICATE` block.
//!
//! A small DER reader rather than a crate: it walks `Certificate →
//! TBSCertificate → validity`, the subject's CN and the first DNS name of
//! subjectAltName (the name shown for certificates without a CN). Every read
//! is bounds-checked, so garbage gives `None`, never a panic.

use base64::Engine as _;
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};

/// What podlight reads from a certificate.
#[derive(Clone, Debug, PartialEq)]
pub struct Cert {
    pub not_before: Timestamp,
    pub not_after: Timestamp,
    /// The subject's CN.
    pub cn: Option<String>,
    /// The first DNS name of subjectAltName.
    pub dns: Option<String>,
}

impl Cert {
    /// `CN=...`, or `DNS:...` for a certificate without a CN.
    pub fn label(&self) -> Option<String> {
        self.cn.as_ref().map(|c| format!("CN={c}")).or_else(|| self.dns.as_ref().map(|d| format!("DNS:{d}")))
    }
}

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";

/// The first certificate of a PEM file (the leaf of a chain).
pub fn first_pem(pem: &[u8]) -> Option<Cert> {
    let text = std::str::from_utf8(pem).ok()?;
    let start = text.find(BEGIN)? + BEGIN.len();
    let end = start + text[start..].find(END)?;
    let b64: String = text[start..end].chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    parse_der(&der)
}

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
/// `[0]` (version), `[3]` (extensions), constructed.
const CTX0: u8 = 0xa0;
const CTX3: u8 = 0xa3;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;
/// dNSName in GeneralNames (`[2]`, primitive).
const DNS_NAME: u8 = 0x82;
/// 2.5.4.3, commonName.
const CN_OID: &[u8] = &[0x55, 0x04, 0x03];
/// 2.5.29.17, subjectAltName.
const SAN_OID: &[u8] = &[0x55, 0x1d, 0x11];

/// One TLV: its tag, its contents, and what follows it.
fn next(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = buf.split_first()?;
    // Multi-byte tags are not used by anything read here.
    if tag & 0x1f == 0x1f {
        return None;
    }
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        (rest[..n].iter().fold(0usize, |a, &b| (a << 8) | b as usize), &rest[n..])
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// The TLV at the head of `buf` when it has tag `want`.
fn expect(buf: &[u8], want: u8) -> Option<(&[u8], &[u8])> {
    let (tag, body, rest) = next(buf)?;
    (tag == want).then_some((body, rest))
}

/// A DER certificate.
pub fn parse_der(der: &[u8]) -> Option<Cert> {
    let (cert, _) = expect(der, SEQUENCE)?;
    let (tbs, _) = expect(cert, SEQUENCE)?;
    let (mut tag, _, mut rest) = next(tbs)?;
    // version is optional ([0], absent for v1).
    if tag == CTX0 {
        (tag, _, rest) = next(rest)?;
    }
    if tag != INTEGER {
        return None;
    }
    let (_, rest) = expect(rest, SEQUENCE)?; // signature algorithm
    let (_, rest) = expect(rest, SEQUENCE)?; // issuer
    let (validity, rest) = expect(rest, SEQUENCE)?;
    let (t1, nb, vrest) = next(validity)?;
    let (t2, na, _) = next(vrest)?;
    let not_before = time(t1, nb)?;
    let not_after = time(t2, na)?;
    let (subject, rest) = expect(rest, SEQUENCE)?;
    Some(Cert { not_before, not_after, cn: common_name(subject), dns: first_dns_name(rest) })
}

/// UTCTime (`YYMMDDHHMMSSZ`, years 1950-2049) or GeneralizedTime (`YYYYMMDDHHMMSSZ`).
fn time(tag: u8, body: &[u8]) -> Option<Timestamp> {
    let s = std::str::from_utf8(body).ok()?;
    let digits = s.strip_suffix('Z')?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (year, rest) = match (tag, digits.len()) {
        (UTC_TIME, 12) => {
            let yy: i16 = digits[..2].parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &digits[2..])
        }
        (GENERALIZED_TIME, 14) => (digits[..4].parse().ok()?, &digits[4..]),
        _ => return None,
    };
    let n = |i: usize| rest[i..i + 2].parse::<i8>().ok();
    let dt = DateTime::new(year, n(0)?, n(2)?, n(4)?, n(6)?, n(8)?, 0).ok()?;
    dt.to_zoned(TimeZone::UTC).ok().map(|z| z.timestamp())
}

/// The first CN of a Name (a SEQUENCE of SETs of `{type, value}`).
fn common_name(mut name: &[u8]) -> Option<String> {
    while !name.is_empty() {
        let (set, rest) = expect(name, 0x31)?;
        name = rest;
        let mut set = set;
        while !set.is_empty() {
            let (atv, more) = expect(set, SEQUENCE)?;
            set = more;
            let (oid, value) = expect(atv, OID)?;
            if oid == CN_OID {
                let (tag, v, _) = next(value)?;
                return Some(string(tag, v)).filter(|s| !s.is_empty());
            }
        }
    }
    None
}

/// A directory string: BMPString is UTF-16, the others are read as UTF-8.
fn string(tag: u8, v: &[u8]) -> String {
    if tag == 0x1e {
        let units: Vec<u16> = v.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(v).into_owned()
    }
}

/// The first DNS name in subjectAltName, from what follows the subject
/// (the public key, optional unique ids, then `[3]` extensions).
fn first_dns_name(after_subject: &[u8]) -> Option<String> {
    let (_, mut rest) = expect(after_subject, SEQUENCE)?; // subjectPublicKeyInfo
    let exts = loop {
        let (tag, body, more) = next(rest)?;
        if tag == CTX3 {
            break body;
        }
        rest = more;
    };
    let (mut exts, _) = expect(exts, SEQUENCE)?;
    while !exts.is_empty() {
        let (ext, more) = expect(exts, SEQUENCE)?;
        exts = more;
        let (oid, mut fields) = expect(ext, OID)?;
        if oid != SAN_OID {
            continue;
        }
        // An optional `critical` BOOLEAN, then the value as an OCTET STRING.
        let (tag, body, more) = next(fields)?;
        let value = if tag == OCTET_STRING {
            body
        } else {
            fields = more;
            expect(fields, OCTET_STRING)?.0
        };
        let (mut names, _) = expect(value, SEQUENCE)?;
        while !names.is_empty() {
            let (tag, body, more) = next(names)?;
            names = more;
            if tag == DNS_NAME {
                return Some(String::from_utf8_lossy(body).into_owned()).filter(|s| !s.is_empty());
            }
        }
        return None;
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// RSA 2048, `O=podlight, CN=shop.example.com`, DNS SANs shop and www,
    /// UTCTime both: 2025-01-01 to 2026-03-01T12:00:00Z.
    pub(crate) const RSA_CN: &str = "-----BEGIN CERTIFICATE-----
MIIDSjCCAjKgAwIBAgIUUJ1oMmuiSD90buVC/1+vHAA5an4wDQYJKoZIhvcNAQEL
BQAwLjERMA8GA1UECgwIcG9kbGlnaHQxGTAXBgNVBAMMEHNob3AuZXhhbXBsZS5j
b20wHhcNMjUwMTAxMDAwMDAwWhcNMjYwMzAxMTIwMDAwWjAuMREwDwYDVQQKDAhw
b2RsaWdodDEZMBcGA1UEAwwQc2hvcC5leGFtcGxlLmNvbTCCASIwDQYJKoZIhvcN
AQEBBQADggEPADCCAQoCggEBALI5+CUlc5mMqLng6mWdKuHeRMUx9D4uaadA3Ur8
X6HcbTOVDmjX6m5nxhNkk0ixr6UMRXb5FlvnTWIXAm50a0roxfcZ7AocCul/FYZh
QbtJmN9++NTV9olVCrcgrJvbNQgLoPbqJQA9/akz1Qs4PV9Uled0So8jENoR3q3O
nYq4J9h8v8jJk/qAvQ1hILXpS5hDkMNKy4ZjPGXAdd4FdEFXRdFcA6IOXBE9Dk61
+iLOspU3sjGfDP9r2FuZUfkW6LvfH+XupTjK66aJSgWr4ns987lDHVcIjh1FN+Hn
2qzbdr1VhYzqYr8U4RHP6hS4TrXOfmBfJ0gEoTluEoTMMNcCAwEAAaNgMF4wHQYD
VR0OBBYEFBFyDDJ9NxrTLhEvR2TtAf7jEPUbMA8GA1UdEwEB/wQFMAMBAf8wLAYD
VR0RBCUwI4IQc2hvcC5leGFtcGxlLmNvbYIPd3d3LmV4YW1wbGUuY29tMA0GCSqG
SIb3DQEBCwUAA4IBAQCTPr/BdcpHHMljrKX65LZ9HkvPv0cHxezQokvDRiY0a3jp
scU2Qo/+QY0YXRdTlQYZjOOnjrAODH3qKn5StT2XjEDBVpkVrb7NnAX24ctSx9Ju
yKLP5XrqN+jdw/I4kKarhJ4f2Zc6NOqnLpxZwI7fbPVemmj0oaPccplQWe7lG0Yw
KuHesrZzNdr5EgD8u1z/UbL4KzEFFXguo1SJLXoEdgtW1rZk9KPgXDvODbdtq32A
FKTRDQ9BWAj7CEjFvlGpbz5YfFjnGNgBE8dPnoW4U5LieaPAei5QrmgxjJN5z5HM
qB4yb7UHx52QNXggf9B+hsrEg4RdYvG2jeYrl1eg
-----END CERTIFICATE-----
";

    /// ECDSA P-256, `O=podlight` (no CN), SANs `DNS:api.example.com, IP:10.0.0.1`,
    /// UTCTime 2025-06-01 to GeneralizedTime 2055-06-01.
    pub(crate) const EC_NO_CN: &str = "-----BEGIN CERTIFICATE-----
MIIBfTCCASSgAwIBAgIUaGzfcuILYbb7w0vVTyLv9d5+xIkwCgYIKoZIzj0EAwIw
EzERMA8GA1UECgwIcG9kbGlnaHQwIBcNMjUwNjAxMDAwMDAwWhgPMjA1NTA2MDEw
MDAwMDBaMBMxETAPBgNVBAoMCHBvZGxpZ2h0MFkwEwYHKoZIzj0CAQYIKoZIzj0D
AQcDQgAE6T/+ppyTkmjPeD4/tQ3F5a8R825d328WbUmCCdC6YV6EcldqB8g6qVBd
/CZudVrdjs5mkDYOlLF51M9K1plewaNUMFIwHQYDVR0OBBYEFPhtEV4sObUAdbnZ
Q+aPDb8WL4FfMA8GA1UdEwEB/wQFMAMBAf8wIAYDVR0RBBkwF4IPYXBpLmV4YW1w
bGUuY29thwQKAAABMAoGCCqGSM49BAMCA0cAMEQCIFmGLPZoj/I5QBWf5O02b52j
WoY26c57hqINxTXecAT7AiAN4kZ5kNhLK0neN25pfyM6fZD2WEe8dM540WF5TclT
Xw==
-----END CERTIFICATE-----
";

    /// ECDSA P-384, `CN=legacy.example.com`, no subjectAltName, serial 7,
    /// 2020-01-01 to 2049-12-31T23:59:59Z (UTCTime `49`).
    const EC_CN: &str = "-----BEGIN CERTIFICATE-----
MIIBmDCCAR6gAwIBAgIBBzAKBggqhkjOPQQDAjAdMRswGQYDVQQDDBJsZWdhY3ku
ZXhhbXBsZS5jb20wHhcNMjAwMTAxMDAwMDAwWhcNNDkxMjMxMjM1OTU5WjAdMRsw
GQYDVQQDDBJsZWdhY3kuZXhhbXBsZS5jb20wdjAQBgcqhkjOPQIBBgUrgQQAIgNi
AAR7BCzeNqlb3ExeXLT1Jjja35EfFHtO+7ZSoYNZb5lertCU1znOJc25COHSx+37
9aKkOEVWFup6diOQgAui4db3I94WqJ2aouIolTpx0hb5r3nfTDOhKdCn0EtRT+AP
cGejMjAwMB0GA1UdDgQWBBQcsdoCLIFRGUzpbwEmA8TyePXwBDAPBgNVHRMBAf8E
BTADAQH/MAoGCCqGSM49BAMCA2gAMGUCMAMSb8XF2hrRctkg8zF5lEWr1vzSnKA6
/gTEpVAZcjVWf/oGLaykPClyf4PYBzYvtwIxAJrhqagzLFNRcliyAyrUHXdHmgOX
DE1tddIuaf3rug8Z6IIcHY93J2lYhSjWN8bC+Q==
-----END CERTIFICATE-----
";

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn reads_openssl_certificates() {
        let c = first_pem(RSA_CN.as_bytes()).unwrap();
        assert_eq!(c.not_before, ts("2025-01-01T00:00:00Z"));
        assert_eq!(c.not_after, ts("2026-03-01T12:00:00Z"));
        assert_eq!(c.cn.as_deref(), Some("shop.example.com"));
        assert_eq!(c.dns.as_deref(), Some("shop.example.com"));
        assert_eq!(c.label().as_deref(), Some("CN=shop.example.com"));

        let c = first_pem(EC_NO_CN.as_bytes()).unwrap();
        assert_eq!(c.not_before, ts("2025-06-01T00:00:00Z"));
        assert_eq!(c.not_after, ts("2055-06-01T00:00:00Z"));
        assert_eq!((c.cn.as_deref(), c.dns.as_deref()), (None, Some("api.example.com")));
        assert_eq!(c.label().as_deref(), Some("DNS:api.example.com"));

        let c = first_pem(EC_CN.as_bytes()).unwrap();
        assert_eq!(c.not_before, ts("2020-01-01T00:00:00Z"));
        assert_eq!(c.not_after, ts("2049-12-31T23:59:59Z"));
        assert_eq!((c.cn.as_deref(), c.dns.as_deref()), (Some("legacy.example.com"), None));
    }

    #[test]
    fn reads_the_first_of_a_chain() {
        let chain = format!("{EC_CN}{RSA_CN}");
        assert_eq!(first_pem(chain.as_bytes()).unwrap().cn.as_deref(), Some("legacy.example.com"));
    }

    #[test]
    fn garbage_is_none() {
        let key = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg\n-----END PRIVATE KEY-----\n";
        let bad_b64 = "-----BEGIN CERTIFICATE-----\n!!!not base64!!!\n-----END CERTIFICATE-----\n";
        let not_der = "-----BEGIN CERTIFICATE-----\naGVsbG8gd29ybGQ=\n-----END CERTIFICATE-----\n";
        for pem in ["", "hello", key, bad_b64, not_der, "-----BEGIN CERTIFICATE-----\nMIIB"] {
            assert_eq!(first_pem(pem.as_bytes()), None, "{pem:?}");
        }
        assert_eq!(first_pem(&[0xff, 0xfe, 0x00]), None);
        // Every truncation and every single-byte change of a real certificate.
        let der = base64::engine::general_purpose::STANDARD
            .decode(EC_NO_CN.lines().filter(|l| !l.starts_with("-----")).collect::<String>())
            .unwrap();
        assert!(parse_der(&der).is_some());
        for n in 0..der.len() {
            let _ = parse_der(&der[..n]);
            let mut d = der.clone();
            for b in [0x00, 0x7f, 0x80, 0x84, 0xff] {
                d[n] = b;
                let _ = parse_der(&d);
            }
        }
    }

    #[test]
    fn times() {
        assert_eq!(time(UTC_TIME, b"491231235959Z"), Some(ts("2049-12-31T23:59:59Z")));
        assert_eq!(time(UTC_TIME, b"500101000000Z"), Some(ts("1950-01-01T00:00:00Z")));
        assert_eq!(time(GENERALIZED_TIME, b"20550601000000Z"), Some(ts("2055-06-01T00:00:00Z")));
        assert_eq!(time(UTC_TIME, b"20550601000000Z"), None);
        assert_eq!(time(UTC_TIME, b"491331235959Z"), None);
        assert_eq!(time(UTC_TIME, b"4912312359+9Z"), None);
        assert_eq!(time(GENERALIZED_TIME, b"20550601000000"), None);
        assert_eq!(time(GENERALIZED_TIME, "2055060100000\u{e9}Z".as_bytes()), None);
        assert_eq!(string(0x1e, &[0, b'A', 0, b'B']), "AB");
    }
}

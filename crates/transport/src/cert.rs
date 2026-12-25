//! Pure-Rust X.509 v3 ECDSA-P256 certificate generation and SHA-256 TOFU helpers.
//! Works identically on Linux and cross-compiled Windows without external OpenSSL.
use anyhow::{Context, Result, bail, ensure};
use pem_rfc7468::LineEnding;
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair},
};
use sha2::{Digest, Sha256};
use std::{
    net::IpAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct GeneratedIdentity {
    pub cert_der: Vec<u8>,
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: String,
}

impl std::fmt::Debug for GeneratedIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedIdentity")
            .field("fingerprint", &self.fingerprint)
            .field("cert_bytes", &self.cert_der.len())
            .finish_non_exhaustive()
    }
}

/// Canonical lowercase hex fingerprint (`sha256:<64-hex>`).
pub fn fingerprint_sha256(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Normalize and validate a `sha256:<64-hex>` (or bare `<64-hex>`) fingerprint string.
pub fn normalize_fingerprint(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    ensure!(
        hex_part.len() == 64 && hex_part.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected sha256:<64-hex> certificate fingerprint"
    );
    Ok(format!("sha256:{}", hex_part.to_ascii_lowercase()))
}

pub fn encode_pem_cert(cert_der: &[u8]) -> Result<String> {
    pem_rfc7468::encode_string("CERTIFICATE", LineEnding::LF, cert_der)
        .map_err(|_| anyhow::anyhow!("failed to encode CERTIFICATE PEM"))
}

pub fn parse_pem_cert(pem_bytes: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(pem_bytes).context("certificate PEM must be UTF-8")?;
    let (label, der) = pem_rfc7468::decode_vec(text.trim().as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid PEM"))?;
    ensure!(label == "CERTIFICATE", "expected CERTIFICATE PEM block");
    ensure!(
        (64..=4096).contains(&der.len()),
        "unexpected certificate size"
    );
    Ok(der)
}

/// Generate a self-signed P-256 client device certificate (`clientAuth`).
pub fn generate_client_identity(label: &str, days: u16) -> Result<GeneratedIdentity> {
    let clean = sanitize_cn(label)?;
    generate_x509(&format!("X-Bridge-client-{clean}"), days, false, &[])
}

/// Generate a self-signed P-256 server TLS certificate (`serverAuth`) with SANs.
pub fn generate_server_identity(hosts: &[String], days: u16) -> Result<GeneratedIdentity> {
    ensure!(
        !hosts.is_empty() && hosts.len() <= 32,
        "expected 1..=32 server hosts"
    );
    let primary = sanitize_cn(&hosts[0])?;
    generate_x509(&format!("X-Bridge-server-{primary}"), days, true, hosts)
}

fn sanitize_cn(s: &str) -> Result<String> {
    let trimmed = s.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 48 && !trimmed.chars().any(char::is_control),
        "invalid certificate label"
    );
    Ok(trimmed.to_owned())
}

fn validate_dns_san(host: &str) -> Result<()> {
    ensure!(
        !host.is_empty()
            && host.len() <= 253
            && host.bytes().any(|b| b.is_ascii_alphabetic())
            && host.split('.').all(|part| {
                (1..=63).contains(&part.len())
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }),
        "invalid DNS name '{host}' for SubjectAltName"
    );
    Ok(())
}

fn der_len(out: &mut Vec<u8>, len: usize) {
    if len < 128 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.extend([0x81, len as u8]);
    } else {
        out.extend([0x82, (len >> 8) as u8, (len & 0xff) as u8]);
    }
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(tag);
    der_len(&mut out, body.len());
    out.extend_from_slice(body);
    out
}

fn der_seq(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut out = Vec::with_capacity(4 + total);
    out.push(0x30);
    der_len(&mut out, total);
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

fn der_bit_string(unused_bits: u8, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + bytes.len());
    body.push(unused_bits);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn der_name_cn(cn: &str) -> Vec<u8> {
    // OID 2.5.4.3 (commonName)
    let oid_cn = [0x06, 0x03, 0x55, 0x04, 0x03];
    let val = der_tlv(0x0c, cn.as_bytes()); // UTF8String
    let atv = der_seq(&[&oid_cn, &val]);
    let rdn = der_tlv(0x31, &atv); // SET
    der_seq(&[&rdn])
}

/// Convert UNIX seconds to RFC 5280 UTCTime (< 2050) or GeneralizedTime (>= 2050).
fn der_time(unix_secs: u64) -> Vec<u8> {
    // Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian).
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }

    if (1950..2050).contains(&y) {
        let yy = y % 100;
        let text = format!("{yy:02}{m:02}{d:02}{hour:02}{min:02}{sec:02}Z");
        der_tlv(0x17, text.as_bytes())
    } else {
        let text = format!("{y:04}{m:02}{d:02}{hour:02}{min:02}{sec:02}Z");
        der_tlv(0x18, text.as_bytes())
    }
}

fn der_ext(oid_body: &[u8], critical: bool, value_der: &[u8]) -> Vec<u8> {
    let oid = der_tlv(0x06, oid_body);
    let octets = der_tlv(0x04, value_der);
    if critical {
        let crit = [0x01, 0x01, 0xff];
        der_seq(&[&oid, &crit, &octets])
    } else {
        der_seq(&[&oid, &octets])
    }
}

fn build_san_ext(hosts: &[String]) -> Result<Vec<u8>> {
    let mut entries = Vec::with_capacity(hosts.len());
    for host in hosts {
        let clean = host
            .trim()
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host.trim());
        if let Ok(ip) = clean.parse::<IpAddr>() {
            match ip {
                IpAddr::V4(v4) => entries.push(der_tlv(0x87, &v4.octets())),
                IpAddr::V6(v6) => entries.push(der_tlv(0x87, &v6.octets())),
            }
        } else {
            validate_dns_san(clean)?;
            entries.push(der_tlv(0x82, clean.as_bytes()));
        }
    }
    let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
    let san_seq = der_seq(&refs);
    // OID 2.5.29.17 (subjectAltName)
    Ok(der_ext(&[0x55, 0x1d, 0x11], false, &san_seq))
}

fn generate_x509(
    cn: &str,
    days: u16,
    is_server: bool,
    hosts: &[String],
) -> Result<GeneratedIdentity> {
    if !(1..=3650).contains(&days) {
        bail!("certificate lifetime must be 1..=3650 days");
    }
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| anyhow::anyhow!("ECDSA P-256 key generation failed"))?;
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| anyhow::anyhow!("ECDSA P-256 key parse failed"))?;

    let mut serial_bytes = [0u8; 16];
    getrandom::fill(&mut serial_bytes).map_err(|_| anyhow::anyhow!("RNG unavailable"))?;
    serial_bytes[0] = (serial_bytes[0] & 0x7f) | 0x40; // fixed 16-byte positive DER INTEGER

    let version = der_tlv(0xa0, &[0x02, 0x01, 0x02]); // [0] EXPLICIT v3 (2)
    let serial = der_tlv(0x02, &serial_bytes);
    // OID 1.2.840.10045.4.3.2 (ecdsa-with-SHA256, parameters omitted per RFC 5758)
    let sig_alg = der_seq(&[&[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]]);
    let name = der_name_cn(cn);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(1_735_000_000))
        .as_secs();
    let not_before = der_time(now.saturating_sub(300));
    let not_after = der_time(now.saturating_add(u64::from(days) * 86_400));
    let validity = der_seq(&[&not_before, &not_after]);

    // SubjectPublicKeyInfo for P-256 uncompressed point
    let ec_alg = der_seq(&[
        &[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01], // id-ecPublicKey
        &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07], // prime256v1
    ]);
    let spki_bits = der_bit_string(0, pair.public_key().as_ref());
    let spki = der_seq(&[&ec_alg, &spki_bits]);

    // Extensions:
    // 1. BasicConstraints (2.5.29.19) critical, CA:FALSE (canonical empty SEQUENCE 30 00)
    let ext_bc = der_ext(&[0x55, 0x1d, 0x13], true, &[0x30, 0x00]);
    // 2. KeyUsage (2.5.29.15) critical, digitalSignature (bit 0)
    let ext_ku = der_ext(&[0x55, 0x1d, 0x0f], true, &[0x03, 0x02, 0x07, 0x80]);
    // 3. ExtendedKeyUsage (2.5.29.37): serverAuth (.1) or clientAuth (.2)
    let eku_oid = if is_server {
        [0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]
    } else {
        [0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02]
    };
    let ext_eku = der_ext(&[0x55, 0x1d, 0x25], false, &der_seq(&[&eku_oid]));

    let mut ext_list = vec![ext_bc, ext_ku, ext_eku];
    if is_server {
        ext_list.push(build_san_ext(hosts)?);
    }
    let ext_refs: Vec<&[u8]> = ext_list.iter().map(Vec::as_slice).collect();
    let extensions = der_tlv(0xa3, &der_seq(&ext_refs));

    let tbs = der_seq(&[
        &version,
        &serial,
        &sig_alg,
        &name,
        &validity,
        &name,
        &spki,
        &extensions,
    ]);
    let sig = pair
        .sign(&rng, &tbs)
        .map_err(|_| anyhow::anyhow!("ECDSA signing failed"))?;
    let sig_bits = der_bit_string(0, sig.as_ref());
    let cert_der = der_seq(&[&tbs, &sig_alg, &sig_bits]);

    let cert_pem = encode_pem_cert(&cert_der)?;
    let key_pem = pem_rfc7468::encode_string("PRIVATE KEY", LineEnding::LF, pkcs8.as_ref())
        .map_err(|_| anyhow::anyhow!("failed to encode PRIVATE KEY PEM"))?;
    let fingerprint = fingerprint_sha256(&cert_der);

    Ok(GeneratedIdentity {
        cert_der,
        cert_pem,
        key_pem,
        fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_rustls::rustls::{
        RootCertStore,
        client::{WebPkiServerVerifier, danger::ServerCertVerifier},
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    };

    #[test]
    #[allow(deprecated)]
    fn generated_server_and_client_certs_pass_rustls_webpki_checks() -> Result<()> {
        let srv = generate_server_identity(
            &[
                "127.0.0.1".into(),
                "::1".into(),
                "cad01.hpc.local".into(),
                "localhost".into(),
            ],
            365,
        )?;
        assert_eq!(parse_pem_cert(srv.cert_pem.as_bytes())?, srv.cert_der);
        assert_eq!(
            normalize_fingerprint(&srv.fingerprint.to_uppercase())?,
            srv.fingerprint
        );
        let cert = CertificateDer::from_pem_slice(srv.cert_pem.as_bytes())?;
        let key = PrivateKeyDer::from_pem_slice(srv.key_pem.as_bytes())?;
        let provider = std::sync::Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        // Verify private key matches certificate SPKI in rustls
        tokio_rustls::rustls::sign::CertifiedKey::from_der(vec![cert.clone()], key, &provider)?;

        // Verify rustls WebPkiServerVerifier accepts our self-signed cert as a trust anchor for all SANs
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone())?;
        let verifier =
            WebPkiServerVerifier::builder_with_provider(roots.into(), provider).build()?;
        let now = UnixTime::now();
        for target in ["127.0.0.1", "::1", "cad01.hpc.local", "localhost"] {
            let name = ServerName::try_from(target.to_owned())?;
            verifier.verify_server_cert(&cert, &[], &name, &[], now)?;
        }
        let wrong = ServerName::try_from("other.hpc.local".to_owned())?;
        assert!(
            verifier
                .verify_server_cert(&cert, &[], &wrong, &[], now)
                .is_err()
        );

        let cli = generate_client_identity("workstation-win11", 365)?;
        let cli_cert = CertificateDer::from_pem_slice(cli.cert_pem.as_bytes())?;
        let cli_key = PrivateKeyDer::from_pem_slice(cli.key_pem.as_bytes())?;
        let provider2 = std::sync::Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        tokio_rustls::rustls::sign::CertifiedKey::from_der(vec![cli_cert], cli_key, &provider2)?;
        Ok(())
    }
}

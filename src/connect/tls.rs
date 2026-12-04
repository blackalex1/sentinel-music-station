use std::fs;
use std::sync::Arc;
use anyhow::{bail, Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::verify_tls12_signature as ring_verify_tls12;
use rustls::crypto::verify_tls13_signature as ring_verify_tls13;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme};
use tracing::warn;

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Вычисляет SHA-256 дайджест произвольного буфера (FIPS 180-4).
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block_start in (0..padded.len()).step_by(64) {
        let block = &padded[block_start..block_start + 64];
        let mut w = [0u32; 64];
        for (i, word) in w[..16].iter_mut().enumerate() {
            let off = i * 4;
            *word = u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, val) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
    }
    out
}

pub fn parse_sha256_fingerprint(raw: &str) -> Result<[u8; 32]> {
    let hex_only: String = raw
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | ' ' | '\t' | '\r' | '\n'))
        .collect();
    if hex_only.len() != 64 {
        bail!(
            "Ожидался 64-символьный hex SHA-256 отпечаток (получено {} симв.)",
            hex_only.len()
        );
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex_only[i * 2..i * 2 + 2], 16)
            .with_context(|| format!("Некорректный hex-байт в tls_cert_sha256 на позиции {}", i * 2))?;
    }
    Ok(out)
}

fn decode_base64_block(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    #[allow(clippy::manual_is_multiple_of)]
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        bail!("Некорректная длина base64 блока PEM-сертификата");
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for idx in (0..bytes.len()).step_by(4) {
        let chunk = &bytes[idx..idx + 4];
        let a = val(chunk[0]).ok_or_else(|| anyhow::anyhow!("Некорректный символ base64"))?;
        let b = val(chunk[1]).ok_or_else(|| anyhow::anyhow!("Некорректный символ base64"))?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        let c = if pad2 { 0 } else { val(chunk[2]).ok_or_else(|| anyhow::anyhow!("Некорректный символ base64"))? };
        let d = if pad3 { 0 } else { val(chunk[3]).ok_or_else(|| anyhow::anyhow!("Некорректный символ base64"))? };

        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

/// Загружает один или несколько X.509 сертификатов из PEM или сырого DER файла.
pub fn parse_certificates_bytes(raw: &[u8]) -> Result<Vec<CertificateDer<'static>>> {
    if let Ok(text) = std::str::from_utf8(raw) {
        if text.contains("-----BEGIN CERTIFICATE-----") {
            let mut certs = Vec::new();
            let mut remainder = text;
            while let Some(begin) = remainder.find("-----BEGIN CERTIFICATE-----") {
                let after_begin = &remainder[begin + "-----BEGIN CERTIFICATE-----".len()..];
                let Some(end) = after_begin.find("-----END CERTIFICATE-----") else {
                    bail!("Незакрытый блок -----BEGIN CERTIFICATE----- в файле CA");
                };
                let body = &after_begin[..end];
                let der = decode_base64_block(body)?;
                certs.push(CertificateDer::from(der));
                remainder = &after_begin[end + "-----END CERTIFICATE-----".len()..];
            }
            if certs.is_empty() {
                bail!("В PEM-файле не найдено ни одного сертификата");
            }
            return Ok(certs);
        }
    }
    if raw.is_empty() {
        bail!("Файл сертификата пуст");
    }
    Ok(vec![CertificateDer::from(raw.to_vec())])
}

#[derive(Debug)]
struct Sha256PinVerifier {
    expected: [u8; 32],
}

impl ServerCertVerifier for Sha256PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        let actual = sha256_digest(end_entity.as_ref());
        let diff: u8 = actual
            .iter()
            .zip(self.expected.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b));
        if diff == 0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::General(
                "Отпечаток SHA-256 сертификата сервера не совпадает с tls_cert_sha256".to_string(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        ring_verify_tls12(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        ring_verify_tls13(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct DangerNoVerify;

impl ServerCertVerifier for DangerNoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Строит кастомный `rustls::ClientConfig`, если настроены pinning SHA-256, свой CA или `allow_insecure_ssl`.
pub fn build_client_config(
    ca_cert_path: Option<&str>,
    cert_sha256: Option<&str>,
    allow_insecure_ssl: bool,
) -> Result<Option<Arc<ClientConfig>>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    if let Some(pin) = cert_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        let expected = parse_sha256_fingerprint(pin)?;
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("Ошибка выбора TLS версий")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Sha256PinVerifier { expected }))
            .with_no_client_auth();
        return Ok(Some(Arc::new(cfg)));
    }

    if let Some(path) = ca_cert_path.map(str::trim).filter(|s| !s.is_empty()) {
        let raw = fs::read(path)
            .with_context(|| format!("Не удалось прочитать CA-сертификат по пути: {}", path))?;
        let certs = parse_certificates_bytes(&raw)
            .with_context(|| format!("Ошибка разбора сертификата CA: {}", path))?;
        let mut root_store = RootCertStore::empty();
        let (added, ignored) = root_store.add_parsable_certificates(certs);
        if added == 0 {
            bail!(
                "Ни один сертификат из {} не добавлен в RootCertStore (ошибок парсинга: {})",
                path,
                ignored
            );
        }
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("Ошибка выбора TLS версий")?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        return Ok(Some(Arc::new(cfg)));
    }

    if allow_insecure_ssl {
        warn!("⚠️ TLS проверка сертификатов отключена (allow_insecure_ssl = true). Используйте tls_ca_cert_path или tls_cert_sha256 для безопасного подключения.");
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("Ошибка выбора TLS версий")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(DangerNoVerify))
            .with_no_client_auth();
        return Ok(Some(Arc::new(cfg)));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha256_digest_nist_vector() {
        let digest = sha256_digest(b"abc");
        let hex: String = digest.iter().map(|b| format!("{:02x}", b)).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_parse_sha256_fingerprint_formats() {
        let expected = parse_sha256_fingerprint(
            "BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23:B0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD",
        )
        .unwrap();
        assert_eq!(expected, sha256_digest(b"abc"));
        assert!(parse_sha256_fingerprint("deadbeef").is_err());
    }

    #[test]
    fn test_parse_certificates_bytes_pem_and_der() {
        let pem = b"-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        let certs = parse_certificates_bytes(pem).unwrap();
        assert_eq!(certs.len(), 1);
        assert_eq!(certs[0].as_ref(), &[1u8, 2, 3]);

        let raw_der = parse_certificates_bytes(&[0x30, 0x82, 0x01]).unwrap();
        assert_eq!(raw_der[0].as_ref(), &[0x30, 0x82, 0x01]);
    }
}

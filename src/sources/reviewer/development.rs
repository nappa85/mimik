//! The `dev-endpoint` build's development flags for the API reviewer (never compiled into a
//! release): the browser check's fake provider on loopback. `--reviewer-dev-resolve
//! <host>=<127.0.0.1:port>` makes the reviewer's HTTPS client resolve that one host to that
//! loopback address — only the address is replaced, the port still comes from the stored base
//! URL (an explicit port there wins, else 443), so the fake's port belongs in the base URL —
//! and `--reviewer-dev-ca <pem>` makes exactly the certificates in that file
//! the trusted roots. The stored base URL stays an ordinary `https://<host>` URL and passes the
//! normal settings validation; only the transport differs: the address policy stays
//! public-only, and the override bypasses it for its own host alone
//! ([`https::Transport::reviewer_development`]). The job manager is opened over that transport
//! through the same per-manager seam the tests use (`job::Manager::open_with_transport`).
use super::job;
use crate::Store;
use crate::assistant::download::https::{self, Roots};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::collections::HashMap;
use std::net::SocketAddr;

/// Parses one `--reviewer-dev-resolve` value, `<host>=<127.0.0.1:port>`: a domain name (never
/// an IP literal, the same rule the base URL's host follows) and a loopback address with a
/// non-zero port.
///
/// # Errors
/// The value is malformed, the host is not a domain name, or the address is not loopback.
pub fn parse_resolve(raw: &str) -> Result<(String, SocketAddr), String> {
    let (host, address) = raw
        .split_once('=')
        .ok_or_else(|| "expected <host>=<127.0.0.1:port>".to_owned())?;
    let host = host.trim().to_ascii_lowercase();
    if !https::is_url_domain_host(&host) {
        return Err("the host must be a domain name, not an IP address".to_owned());
    }
    let address: SocketAddr = address
        .trim()
        .parse()
        .map_err(|_| "the address must be 127.0.0.1:<port>".to_owned())?;
    if !address.ip().is_loopback() {
        return Err("the address must be a loopback address (127.0.0.0/8 or ::1)".to_owned());
    }
    if address.port() == 0 {
        return Err("the port must not be zero".to_owned());
    }
    Ok((host, address))
}

/// Parses a `--reviewer-dev-ca` PEM file into its certificates with
/// [`pem::PemObject`]: every `CERTIFICATE` block's DER, other block types skipped by the
/// iterator.
///
/// # Errors
/// The file has a malformed or unterminated PEM block, or holds no certificate at all.
pub fn parse_ca_pem(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut certificates = Vec::new();
    for item in CertificateDer::pem_slice_iter(pem) {
        certificates
            .push(item.map_err(|error| format!("the CA file has a malformed PEM block: {error}"))?);
    }
    if certificates.is_empty() {
        return Err("the CA file holds no CERTIFICATE block".to_owned());
    }
    Ok(certificates)
}

/// Opens the reviewer's job manager over the development transport: the `--reviewer-dev-ca`
/// file's certificates as the only trusted roots (the platform store when the flag is absent)
/// and the `--reviewer-dev-resolve` overrides. Called once from `main` in a `dev-endpoint`
/// build; the manager keeps the transport and its `start` builds the reviewer over it, so a
/// send reaches the loopback fake through the manager, exactly as a test's does.
///
/// # Errors
/// The CA file does not parse, or a database failure.
pub async fn open_manager(
    store: Store,
    resolve: Vec<(String, SocketAddr)>,
    ca_pem: Option<Vec<u8>>,
) -> Result<job::Manager, String> {
    let roots = match ca_pem {
        Some(bytes) => Roots::Only(parse_ca_pem(&bytes)?),
        None => Roots::Platform,
    };
    let overrides: HashMap<String, SocketAddr> = resolve.into_iter().collect();
    let transport = https::Transport::reviewer_development(roots, overrides);
    job::Manager::open_with_transport(store, transport)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_values_parse_a_domain_and_a_loopback_address() {
        assert_eq!(
            parse_resolve("Provider.Example=127.0.0.1:8443").unwrap(),
            (
                "provider.example".to_owned(),
                "127.0.0.1:8443".parse().unwrap()
            )
        );
        assert_eq!(
            parse_resolve(" Provider.Example = [::1]:443 ").unwrap(),
            ("provider.example".to_owned(), "[::1]:443".parse().unwrap())
        );
        for bad in [
            "no-equals-sign",
            // IP-literal hosts, in every form the URL parser accepts as an IP host.
            "127.0.0.1=127.0.0.1:443",
            "127.1=127.0.0.1:443",
            "0x7f.1=127.0.0.1:443",
            "2130706433=127.0.0.1:443",
            "[::1]=[::1]:443",
            // A non-loopback or malformed address.
            "provider.example=8.8.8.8:443",
            "provider.example=192.168.1.1:443",
            "provider.example=127.0.0.1:0",
            "provider.example=127.0.0.1",
            "provider.example=not-an-address",
            "=127.0.0.1:443",
        ] {
            assert!(parse_resolve(bad).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn a_pem_file_parses_its_certificates_and_refuses_broken_ones() {
        const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
        const END: &str = "-----END CERTIFICATE-----";
        // A real certificate block (the tests' own root would do; any DER works here, the
        // transport's root store is what validates it): 30 zero bytes base64-encoded.
        let der = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0_u8; 30]);
        let good = format!("text before\n{BEGIN}\n{der}\n{END}\nafter\n");
        let parsed = parse_ca_pem(good.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].as_ref(), &[0_u8; 30]);
        // Two certificate blocks parse as two; a block of another type is skipped.
        let two = format!(
            "{BEGIN}\n{der}\n{END}\n-----BEGIN PRIVATE KEY-----\n{der}\n-----END PRIVATE KEY-----\n{BEGIN}\n{der}\n{END}\n"
        );
        assert_eq!(parse_ca_pem(two.as_bytes()).unwrap().len(), 2);
        assert!(parse_ca_pem(b"no blocks here").is_err());
        assert!(parse_ca_pem(format!("{BEGIN}\n{der}\n").as_bytes()).is_err());
        assert!(parse_ca_pem(format!("{BEGIN}\n!!!not base64!!!\n{END}\n").as_bytes()).is_err());
        assert!(parse_ca_pem(&[0xff, 0xfe]).is_err());
    }
}

use anyhow::{Context, Result};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use std::path::PathBuf;
use rustls::ServerConfig;
use rustls_pemfile::{certs, pkcs8_private_keys};
use std::sync::Arc;
use std::io::BufReader;

pub struct TlsCreds {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
}

pub fn load_or_generate(certs_dir: &PathBuf) -> Result<TlsCreds> {
    let cert_path = certs_dir.join("server.cert");
    let key_path  = certs_dir.join("server.key");

    if cert_path.exists() && key_path.exists() {
        tracing::info!("[tls] Loaded existing certificate from certs/");
        return Ok(TlsCreds {
            cert_pem: std::fs::read(&cert_path)?,
            key_pem:  std::fs::read(&key_path)?,
        });
    }

    tracing::info!("[tls] Generating self-signed certificate...");

    // Include LAN IP so Android / phones on same WiFi don't get cert errors
    let lan_ip = get_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    tracing::info!("[tls] Including LAN IP in cert SAN: {}", lan_ip);

    let subject_alt_names = vec![
        "RemoteAI-Server".to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        lan_ip,
    ];

    let CertifiedKey { cert, key_pair } =
        generate_simple_self_signed(subject_alt_names)
            .map_err(|e| anyhow::anyhow!("Generating self-signed cert: {e}"))?;

    let cert_pem = cert.pem().into_bytes();
    let key_pem  = key_pair.serialize_pem().into_bytes();

    std::fs::create_dir_all(certs_dir)?;
    std::fs::write(&cert_path, &cert_pem)?;
    std::fs::write(&key_path,  &key_pem)?;

    tracing::info!("[tls] Certificate saved to certs/");
    Ok(TlsCreds { cert_pem, key_pem })
}

pub fn build_rustls_config(creds: &TlsCreds) -> Result<Arc<ServerConfig>> {
    let cert_chain = certs(&mut BufReader::new(creds.cert_pem.as_slice()))
        .collect::<Result<Vec<_>, _>>()
        .context("Parsing certificate PEM")?;

    let mut keys = pkcs8_private_keys(&mut BufReader::new(creds.key_pem.as_slice()))
        .collect::<Result<Vec<_>, _>>()
        .context("Parsing private key PEM")?;

    if keys.is_empty() {
        anyhow::bail!("No private key found in key PEM");
    }

    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(keys.remove(0));

    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .map_err(|e| anyhow::anyhow!("Building TLS ServerConfig: {e}"))?;

    // Force HTTP/1.1 ALPN so WebSocket upgrades (101 Switching Protocols) work reliably
    // with Android OkHttp and all browsers over TLS.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(Arc::new(config))
}

fn get_lan_ip() -> Option<String> {
    use std::net::UdpSocket;
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

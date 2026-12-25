//! Which certificates of a server `ov-agy` accepts, and what `doctor` says about the others.

use std::net::Ipv4Addr;

use rcgen::{
    date_time_ymd, BasicConstraints, Certificate, CertificateParams, DnType, IsCa, KeyPair,
    KeyUsagePurpose, SanType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;

const HEALTH: &str = r#"{"status":"ok","healthy":true,"version":"tls-test","auth_mode":"api_key","account_id":"acme","user_id":"alice","role":"user"}"#;

/// Serves `/health` over TLS with this certificate, on 127.0.0.1, and returns the port.
async fn serve(cert: &Certificate, key: &KeyPair) -> u16 {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let tls = tokio_rustls::rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let (status, body) = if request.starts_with(b"GET /health") {
                    ("200 OK", HEALTH)
                } else {
                    ("404 Not Found", r#"{"status":"error"}"#)
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tls.write_all(reply.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

/// A self-signed certificate for 127.0.0.1 as `openssl req -x509` makes it: marked as a CA.
fn self_signed(change: impl FnOnce(&mut CertificateParams)) -> (Certificate, KeyPair) {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.subject_alt_names = vec![SanType::IpAddress(Ipv4Addr::LOCALHOST.into())];
    change(&mut params);
    (params.self_signed(&key).unwrap(), key)
}

/// A machine whose `ov-agy` talks to the server on this port.
struct Machine {
    temp: TempDir,
    url: String,
}

impl Machine {
    fn new(port: u16) -> Self {
        Self {
            temp: TempDir::new().unwrap(),
            url: format!("https://127.0.0.1:{port}"),
        }
    }

    /// Saves the certificate as a PEM file and returns its path.
    fn pem(&self, name: &str, cert: &Certificate) -> String {
        let path = self.temp.path().join(name);
        fs::write(&path, cert.pem()).unwrap();
        path.display().to_string()
    }

    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Value {
        let home = self.temp.path().display().to_string();
        let data = self.temp.path().join("data").display().to_string();
        let mut envs = vec![
            ("HOME", home.as_str()),
            ("OPENVIKING_CREDENTIAL_SOURCE", "env"),
            ("OPENVIKING_URL", self.url.as_str()),
            ("OPENVIKING_API_KEY", "tls-key"),
            ("OPENVIKING_MEMORY_ENABLED", "1"),
            ("OPENVIKING_PLUGIN_DATA", data.as_str()),
            ("NO_PROXY", "127.0.0.1,localhost"),
            ("no_proxy", "127.0.0.1,localhost"),
        ];
        envs.extend_from_slice(extra);
        let out = run_hook_cmd(args, "", &envs);
        serde_json::from_str(out.stdout.trim())
            .unwrap_or_else(|err| panic!("{err}: {}\n{}", out.stdout, out.stderr))
    }

    fn reaches_the_server(&self, extra: &[(&str, &str)]) -> bool {
        let report = self.run(&["status", "--json"], extra);
        report["server"]["reachable"].as_bool().unwrap()
    }

    fn doctor(&self, extra: &[(&str, &str)]) -> Value {
        self.run(&["doctor", "--json", "--timeout-ms", "2000"], extra)
    }

    /// What `doctor` says about the server that it cannot reach, and what it advises.
    fn complaint(&self, extra: &[(&str, &str)]) -> (String, String) {
        let report = self.doctor(extra);
        assert_eq!(report["health_ok"], false, "{report:#}");
        let finding = findings(&report)
            .into_iter()
            .find(|f| {
                let title = f["title"].as_str().unwrap();
                title.starts_with("server unreachable")
            })
            .expect("the TLS failure must be reported");
        let text = |key: &str| finding[key].as_str().unwrap().to_string();
        (text("detail"), text("fix"))
    }
}

fn findings(report: &Value) -> Vec<Value> {
    report["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["findings"].as_array().unwrap().clone())
        .collect()
}

/// A server behind a private CA is rejected on the bundled roots alone, and trusted through
/// `OPENVIKING_CA_CERTS` or through a trust store that `SSL_CERT_FILE` names, which the client
/// turns to after the bundled roots fail. `doctor` names the cause and the fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_ca_is_trusted_through_the_ca_bundle_or_the_trust_store() {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "ov-agy test CA");
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &ca_cert, &ca_key)
        .unwrap();
    let machine = Machine::new(serve(&cert, &key).await);
    let ca = machine.pem("ca.pem", &ca_cert);

    // Neither the bundled roots nor this machine's store know the test CA.
    assert!(!machine.reaches_the_server(&[]));
    let trusted = machine.run(&["status", "--json"], &[("OPENVIKING_CA_CERTS", &ca)]);
    assert_eq!(trusted["server"]["reachable"], true, "{trusted}");
    assert_eq!(trusted["server"]["user"], "alice");
    assert!(machine.reaches_the_server(&[("SSL_CERT_FILE", &ca)]));

    let (detail, fix) = machine.complaint(&[]);
    assert!(detail.starts_with("tls:"), "{detail}");
    assert!(fix.contains("OPENVIKING_CA_CERTS"), "{fix}");

    let report = machine.doctor(&[("OPENVIKING_CA_CERTS", &ca)]);
    assert_eq!(report["health_ok"], true, "{report:#}");
    assert!(findings(&report).iter().any(|f| f["title"]
        .as_str()
        .unwrap()
        .ends_with(&format!("+ 1 from {ca}"))));

    let report = machine.doctor(&[("OPENVIKING_CA_CERTS", "/missing/ca.pem")]);
    assert!(findings(&report)
        .iter()
        .any(|f| f["level"] == "fail" && f["title"] == "the extra CA bundle cannot be used"));
}

/// `openssl req -x509` marks its certificate as a CA, and webpki takes no CA for a server's own
/// certificate. One that the user trusts itself has to work all the same, as it does with curl.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_self_signed_certificate_works_once_the_user_trusts_it() {
    let (cert, key) = self_signed(|_| {});
    let machine = Machine::new(serve(&cert, &key).await);
    let own = machine.pem("own.pem", &cert);

    assert!(!machine.reaches_the_server(&[]));
    let (detail, fix) = machine.complaint(&[]);
    assert!(detail.starts_with("tls:"), "{detail}");
    assert!(fix.contains("OPENVIKING_CA_CERTS"), "{fix}");
    assert!(fix.contains("the certificate itself"), "{fix}");

    assert!(machine.reaches_the_server(&[("OPENVIKING_CA_CERTS", &own)]));
    assert!(machine.reaches_the_server(&[("SSL_CERT_FILE", &own)]));
    let report = machine.doctor(&[("OPENVIKING_CA_CERTS", &own)]);
    assert_eq!(report["health_ok"], true, "{report:#}");

    // Another certificate for the same address and with the same subject is another certificate.
    let (other, _) = self_signed(|_| {});
    let other = machine.pem("other.pem", &other);
    assert!(!machine.reaches_the_server(&[("OPENVIKING_CA_CERTS", &other)]));
}

/// Trusting a certificate does not stretch it: it still counts only for its hosts and its dates.
/// `doctor` then says which of the two is wrong, since naming the file once more would not help.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_certificate_counts_for_its_hosts_and_dates_only() {
    let elsewhere = self_signed(|params| {
        params.subject_alt_names = vec![SanType::DnsName("ov.example.test".try_into().unwrap())];
    });
    // Browsers, curl's rustls build and `ov-agy` do not take the common name for a host name.
    let nameless = self_signed(|params| {
        params.subject_alt_names.clear();
        params
            .distinguished_name
            .push(DnType::CommonName, "127.0.0.1");
    });
    let expired = self_signed(|params| {
        params.not_before = date_time_ymd(2020, 1, 1);
        params.not_after = date_time_ymd(2021, 1, 1);
    });
    let future = self_signed(|params| {
        params.not_before = date_time_ymd(2200, 1, 1);
        params.not_after = date_time_ymd(2201, 1, 1);
    });
    for ((cert, key), expected, advice) in [
        (elsewhere, "ov.example.test", "subjectAltName"),
        (nameless, "not valid for any names", "subjectAltName"),
        (expired, "expired", "renew"),
        (future, "not valid yet", "clock"),
    ] {
        let machine = Machine::new(serve(&cert, &key).await);
        let own = machine.pem("own.pem", &cert);
        let trust = [("OPENVIKING_CA_CERTS", own.as_str())];
        assert!(!machine.reaches_the_server(&trust), "{expected}");
        let (detail, fix) = machine.complaint(&trust);
        assert!(detail.starts_with("tls:"), "{detail}");
        assert!(detail.contains(expected), "{detail}");
        assert!(fix.contains(advice), "{fix}");
        assert!(!fix.contains("OPENVIKING_CA_CERTS"), "{fix}");
    }
}

//! The management API over TLS, with a node-CA client certificate as a
//! credential (#203).
//!
//! Real sockets and real handshakes: the engine's own listener
//! (`start_management_server`, `serve_tls`) and reqwest as the caller. The
//! certificates are made here with the `openssl` CLI, as stormcert would make
//! them: a node CA, the node's serving pair (127.0.0.1), a client pair from
//! the node CA, and a client pair from a CA the node does not know.

use crate::common;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use stormblock::drive::BlockDevice;
use stormblock::mgmt::config::StormBlockConfig;
use stormblock::mgmt::tls::{Reloader, TlsFiles};
use stormblock::mgmt::AppState;
use stormblock::raid::{RaidArray, RaidLevel};
use stormblock::volume::VolumeManager;

use tempfile::TempDir;

const TOKEN: &str = "node-token-203";

fn openssl(dir: &Path, args: &[&str]) {
    let out = Command::new("openssl").args(args).current_dir(dir).output().expect("openssl runs");
    assert!(out.status.success(), "openssl {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn have_openssl() -> bool {
    Command::new("openssl").arg("version").output().map(|o| o.status.success()).unwrap_or(false)
}

/// A CA (`<name>.crt`, `<name>.key`).
fn ca(dir: &Path, name: &str) {
    openssl(
        dir,
        &[
            "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", &format!("{name}.key"), "-out", &format!("{name}.crt"), "-days", "3650",
            "-subj", &format!("/CN={name}"),
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        ],
    );
}

/// A leaf `<name>.crt`/`<name>.key` signed by `ca`, for `usage`
/// (serverAuth|clientAuth), with `days` of validity.
fn leaf(dir: &Path, ca: &str, name: &str, usage: &str, days: u32) {
    leaf_san(dir, ca, name, usage, days, "IP:127.0.0.1,DNS:localhost")
}

fn leaf_san(dir: &Path, ca: &str, name: &str, usage: &str, days: u32, san: &str) {
    openssl(
        dir,
        &[
            "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", &format!("{name}.key"), "-out", &format!("{name}.csr"), "-subj", &format!("/CN={name}"),
        ],
    );
    let ext = format!("{name}.ext");
    std::fs::write(
        dir.join(&ext),
        format!(
            "basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={usage}\nsubjectAltName={san}\n"
        ),
    )
    .unwrap();
    openssl(
        dir,
        &[
            "x509", "-req", "-in", &format!("{name}.csr"), "-CA", &format!("{ca}.crt"), "-CAkey",
            &format!("{ca}.key"), "-CAcreateserial", "-out", &format!("{name}.crt"), "-days",
            &days.to_string(), "-extfile", &ext,
        ],
    );
}

/// A forge client certificate as stormcert#117 signs it: client auth only,
/// no subjectAltName of any kind, named by its subject (`subj`, e.g.
/// `/CN=stormcentral/O=stormcentral:checks`). Files `<file>.crt`/`.key`.
fn leaf_no_san(dir: &Path, ca: &str, file: &str, subj: &str) {
    openssl(
        dir,
        &[
            "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", &format!("{file}.key"), "-out", &format!("{file}.csr"), "-subj", subj,
        ],
    );
    let ext = format!("{file}.ext");
    std::fs::write(dir.join(&ext), "basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\n").unwrap();
    openssl(
        dir,
        &[
            "x509", "-req", "-in", &format!("{file}.csr"), "-CA", &format!("{ca}.crt"), "-CAkey",
            &format!("{ca}.key"), "-CAcreateserial", "-out", &format!("{file}.crt"), "-days", "365",
            "-extfile", &ext,
        ],
    );
}

struct Pki {
    dir: PathBuf,
}

impl Pki {
    fn new(tmp: &TempDir) -> Self {
        let dir = tmp.path().join("pki");
        std::fs::create_dir_all(&dir).unwrap();
        ca(&dir, "node-ca");
        ca(&dir, "rogue-ca");
        leaf(&dir, "node-ca", "server", "serverAuth", 365);
        leaf(&dir, "node-ca", "kubelet", "clientAuth", 365);
        leaf(&dir, "rogue-ca", "intruder", "clientAuth", 365);
        Pki { dir }
    }
    fn p(&self, f: &str) -> PathBuf {
        self.dir.join(f)
    }
    fn read(&self, f: &str) -> Vec<u8> {
        std::fs::read(self.p(f)).unwrap()
    }
    fn files(&self) -> TlsFiles {
        TlsFiles {
            cert: self.p("server.crt"),
            key: self.p("server.key"),
            client_ca: Some(self.p("node-ca.crt")),
            admin_ca: None,
            admin_crl: None,
            client_crl: None,
            admin_names: Vec::new(),
            admin_subjects: Vec::new(),
        }
    }
    /// A caller trusting the node CA, presenting `identity` (a leaf name).
    fn client(&self, identity: Option<&str>) -> reqwest::Client {
        let mut b = reqwest::Client::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .add_root_certificate(reqwest::Certificate::from_pem(&self.read("node-ca.crt")).unwrap())
            .tls_info(true)
            .timeout(Duration::from_secs(10));
        if let Some(name) = identity {
            let mut pem = self.read(&format!("{name}.crt"));
            pem.extend(self.read(&format!("{name}.key")));
            b = b.identity(reqwest::Identity::from_pem(&pem).unwrap());
        }
        b.build().unwrap()
    }
}

async fn state_with(dir: &TempDir, config: StormBlockConfig) -> Arc<AppState> {
    let devices = common::create_file_devices(dir, 2, 16 * 1024 * 1024).await;
    let array = RaidArray::create(RaidLevel::Raid1, devices, None).await.unwrap();
    let array_id = array.array_id();
    let backing: Arc<dyn BlockDevice> = Arc::new(array);
    let mut vm = VolumeManager::new(4096);
    vm.add_backing_device(array_id, backing).await;
    let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
    Arc::new(AppState::new(config, vm, reg, gem))
}

fn config(pki: &Pki, listen: &str) -> StormBlockConfig {
    let mut c = StormBlockConfig::default();
    c.management.node_name = Some("n1".into());
    c.management.api_token = Some(TOKEN.into());
    c.management.listen_addr = listen.into();
    c.management.tls_cert = Some(pki.p("server.crt").display().to_string());
    c.management.tls_key = Some(pki.p("server.key").display().to_string());
    c.management.tls_client_ca = Some(pki.p("node-ca.crt").display().to_string());
    c
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

async fn wait_listening(port: u16) {
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nothing listening on {port}");
}

/// The node's own listener, from its config: HTTPS with the stormcert pair;
/// a node-CA client certificate is a credential at the node token's tier;
/// one from another CA is refused at the handshake; the token still works
/// without a certificate; health answers anyone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_ca_client_certificate_is_a_credential_and_no_other_is() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let port = free_port();
    let cfg = config(&pki, &format!("127.0.0.1:{port}"));
    cfg.validate().expect("the config validates");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state));
    wait_listening(port).await;
    let base = format!("https://127.0.0.1:{port}");

    // Plain HTTP on the port is not an API.
    let plain = reqwest::Client::new().get(format!("http://127.0.0.1:{port}/api/v1/health")).send().await;
    assert!(plain.map(|r| !r.status().is_success()).unwrap_or(true), "plaintext answered");

    // Health: anyone with the node CA, no credential.
    let anon = pki.client(None);
    let r = anon.get(format!("{base}/api/v1/health")).send().await.unwrap();
    assert_eq!(r.status(), 200, "health is public");

    // No certificate, no token: refused. The token: allowed.
    let r = anon.get(format!("{base}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = anon.get(format!("{base}/api/v1/volumes")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), 200, "the token still works over TLS");

    // A node-CA client certificate and no token: the ordinary verbs.
    let kubelet = pki.client(Some("kubelet"));
    let r = kubelet.get(format!("{base}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 200, "a node-CA certificate reads");
    let r = kubelet
        .post(format!("{base}/api/v1/volumes"))
        .json(&serde_json::json!({"name": "by-cert", "size": "4M"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "a node-CA certificate creates a volume: {}", r.status());

    // …but not a destructive one: that is the admin token's (#274).
    let r = kubelet
        .delete(format!("{base}/api/v1/slabs/{}", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "a certificate is not the admin token");
    let body = r.text().await.unwrap();
    assert!(body.contains("admin token required"), "{body}");

    // A certificate from a CA the node does not know: no connection at all.
    let intruder = pki.client(Some("intruder"));
    let e = intruder.get(format!("{base}/api/v1/volumes")).send().await;
    assert!(e.is_err(), "another CA's certificate got an answer: {:?}", e.map(|r| r.status()));
}

/// stormcert renews the pair: a renewed one is served to the next
/// connection with no restart, and a broken one leaves the old one served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewed_pair_is_served_without_a_restart() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let state = state_with(&tmp, config(&pki, "127.0.0.1:0")).await;
    let reloader = Arc::new(Reloader::with_interval(pki.files(), Duration::ZERO).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = stormblock::mgmt::api::router(state);
    tokio::spawn(stormblock::mgmt::serve_tls(listener, router, reloader));
    wait_listening(port).await;
    let base = format!("https://127.0.0.1:{port}");

    let served = |client: reqwest::Client| {
        let base = base.clone();
        async move {
            let r = client.get(format!("{base}/api/v1/health")).send().await.unwrap();
            assert_eq!(r.status(), 200);
            r.extensions()
                .get::<reqwest::tls::TlsInfo>()
                .and_then(|i| i.peer_certificate().map(<[u8]>::to_vec))
                .expect("the server's certificate")
        }
    };
    let der = |pem: &[u8]| -> Vec<u8> {
        rustls_pemfile::certs(&mut &pem[..]).next().unwrap().unwrap().as_ref().to_vec()
    };

    let first = served(pki.client(None)).await;
    assert_eq!(first, der(&pki.read("server.crt")));

    // Renewed in place, as stormcert does.
    leaf(&pki.dir, "node-ca", "server", "serverAuth", 30);
    let renewed = der(&pki.read("server.crt"));
    assert_ne!(renewed, first);
    let now = served(pki.client(None)).await;
    assert_eq!(now, renewed, "the renewed pair is served without a restart");

    // And the client CA with it: a client certificate still verifies.
    let r = pki.client(Some("kubelet")).get(format!("{base}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 200);

    // A half-written renewal does not take the API down.
    std::fs::write(pki.p("server.crt"), b"-----BEGIN CERTIFICATE-----\ngarbage\n").unwrap();
    let still = served(pki.client(None)).await;
    assert_eq!(still, renewed, "the previous pair is kept while the new one does not load");
}

/// The served certificate's names and the node's addresses it misses
/// (#662: forge1 holds .203 and .204, its pair named .204 alone, and every
/// caller on .203 failed the name check). The node's addresses stand in
/// through `STORMBLOCK_IFADDRS`; a pod's interface is no caller's address.
#[tokio::test]
async fn health_names_the_addresses_the_served_certificate_misses() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    // Holds STORMBLOCK_IFADDRS against the other tests that set it, and
    // removes it on drop.
    let _env = common::nvme_tcp_env(None).await;
    std::env::set_var("STORMBLOCK_IFADDRS", "eno1=192.0.2.4/20,eno2=192.0.2.3/20,lxc9=10.244.0.5/24,cilium_host=10.0.0.1/32");
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    // forge1's pair: the node name, localhost, one lease.
    leaf_san(&pki.dir, "node-ca", "server", "serverAuth", 365, "DNS:forge1-p2,DNS:localhost,IP:192.0.2.4,IP:127.0.0.1");
    let r = Reloader::with_interval(pki.files(), Duration::ZERO).unwrap();
    let st = r.status();
    let names = st.names.clone().expect("the served certificate's names");
    assert_eq!(names.dns, vec!["forge1-p2", "localhost"]);
    assert_eq!(names.ip, vec!["192.0.2.4".parse::<std::net::IpAddr>().unwrap(), "127.0.0.1".parse().unwrap()]);
    assert_eq!(st.uncovered, vec!["192.0.2.3".parse::<std::net::IpAddr>().unwrap()], "the second lease, not the pods'");
    let v = serde_json::to_value(&st).unwrap();
    assert_eq!(v["uncovered"], serde_json::json!(["192.0.2.3"]));
    assert_eq!(v["names"]["ip"], serde_json::json!(["192.0.2.4", "127.0.0.1"]));

    // Re-issued with every address (stormcert's `--node-names`): taken up
    // when the files change, nothing uncovered.
    leaf_san(
        &pki.dir,
        "node-ca",
        "server",
        "serverAuth",
        365,
        "DNS:forge1-p2,DNS:localhost,IP:192.0.2.4,IP:192.0.2.3,IP:2001:db8::4,IP:127.0.0.1",
    );
    r.refresh();
    let st = r.status();
    assert!(st.uncovered.is_empty(), "every address named: {:?}", st.uncovered);
    assert!(st.names.as_ref().unwrap().ip.contains(&"2001:db8::4".parse().unwrap()), "an IPv6 SAN is read");
    assert!(serde_json::to_value(&st).unwrap().get("uncovered").is_none(), "left out when empty");

    // An address that appears (a new lease, a VIP) is uncovered until the
    // pair is re-issued, without a change to the files.
    std::env::set_var("STORMBLOCK_IFADDRS", "eno1=192.0.2.4/20,eno2=192.0.2.3/20,eno3=198.51.100.20/24,eno3=fe80::1/64");
    r.refresh();
    assert_eq!(r.status().uncovered, vec!["198.51.100.20".parse::<std::net::IpAddr>().unwrap()], "link-local is no caller's");
}

/// A client CA without a serving pair is a configuration error, said at
/// startup rather than served as plain HTTP.
#[test]
fn a_client_ca_needs_tls() {
    let mut c = StormBlockConfig::default();
    c.management.tls_client_ca = Some("/nonexistent/ca.crt".into());
    let e = c.validate().unwrap_err().to_string();
    assert!(e.contains("tls_client_ca needs tls_cert"), "{e}");
}

/// Forge's CA, stormcentral's certificate, another node's, and a revoked
/// stormcentral's, with the CRL that says so (stormcert#61).
fn forge_pki(d: &Path) {
    ca(d, "forge-ca");
    leaf_san(d, "forge-ca", "stormcentral", "clientAuth", 365, "DNS:stormcentral.g8.lo");
    leaf_san(d, "forge-ca", "server7", "clientAuth", 365, "DNS:server7.g8.lo");
    leaf_san(d, "forge-ca", "old-stormcentral", "clientAuth", 365, "DNS:stormcentral.g8.lo");
    // Forge revokes one (stormcert#61): its CRL.
    std::fs::write(d.join("index.txt"), "").unwrap();
    std::fs::write(d.join("crlnumber"), "1000\n").unwrap();
    std::fs::write(
        d.join("ca.cnf"),
        "[ ca ]\ndefault_ca = d\n[ d ]\ndir = .\ndatabase = index.txt\ncrlnumber = crlnumber\n\
         default_md = sha256\ndefault_crl_days = 30\ncertificate = forge-ca.crt\nprivate_key = forge-ca.key\n",
    )
    .unwrap();
    openssl(d, &["ca", "-config", "ca.cnf", "-revoke", "old-stormcentral.crt"]);
    openssl(d, &["ca", "-config", "ca.cnf", "-gencrl", "-out", "forge.crl"]);
}

/// #379 (stormcentral#416): a client certificate forge's CA issued to a
/// listed admin identity is the admin token's tier, with nothing handed over
/// by hand; one forge issued to another node is no credential here at all;
/// one forge revoked (its CRL) is refused; a node-CA certificate is still not
/// admin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forge_issued_certificate_for_a_listed_identity_is_admin_and_revocable() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let d = pki.dir.clone();
    forge_pki(&d);

    let port = free_port();
    let mut cfg = config(&pki, &format!("127.0.0.1:{port}"));
    cfg.management.admin_token = Some("admin-379".into());
    cfg.management.data_dir = Some(tmp.path().join("data").display().to_string());
    std::fs::create_dir_all(tmp.path().join("data")).unwrap();
    cfg.management.tls_admin_ca = Some(pki.p("forge-ca.crt").display().to_string());
    cfg.management.tls_admin_crl = Some(pki.p("forge.crl").display().to_string());
    cfg.management.tls_admin_names = vec!["stormcentral.g8.lo".into()];
    cfg.validate().expect("the config validates");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state));
    wait_listening(port).await;
    let base = format!("https://127.0.0.1:{port}");
    let trust = serde_json::json!({
        "ca": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        "bootstrap_token": "abc.def"
    });

    // stormcentral, by its forge-issued certificate: admin, no token.
    let sc = pki.client(Some("stormcentral"));
    let r = sc.put(format!("{base}/api/v1/forge/trust")).json(&trust).send().await.unwrap();
    assert_eq!(r.status(), 200, "an admin verb by forge's certificate: {}", r.text().await.unwrap_or_default());
    let r = sc.get(format!("{base}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 200, "and the ordinary ones");

    // Another node forge enrolled: no credential here at all.
    let other = pki.client(Some("server7"));
    assert_eq!(other.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 401);
    assert_eq!(other.put(format!("{base}/api/v1/forge/trust")).json(&trust).send().await.unwrap().status(), 401);

    // Revoked by forge: refused, though it names stormcentral.
    let old = pki.client(Some("old-stormcentral"));
    assert_eq!(old.put(format!("{base}/api/v1/forge/trust")).json(&trust).send().await.unwrap().status(), 401);
    assert_eq!(old.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 401);

    // A node-CA certificate: ordinary verbs, never admin.
    let kubelet = pki.client(Some("kubelet"));
    assert_eq!(kubelet.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 200);
    assert_eq!(kubelet.put(format!("{base}/api/v1/forge/trust")).json(&trust).send().await.unwrap().status(), 401);
}

/// #453: stormcentral's forge-issued client certificate carries no SAN
/// (stormcert#117: `CN=stormcentral`, `O=stormcentral:checks`, client auth
/// only), so `tls_admin_names` can never match it. Listed by subject CN in
/// `tls_admin_subjects`, it is admin; another forge client (a CN not listed)
/// gets no admin verb; a `system:` subject is never admin even when listed
/// (forge's nodes are `system:node:*`); one forge revoked is nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forge_client_certificate_is_admin_by_its_subject_cn() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let d = pki.dir.clone();
    ca(&d, "forge-ca");
    leaf_no_san(&d, "forge-ca", "stormcentral", "/CN=stormcentral/O=stormcentral:checks");
    leaf_no_san(&d, "forge-ca", "someone", "/CN=someone/O=stormcentral:checks");
    leaf_no_san(&d, "forge-ca", "node7", "/CN=system:node:server7/O=system:nodes");
    leaf_no_san(&d, "forge-ca", "old-stormcentral", "/CN=stormcentral/O=stormcentral:checks");
    std::fs::write(d.join("index.txt"), "").unwrap();
    std::fs::write(d.join("crlnumber"), "1000\n").unwrap();
    std::fs::write(
        d.join("ca.cnf"),
        "[ ca ]\ndefault_ca = d\n[ d ]\ndir = .\ndatabase = index.txt\ncrlnumber = crlnumber\n\
         default_md = sha256\ndefault_crl_days = 30\ncertificate = forge-ca.crt\nprivate_key = forge-ca.key\n",
    )
    .unwrap();
    openssl(&d, &["ca", "-config", "ca.cnf", "-revoke", "old-stormcentral.crt"]);
    openssl(&d, &["ca", "-config", "ca.cnf", "-gencrl", "-out", "forge.crl"]);
    let cn = stormblock::mgmt::tls::subject_cn(&pem_der(&pki.read("stormcentral.crt"))).expect("one CN");
    assert_eq!(cn, "stormcentral");
    assert_eq!(stormblock::mgmt::tls::subject_cn(&pem_der(&pki.read("node7.crt"))).as_deref(), Some("system:node:server7"));

    let port = free_port();
    let mut cfg = config(&pki, &format!("127.0.0.1:{port}"));
    cfg.management.admin_token = Some("admin-453".into());
    cfg.management.data_dir = Some(tmp.path().join("data").display().to_string());
    std::fs::create_dir_all(tmp.path().join("data")).unwrap();
    cfg.management.tls_admin_ca = Some(pki.p("forge-ca.crt").display().to_string());
    cfg.management.tls_admin_crl = Some(pki.p("forge.crl").display().to_string());
    cfg.management.tls_admin_subjects = vec!["stormcentral".into(), "system:node:server7".into()];
    cfg.validate().expect("the config validates");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state));
    wait_listening(port).await;
    let base = format!("https://127.0.0.1:{port}");
    let trust = serde_json::json!({
        "ca": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        "bootstrap_token": "abc.def"
    });

    // stormcentral by subject: an admin verb and the ordinary ones, no token.
    let sc = pki.client(Some("stormcentral"));
    let r = sc.put(format!("{base}/api/v1/forge/trust")).json(&trust).send().await.unwrap();
    assert_eq!(r.status(), 200, "admin by its CN: {}", r.text().await.unwrap_or_default());
    assert_eq!(sc.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 200);

    // Not listed, or a node's `system:` name even when listed: no admin verb.
    for who in ["someone", "node7"] {
        let c = pki.client(Some(who));
        assert_eq!(c.put(format!("{base}/api/v1/forge/trust")).json(&trust).send().await.unwrap().status(), 401, "{who}");
        assert_eq!(c.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 401, "{who}");
    }
    // Revoked by forge: nothing, though its CN is listed.
    let old = pki.client(Some("old-stormcentral"));
    assert_eq!(old.put(format!("{base}/api/v1/forge/trust")).json(&trust).send().await.unwrap().status(), 401);
    assert_eq!(old.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 401);
}

/// The first certificate of a PEM file, as DER.
fn pem_der(pem: &[u8]) -> Vec<u8> {
    rustls_pemfile::certs(&mut std::io::BufReader::new(pem)).next().unwrap().unwrap().as_ref().to_vec()
}

/// The configured files, each in `live/`, where nothing is yet.
fn config_on_live(pki: &Pki, live: &Path, port: u16, data: &Path) -> StormBlockConfig {
    let at = |f: &str| Some(live.join(f).display().to_string());
    let mut c = config(pki, &format!("127.0.0.1:{port}"));
    c.management.admin_token = Some("admin-483".into());
    c.management.data_dir = Some(data.display().to_string());
    c.management.tls_cert = at("server.crt");
    c.management.tls_key = at("server.key");
    c.management.tls_client_ca = at("node-ca.crt");
    c.management.tls_admin_ca = at("forge-ca.crt");
    c.management.tls_admin_crl = at("forge.crl");
    c.management.tls_admin_subjects = vec!["stormcentral".into()];
    c
}

/// A renamed copy: how a file appears, whole.
fn appear(pki: &Pki, live: &Path, f: &str) {
    let tmp = live.join(format!(".{f}.tmp"));
    std::fs::copy(pki.p(f), &tmp).unwrap();
    std::fs::rename(&tmp, live.join(f)).unwrap();
}

async fn eventually<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..150 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never: {what}");
}

/// A GET's status; a kept connection the server just ended counts as 0.
async fn status(c: &reqwest::Client, url: &str) -> u16 {
    c.get(url).send().await.map_or(0, |r| r.status().as_u16())
}

fn plain_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(10)).build().unwrap()
}

async fn missing_of(r: reqwest::Response) -> (String, Vec<String>) {
    let v: serde_json::Value = r.json().await.unwrap();
    let t = &v["tls"];
    (
        t["serving"].as_str().unwrap_or_default().to_string(),
        t["missing"].as_array().unwrap().iter().map(|k| k.as_str().unwrap().to_string()).collect(),
    )
}

/// #483, the node's first boot from its config through the real listener: every
/// file named and none there. The config validates, the API answers plain with
/// its credential checks on, and health names what is missing. Then each file
/// appears and is taken up with no restart: the pair turns the listener to TLS
/// and ends an open plain connection; a missing CRL fails closed; the pair going
/// away never turns it back to plain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_tls_file_is_taken_up_as_it_appears_and_a_missing_crl_fails_closed() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    // Its plain requests before the pair are counted (#525), on the
    // process's counter: not while a test is counting (#585).
    let _counting = plain_lock().await;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    forge_pki(&pki.dir);
    let live = tmp.path().join("live");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let port = free_port();
    let cfg = config_on_live(&pki, &live, port, &data);
    cfg.validate().expect("files not there yet are no reason to refuse the config");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state.clone()));
    wait_listening(port).await;
    let http = format!("http://127.0.0.1:{port}");
    let https = format!("https://127.0.0.1:{port}");
    let asker: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
    let url_scheme = || stormblock::mgmt::finder::answer_url(&state, asker).unwrap();

    // Nothing there: plain, and the token is still required.
    let plain = plain_client();
    let (serving, missing) = missing_of(plain.get(format!("{http}/api/v1/health")).send().await.unwrap()).await;
    assert_eq!(serving, "http");
    assert_eq!(missing, ["tls_cert", "tls_key", "tls_client_ca", "tls_admin_ca", "tls_admin_crl"]);
    assert_eq!(plain.get(format!("{http}/api/v1/volumes")).send().await.unwrap().status(), 401);
    let r = plain.get(format!("{http}/api/v1/volumes")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(url_scheme().starts_with("http://"), "{}", url_scheme());

    // Half a pair: still plain.
    appear(&pki, &live, "server.crt");
    eventually("the cert is seen", || async {
        let (_, m) = missing_of(plain.get(format!("{http}/api/v1/health")).send().await.unwrap()).await;
        !m.iter().any(|k| k == "tls_cert")
    })
    .await;
    assert_eq!(plain.get(format!("{http}/api/v1/health")).send().await.unwrap().status(), 200);

    // A plain connection held open, as a caller's keep-alive is.
    let mut held = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    held.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: n1\r\n\r\n").await.unwrap();
    let mut first = [0u8; 16];
    held.read_exact(&mut first).await.unwrap();
    assert!(first.starts_with(b"HTTP/1.1 200"));

    // The whole pair: HTTPS, the held connection ended, plain refused.
    appear(&pki, &live, "server.key");
    let anon = pki.client(None);
    eventually("the listener serves TLS", || async {
        anon.get(format!("{https}/api/v1/health")).send().await.is_ok()
    })
    .await;
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), held.read_to_end(&mut rest))
        .await
        .expect("the plain connection ends when the pair appears")
        .unwrap();
    assert!(plain_client().get(format!("{http}/api/v1/health")).send().await.is_err(), "no plain once TLS is up");
    let (serving, missing) = missing_of(anon.get(format!("{https}/api/v1/health")).send().await.unwrap()).await;
    assert_eq!(serving, "https");
    assert_eq!(missing, ["tls_client_ca", "tls_admin_ca", "tls_admin_crl"]);
    assert!(url_scheme().starts_with("https://"), "{}", url_scheme());

    // The node CA: its client certificate becomes a credential, for this very
    // client too, whose kept connection was asked for no certificate.
    let kubelet = pki.client(Some("kubelet"));
    let volumes = format!("{https}/api/v1/volumes");
    assert_eq!(kubelet.get(&volumes).send().await.unwrap().status(), 401);
    appear(&pki, &live, "node-ca.crt");
    eventually("a node-CA certificate is a credential", || async {
        status(&kubelet, &volumes).await == 200
    })
    .await;

    // Forge's CA with no CRL: fails closed, for admin and a forge node alike.
    let trust = serde_json::json!({
        "ca": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        "bootstrap_token": "abc.def"
    });
    appear(&pki, &live, "forge-ca.crt");
    eventually("forge's CA is seen", || async {
        // A changed trust file ends kept connections after their request:
        // one met at that moment is "not yet", never a failure.
        let Ok(r) = anon.get(format!("{https}/api/v1/health")).send().await else { return false };
        let (_, m) = missing_of(r).await;
        m == ["tls_admin_crl"]
    })
    .await;
    let manifest = format!("{https}/api/v1/releases/nosuch/manifest");
    let sc = pki.client(Some("stormcentral"));
    let node = pki.client(Some("server7"));
    assert_eq!(sc.get(&volumes).send().await.unwrap().status(), 401, "no CRL: not admin");
    assert_eq!(sc.put(format!("{https}/api/v1/forge/trust")).json(&trust).send().await.unwrap().status(), 401);
    assert_eq!(node.get(&manifest).send().await.unwrap().status(), 401, "no CRL: not a forge node");

    // The CRL: admin by certificate, a forge node's read, the revoked one not.
    appear(&pki, &live, "forge.crl");
    eventually("forge's certificate is admin", || async {
        sc.put(format!("{https}/api/v1/forge/trust"))
            .json(&trust)
            .send()
            .await
            .is_ok_and(|r| r.status() == 200)
    })
    .await;
    eventually("a forge node reads; there is no such release", || async {
        status(&node, &manifest).await == 404
    })
    .await;
    let old = pki.client(Some("old-stormcentral"));
    assert_eq!(old.get(&volumes).send().await.unwrap().status(), 401);
    assert!(missing_of(anon.get(format!("{https}/api/v1/health")).send().await.unwrap()).await.1.is_empty());

    // The CRL gone again: closed again. The pair gone: never plain again.
    std::fs::remove_file(live.join("forge.crl")).unwrap();
    std::fs::remove_file(live.join("server.crt")).unwrap();
    std::fs::remove_file(live.join("server.key")).unwrap();
    eventually("the files going is seen", || async {
        // The CRL going ends kept connections after their request (#379):
        // a request that meets that is "not yet".
        let Ok(r) = anon.get(format!("{https}/api/v1/health")).send().await else { return false };
        let (s, m) = missing_of(r).await;
        s == "https" && m == ["tls_cert", "tls_key", "tls_admin_crl"]
    })
    .await;
    eventually("the CRL gone: closed again, on the kept connection too", || async {
        status(&sc, &volumes).await == 401
    })
    .await;
    eventually("the node CA's certificate still works", || async {
        status(&kubelet, &volumes).await == 200
    })
    .await;
    assert!(plain_client().get(format!("{http}/api/v1/health")).send().await.is_err(), "the pair held is still served");
}

/// #483: "not there" is the only leniency. A file that is there and does not
/// parse refuses at start, whichever it is, pair or not; half a pair in the
/// config is still refused; and at run time a broken file is retried, with the
/// listener staying as it was until a good one arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tls_file_that_is_there_and_broken_is_still_an_error() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    // Its plain requests before the pair are counted (#525), on the
    // process's counter: not while a test is counting (#585).
    let _counting = plain_lock().await;
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let live = tmp.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    let files = TlsFiles {
        cert: live.join("server.crt"),
        key: live.join("server.key"),
        client_ca: Some(live.join("node-ca.crt")),
        admin_ca: Some(live.join("forge-ca.crt")),
        admin_crl: Some(live.join("forge.crl")),
        client_crl: Some(live.join("node.crl")),
        admin_names: Vec::new(),
        admin_subjects: Vec::new(),
    };
    Reloader::new(files.clone()).expect("nothing there: no error");
    for f in ["server.crt", "server.key", "node-ca.crt", "forge-ca.crt", "forge.crl", "node.crl"] {
        std::fs::write(live.join(f), b"not what it should be").unwrap();
        assert!(Reloader::new(files.clone()).is_err(), "{f} broken, the rest not there");
        std::fs::remove_file(live.join(f)).unwrap();
    }

    let mut c = StormBlockConfig::default();
    c.management.tls_cert = Some("/nonexistent/server.crt".into());
    assert!(c.validate().unwrap_err().to_string().contains("tls_cert requires tls_key"));

    // At run time: a broken pair leaves it plain, a good one turns it to TLS.
    let state = state_with(&tmp, config(&pki, "127.0.0.1:0")).await;
    let reloader = Arc::new(Reloader::with_interval(files, Duration::from_millis(50)).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = stormblock::mgmt::api::router(state);
    tokio::spawn(stormblock::mgmt::serve_tls(listener, router, reloader.clone()));
    wait_listening(port).await;
    let plain = plain_client();
    std::fs::write(live.join("server.crt"), b"half written").unwrap();
    std::fs::write(live.join("server.key"), b"half written").unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!reloader.serving_tls());
    assert_eq!(plain.get(format!("http://127.0.0.1:{port}/api/v1/health")).send().await.unwrap().status(), 200);
    appear(&pki, &live, "server.crt");
    appear(&pki, &live, "server.key");
    let anon = pki.client(None);
    eventually("the good pair is served", || async {
        anon.get(format!("https://127.0.0.1:{port}/api/v1/health")).send().await.is_ok()
    })
    .await;
    assert!(reloader.serving_tls());
}

/// The plain-request counter is process-wide (the metrics recorder is), and
/// every test in this binary shares it: the tests that count, and the tests
/// that make plain requests a listener counts (optional, or no pair yet), take
/// this lock; the counting ones count from what was there when they started
/// (#585).
async fn plain_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static L: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    L.lock().await
}

/// One caller + route's count, as `/metrics` serves it.
async fn plain_caller_count(pki: &Pki, base: &str, caller: &str, route: &str) -> u64 {
    let body = pki.client(None).get(format!("{base}/metrics")).bearer_auth(TOKEN).send().await.unwrap().text().await.unwrap();
    let line = format!("stormblock_mgmt_plain_requests_total{{caller=\"{caller}\",route=\"{route}\"}} ");
    body.lines().find_map(|l| l.strip_prefix(&line)).map(|v| v.parse::<u64>().unwrap()).unwrap_or(0)
}

async fn plain_count(pki: &Pki, base: &str, route: &str) -> u64 {
    let body = pki.client(None).get(format!("{base}/metrics")).bearer_auth(TOKEN).send().await.unwrap().text().await.unwrap();
    let want = format!("route=\"{route}\"");
    body.lines()
        .filter(|l| l.starts_with("stormblock_mgmt_plain_requests_total") && l.contains(&want))
        .map(|l| l.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
        .sum()
}

/// #525: with a pair and `tls_mode = "optional"`, one port answers the same
/// request over both; only the plain one is counted, once per request, by
/// caller and route; its first request from a caller and route is in the audit
/// log once. A plain connection carries no credential but a token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_optional_listener_answers_both_and_counts_only_the_plain_one() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    stormblock::mgmt::metrics::init_metrics();
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let port = free_port();
    let audit = tmp.path().join("audit.log");
    let mut cfg = config(&pki, &format!("127.0.0.1:{port}"));
    cfg.management.tls_mode = Some("optional".into());
    cfg.management.audit_log = Some(audit.display().to_string());
    cfg.validate().expect("the config validates");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state.clone()));
    wait_listening(port).await;
    let tls = format!("https://127.0.0.1:{port}");
    let plain = format!("http://127.0.0.1:{port}");

    // A caller saying nothing keeps nobody else waiting.
    let _silent = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();

    // Counted from here: the counter is the process's (#585).
    let _counting = plain_lock().await;
    let get0 = plain_count(&pki, &tls, "GET /api/v1/volumes").await;
    let post0 = plain_count(&pki, &tls, "POST /api/v1/volumes").await;
    let id0 = plain_count(&pki, &tls, "GET /api/v1/volumes/…").await;
    let caller0 = plain_caller_count(&pki, &tls, "127.0.0.1", "GET /api/v1/volumes").await;

    // The same request, both ways, the same answer.
    let over_tls = pki.client(None).get(format!("{tls}/api/v1/volumes")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(over_tls.status(), 200);
    let over_tls = over_tls.text().await.unwrap();
    assert_eq!(plain_count(&pki, &tls, "GET /api/v1/volumes").await, get0, "TLS is not counted");

    let client = reqwest::Client::new();
    let over_plain = client.get(format!("{plain}/api/v1/volumes")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(over_plain.status(), 200);
    assert_eq!(over_plain.text().await.unwrap(), over_tls);
    assert_eq!(plain_count(&pki, &tls, "GET /api/v1/volumes").await, get0 + 1, "the plain one is");

    // Each request, also on a connection kept; a refused one too (its token
    // would have crossed in the clear all the same).
    let r = client.get(format!("{plain}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 401, "plain changes nothing about who may call");
    assert_eq!(plain_count(&pki, &tls, "GET /api/v1/volumes").await, get0 + 2);

    // A body comes through the peek whole.
    let r = client
        .post(format!("{plain}/api/v1/volumes"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"name": "by-plain", "size": "4M"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "a plain create: {}", r.status());
    assert_eq!(plain_count(&pki, &tls, "POST /api/v1/volumes").await, post0 + 1);

    // No id in a route, and the caller by address alone.
    let _ = client.get(format!("{plain}/api/v1/volumes/some-name-525")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(plain_count(&pki, &tls, "GET /api/v1/volumes/…").await, id0 + 1);
    let body = pki.client(None).get(format!("{tls}/metrics")).bearer_auth(TOKEN).send().await.unwrap().text().await.unwrap();
    assert!(!body.contains("some-name-525"), "an id in a label");
    assert_eq!(plain_caller_count(&pki, &tls, "127.0.0.1", "GET /api/v1/volumes").await, caller0 + 2, "{body}");

    // One audit line per caller + route, however many requests.
    let mut lines = Vec::new();
    for _ in 0..100 {
        lines = std::fs::read_to_string(&audit).unwrap_or_default().lines().map(str::to_string).collect();
        if lines.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(lines.len(), 3, "{lines:?}");
    let first: serde_json::Value = lines.iter().map(|l| serde_json::from_str(l).unwrap()).find(|v: &serde_json::Value| v["method"] == "GET" && v["path"] == "/api/v1/volumes").unwrap();
    assert_eq!(first["who"], "127.0.0.1");
    assert_eq!(first["verb"], "plain-request");

    // A handed-out URL works for a caller who has not moved.
    assert_eq!(state.api_scheme(), "http");
    let health: serde_json::Value = client.get(format!("{plain}/api/v1/health")).send().await.unwrap().json().await.unwrap();
    assert_eq!(health["tls"]["serving"], "https");
    assert_eq!(health["tls"]["mode"], "optional");

    // A certificate still means what it meant, over TLS.
    let r = pki.client(Some("kubelet")).get(format!("{tls}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 200);
}

/// #525 with #483: `optional` with no pair yet is plain; when the pair appears
/// it is both, with no restart. Plain with no pair is counted too: a caller
/// that has moved fails its handshake then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_optional_listener_with_no_pair_yet_is_plain_then_both() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    stormblock::mgmt::metrics::init_metrics();
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let mut files = pki.files();
    files.cert = pki.p("later.crt");
    files.key = pki.p("later.key");
    let mut cfg = config(&pki, "127.0.0.1:0");
    cfg.management.tls_mode = Some("optional".into());
    let state = state_with(&tmp, cfg).await;
    let reloader = Arc::new(Reloader::with_interval(files, Duration::ZERO).unwrap().with_mode(true, None));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(stormblock::mgmt::serve_tls(listener, stormblock::mgmt::api::router(state), reloader));
    wait_listening(port).await;
    let tls = format!("https://127.0.0.1:{port}");
    let plain = format!("http://127.0.0.1:{port}");

    let _counting = plain_lock().await;
    // No pair yet: the count is read in plain too.
    let slabs0 = plain_count(&pki, &plain, "GET /api/v1/slabs").await;
    let r = reqwest::Client::new().get(format!("{plain}/api/v1/slabs")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), 200, "no pair yet: plain");
    assert!(pki.client(None).get(format!("{tls}/api/v1/health")).send().await.is_err(), "no pair yet: no TLS");

    std::fs::copy(pki.p("server.key"), pki.p("later.key")).unwrap();
    std::fs::copy(pki.p("server.crt"), pki.p("later.crt")).unwrap();
    let mut up = false;
    for _ in 0..100 {
        if pki.client(None).get(format!("{tls}/api/v1/health")).send().await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(up, "the pair was never taken up");

    let r = reqwest::Client::new().get(format!("{plain}/api/v1/slabs")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), 200, "a pair, and plain still answers");
    assert_eq!(plain_count(&pki, &tls, "GET /api/v1/slabs").await, slabs0 + 2, "both plain requests, either side of the pair");
}

/// #525: `required`, also when it is not written down, refuses plain once there
/// is a pair, and nothing is counted. An unknown mode is refused at validate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_listener_refuses_plain_and_counts_nothing() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    stormblock::mgmt::metrics::init_metrics();
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let port = free_port();
    let mut bad = config(&pki, &format!("127.0.0.1:{port}"));
    bad.management.tls_mode = Some("sometimes".into());
    assert!(bad.validate().unwrap_err().to_string().contains("tls_mode"));

    for mode in [None, Some("required")] {
        let port = free_port();
        let mut cfg = config(&pki, &format!("127.0.0.1:{port}"));
        cfg.management.tls_mode = mode.map(Into::into);
        cfg.validate().expect("the config validates");
        let state = state_with(&tmp, cfg).await;
        tokio::spawn(stormblock::mgmt::start_management_server(state.clone()));
        wait_listening(port).await;
        let tls = format!("https://127.0.0.1:{port}");

        let plain = reqwest::Client::new().get(format!("http://127.0.0.1:{port}/api/v1/arrays")).bearer_auth(TOKEN).send().await;
        assert!(plain.map(|r| !r.status().is_success()).unwrap_or(true), "plaintext answered under {mode:?}");
        assert_eq!(plain_count(&pki, &tls, "GET /api/v1/arrays").await, 0);
        assert_eq!(state.api_scheme(), "https");
        let health: serde_json::Value = pki.client(None).get(format!("{tls}/api/v1/health")).send().await.unwrap().json().await.unwrap();
        assert_eq!(health["tls"]["mode"], "required");
    }
}

/// #524: with TLS on the API, the boot port answers the boot verbs in plain,
/// with no credential, and a full claim works through it; anything else there
/// is 404 whatever is presented; the reply names the management API.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_boot_port_answers_the_boot_verbs_beside_a_tls_api() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    stormblock::mgmt::metrics::init_metrics();
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let (api, boot) = (free_port(), free_port());
    let mut cfg = config(&pki, &format!("127.0.0.1:{api}"));
    cfg.management.boot_listen = Some(format!("127.0.0.1:{boot}"));
    cfg.management.admin_token = Some("admin-524".into());
    cfg.validate().expect("the config validates");
    let mut same = cfg.clone();
    same.management.boot_listen = Some(format!("127.0.0.1:{api}"));
    assert!(same.validate().unwrap_err().to_string().contains("boot_listen"), "a port of its own");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state.clone()));
    wait_listening(api).await;
    wait_listening(boot).await;
    let tls = format!("https://127.0.0.1:{api}");
    let plain = format!("http://127.0.0.1:{boot}");
    let c = reqwest::Client::new();
    let admin = pki.client(None);
    let host = format!("{plain}/api/v1/synonyms/boothost/server8");

    // The API is TLS, and this port is not.
    assert!(c.get(format!("http://127.0.0.1:{api}/api/v1/health")).send().await.map(|r| !r.status().is_success()).unwrap_or(true));
    let health: serde_json::Value = c.get(format!("{plain}/api/v1/health")).send().await.unwrap().json().await.unwrap();
    assert_eq!(health["boot_listen"]["listening"], true, "{health}");
    assert_eq!(health["tls"]["serving"], "https");

    // A sealed image, assigned over TLS.
    let r: serde_json::Value = admin.post(format!("{tls}/api/v1/volumes")).bearer_auth(TOKEN)
        .json(&serde_json::json!({"name": "release", "size": "4M"})).send().await.unwrap().json().await.unwrap();
    let id = r["id"].as_str().expect("a volume id").to_string();
    let r = admin.post(format!("{tls}/api/v1/volumes/{id}/seal")).bearer_auth("admin-524").json(&serde_json::json!({"force": true})).send().await.unwrap();
    assert!(r.status().is_success(), "seal: {}", r.status());
    let r = admin.post(format!("{tls}/api/v1/synonyms")).bearer_auth(TOKEN)
        .json(&serde_json::json!({"namespace": "boothost", "name": "server8", "volume": id})).send().await.unwrap();
    assert!(r.status().is_success(), "synonym: {}", r.status());

    // Everything a machine asks, with nothing presented.
    let r = c.get(format!("{host}/intent")).send().await.unwrap();
    assert_eq!(r.status(), 200, "intent");
    let r = c.post(format!("{host}/claim")).json(&serde_json::json!({})).send().await.unwrap();
    assert_eq!(r.status(), 201, "claim");
    let claim: serde_json::Value = r.json().await.unwrap();
    let clone = claim["volume"]["id"].as_str().expect("a clone").to_string();
    assert_ne!(clone, id, "a clone, not the image");
    assert!(claim["host_secret"].is_string(), "{claim}");
    // The secret's verbs are not here: the reply says where they are.
    assert_eq!(claim["management_url"], format!("https://127.0.0.1:{api}"));

    let r = c.post(format!("{plain}/api/v1/synonyms/boothost/default/claim"))
        .json(&serde_json::json!({})).send().await.unwrap();
    assert_eq!(r.status(), 400, "the default claim is reached, and wants a MAC");
    let not_filtered = |b: &str| !b.contains("not on the boot port");
    // None pending is the handler's own answer: reached.
    let r = c.get(format!("{host}/command")).send().await.unwrap();
    assert!(not_filtered(&r.text().await.unwrap()), "command is on the list");
    let r = c.post(format!("{host}/command/done")).json(&serde_json::json!({"id": 1, "result": "ok"})).send().await.unwrap();
    assert!(not_filtered(&r.text().await.unwrap()), "command/done is on the list");
    let r = c.post(format!("{host}/installed")).json(&serde_json::json!({"volume": clone})).send().await.unwrap();
    assert!(not_filtered(&r.text().await.unwrap()), "installed is on the list");

    // Anything else: 404, the token making no difference.
    for path in ["/api/v1/volumes", "/metrics", "/api/v1/version", "/debug/stalls", "/api/v1/synonyms/boothost/server8", "/nothing"] {
        for token in [None, Some(TOKEN)] {
            let mut q = c.get(format!("{plain}{path}"));
            if let Some(t) = token {
                q = q.bearer_auth(t);
            }
            let r = q.send().await.unwrap();
            assert_eq!(r.status(), 404, "{path} with {token:?}");
            assert!(!not_filtered(&r.text().await.unwrap()), "{path}");
        }
    }
    let r = c.put(format!("{host}/intent")).bearer_auth(TOKEN).json(&serde_json::json!({"intent": "install"})).send().await.unwrap();
    assert_eq!(r.status(), 404, "setting an intent is not a machine's");
    let r = c.delete(format!("{plain}/api/v1/volumes/{clone}")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), 404, "a delete");
    let r = admin.get(format!("{tls}/api/v1/volumes/{clone}")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), 200, "and the clone is still there");

    // This port is not who is left on the API (#525).
    let body = admin.get(format!("{tls}/metrics")).bearer_auth(TOKEN).send().await.unwrap().text().await.unwrap();
    assert!(!body.contains("/api/v1/synonyms/…\"} "), "the boot port counted as plain on the API: {body}");

    // The finder sends a machine to this port.
    let url = stormblock::mgmt::finder::answer_url(&state, "127.0.0.1:1".parse().unwrap());
    let url = url.expect("an answer");
    assert!(url.starts_with("http://") && url.ends_with(&format!(":{boot}")), "{url}");
}

/// A stand-in apiserver that answers SubjectAccessReviews only: allowed
/// when the groups hold `stormcentral:forge` (stormcos binding
/// `storage-admin` to it), and keeps what it was asked. A TokenReview is a
/// 404: a certificate's identity is never a bearer.
async fn sar_apiserver(asked: Arc<std::sync::Mutex<Vec<serde_json::Value>>>) -> String {
    use axum::{routing::post, Json, Router};
    let app = Router::new().route(
        "/apis/authorization.k8s.io/v1/subjectaccessreviews",
        post(move |Json(b): Json<serde_json::Value>| {
            let a = asked.clone();
            async move {
                a.lock().unwrap().push(b.clone());
                let ok = b["spec"]["groups"].as_array().is_some_and(|g| g.iter().any(|x| x == "stormcentral:forge"))
                    && b["spec"]["resourceAttributes"]["group"] == "storage.storm.io";
                Json(serde_json::json!({ "status": { "allowed": ok, "reason": if ok { "storage-admin" } else { "no RBAC policy matched" } } }))
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

/// stormcentral's credential on a forge (#731, stormcentral#1676): a client
/// certificate from the node's own CA, `CN=stormcentral,
/// O=stormcentral:forge`. Its destructive call is reviewed with the node's
/// apiserver as that user and group (no TokenReview), so RBAC makes it
/// admin; a node-CA certificate RBAC does not allow stays at the node
/// token's tier (403 with the apiserver's reason). The audit log names who.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_ca_certificate_is_admin_when_rbac_allows_its_subject() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let d = pki.dir.clone();
    leaf_no_san(&d, "node-ca", "stormcentral", "/O=stormcentral:forge/CN=stormcentral");
    leaf_no_san(&d, "node-ca", "two-groups", "/O=a/O=b/CN=two-groups");
    let who = stormblock::mgmt::tls::kube_identity(&pem_der(&pki.read("stormcentral.crt"))).expect("an identity");
    assert_eq!(who.username, "stormcentral");
    assert_eq!(who.groups, vec!["stormcentral:forge", "system:authenticated"]);
    let two = stormblock::mgmt::tls::kube_identity(&pem_der(&pki.read("two-groups.crt"))).expect("an identity");
    assert_eq!(two.groups, vec!["a", "b", "system:authenticated"]);

    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let api = sar_apiserver(asked.clone()).await;
    let port = free_port();
    let mut cfg = config(&pki, &format!("127.0.0.1:{port}"));
    cfg.management.admin_token = Some("admin-731".into());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    cfg.management.data_dir = Some(data.display().to_string());
    cfg.management.kubernetes =
        Some(stormblock::mgmt::config::KubeAuthConfig { api_url: api, ..Default::default() });
    cfg.validate().expect("the config validates");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state));
    wait_listening(port).await;
    let base = format!("https://127.0.0.1:{port}");
    let slab = uuid::Uuid::new_v4();

    // stormcentral: past the admin gate (the slab is not there: 404).
    let sc = pki.client(Some("stormcentral"));
    let r = sc.delete(format!("{base}/api/v1/slabs/{slab}")).send().await.unwrap();
    assert_eq!(r.status(), 404, "admin by RBAC: {}", r.text().await.unwrap_or_default());
    assert_eq!(sc.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 200);
    {
        let a = asked.lock().unwrap();
        let spec = &a.last().expect("a review was asked")["spec"];
        assert_eq!(spec["user"], "stormcentral");
        assert_eq!(spec["groups"], serde_json::json!(["stormcentral:forge", "system:authenticated"]));
        assert_eq!(spec["resourceAttributes"]["resource"], "slabs");
        assert!(spec.get("uid").is_none(), "no uid: {spec}");
    }

    // A node-CA certificate RBAC does not allow: the node token's tier.
    let kubelet = pki.client(Some("kubelet"));
    let r = kubelet.delete(format!("{base}/api/v1/slabs/{slab}")).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let body = r.text().await.unwrap();
    assert!(body.contains("kubelet may not") && body.contains("no RBAC policy matched"), "{body}");
    assert_eq!(kubelet.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status(), 200);

    let log = std::fs::read_to_string(data.join("audit.log")).unwrap_or_default();
    let recs: Vec<serde_json::Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(
        recs.iter().any(|r| r["decision"] == "allowed"
            && r["who"].as_str().is_some_and(|w| w.starts_with("client-cert-kubernetes:stormcentral:sha256:"))),
        "{log}"
    );
    assert!(
        recs.iter().any(|r| r["decision"] == "refused"
            && r["who"].as_str().is_some_and(|w| w.starts_with("client-cert-kubernetes:kubelet:"))),
        "{log}"
    );
}

/// The node CA's own `openssl ca` set-up (#772): its index, its CRL number
/// and serial, and `node.crl`, empty at first. `expired.crt` is a named client
/// whose validity ended in 2020.
fn node_ca_issuing(d: &Path) {
    std::fs::write(d.join("node-index.txt"), "").unwrap();
    std::fs::write(d.join("node-crlnumber"), "2000\n").unwrap();
    std::fs::write(d.join("node-serial"), "7720\n").unwrap();
    std::fs::write(
        d.join("node-ca.cnf"),
        "[ ca ]\ndefault_ca = d\n[ d ]\ndir = .\ndatabase = node-index.txt\ncrlnumber = node-crlnumber\n\
         serial = node-serial\nnew_certs_dir = .\nunique_subject = no\npolicy = p\n\
         default_md = sha256\ndefault_crl_days = 30\ncertificate = node-ca.crt\nprivate_key = node-ca.key\n\
         [ p ]\ncommonName = supplied\norganizationName = optional\n",
    )
    .unwrap();
    openssl(d, &["ca", "-config", "node-ca.cnf", "-gencrl", "-out", "node.crl"]);
    openssl(
        d,
        &[
            "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout", "expired.key",
            "-out", "expired.csr", "-subj", "/O=stormcentral:forge-client:read/CN=forge-client:expired",
        ],
    );
    std::fs::write(d.join("expired.ext"), "basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\n").unwrap();
    openssl(
        d,
        &[
            "ca", "-batch", "-config", "node-ca.cnf", "-preserveDN", "-notext", "-in", "expired.csr", "-out",
            "expired.crt", "-startdate", "20200101000000Z", "-enddate", "20200102000000Z", "-extfile", "expired.ext",
        ],
    );
}

/// The node's apiserver as stormcos binds named clients (stormcos#1709):
/// `<scope>` on `storage.storm.io/forge-clients` for group
/// `stormcentral:forge-client:<scope>`, and nothing else. Keeps what it was
/// asked.
async fn scope_apiserver(asked: Arc<std::sync::Mutex<Vec<serde_json::Value>>>) -> String {
    use axum::{routing::post, Json, Router};
    let app = Router::new().route(
        "/apis/authorization.k8s.io/v1/subjectaccessreviews",
        post(move |Json(b): Json<serde_json::Value>| {
            let a = asked.clone();
            async move {
                a.lock().unwrap().push(b.clone());
                let ra = &b["spec"]["resourceAttributes"];
                let verb = ra["verb"].as_str().unwrap_or("");
                let want = format!("stormcentral:forge-client:{verb}");
                let ok = ra["group"] == "storage.storm.io"
                    && ra["resource"] == "forge-clients"
                    && b["spec"]["groups"].as_array().is_some_and(|g| g.iter().any(|x| x.as_str() == Some(want.as_str())));
                Json(serde_json::json!({ "status": { "allowed": ok, "reason": if ok { "stormcos:forge-client" } else { "no RBAC policy matched" } } }))
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

/// What `classify` makes of a PEM certificate file, for these files.
fn classified(files: &TlsFiles, pem: &[u8]) -> Option<stormblock::mgmt::tls::ClientCert> {
    let chain = vec![rustls::pki_types::CertificateDer::from(pem_der(pem))];
    stormblock::mgmt::tls::classifier(files).unwrap().classify(&chain)
}

/// #772 (stormcentral#1996, stormcos#1709): a named forge client certificate
/// (`CN=forge-client:<name>`, one O a scope) reaches its scopes' calls and
/// nothing else, each reviewed for `<scope> storage.storm.io/forge-clients`;
/// the node CA's CRL, re-read with no restart, makes a revoked one a 401
/// while another stays; an expired one gets no answer; its last use is read
/// back by serial with no certificate material. The node CA's other
/// certificates keep the node token's tier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_forge_client_reaches_its_scopes_only_until_revoked() {
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let d = pki.dir.clone();
    let scopes = "/O=stormcentral:forge-client:read/O=stormcentral:forge-client:map/O=stormcentral:forge-client:seal";
    leaf_no_san(&d, "node-ca", "tool", &format!("{scopes}/CN=forge-client:drive-tool"));
    leaf_no_san(&d, "node-ca", "reader", "/O=stormcentral:forge-client:read/CN=forge-client:ktest");
    leaf_no_san(&d, "node-ca", "stormcentral", "/O=stormcentral:forge/CN=stormcentral");
    node_ca_issuing(&d);

    // What the certificate says, before any request.
    let mut files = pki.files();
    let tool_pem = pki.read("tool.crt");
    let n = classified(&files, &tool_pem).expect("verified").named.expect("a named client");
    assert_eq!(n.name, "forge-client:drive-tool");
    assert_eq!(n.scopes, vec!["read", "map", "seal"]);
    assert_eq!(n.refused, Some("no-crl"), "no CRL configured: never a credential");
    assert!(!n.serial.is_empty() && n.not_after.is_some_and(|t| t > 1_700_000_000), "{n:?}");
    let k = classified(&files, &pki.read("kubelet.crt")).expect("verified");
    assert!(k.node && k.named.is_none(), "an unnamed node-CA certificate keeps its tier: {k:?}");
    files.client_crl = Some(d.join("not-yet.crl"));
    let n = classified(&files, &tool_pem).unwrap().named.unwrap();
    assert_eq!(n.refused, Some("crl-missing"));
    assert!(classified(&files, &pki.read("kubelet.crt")).unwrap().node, "the others as before meanwhile");
    files.client_crl = Some(d.join("node.crl"));
    assert_eq!(classified(&files, &tool_pem).unwrap().named.unwrap().refused, None);
    let sc = classified(&files, &pki.read("stormcentral.crt")).unwrap();
    assert!(sc.node && sc.named.is_none() && sc.kube.is_some(), "stormcentral's own enrolment unchanged: {sc:?}");

    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let api = scope_apiserver(asked.clone()).await;
    let port = free_port();
    let mut cfg = config(&pki, &format!("127.0.0.1:{port}"));
    cfg.management.admin_token = Some("admin-772".into());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    cfg.management.data_dir = Some(data.display().to_string());
    let live_crl = tmp.path().join("root.crl");
    std::fs::copy(d.join("node.crl"), &live_crl).unwrap();
    cfg.management.tls_client_crl = Some(live_crl.display().to_string());
    cfg.management.kubernetes =
        Some(stormblock::mgmt::config::KubeAuthConfig { api_url: api, ..Default::default() });
    cfg.validate().expect("the config validates");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state));
    wait_listening(port).await;
    let base = format!("https://127.0.0.1:{port}");
    // A named client fails closed until the revocation list is read (#773):
    // this apiserver has no such ConfigMap, a good read of an empty list.
    wait_revocation_known(&pki, &base).await;

    // read: the list.
    let tool = pki.client(Some("tool"));
    let r = tool.get(format!("{base}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 200, "read: {}", r.text().await.unwrap_or_default());
    {
        let a = asked.lock().unwrap();
        let spec = &a.last().expect("a review was asked")["spec"];
        assert_eq!(spec["user"], "forge-client:drive-tool");
        assert_eq!(spec["resourceAttributes"]["resource"], "forge-clients");
        assert_eq!(spec["resourceAttributes"]["verb"], "read");
    }
    // map: create, then attach (whatever the attach itself answers here, the
    // scope let it through).
    let r = tool.post(format!("{base}/api/v1/volumes")).json(&serde_json::json!({"name": "tool-disk", "size": "4M"})).send().await.unwrap();
    assert!(r.status().is_success(), "map: create: {}", r.status());
    let v: serde_json::Value = r.json().await.unwrap();
    let id = v["id"].as_str().expect("a volume id").to_string();
    let r = tool.post(format!("{base}/api/v1/volumes/{id}/attach")).json(&serde_json::json!({})).send().await.unwrap();
    assert!(!matches!(r.status().as_u16(), 401 | 403), "map: attach refused: {}", r.text().await.unwrap_or_default());
    let _ = tool.delete(format!("{base}/api/v1/volumes/{id}/attach")).send().await.unwrap();
    // seal: destructive for the node token, the seal scope's here.
    let r = tool.post(format!("{base}/api/v1/volumes/{id}/seal")).json(&serde_json::json!({"force": true})).send().await.unwrap();
    assert!(r.status().is_success(), "seal: {} {}", r.status(), r.text().await.unwrap_or_default());
    assert_eq!(asked.lock().unwrap().last().unwrap()["spec"]["resourceAttributes"]["verb"], "seal");

    // Outside every scope: an ordinary verb, a destructive one, another
    // surface, the record itself. Refused before any review.
    let before = asked.lock().unwrap().len();
    for (what, r) in [
        ("GET /api/v1/drives", tool.get(format!("{base}/api/v1/drives")).send().await.unwrap()),
        ("PATCH resize", tool.patch(format!("{base}/api/v1/volumes/{id}/resize")).json(&serde_json::json!({"size": "8M"})).send().await.unwrap()),
        ("DELETE volume", tool.delete(format!("{base}/api/v1/volumes/{id}")).send().await.unwrap()),
        ("DELETE seal", tool.delete(format!("{base}/api/v1/volumes/{id}/seal")).send().await.unwrap()),
        ("GET /v1/volumes", tool.get(format!("{base}/v1/volumes")).send().await.unwrap()),
        ("GET forge-clients", tool.get(format!("{base}/api/v1/forge-clients")).send().await.unwrap()),
    ] {
        assert_eq!(r.status(), 403, "{what}");
        let body = r.text().await.unwrap();
        assert!(body.contains("in none of them"), "{what}: {body}");
    }
    assert_eq!(asked.lock().unwrap().len(), before, "no review for what no scope covers");
    // Health stays open to it.
    assert_eq!(tool.get(format!("{base}/api/v1/health")).send().await.unwrap().status(), 200);

    // A read-only client: reads, and its map is the review's refusal.
    let reader = pki.client(Some("reader"));
    assert_eq!(reader.get(format!("{base}/api/v1/volumes/{id}")).send().await.unwrap().status(), 200);
    let r = reader.post(format!("{base}/api/v1/volumes")).json(&serde_json::json!({"name": "nope", "size": "4M"})).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let body = r.text().await.unwrap();
    assert!(body.contains("may not map") && body.contains("no RBAC policy matched"), "{body}");

    // The node CA's other certificates: the node token's tier, as before.
    let kubelet = pki.client(Some("kubelet"));
    assert_eq!(kubelet.get(format!("{base}/api/v1/drives")).send().await.unwrap().status(), 200);

    // Expired: no answer at all, as for any certificate past its date.
    let e = pki.client(Some("expired")).get(format!("{base}/api/v1/volumes")).send().await;
    assert!(e.is_err(), "an expired certificate got an answer: {:?}", e.map(|r| r.status()));

    // Revoked: the node CA's CRL changes, no restart; the next connection is
    // a 401 for ktest while drive-tool and the kubelet carry on.
    openssl(&d, &["ca", "-config", "node-ca.cnf", "-revoke", "reader.crt"]);
    openssl(&d, &["ca", "-config", "node-ca.cnf", "-gencrl", "-out", "node.crl"]);
    let tmp_crl = tmp.path().join(".root.crl.tmp");
    std::fs::copy(d.join("node.crl"), &tmp_crl).unwrap();
    std::fs::rename(&tmp_crl, &live_crl).unwrap();
    let url = format!("{base}/api/v1/volumes");
    eventually("the revoked named client is a 401", || {
        let (c, u) = (pki.client(Some("reader")), url.clone());
        async move { status(&c, &u).await == 401 }
    })
    .await;
    let r = pki.client(Some("reader")).get(&url).send().await.unwrap();
    assert!(r.text().await.unwrap().contains("revoked"));
    assert_eq!(status(&pki.client(Some("tool")), &url).await, 200, "another named client stays");
    assert_eq!(status(&pki.client(Some("kubelet")), &url).await, 200, "and the node CA's others");

    // Last used, by serial, for stormcentral's Credentials page.
    let r = kubelet.get(format!("{base}/api/v1/forge-clients")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    assert!(!text.contains("BEGIN"), "no certificate material: {text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let items = v["items"].as_array().unwrap();
    let tool_rec = items.iter().find(|i| i["name"] == "forge-client:drive-tool").expect("drive-tool seen");
    assert!(tool_rec["last_used_at"].as_u64().unwrap() > 0 && tool_rec["last_allowed_at"].as_u64().is_some(), "{tool_rec}");
    assert!(tool_rec["refused"].as_u64().unwrap() >= 6, "{tool_rec}");
    assert_eq!(tool_rec["scopes"], serde_json::json!(["read", "map", "seal"]));
    assert_eq!(tool_rec["expired"], false);
    let serial = tool_rec["serial"].as_str().unwrap();
    let serial_der = stormblock::mgmt::tls::serial_hex(&pem_der(&tool_pem)).unwrap();
    assert_eq!(serial, serial_der);
    let ktest = items.iter().find(|i| i["name"] == "forge-client:ktest").expect("ktest seen");
    assert!(ktest["revoked_seen_at"].as_u64().is_some(), "{ktest}");
    assert_eq!(ktest["last_decision"], "revoked");
    let r = kubelet.get(format!("{base}/api/v1/forge-clients/drive-tool")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(kubelet.get(format!("{base}/api/v1/forge-clients/nobody")).send().await.unwrap().status(), 404);
    assert!(std::fs::read_to_string(data.join("forge-clients.json")).unwrap().contains("forge-client:ktest"));

    // The audit log names it, its seal allowed and its refusals.
    let log = std::fs::read_to_string(data.join("audit.log")).unwrap_or_default();
    let recs: Vec<serde_json::Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(
        recs.iter().any(|r| r["decision"] == "allowed" && r["verb"] == "seal"
            && r["who"].as_str().is_some_and(|w| w.starts_with("forge-client:drive-tool:sha256:"))),
        "{log}"
    );
    assert!(recs.iter().any(|r| r["decision"] == "refused" && r["verb"] == "none"), "{log}");
}

/// Until health says the live revocation list has been read (#773).
async fn wait_revocation_known(pki: &Pki, base: &str) {
    let anon = pki.client(None);
    for _ in 0..200 {
        let h: serde_json::Value = anon.get(format!("{base}/api/v1/health")).send().await.unwrap().json().await.unwrap();
        if h["revoked_clients"]["known"] == true {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the revocation list was never read");
}

/// An apiserver serving `storm-block/stormblock-revoked-clients` from
/// `data` (`None`: the ConfigMap does not exist, a 404), or answering 503
/// while `down`.
async fn revocation_apiserver(
    data: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
    down: Arc<std::sync::atomic::AtomicBool>,
) -> String {
    use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::get, Json, Router};
    type S = (Arc<std::sync::Mutex<Option<serde_json::Value>>>, Arc<std::sync::atomic::AtomicBool>);
    let app = Router::new()
        .route(
            "/api/v1/namespaces/storm-block/configmaps/stormblock-revoked-clients",
            get(|State((data, down)): State<S>| async move {
                if down.load(std::sync::atomic::Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"message": "down"}))).into_response();
                }
                match data.lock().unwrap().clone() {
                    Some(d) => Json(serde_json::json!({"kind": "ConfigMap", "data": d})).into_response(),
                    None => (StatusCode::NOT_FOUND, Json(serde_json::json!({"message": "not found"}))).into_response(),
                }
            }),
        )
        // A named client's scope review (#772): allowed, as stormcos's RBAC
        // would for a credential's scope.
        .route(
            "/apis/authorization.k8s.io/v1/subjectaccessreviews",
            axum::routing::post(|| async { Json(serde_json::json!({"status": {"allowed": true, "reason": "test"}})) }),
        )
        .with_state((data, down));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

/// #773 (stormcentral#1996): a stormcentral credential (`CN=sc-cred-<name>`,
/// `O=stormcentral:credential`, from the node CA; a named client since #772,
/// so reviewed, and with the node CA's CRL held as on stormcos) reads until
/// its SHA-256 is on the live list; then 401, while another credential and
/// the node's own certificate stay. The CRL cannot list it: the apiserver's
/// signer issued it. Taken off the list, it
/// reads again. The list unreadable for long: a credential is refused, the
/// node's own certificates are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_on_the_live_revocation_list_is_refused() {
    use sha2::Digest;
    if !have_openssl() {
        eprintln!("SKIP: needs the openssl CLI to make the certificates");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let pki = Pki::new(&tmp);
    let d = pki.dir.clone();
    leaf_no_san(&d, "node-ca", "cred", "/O=stormcentral:credential/CN=sc-cred-drive-tool");
    leaf_no_san(&d, "node-ca", "cred2", "/O=stormcentral:credential/CN=sc-cred-ktest");
    node_ca_issuing(&d);
    let der = rustls_pemfile::certs(&mut &pki.read("cred.crt")[..]).next().unwrap().unwrap();
    let sha: String = sha2::Sha256::digest(der.as_ref()).iter().map(|b| format!("{b:02x}")).collect();

    let data = Arc::new(std::sync::Mutex::new(None));
    let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let api = revocation_apiserver(data.clone(), down.clone()).await;
    let port = free_port();
    let mut cfg = config(&pki, &format!("127.0.0.1:{port}"));
    cfg.management.tls_client_crl = Some(d.join("node.crl").display().to_string());
    cfg.management.kubernetes =
        Some(stormblock::mgmt::config::KubeAuthConfig { api_url: api, ..Default::default() });
    cfg.validate().expect("the config validates");
    let state = state_with(&tmp, cfg).await;
    tokio::spawn(stormblock::mgmt::start_management_server(state.clone()));
    wait_listening(port).await;
    let base = format!("https://127.0.0.1:{port}");
    wait_revocation_known(&pki, &base).await;

    let (cred, cred2, kubelet) = (pki.client(Some("cred")), pki.client(Some("cred2")), pki.client(Some("kubelet")));
    let status = |c: &reqwest::Client| {
        let (c, base) = (c.clone(), base.clone());
        async move { c.get(format!("{base}/api/v1/volumes")).send().await.unwrap().status().as_u16() }
    };
    assert_eq!(status(&cred).await, 200, "no ConfigMap: nothing revoked");

    // Revoked: on the list by its digest. The same connection pool's next
    // request is refused; the others are not.
    *data.lock().unwrap() = Some(serde_json::json!({ sha.clone(): "drive-tool, revoked by the owner" }));
    stormblock::mgmt::revoked_clients::refresh_once(&state).await;
    let r = cred.get(format!("{base}/api/v1/volumes")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let body = r.text().await.unwrap_or_default();
    assert!(body.contains("revoked") && body.contains("storm-block/stormblock-revoked-clients"), "{body}");
    assert_eq!(status(&cred2).await, 200, "another credential stays");
    assert_eq!(status(&kubelet).await, 200, "the node's own certificate stays");
    // A bearer beside it is judged by itself.
    let r = cred.get(format!("{base}/api/v1/volumes")).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), 200, "the token works whatever certificate comes with it");
    let h: serde_json::Value = pki.client(None).get(format!("{base}/api/v1/health")).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["revoked_clients"]["listed"], 1, "{}", h["revoked_clients"]);

    // Taken off the list: a credential again.
    *data.lock().unwrap() = Some(serde_json::json!({}));
    stormblock::mgmt::revoked_clients::refresh_once(&state).await;
    assert_eq!(status(&cred).await, 200);

    // The list unreadable past its trust: credentials refused, the node's
    // own certificate taken.
    down.store(true, std::sync::atomic::Ordering::SeqCst);
    state.revoked_clients.take(Err("down".into()), std::time::Instant::now());
    let stale = std::time::Instant::now() + stormblock::mgmt::revoked_clients::KNOWN_FOR + Duration::from_secs(1);
    assert!(matches!(
        state.revoked_clients.verdict(&sha, true, stale),
        stormblock::mgmt::revoked_clients::Verdict::Unknown(_)
    ));
    assert_eq!(state.revoked_clients.verdict(&sha, false, stale), stormblock::mgmt::revoked_clients::Verdict::Clear);
}

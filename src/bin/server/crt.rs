use anyhow::{Context, Result, bail};
use std::io::Write;
use tempfile::{NamedTempFile, TempDir};

/// Number of days the certificates of deployed services are valid
pub const SERVICE_CRT_DAYS: u32 = 999;

/// Remove the BEGIN and END lines
pub fn strip(crt: &str) -> &str {
    let mut ans = crt;
    while let Some((head, rem)) = ans.split_once('\n') {
        if head.starts_with("-----") && head.ends_with("-----") {
            ans = rem;
        } else {
            break;
        }
    }
    while let Some((rem, tail)) = ans.rsplit_once("\n") {
        if tail.is_empty() || (tail.starts_with("-----") && tail.ends_with("-----")) {
            ans = rem;
        } else {
            break;
        }
    }
    ans
}

/// Validate that `pem` is exactly one parsable PEM certificate, and return it as
/// re-encoded by openssl. A malformed certificate must be rejected here, since it
/// makes clients reject the whole CA bundle it is appended to.
pub async fn normalize_single_cert(pem: &str) -> Result<String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let pem = pem.replace("\r\n", "\n");
    let pem = pem.trim();
    if !pem.starts_with(BEGIN) || !pem.ends_with(END) {
        bail!("Expected a PEM encoded certificate");
    }
    if pem.matches(BEGIN).count() != 1 {
        bail!("Expected exactly one certificate");
    }
    let mut t1 = NamedTempFile::new()?;
    writeln!(&mut t1, "{pem}")?;
    let res = tokio::process::Command::new("openssl")
        .args(["x509", "-in"])
        .arg(t1.path())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!(
            "openssl exited with code {} in normalize_single_cert: {}",
            res.status,
            String::from_utf8_lossy(&res.stderr)
        );
    }
    Ok(String::from_utf8(res.stdout)?)
}

pub async fn generate_key() -> Result<String> {
    let res = tokio::process::Command::new("openssl")
        .args([
            "ecparam",
            "-name",
            "secp384r1",
            "-genkey",
            "-noout",
            "-out",
            "-",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!("openssl exited with code {} in generate_key", res.status);
    }
    Ok(String::from_utf8(res.stdout)?)
}

pub async fn generate_ca_crt(key: &str) -> Result<String> {
    let mut t1 = NamedTempFile::new()?;
    t1.write_all(
        "[req]\nprompt = no\ndistinguished_name = distinguished_name\nx509_extensions = v3_ca\n[distinguished_name]\nC=US\n[v3_ca]\nbasicConstraints = critical, CA:TRUE\nkeyUsage = critical, keyCertSign, cRLSign\nsubjectKeyIdentifier = hash\n"
            .as_bytes(),
    )?;

    let mut t2 = NamedTempFile::new()?;
    t2.write_all(key.as_bytes())?;

    let res = tokio::process::Command::new("openssl")
        .args(["req", "-x509", "-new", "-nodes", "-key"])
        .arg(t2.path())
        .args(digest_arg(key).await?)
        .args(["-days", "9999", "-out", "-", "-config"])
        .arg(t1.path())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!("openssl exited with code {} in generate_ca_crt", res.status);
    }
    Ok(String::from_utf8(res.stdout)?)
}

pub async fn generate_srs(key: &str, cn: &str) -> Result<String> {
    let mut t1 = NamedTempFile::new()?;
    write!(
        &mut t1,
        "[req]\nprompt = no\ndistinguished_name = distinguished_name\n[distinguished_name]\nCN={cn}\n"
    )?;
    let mut t2 = NamedTempFile::new()?;
    t2.write_all(key.as_bytes())?;
    let res = tokio::process::Command::new("openssl")
        .args(["req", "-new", "-key"])
        .arg(t2.path())
        .args(["-out", "-", "-config"])
        .arg(t1.path())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!("openssl exited with code {} in generate_srs", res.status);
    }
    Ok(String::from_utf8(res.stdout)?)
}

/// Sign `srs` with the CA. The certificate identity `name` (also the CN of the
/// CSR) is repeated as a dNSName SAN, so verifiers can move from the CN to the SAN.
pub async fn generate_crt(
    ca_key: &str,
    ca_crt: &str,
    srs: &str,
    name: &str,
    subcerts: &[String],
    timeout_days: u32,
) -> Result<String> {
    generate_crt_inner(ca_key, ca_crt, srs, Some(name), subcerts, &[], timeout_days).await
}

pub async fn generate_crt_san(
    ca_key: &str,
    ca_crt: &str,
    srs: &str,
    subcerts: &[String],
    sans: &[String],
    timeout_days: u32,
) -> Result<String> {
    generate_crt_inner(ca_key, ca_crt, srs, None, subcerts, sans, timeout_days).await
}

/// Is the name valid as a dNSName. Strict TLS libraries such as rustls ignore those that are
/// not. The valid ones can also be written to an openssl config file without escaping
fn is_dns_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

/// The digest argument for openssl when signing with `key`. The default is SHA-256 for
/// all curves, which is weaker than the larger ones.
async fn digest_arg(key: &str) -> Result<Option<&'static str>> {
    let mut t1 = NamedTempFile::new()?;
    t1.write_all(key.as_bytes())?;
    let res = tokio::process::Command::new("openssl")
        .args(["pkey", "-noout", "-text_pub", "-in"])
        .arg(t1.path())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!(
            "openssl exited with code {} in digest_arg: {}",
            res.status,
            String::from_utf8_lossy(&res.stderr)
        );
    }
    let text = String::from_utf8_lossy(&res.stdout);
    Ok(if text.contains("NIST CURVE: P-384") {
        Some("-sha384")
    } else if text.contains("NIST CURVE: P-521") {
        Some("-sha512")
    } else {
        None
    })
}

async fn generate_crt_inner(
    ca_key: &str,
    ca_crt: &str,
    srs: &str,
    identity: Option<&str>,
    subcerts: &[String],
    sans: &[String],
    timeout_days: u32,
) -> Result<String> {
    let identity = identity.filter(|v| {
        let ok = is_dns_name(v);
        if !ok {
            log::warn!("Not adding SAN for certificate name {v:?}, it is not a valid DNS name");
        }
        ok
    });
    let mut t1 = NamedTempFile::new()?;
    let mut t2 = NamedTempFile::new()?;
    let mut t3 = NamedTempFile::new()?;
    let mut t4 = NamedTempFile::new()?;
    t1.write_all(srs.as_bytes())?;
    t2.write_all(ca_crt.as_bytes())?;
    t4.write_all(ca_key.as_bytes())?;

    let mut cmd = tokio::process::Command::new("openssl");
    cmd.arg("x509");
    cmd.arg("-req");
    if let Some(digest) = digest_arg(ca_key).await? {
        cmd.arg(digest);
    }
    cmd.arg("-days");
    cmd.arg(timeout_days.to_string());
    cmd.arg("-in");
    cmd.arg(t1.path());
    cmd.arg("-CA");
    cmd.arg(t2.path());
    cmd.arg("-CAkey");
    cmd.arg(t4.path());
    // The default serial file is derived from the CA path by replacing its extension,
    // which for our temp files is a shared /tmp/.srl that concurrent calls race on
    let serial_dir = TempDir::new()?;
    cmd.arg("-CAcreateserial");
    cmd.arg("-CAserial");
    cmd.arg(serial_dir.path().join("ca.srl"));
    cmd.arg("-out");
    cmd.arg("-");
    if !subcerts.is_empty() {
        write!(&mut t3, "basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign, digitalSignature, nonRepudiation, keyEncipherment, keyAgreement
subjectKeyIdentifier = hash
nameConstraints = critical")?;
        for v in subcerts {
            write!(&mut t3, ", permitted;DNS:{v}")?;
        }
        writeln!(&mut t3)?;
        if let Some(identity) = identity {
            write!(
                &mut t3,
                "subjectAltName = @sadmin_san\n\n[sadmin_san]\nDNS.1 = {identity}\n"
            )?;
        }
        cmd.arg("-extfile");
        cmd.arg(t3.path());
    } else if !sans.is_empty() {
        write!(
            &mut t3,
            "basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment, keyAgreement
extendedKeyUsage = serverAuth, clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid, issuer
subjectAltName = "
        )?;
        for (i, v) in sans.iter().enumerate() {
            if i != 0 {
                write!(&mut t3, ", ")?;
            }
            write!(&mut t3, "DNS:{v}")?;
        }
        cmd.arg("-extfile");
        cmd.arg(t3.path());
    } else if let Some(identity) = identity {
        write!(
            &mut t3,
            "subjectAltName = @sadmin_san\n\n[sadmin_san]\nDNS.1 = {identity}\n"
        )?;
        cmd.arg("-extfile");
        cmd.arg(t3.path());
    }
    let res = cmd
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!(
            "openssl exited with code {} in generate_crt:{}{}",
            res.status,
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
    }
    Ok(String::from_utf8(res.stdout)?)
}

/// Check that `crt` was issued by the root `ca_crt`, possibly through `intermediates`
async fn verify_chain(
    ca_crt: &str,
    intermediates: &[&str],
    crt: &str,
    purpose: &str,
) -> Result<()> {
    let mut t1 = NamedTempFile::new()?;
    let mut t2 = NamedTempFile::new()?;
    let mut t3 = NamedTempFile::new()?;
    t1.write_all(ca_crt.as_bytes())?;
    for v in intermediates {
        writeln!(&mut t2, "{}", v.trim_end())?;
    }
    t3.write_all(crt.as_bytes())?;
    let mut cmd = tokio::process::Command::new("openssl");
    cmd.args(["verify", "-purpose", purpose, "-CAfile"]);
    cmd.arg(t1.path());
    if !intermediates.is_empty() {
        cmd.arg("-untrusted");
        cmd.arg(t2.path());
    }
    let res = cmd
        .arg(t3.path())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!(
            "openssl exited with code {} in verify_chain: {}{}",
            res.status,
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
    }
    Ok(())
}

/// Does the certificate expire within `days` days
async fn expires_within(crt: &str, days: u32) -> Result<bool> {
    let mut t1 = NamedTempFile::new()?;
    t1.write_all(crt.as_bytes())?;
    let status = tokio::process::Command::new("openssl")
        .args(["x509", "-noout", "-checkend"])
        .arg((u64::from(days) * 24 * 60 * 60).to_string())
        .arg("-in")
        .arg(t1.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .await?;
    Ok(!status.success())
}

/// Check that a signing certificate is allowed to issue certificates, including those of
/// services with ssl_subcert, which are CAs themselves
async fn check_can_issue(crt: &str) -> Result<()> {
    let mut t1 = NamedTempFile::new()?;
    t1.write_all(crt.as_bytes())?;
    let res = tokio::process::Command::new("openssl")
        .args(["x509", "-noout", "-purpose", "-ext", "basicConstraints"])
        .arg("-in")
        .arg(t1.path())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;
    if !res.status.success() {
        bail!(
            "openssl exited with code {} in check_can_issue: {}",
            res.status,
            String::from_utf8_lossy(&res.stderr)
        );
    }
    let text = String::from_utf8_lossy(&res.stdout);
    if !text.lines().any(|v| v.trim() == "SSL server CA : Yes") {
        bail!("It is not a CA certificate");
    }
    if text.lines().any(|v| v.trim().ends_with("pathlen:0")) {
        bail!("Its pathlen of 0 does not allow services with ssl_subcert");
    }
    Ok(())
}

/// The public certificates of a CA
pub struct CaCerts {
    pub root: String,
    /// Intermediate that certificates are issued from, if it is not done by the root
    pub signing: Option<String>,
}

impl CaCerts {
    /// Check and normalize operator supplied certificates
    pub async fn new(root: &str, signing: Option<&str>) -> Result<Self> {
        let root = normalize_single_cert(root).await.context("Invalid root")?;
        let signing = match signing {
            Some(v) => {
                let v = normalize_single_cert(v)
                    .await
                    .context("Invalid signing certificate")?;
                verify_chain(&root, &[], &v, "any")
                    .await
                    .context("The signing certificate is not signed by the root")?;
                check_can_issue(&v)
                    .await
                    .context("Unusable signing certificate")?;
                Some(v)
            }
            None => None,
        };
        Ok(Self { root, signing })
    }

    /// The certificates concatenated, with the root first
    pub fn bundle(&self) -> String {
        match &self.signing {
            Some(v) => format!("{}\n{v}", self.root.trim_end()),
            None => self.root.clone(),
        }
    }
}

/// Issues certificates, either directly from a root or from an intermediate
pub struct Issuer {
    key: String,
    pub certs: CaCerts,
}

impl Issuer {
    /// Issue directly from a root
    pub fn from_root(key: String, crt: String) -> Self {
        Self {
            key,
            certs: CaCerts {
                root: crt,
                signing: None,
            },
        }
    }

    /// Issue from an intermediate. Fails unless the issued certificates are valid for
    /// someone who only trusts the root
    pub async fn from_intermediate(root: &str, signing: &str, key: &str) -> Result<Self> {
        let res = Self {
            key: key.to_string(),
            certs: CaCerts::new(root, Some(signing)).await?,
        };

        // Issue through a sub CA, like services with ssl_subcert do, since that also
        // detects a too small pathlen
        let probe_key = generate_key().await?;
        let ca_srs = generate_srs(&probe_key, "ca.probe").await?;
        let ca = res
            .issue(&ca_srs, "ca.probe", &[".sub.probe".to_string()], 1)
            .await
            .context("Unable to sign with the signing key")?;
        let srs = generate_srs(&probe_key, "a.sub.probe").await?;
        let leaf = generate_crt(&probe_key, &ca, &srs, "a.sub.probe", &[], 1).await?;
        let signing = res.signing_crt();
        verify_chain(&res.certs.root, &[signing, &ca], &leaf, "sslserver")
            .await
            .context("Certificates issued from the signing certificate are not valid")?;

        if expires_within(signing, SERVICE_CRT_DAYS).await? {
            log::warn!(
                "The signing certificate expires in less than {SERVICE_CRT_DAYS} days, \
                 before the service certificates issued from it. Please replace it"
            );
        }
        Ok(res)
    }

    fn signing_crt(&self) -> &str {
        self.certs.signing.as_ref().unwrap_or(&self.certs.root)
    }

    /// Issue a certificate, see `generate_crt`. The intermediate is not included
    pub async fn issue(
        &self,
        srs: &str,
        name: &str,
        subcerts: &[String],
        timeout_days: u32,
    ) -> Result<String> {
        generate_crt(
            &self.key,
            self.signing_crt(),
            srs,
            name,
            subcerts,
            timeout_days,
        )
        .await
    }
}

pub enum Type {
    Host,
    User,
}

pub async fn generate_ssh_crt(
    key_id: &str,
    principal: &str,
    ca_private_key: &str,
    client_public_key: &str,
    validity_days: u32,
    r#type: Type,
) -> Result<String> {
    let mut ssh_host_ca_key_file = NamedTempFile::with_suffix(".pem")?;
    let tmp_dir = TempDir::new()?;
    let client_public_key_path = tmp_dir.path().join("thing.pub");
    std::fs::write(&client_public_key_path, client_public_key.as_bytes())?;
    let output_certificate_path = tmp_dir.path().join("thing-cert.pub");
    writeln!(
        ssh_host_ca_key_file,
        "-----BEGIN OPENSSH PRIVATE KEY-----\n{ca_private_key}\n-----END OPENSSH PRIVATE KEY-----"
    )?;
    ssh_host_ca_key_file.flush()?;

    let mut cmd = tokio::process::Command::new("ssh-keygen");
    cmd.arg("-s");
    cmd.arg(ssh_host_ca_key_file.path());
    cmd.arg("-I");
    cmd.arg(key_id);
    if matches!(r#type, Type::Host) {
        cmd.arg("-h");
    }
    cmd.arg("-n");
    cmd.arg(principal);
    cmd.arg("-V");
    cmd.arg(format!("-5m:+{validity_days}d"));
    cmd.arg("-z");
    cmd.arg("42");
    cmd.arg(&client_public_key_path);
    let res = cmd
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .output()
        .await?;

    if !res.status.success() {
        bail!(
            "ssh-keygen exited with code {}: {}{}",
            res.status,
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
    }
    Ok(std::fs::read_to_string(output_certificate_path)?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn test_strip() {
        assert_eq!(
            strip("-----BEGIN EC PRIVATE KEY-----\nX\nY\n-----END EC PRIVATE KEY-----\n"),
            "X\nY"
        );
        assert_eq!(
            strip("-----BEGIN EC PRIVATE KEY-----\nX\nY\n-----END EC PRIVATE KEY-----"),
            "X\nY"
        );
    }

    #[tokio::test]
    async fn test_generate_crt_adds_san() {
        async fn dump(crt: &str) -> String {
            let mut child = tokio::process::Command::new("openssl")
                .args(["x509", "-noout", "-text"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut stdin, crt.as_bytes())
                .await
                .unwrap();
            drop(stdin);
            let out = child.wait_with_output().await.unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        }

        let ca_key = generate_key().await.unwrap();
        let ca_crt = generate_ca_crt(&ca_key).await.unwrap();
        let key = generate_key().await.unwrap();

        let name = "production.rustweb";
        let srs = generate_srs(&key, name).await.unwrap();
        let text = dump(
            &generate_crt(&ca_key, &ca_crt, &srs, name, &[], 1)
                .await
                .unwrap(),
        )
        .await;
        assert!(text.contains("DNS:production.rustweb"), "{text}");
        assert!(text.contains("CN"), "{text}");

        let name = "a.computestarter";
        let srs = generate_srs(&key, name).await.unwrap();
        let subcerts = vec![".a.job".to_string()];
        let text = dump(
            &generate_crt(&ca_key, &ca_crt, &srs, name, &subcerts, 1)
                .await
                .unwrap(),
        )
        .await;
        assert!(text.contains("DNS:a.computestarter"), "{text}");
        assert!(text.contains("CA:TRUE"), "{text}");
        assert!(text.contains("DNS:.a.job"), "{text}");

        // Names that are not valid DNS names only get a CN, as before
        for name in ["x,y.user", "me.33.cron~ssh.user"] {
            let srs = generate_srs(&key, name).await.unwrap();
            let text = dump(
                &generate_crt(&ca_key, &ca_crt, &srs, name, &[], 1)
                    .await
                    .unwrap(),
            )
            .await;
            assert!(!text.contains("Subject Alternative Name"), "{text}");
            assert!(text.contains(name), "{text}");
        }
    }

    #[tokio::test]
    async fn test_generated_ca_verifies() {
        let ca_key = generate_key().await.unwrap();
        let ca_crt = generate_ca_crt(&ca_key).await.unwrap();
        let key = generate_key().await.unwrap();
        let name = "production.rustweb";
        let srs = generate_srs(&key, name).await.unwrap();
        let crt = generate_crt(&ca_key, &ca_crt, &srs, name, &[], 1)
            .await
            .unwrap();

        let mut ca_file = NamedTempFile::new().unwrap();
        ca_file.write_all(ca_crt.as_bytes()).unwrap();
        let mut crt_file = NamedTempFile::new().unwrap();
        crt_file.write_all(crt.as_bytes()).unwrap();
        for purpose in ["sslclient", "sslserver"] {
            let res = tokio::process::Command::new("openssl")
                .args(["verify", "-purpose", purpose, "-CAfile"])
                .arg(ca_file.path())
                .arg(crt_file.path())
                .output()
                .await
                .unwrap();
            assert!(res.status.success(), "{purpose}: {res:?}");
        }
    }

    /// Is the certificate accepted by someone with the given trusted certificates
    pub(crate) async fn verify(trusted: &str, crt: &str) -> bool {
        verify_chain(trusted, &[], crt, "sslserver").await.is_ok()
    }

    /// Create the key and certificate of an intermediate signed by the given root
    pub(crate) async fn intermediate(
        ca_key: &str,
        ca_crt: &str,
        constraints: &str,
    ) -> (String, String) {
        let key = generate_key().await.unwrap();
        let mut files = Vec::new();
        for content in [
            &generate_srs(&key, "signing").await.unwrap(),
            ca_crt,
            ca_key,
            &format!("basicConstraints=critical,{constraints}\nkeyUsage=critical,keyCertSign\n"),
        ] {
            let mut f = NamedTempFile::new().unwrap();
            f.write_all(content.as_bytes()).unwrap();
            files.push(f);
        }
        let res = tokio::process::Command::new("openssl")
            .args(["x509", "-req", "-days", "9", "-set_serial", "1", "-in"])
            .arg(files[0].path())
            .arg("-CA")
            .arg(files[1].path())
            .arg("-CAkey")
            .arg(files[2].path())
            .arg("-extfile")
            .arg(files[3].path())
            .output()
            .await
            .unwrap();
        assert!(res.status.success(), "{res:?}");
        (key, String::from_utf8(res.stdout).unwrap())
    }

    #[tokio::test]
    async fn test_issue_from_intermediate() {
        let ca_key = generate_key().await.unwrap();
        let ca_crt = generate_ca_crt(&ca_key).await.unwrap();
        let (key, crt) = intermediate(&ca_key, &ca_crt, "CA:TRUE").await;
        let issuer = Issuer::from_intermediate(&ca_crt, &crt, &key)
            .await
            .unwrap();
        assert_eq!(
            issuer.certs.bundle().matches("BEGIN CERTIFICATE").count(),
            2
        );

        let name = "production.rustweb";
        let srs = generate_srs(&generate_key().await.unwrap(), name)
            .await
            .unwrap();
        let leaf = issuer.issue(&srs, name, &[], 1).await.unwrap();
        // Services only parse a single certificate from their _PEM variable
        assert_eq!(leaf.matches("BEGIN CERTIFICATE").count(), 1);
        verify_chain(&issuer.certs.bundle(), &[], &leaf, "sslserver")
            .await
            .unwrap();
        assert!(
            verify_chain(&ca_crt, &[], &leaf, "sslserver")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_unusable_intermediate() {
        let ca_key = generate_key().await.unwrap();
        let ca_crt = generate_ca_crt(&ca_key).await.unwrap();
        let (_, crt) = intermediate(&ca_key, &ca_crt, "CA:TRUE").await;

        let other_key = generate_key().await.unwrap();
        let other_ca = generate_ca_crt(&other_key).await.unwrap();
        assert!(CaCerts::new(&ca_crt, Some(&crt)).await.is_ok());
        assert!(CaCerts::new(&other_ca, Some(&crt)).await.is_err());
        assert!(
            Issuer::from_intermediate(&ca_crt, &crt, &other_key)
                .await
                .is_err()
        );

        for constraints in ["CA:FALSE", "CA:TRUE,pathlen:0"] {
            let (key, crt) = intermediate(&ca_key, &ca_crt, constraints).await;
            // Also when it is only trusted, and not used until the CAs are swapped
            assert!(
                CaCerts::new(&ca_crt, Some(&crt)).await.is_err(),
                "{constraints}"
            );
            assert!(
                Issuer::from_intermediate(&ca_crt, &crt, &key)
                    .await
                    .is_err(),
                "{constraints}"
            );
        }
    }

    #[tokio::test]
    async fn test_digest_matches_curve() {
        for (curve, digest) in [
            ("P-256", "ecdsa-with-SHA256"),
            ("P-384", "ecdsa-with-SHA384"),
        ] {
            let res = tokio::process::Command::new("openssl")
                .args(["genpkey", "-algorithm", "EC", "-pkeyopt"])
                .arg(format!("ec_paramgen_curve:{curve}"))
                .output()
                .await
                .unwrap();
            let ca_key = String::from_utf8(res.stdout).unwrap();
            let ca_crt = generate_ca_crt(&ca_key).await.unwrap();
            let srs = generate_srs(&generate_key().await.unwrap(), "a.b")
                .await
                .unwrap();
            let crt = generate_crt(&ca_key, &ca_crt, &srs, "a.b", &[], 1)
                .await
                .unwrap();
            let mut f = NamedTempFile::new().unwrap();
            f.write_all(crt.as_bytes()).unwrap();
            let res = tokio::process::Command::new("openssl")
                .args(["x509", "-noout", "-text", "-in"])
                .arg(f.path())
                .output()
                .await
                .unwrap();
            let text = String::from_utf8(res.stdout).unwrap();
            assert!(text.contains(digest), "{curve}: {text}");
            // The key of the certificate itself
            assert!(text.contains("NIST CURVE: P-384"), "{curve}: {text}");
            assert!(verify(&ca_crt, &crt).await, "{curve}");
        }
    }

    #[test]
    fn test_is_dns_name() {
        for name in ["production.rustweb", "a_b.33.schedule-cron-ssh.user"] {
            assert!(is_dns_name(name), "{name}");
        }
        for name in [
            "a.33.cron~ssh.user",
            "a@b.user",
            "a..user",
            "a.-b",
            "a.b-",
            "",
        ] {
            assert!(!is_dns_name(name), "{name}");
        }
    }

    #[tokio::test]
    async fn test_normalize_single_cert() {
        let key = generate_key().await.unwrap();
        let one = generate_ca_crt(&key).await.unwrap();
        assert_eq!(
            normalize_single_cert(&format!("\n{one}\n\n"))
                .await
                .unwrap(),
            one
        );
        assert_eq!(
            normalize_single_cert(&one.replace('\n', "\r\n"))
                .await
                .unwrap(),
            one
        );

        let mut lines: Vec<&str> = one.lines().collect();
        lines.remove(2);
        let truncated = lines.join("\n");
        let garbage = "-----BEGIN CERTIFICATE-----\nX\n-----END CERTIFICATE-----";
        for bad in ["", &key, &format!("{one}{one}"), &truncated, garbage] {
            assert!(normalize_single_cert(bad).await.is_err(), "{bad}");
        }
    }
}

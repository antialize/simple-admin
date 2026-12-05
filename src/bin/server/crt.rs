use anyhow::{Result, bail};
use std::io::Write;
use tempfile::{NamedTempFile, TempDir};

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

/// Validate the shape of a single PEM certificate supplied by the operator
/// and return it with exactly one trailing newline.
pub fn normalize_single_cert(pem: &str) -> Result<String> {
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
    Ok(format!("{pem}\n"))
}

pub async fn generate_key() -> Result<String> {
    let res = tokio::process::Command::new("openssl")
        .args([
            "ecparam",
            "-name",
            "prime256v1",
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
    generate_ca_crt_ex(key, false).await
}

pub async fn generate_ca_crt_ex(key: &str, nfs: bool) -> Result<String> {
    let mut t1 = NamedTempFile::new()?;
    if nfs {
        t1.write_all(
            "[req]\nprompt = no\ndistinguished_name = distinguished_name\nx509_extensions = v3_ca\n[distinguished_name]\nC=US\n[v3_ca]\nbasicConstraints = critical, CA:TRUE\nkeyUsage = critical, keyCertSign, cRLSign\nsubjectKeyIdentifier = hash\n"
                .as_bytes(),
        )?;
    } else {
        t1.write_all(
            "[req]\nprompt = no\ndistinguished_name = distinguished_name\n[distinguished_name]\nC=US\n"
                .as_bytes(),
        )?;
    }

    let mut t2 = NamedTempFile::new()?;
    t2.write_all(key.as_bytes())?;

    let res = tokio::process::Command::new("openssl")
        .args(["req", "-x509", "-new", "-nodes", "-key"])
        .arg(t2.path())
        .args(["-sha256", "-days", "9999", "-out", "-", "-config"])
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

/// Names that can be written to an openssl config file and a dNSName without escaping
fn is_safe_san_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._~@+-".contains(c))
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
        let ok = is_safe_san_name(v);
        if !ok {
            log::warn!(
                "Not adding SAN for certificate name {v:?}, it contains unsupported characters"
            );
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
    cmd.arg("-days");
    cmd.arg(timeout_days.to_string());
    cmd.arg("-in");
    cmd.arg(t1.path());
    cmd.arg("-CA");
    cmd.arg(t2.path());
    cmd.arg("-CAkey");
    cmd.arg(t4.path());
    cmd.arg("-CAcreateserial");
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
mod tests {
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

        // Names that cannot be represented safely only get a CN, as before
        let name = "x,y.user";
        let srs = generate_srs(&key, name).await.unwrap();
        let text = dump(
            &generate_crt(&ca_key, &ca_crt, &srs, name, &[], 1)
                .await
                .unwrap(),
        )
        .await;
        assert!(!text.contains("Subject Alternative Name"), "{text}");
    }

    #[test]
    fn test_normalize_single_cert() {
        let one = "-----BEGIN CERTIFICATE-----\nX\n-----END CERTIFICATE-----";
        assert_eq!(
            normalize_single_cert(&format!("\n{one}\n\n")).unwrap(),
            format!("{one}\n")
        );
        assert!(normalize_single_cert(&format!("{one}\n{one}\n")).is_err());
        assert!(
            normalize_single_cert(
                "-----BEGIN EC PRIVATE KEY-----\nX\n-----END EC PRIVATE KEY-----"
            )
            .is_err()
        );
        assert!(normalize_single_cert("").is_err());
    }
}

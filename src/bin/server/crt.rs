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
}

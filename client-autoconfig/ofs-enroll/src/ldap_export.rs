use crate::config::LdapConfig;
use crate::store::Lease;
use anyhow::{anyhow, Result};
use std::io::Write;
use std::process::{Command, Stdio};

/// Export a lease with the OpenLDAP command-line tools. The enrollment
/// service runs on Linux next to the directory the servers already query.
pub fn export_lease(cfg: &LdapConfig, lease: &Lease) -> Result<()> {
    let dn = format!("cn={},{}", lease.username, cfg.people_dn);
    if lease.state == "tombstoned" {
        let _ = ldapdelete(cfg, &dn);
        return Ok(());
    }
    let gid = lease.gids.first().copied().unwrap_or(lease.uid);
    if ldap_exists(cfg, &dn)? {
        let ldif = format!(
            "dn: {dn}\nchangetype: modify\nreplace: uidNumber\nuidNumber: {}\n-\nreplace: gidNumber\ngidNumber: {gid}\n-\n",
            lease.uid
        );
        ldapmodify(cfg, &ldif)?;
    } else {
        let ldif = format!(
            "dn: {dn}\nobjectClass: inetOrgPerson\nobjectClass: posixAccount\ncn: {user}\nsn: {user}\nuid: {user}\nuidNumber: {uid}\ngidNumber: {gid}\nhomeDirectory: /nonexistent\n",
            user = lease.username,
            uid = lease.uid
        );
        ldapadd(cfg, &ldif)?;
    }
    for g in &lease.gids {
        let gdn = format!("cn=gid-{g},{}", cfg.groups_dn);
        if ldap_exists(cfg, &gdn)? {
            let ldif = format!(
                "dn: {gdn}\nchangetype: modify\nadd: memberUid\nmemberUid: {}\n-\n",
                lease.username
            );
            let _ = ldapmodify(cfg, &ldif);
        } else {
            let ldif = format!(
                "dn: {gdn}\nobjectClass: posixGroup\ncn: gid-{g}\ngidNumber: {g}\nmemberUid: {}\n",
                lease.username
            );
            ldapadd(cfg, &ldif)?;
        }
    }
    Ok(())
}

fn ldap_exists(cfg: &LdapConfig, dn: &str) -> Result<bool> {
    let out = Command::new("ldapsearch")
        .args([
            "-x",
            "-LLL",
            "-H",
            &cfg.url,
            "-D",
            &cfg.bind_dn,
            "-w",
            &cfg.bind_password,
            "-b",
            dn,
            "-s",
            "base",
            "(objectClass=*)",
            "dn",
        ])
        .output()?;
    Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("dn:"))
}

fn ldapadd(cfg: &LdapConfig, ldif: &str) -> Result<()> {
    run_ldap(cfg, "ldapadd", ldif)
}

fn ldapmodify(cfg: &LdapConfig, ldif: &str) -> Result<()> {
    run_ldap(cfg, "ldapmodify", ldif)
}

fn ldapdelete(cfg: &LdapConfig, dn: &str) -> Result<()> {
    let status = Command::new("ldapdelete")
        .args([
            "-x",
            "-H",
            &cfg.url,
            "-D",
            &cfg.bind_dn,
            "-w",
            &cfg.bind_password,
            dn,
        ])
        .status()?;
    if !status.success() {
        return Err(anyhow!("ldapdelete failed for {dn}"));
    }
    Ok(())
}

fn run_ldap(cfg: &LdapConfig, tool: &str, ldif: &str) -> Result<()> {
    let mut child = Command::new(tool)
        .args([
            "-x",
            "-H",
            &cfg.url,
            "-D",
            &cfg.bind_dn,
            "-w",
            &cfg.bind_password,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.as_mut().unwrap().write_all(ldif.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "{tool} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

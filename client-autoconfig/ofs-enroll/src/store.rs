use anyhow::{anyhow, Result};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Lease {
    pub issuer: String,
    pub sub: String,
    pub username: String,
    pub uid: u32,
    pub gids: Vec<u32>,
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub kid: String,
    pub issuer: String,
    pub sub: String,
    pub username: String,
    pub cert_pem: String,
    pub exp: i64,
    pub revoked: bool,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS leases (
                issuer TEXT NOT NULL,
                sub TEXT NOT NULL,
                username TEXT NOT NULL UNIQUE,
                uid INTEGER NOT NULL UNIQUE,
                gids TEXT NOT NULL,
                state TEXT NOT NULL,
                PRIMARY KEY (issuer, sub)
            );
            CREATE TABLE IF NOT EXISTS devices (
                kid TEXT PRIMARY KEY,
                issuer TEXT NOT NULL,
                sub TEXT NOT NULL,
                username TEXT NOT NULL,
                cert_pem TEXT NOT NULL,
                exp INTEGER NOT NULL,
                revoked INTEGER NOT NULL DEFAULT 0,
                pubkey_pem TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS used_uids (
                uid INTEGER PRIMARY KEY
            );
            ",
        )?;
        Ok(Self { conn })
    }

    pub fn lease_for(&self, issuer: &str, sub: &str) -> Result<Option<Lease>> {
        let mut stmt = self.conn.prepare(
            "SELECT issuer, sub, username, uid, gids, state FROM leases WHERE issuer=?1 AND sub=?2",
        )?;
        let mut rows = stmt.query(params![issuer, sub])?;
        if let Some(row) = rows.next()? {
            Ok(Some(Lease {
                issuer: row.get(0)?,
                sub: row.get(1)?,
                username: row.get(2)?,
                uid: row.get::<_, i64>(3)? as u32,
                gids: serde_json::from_str(&row.get::<_, String>(4)?)?,
                state: row.get(5)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn allocate_lease(
        &self,
        issuer: &str,
        sub: &str,
        pool: [u32; 2],
        gids: Vec<u32>,
    ) -> Result<Lease> {
        if let Some(existing) = self.lease_for(issuer, sub)? {
            if existing.state == "tombstoned" {
                return Err(anyhow!("lease is tombstoned"));
            }
            return Ok(existing);
        }
        let username = lease_username(issuer, sub);
        let mut uid = None;
        for candidate in pool[0]..=pool[1] {
            let used: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM used_uids WHERE uid=?1",
                params![candidate as i64],
                |r| r.get(0),
            )?;
            if used == 0 {
                uid = Some(candidate);
                break;
            }
        }
        let uid = uid.ok_or_else(|| anyhow!("uid pool exhausted"))?;
        self.conn.execute(
            "INSERT INTO used_uids(uid) VALUES (?1)",
            params![uid as i64],
        )?;
        let gids_json = serde_json::to_string(&gids)?;
        self.conn.execute(
            "INSERT INTO leases(issuer, sub, username, uid, gids, state) VALUES (?1,?2,?3,?4,?5,'active')",
            params![issuer, sub, username, uid as i64, gids_json],
        )?;
        Ok(Lease {
            issuer: issuer.into(),
            sub: sub.into(),
            username,
            uid,
            gids,
            state: "active".into(),
        })
    }

    pub fn tombstone(&self, issuer: &str, sub: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE leases SET state='tombstoned' WHERE issuer=?1 AND sub=?2",
            params![issuer, sub],
        )?;
        self.conn.execute(
            "UPDATE devices SET revoked=1 WHERE issuer=?1 AND sub=?2",
            params![issuer, sub],
        )?;
        Ok(())
    }

    pub fn insert_device(&self, d: &Device, pubkey_pem: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO devices(kid, issuer, sub, username, cert_pem, exp, revoked, pubkey_pem)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                d.kid,
                d.issuer,
                d.sub,
                d.username,
                d.cert_pem,
                d.exp,
                d.revoked as i64,
                pubkey_pem
            ],
        )?;
        Ok(())
    }

    pub fn device(&self, kid: &str) -> Result<Option<(Device, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT kid, issuer, sub, username, cert_pem, exp, revoked, pubkey_pem FROM devices WHERE kid=?1",
        )?;
        let mut rows = stmt.query(params![kid])?;
        if let Some(row) = rows.next()? {
            Ok(Some((
                Device {
                    kid: row.get(0)?,
                    issuer: row.get(1)?,
                    sub: row.get(2)?,
                    username: row.get(3)?,
                    cert_pem: row.get(4)?,
                    exp: row.get(5)?,
                    revoked: row.get::<_, i64>(6)? != 0,
                },
                row.get(7)?,
            )))
        } else {
            Ok(None)
        }
    }

    pub fn devices_for(&self, issuer: &str, sub: &str) -> Result<Vec<Device>> {
        let mut stmt = self.conn.prepare(
            "SELECT kid, issuer, sub, username, cert_pem, exp, revoked FROM devices WHERE issuer=?1 AND sub=?2",
        )?;
        let rows = stmt.query_map(params![issuer, sub], |row| {
            Ok(Device {
                kid: row.get(0)?,
                issuer: row.get(1)?,
                sub: row.get(2)?,
                username: row.get(3)?,
                cert_pem: row.get(4)?,
                exp: row.get(5)?,
                revoked: row.get::<_, i64>(6)? != 0,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn revoke_kid(&self, kid: &str) -> Result<()> {
        self.conn
            .execute("UPDATE devices SET revoked=1 WHERE kid=?1", params![kid])?;
        Ok(())
    }

    pub fn kid_map(&self) -> Result<serde_json::Map<String, serde_json::Value>> {
        let mut stmt = self
            .conn
            .prepare("SELECT sub, kid, exp, revoked FROM devices")?;
        let mut map = serde_json::Map::new();
        let now = ofs_profile::now_unix();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (sub, kid, exp, revoked) = row?;
            // Keep kids until certificate expiry plus 300 s skew.
            if exp + 300 < now && revoked == 0 {
                continue;
            }
            let entry = map.entry(sub).or_insert_with(|| serde_json::json!([]));
            if let Some(arr) = entry.as_array_mut() {
                arr.push(serde_json::json!(kid));
            }
        }
        Ok(map)
    }

    pub fn revoked_kids(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT kid FROM devices WHERE revoked=1")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }
}

pub fn lease_username(issuer: &str, sub: &str) -> String {
    let digest = Sha256::digest(format!("{issuer}|{sub}").as_bytes());
    const ALPH: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::from("f");
    for i in 0..11 {
        out.push(ALPH[(digest[i] as usize) % 32] as char);
    }
    out
}

/// OrangeFS kid: first 16 bytes of SHA-256 over DER SubjectPublicKeyInfo.
pub fn ofs_kid_from_spki(spki_der: &[u8]) -> String {
    hex::encode(&Sha256::digest(spki_der)[..16])
}

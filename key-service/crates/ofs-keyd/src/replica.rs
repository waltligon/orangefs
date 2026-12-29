//! Quorum rotation and sealed export.
//!
//! A new KEK version is committed only after a majority of replicas have
//! stored the same sealed record with write-if-absent.  Two concurrent
//! rotations cannot both commit different KEKs for one version: prepare
//! records the proposal id, and commit refuses a different sealed blob.

use crate::state::{KekVersion, Service};
use ofs_key_proto::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Clone)]
struct Prepare {
    proposal: [u8; 16],
    sealed: Vec<u8>,
}

fn prepares() -> &'static Mutex<HashMap<(u32, String, u32), Prepare>> {
    static P: OnceLock<Mutex<HashMap<(u32, String, u32), Prepare>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

fn proposal_payload(fs: u32, kek_id: &str, version: u32, proposal: &[u8; 16], sealed: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&fs.to_le_bytes());
    put_kek_id(&mut p, kek_id);
    p.extend_from_slice(&version.to_le_bytes());
    p.extend_from_slice(proposal);
    p.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
    p.extend_from_slice(sealed);
    p
}

fn parse_proposal(payload: &[u8]) -> Result<(u32, String, u32, [u8; 16], Vec<u8>), ()> {
    let mut c = Cursor::new(payload);
    let fs = c.u32().map_err(|_| ())?;
    let kek = c.kek_id().map_err(|_| ())?.to_string();
    let ver = c.u32().map_err(|_| ())?;
    let pr = c.take(16).map_err(|_| ())?;
    let mut proposal = [0u8; 16];
    proposal.copy_from_slice(pr);
    let n = c.u32().map_err(|_| ())? as usize;
    let sealed = c.take(n).map_err(|_| ())?.to_vec();
    if c.rest() != 0 {
        return Err(());
    }
    Ok((fs, kek, ver, proposal, sealed))
}

pub fn accept_prepare(svc: &Service, payload: &[u8]) -> Result<(), String> {
    let (fs, kek, ver, proposal, sealed) = parse_proposal(payload).map_err(|_| "bad prepare")?;
    // sealed record must unseal under our root and match the binding
    let pt = unseal_record(&svc.root, KIND_KEK, fs, &kek, ver, &sealed)
        .map_err(|_| "prepare unseal")?;
    if pt.len() != 32 {
        return Err("prepare length".into());
    }
    let key = record_key(KIND_KEK, fs, &kek, ver);
    if let Ok(existing) = svc.store.get(&key) {
        if existing == sealed {
            return Ok(());
        }
        return Err("version already committed to a different KEK".into());
    }
    let mut map = prepares().lock();
    match map.get(&(fs, kek.clone(), ver)) {
        Some(p) if p.proposal == proposal && p.sealed == sealed => Ok(()),
        Some(_) => Err("conflicting prepare".into()),
        None => {
            map.insert((fs, kek, ver), Prepare { proposal, sealed });
            Ok(())
        }
    }
}

pub fn accept_commit(svc: &Service, payload: &[u8]) -> Result<(), String> {
    let (fs, kek, ver, proposal, sealed) = parse_proposal(payload).map_err(|_| "bad commit")?;
    {
        let map = prepares().lock();
        if let Some(p) = map.get(&(fs, kek.clone(), ver)) {
            if p.proposal != proposal || p.sealed != sealed {
                return Err("commit does not match prepare".into());
            }
        }
    }
    let key = record_key(KIND_KEK, fs, &kek, ver);
    match svc.store.put_if_absent(&key, &sealed) {
        Ok(()) => {}
        Err(crate::store::StoreError::Exists) => return Err("commit conflict".into()),
        Err(e) => return Err(e.to_string()),
    }
    // refresh memory
    let pt = unseal_record(&svc.root, KIND_KEK, fs, &kek, ver, &sealed).map_err(|_| "unseal")?;
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&pt);
    install_version(svc, fs, &kek, ver, raw);
    prepares().lock().remove(&(fs, kek, ver));
    Ok(())
}

fn install_version(svc: &Service, fs: u32, kek_id: &str, version: u32, kek: [u8; 32]) {
    let mut table = (**svc.keys.load()).clone_table();
    let slot = table.keys.entry((fs, kek_id.to_string())).or_default();
    if !slot.iter().any(|k| k.version == version) {
        slot.push(KekVersion { version, kek });
        slot.sort_by_key(|k| k.version);
    }
    svc.keys.store(std::sync::Arc::new(table));
}

impl crate::state::KeyTable {
    fn clone_table(&self) -> Self {
        Self {
            keys: self.keys.clone(),
        }
    }
}

pub fn rotate_key(svc: &Service, fs: u32, kek_id: &str) -> Result<u32, String> {
    let next = svc
        .current_kek(fs, kek_id)
        .map(|k| k.version + 1)
        .unwrap_or(1);
    let mut kek = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut kek);
    let sealed = seal_record(&svc.root, KIND_KEK, fs, kek_id, next, &kek).map_err(|_| "seal")?;
    let mut proposal = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut proposal);
    let payload = proposal_payload(fs, kek_id, next, &proposal, &sealed);

    // local prepare + peer prepares
    accept_prepare(svc, &payload)?;
    let mut prepared = 1usize;
    for peer in &svc.peers {
        if peer_call(svc, peer, Op::ReplicaPrepare, &payload).is_ok() {
            prepared += 1;
        }
    }
    let need = svc.quorum.max(1);
    if prepared < need {
        return Err(format!("prepare quorum {prepared} < {need}"));
    }

    accept_commit(svc, &payload)?;
    let mut committed = 1usize;
    for peer in &svc.peers {
        if peer_call(svc, peer, Op::ReplicaCommit, &payload).is_ok() {
            committed += 1;
        }
    }
    if committed < need {
        return Err(format!("commit quorum {committed} < {need}"));
    }
    // Do not issue DEKs under `next` until this function returns Ok.
    // current_kek reads the in-memory table, which install_version updates
    // only inside accept_commit after the local durable write.  Peers that
    // missed the commit catch up by repair before they serve the version.
    let _ = kek;
    Ok(next)
}

fn peer_call(svc: &Service, peer: &crate::config::Peer, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
    let tls = svc
        .replica_tls
        .clone()
        .ok_or_else(|| "no replica tls".to_string())?;
    let addr = peer.addr.clone();
    // blocking call from the request thread; rotation is rare
    let rt = tokio::runtime::Handle::try_current();
    let fut = async move { peer_rpc(&addr, tls, op, payload).await };
    match rt {
        Ok(h) => tokio::task::block_in_place(|| h.block_on(fut)),
        Err(_) => Err("no runtime".into()),
    }
}

async fn peer_rpc(
    addr: &str,
    tls: std::sync::Arc<rustls::ClientConfig>,
    op: Op,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tcp = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).ok();
    let host = addr.split(':').next().unwrap_or("localhost");
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .or_else(|_| rustls::pki_types::ServerName::try_from("localhost".to_string()))
        .map_err(|e| e.to_string())?;
    let connector = tokio_rustls::TlsConnector::from(tls);
    let mut tls = connector
        .connect(name, tcp)
        .await
        .map_err(|e| e.to_string())?;
    let frame = encode_frame(op, 1, payload);
    tls.write_all(&frame).await.map_err(|e| e.to_string())?;
    let mut lenb = [0u8; 4];
    tls.read_exact(&mut lenb).await.map_err(|e| e.to_string())?;
    let n = u32::from_le_bytes(lenb) as usize;
    if n < 6 || n > MAX_FRAME {
        return Err("bad peer frame".into());
    }
    let mut body = vec![0u8; n];
    tls.read_exact(&mut body).await.map_err(|e| e.to_string())?;
    if body[1] != Status::Ok as u8 {
        return Err(format!("peer status {}", body[1]));
    }
    Ok(body[6..].to_vec())
}

pub fn export_sealed(svc: &Service) -> Result<Vec<u8>, String> {
    let rows = svc
        .store
        .list_prefix(&[KIND_KEK])
        .map_err(|e| e.to_string())?;
    let mut plain = Vec::new();
    plain.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (k, v) in rows {
        plain.extend_from_slice(&(k.len() as u16).to_le_bytes());
        plain.extend_from_slice(&k);
        plain.extend_from_slice(&(v.len() as u32).to_le_bytes());
        plain.extend_from_slice(&v);
    }
    // outer seal so a backup file is useless without the root key
    seal_record(&svc.root, KIND_META, 0, "export", 0, &plain).map_err(|_| "export seal".into())
}

pub fn restore_sealed(svc: &Service, blob: &[u8]) -> Result<(), String> {
    let plain = unseal_record(&svc.root, KIND_META, 0, "export", 0, blob).map_err(|_| "restore unseal")?;
    if plain.len() < 4 {
        return Err("short export".into());
    }
    let n = u32::from_le_bytes(plain[0..4].try_into().unwrap()) as usize;
    let mut i = 4;
    let mut pending = Vec::new();
    for _ in 0..n {
        if i + 2 > plain.len() {
            return Err("trunc".into());
        }
        let klen = u16::from_le_bytes(plain[i..i + 2].try_into().unwrap()) as usize;
        i += 2;
        if i + klen + 4 > plain.len() {
            return Err("trunc".into());
        }
        let key = &plain[i..i + klen];
        i += klen;
        let vlen = u32::from_le_bytes(plain[i..i + 4].try_into().unwrap()) as usize;
        i += 4;
        if i + vlen > plain.len() {
            return Err("trunc".into());
        }
        let val = &plain[i..i + vlen];
        i += vlen;
        // verify each record unseals before writing
        let (fs, kek, ver) = crate::state::parse_record_key(key)?;
        unseal_record(&svc.root, KIND_KEK, fs, &kek, ver, val).map_err(|_| "record unseal")?;
        pending.push((key.to_vec(), val.to_vec()));
    }
    // Validate every record before writing any of them.
    for (key, val) in &pending {
        match svc.store.put_if_absent(key, val) {
            Ok(()) => {}
            Err(crate::store::StoreError::Exists) => return Err("restore conflict".into()),
            Err(e) => return Err(e.to_string()),
        }
    }
    svc.load_keys_from_store()
}

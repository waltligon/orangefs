//! Reproducible key-service benchmarks.

use clap::Parser;
use ofs_key_client::Client;
use ofs_key_proto::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[arg(long, default_value_t = 1)]
    fs: u32,
    #[arg(long, default_value = "bench/key")]
    kek: String,
    #[arg(long, default_value_t = 8)]
    concurrency: usize,
    #[arg(long, default_value_t = 1)]
    batch: usize,
    #[arg(long, default_value_t = 3)]
    seconds: u64,
    #[arg(long, default_value = "unwrap")]
    mode: String,
    #[arg(long)]
    pin: Option<usize>,
    #[arg(long, default_value_t = 1)]
    pipeline: usize,
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i]
}

fn main() {
    let args = Args::parse();
    if let Some(cpu) = args.pin {
        pin(cpu);
    }
    if args.mode == "handshake" {
        let n = args.concurrency.max(1) * 200;
        let t0 = Instant::now();
        for _ in 0..n {
            let c = Client::open(&args.config).expect("client");
            // force a new TLS session
            let oid = oid_from_handle(args.fs, 1);
            let _ = c.get_dek(args.fs, &oid, &args.kek, &[], 0);
        }
        let dt = t0.elapsed().as_secs_f64();
        println!("mode=handshake n={n} rate={:.1}/s", n as f64 / dt);
        return;
    }
    let client = Arc::new(Client::open(&args.config).expect("client"));
    let oid = oid_from_handle(args.fs, 1);
    let created = client
        .get_dek(args.fs, &oid, &args.kek, &[], 0)
        .expect("create");
    let wrapped = created.wrapped.clone();
    let ver = created.version;

    let conc = args.concurrency.max(1);
    let batch = args.batch.max(1);
    let dur = Duration::from_secs(args.seconds.max(1));
    let start = Instant::now();
    let mut handles = Vec::new();
    for t in 0..conc {
        let client = client.clone();
        let kek = args.kek.clone();
        let wrapped = wrapped.clone();
        let mode = args.mode.clone();
        let fs = args.fs;
        let pipe = args.pipeline.max(1);
        handles.push(std::thread::spawn(move || {
            let mut lats = Vec::new();
            let mut n = 0u64;
            let mut i = 0u64;
            while start.elapsed() < dur {
                let t0 = Instant::now();
                if mode == "batch" {
                    let mut items: Vec<(u32, [u8; 16], String, u32, Vec<u8>)> =
                        Vec::with_capacity(batch);
                    for b in 0..batch {
                        let oid = oid_from_handle(fs, 1000 + t as u64 * 100000 + i + b as u64);
                        // unwrap the same wrapped blob against its original oid
                        // fails binding; create then unwrap instead
                        let _ = b;
                        let c = client.get_dek(fs, &oid, &kek, &[], 0).expect("create");
                        let _ = client
                            .get_dek(fs, &oid, &kek, &c.wrapped, c.version)
                            .expect("unwrap");
                    }
                    n += batch as u64;
                } else if mode == "create" {
                    let oid = oid_from_handle(fs, 1_000_000 + t as u64 * 1_000_000 + i);
                    let _ = client.get_dek(fs, &oid, &kek, &[], 0).expect("create");
                    n += 1;
                } else if mode == "batch-unwrap" {
                    let mut items = Vec::with_capacity(batch);
                    for _ in 0..batch {
                        items.push((fs, oid, kek.clone(), ver, wrapped.clone()));
                    }
                    client.unwrap_batch(&items).expect("batch unwrap");
                    n += batch as u64;
                } else if mode == "pipeline" {
                    let got = client
                        .pipeline_unwrap(fs, &oid, &kek, &wrapped, ver, pipe)
                        .expect("pipeline");
                    n += got as u64;
                } else {
                    // bypass client DEK cache by using the raw path through
                    // get_dek after purge would hide service latency; use a
                    // unique version cache key by not purging and accepting
                    // cache hits would inflate numbers.  Call unwrap_batch of 1
                    // which does not use the DEK cache.
                    let items = vec![(fs, oid, kek.clone(), ver, wrapped.clone())];
                    client.unwrap_batch(&items).expect("unwrap");
                    n += 1;
                }
                lats.push(t0.elapsed().as_nanos() as u64);
                i += 1;
            }
            (n, lats)
        }));
    }
    let mut total = 0u64;
    let mut lats = Vec::new();
    for h in handles {
        let (n, mut l) = h.join().unwrap();
        total += n;
        lats.append(&mut l);
    }
    let elapsed = start.elapsed().as_secs_f64();
    lats.sort_unstable();
    let ops = total as f64 / elapsed;
    println!(
        "mode={} conc={} batch={} secs={:.3} ops={} rate={:.1}/s p50_us={:.1} p99_us={:.1} p999_us={:.1}",
        args.mode,
        conc,
        batch,
        elapsed,
        total,
        ops,
        pct(&lats, 0.50) as f64 / 1000.0,
        pct(&lats, 0.99) as f64 / 1000.0,
        pct(&lats, 0.999) as f64 / 1000.0,
    );
}

fn pin(cpu: usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

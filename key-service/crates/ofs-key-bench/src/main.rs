//! Reproducible key-service benchmarks.
//! Distinct objects by default.  `--same-object` repeats one oid.

use clap::Parser;
use ofs_key_client::Client;
use ofs_key_proto::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[arg(long, default_value_t = 7)]
    fs: u32,
    #[arg(long, default_value = "org/data")]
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
    #[arg(long, default_value_t = 16)]
    pipeline: usize,
    #[arg(long, default_value_t = 2000)]
    objects: u64,
    #[arg(long, default_value_t = 0)]
    rate: u64,
    #[arg(long, default_value_t = false)]
    same_object: bool,
    #[arg(long, default_value_t = 1)]
    keys: u32,
    #[arg(long)]
    configs: Option<String>,
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i]
}

fn report(mode: &str, conc: usize, batch: usize, elapsed: f64, total: u64, lats: &mut [u64]) {
    lats.sort_unstable();
    let ops = total as f64 / elapsed;
    println!(
        "mode={} conc={} batch={} secs={:.3} ops={} rate={:.1}/s p50_us={:.1} p99_us={:.1} p999_us={:.1}",
        mode,
        conc,
        batch,
        elapsed,
        total,
        ops,
        pct(lats, 0.50) as f64 / 1000.0,
        pct(lats, 0.99) as f64 / 1000.0,
        pct(lats, 0.999) as f64 / 1000.0,
    );
}

fn main() {
    let args = Args::parse();
    if let Some(cpu) = args.pin {
        pin_range(cpu, cpu);
    }
    if args.mode == "handshake" || args.mode == "handshake-resume" || args.mode == "handshake-concurrent" {
        handshake(&args);
        return;
    }
    if args.mode == "idle" {
        idle(&args);
        return;
    }
    if args.mode == "open-loop" {
        open_loop(&args);
        return;
    }
    if args.mode == "many-identities" {
        many_identities(&args);
        return;
    }

    let client = Arc::new(Client::open(&args.config).expect("client"));
    let kek = args.kek.clone();
    let nobj = args.objects.max(1);
    let mut objs = Vec::new();
    for i in 0..nobj {
        let oid = oid_from_handle(args.fs, 10_000 + i);
        let created = client.get_dek(args.fs, &oid, &kek, &[], 0).expect("create");
        objs.push((oid, created.version, created.wrapped.clone()));
    }

    let conc = args.concurrency.max(1);
    let batch = args.batch.max(1);
    let dur = Duration::from_secs(args.seconds.max(1));
    let start = Instant::now();
    let mut handles = Vec::new();
    for t in 0..conc {
        let client = client.clone();
        let kek = kek.clone();
        let objs = objs.clone();
        let mode = args.mode.clone();
        let fs = args.fs;
        let pipe = args.pipeline.max(1);
        let same = args.same_object;
        handles.push(std::thread::spawn(move || {
            let mut lats = Vec::new();
            let mut n = 0u64;
            let mut i = 0u64;
            while start.elapsed() < dur {
                let idx = if same { 0 } else { ((t as u64) * 10007 + i) % objs.len() as u64 } as usize;
                let (oid, ver, wrapped) = &objs[idx];
                let t0 = Instant::now();
                if mode == "batch-unwrap" {
                    let mut items = Vec::with_capacity(batch);
                    for b in 0..batch {
                        let j = if same { 0 } else { (idx + b) % objs.len() };
                        let (o, v, w) = &objs[j];
                        items.push((fs, *o, kek.clone(), *v, w.clone()));
                    }
                    client.unwrap_batch(&items).expect("batch unwrap");
                    n += batch as u64;
                } else if mode == "create" {
                    let oid = oid_from_handle(fs, 1_000_000 + t as u64 * 1_000_000 + i);
                    let _ = client.get_dek(fs, &oid, &kek, &[], 0).expect("create");
                    n += 1;
                } else if mode == "pipeline" {
                    let got = client.pipeline_unwrap(fs, oid, &kek, wrapped, *ver, pipe).expect("pipeline");
                    n += got as u64;
                } else if mode == "coalesce" {
                    let _ = client.get_dek(fs, oid, &kek, wrapped, *ver).expect("unwrap");
                    n += 1;
                } else {
                    let items = vec![(fs, *oid, kek.clone(), *ver, wrapped.clone())];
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
    report(&args.mode, conc, batch, start.elapsed().as_secs_f64(), total, &mut lats);
}

fn handshake(args: &Args) {
    let n = args.concurrency.max(1) * 200;
    if args.mode == "handshake-concurrent" {
        let start = Instant::now();
        let mut hs = Vec::new();
        let conc = args.concurrency.max(1);
        for _ in 0..conc {
            let cfg = args.config.clone();
            hs.push(std::thread::spawn(move || {
                let c = Client::open(&cfg).expect("client");
                let mut ok = 0u64;
                for _ in 0..200 {
                    if c.probe_handshake().is_ok() {
                        ok += 1;
                    }
                }
                ok
            }));
        }
        let mut total = 0u64;
        for h in hs {
            total += h.join().unwrap();
        }
        let dt = start.elapsed().as_secs_f64();
        println!("mode=handshake-concurrent n={total} rate={:.1}/s", total as f64 / dt);
        return;
    }
    let c = Client::open(&args.config).expect("client");
    let t0 = Instant::now();
    let mut resumed = 0u64;
    for i in 0..n {
        let r = c.probe_handshake().expect("handshake");
        if args.mode == "handshake-resume" && i > 0 && r {
            resumed += 1;
        }
    }
    let dt = t0.elapsed().as_secs_f64();
    let (hs, rs) = c.handshake_stats();
    println!(
        "mode={} n={n} rate={:.1}/s resumed={resumed} handshakes={hs} resumed_total={rs}",
        args.mode,
        n as f64 / dt
    );
}

fn idle(args: &Args) {
    let n = args.concurrency.max(1);
    let mut clients = Vec::new();
    for _ in 0..n {
        let c = Client::open(&args.config).expect("client");
        let _ = c.probe_handshake().expect("handshake");
        clients.push(c);
    }
    std::thread::sleep(Duration::from_secs(args.seconds.max(1)));
    println!("mode=idle connections={n} held_s={}", args.seconds.max(1));
    drop(clients);
}

fn open_loop(args: &Args) {
    let client = Arc::new(Client::open(&args.config).expect("client"));
    let nobj = args.objects.max(1);
    let mut objs = Vec::new();
    for i in 0..nobj {
        let oid = oid_from_handle(args.fs, 10_000 + i);
        let created = client.get_dek(args.fs, &oid, &args.kek, &[], 0).expect("create");
        objs.push((oid, created.version, created.wrapped.clone()));
    }
    let rate = args.rate.max(1);
    let conc = args.concurrency.max(1);
    let per = (rate / conc as u64).max(1);
    let interval = Duration::from_secs_f64(1.0 / per as f64);
    let dur = Duration::from_secs(args.seconds.max(1));
    let start = Instant::now();
    let objs = Arc::new(objs);
    let mut hs = Vec::new();
    for t in 0..conc {
        let client = client.clone();
        let objs = objs.clone();
        let kek = args.kek.clone();
        let fs = args.fs;
        hs.push(std::thread::spawn(move || {
            let mut next = Instant::now();
            let mut lats = Vec::new();
            let mut n = 0u64;
            while start.elapsed() < dur {
                let now = Instant::now();
                if now < next {
                    std::thread::sleep(next - now);
                }
                next += interval;
                let (oid, ver, wrapped) = objs[(t + n as usize) % objs.len()].clone();
                let sched = next - interval;
                let t0 = Instant::now();
                let items = vec![(fs, oid, kek.clone(), ver, wrapped)];
                let _ = client.unwrap_batch(&items);
                // Latency from the scheduled issue time, the open-loop measure.
                let lat = t0.elapsed().as_nanos() as u64 + now.saturating_duration_since(sched).as_nanos() as u64;
                lats.push(lat);
                n += 1;
            }
            (n, lats)
        }));
    }
    let mut total = 0u64;
    let mut lats = Vec::new();
    for h in hs {
        let (n, mut l) = h.join().unwrap();
        total += n;
        lats.append(&mut l);
    }
    report("open-loop", conc, 1, start.elapsed().as_secs_f64(), total, &mut lats);
}

fn many_identities(args: &Args) {
    let paths: Vec<PathBuf> = args
        .configs
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if paths.is_empty() {
        eprintln!("--configs a.toml,b.toml required");
        std::process::exit(2);
    }
    let start = Instant::now();
    let dur = Duration::from_secs(args.seconds.max(1));
    let mut hs = Vec::new();
    for p in paths {
        let fs = args.fs;
        let kek = args.kek.clone();
        hs.push(std::thread::spawn(move || {
            let c = Client::open(&p).expect("client");
            let oid = oid_from_handle(fs, 42);
            let created = c.get_dek(fs, &oid, &kek, &[], 0).expect("create");
            let mut n = 0u64;
            let mut lats = Vec::new();
            while start.elapsed() < dur {
                let t0 = Instant::now();
                let items = vec![(fs, oid, kek.clone(), created.version, created.wrapped.clone())];
                c.unwrap_batch(&items).expect("unwrap");
                lats.push(t0.elapsed().as_nanos() as u64);
                n += 1;
            }
            (n, lats)
        }));
    }
    let mut total = 0u64;
    let mut lats = Vec::new();
    for h in hs {
        let (n, mut l) = h.join().unwrap();
        total += n;
        lats.append(&mut l);
    }
    report("many-identities", hs_len(&args), 1, start.elapsed().as_secs_f64(), total, &mut lats);
}

fn hs_len(args: &Args) -> usize {
    args.configs.as_deref().unwrap_or("").split(',').filter(|s| !s.is_empty()).count()
}

fn pin_range(lo: usize, hi: usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for c in lo..=hi {
            libc::CPU_SET(c, &mut set);
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

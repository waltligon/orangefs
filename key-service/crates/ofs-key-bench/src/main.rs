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
    /// purge-check: wait for this file before the post-revocation reads.
    #[arg(long)]
    wait_file: Option<PathBuf>,
    /// open-loop: requests allowed in flight before new ones count as overload.
    #[arg(long, default_value_t = 4096)]
    max_inflight: usize,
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
    if args.mode == "purge-check" {
        purge_check(&args);
        return;
    }
    if args.mode == "rate-check" {
        rate_check(&args);
        return;
    }
    if args.mode == "rotate-scale" {
        rotate_scale(&args);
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
                    // Op::Unwrap itself: no coalescing, no cache, not a one-item batch.
                    let _ = client.unwrap_direct(fs, oid, &kek, wrapped, *ver).expect("unwrap");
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
    // Async open-loop generator.  A pacing thread issues request i at
    // start + i/rate whether or not earlier requests finished, and latency is
    // measured from that scheduled time, so client queueing counts against
    // the result.  Requests run on a multi-thread runtime with many in flight.
    let client = Arc::new(Client::open(&args.config).expect("client"));
    let batch = args.batch.max(1);
    let rate = args.rate.max(1);
    let secs = args.seconds.max(1);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args.concurrency.max(1))
        .enable_all()
        .build()
        .expect("runtime");
    // Create the objects from inside the generator runtime so the pooled
    // connections, and their reader and writer tasks, live on it too.
    let nobj = args.objects.max(1);
    let objs = rt.block_on(async {
        let mut objs = Vec::new();
        for i in 0..nobj {
            let oid = oid_from_handle(args.fs, 10_000 + i);
            let created = client.get_dek(args.fs, &oid, &args.kek, &[], 0).expect("create");
            objs.push((oid, created.version, created.wrapped.clone()));
        }
        objs
    });
    let objs = Arc::new(objs);
    // Warm the connection pool on this runtime.
    rt.block_on(async {
        for i in 0..16usize {
            let (oid, ver, w) = &objs[i % objs.len()];
            let _ = client.unwrap_async(args.fs, oid, &args.kek, w, *ver).await;
        }
    });
    let total = rate * secs;
    let lats = Arc::new(std::sync::Mutex::new(Vec::<u64>::with_capacity(total as usize)));
    // Service time: from the moment the request task starts to its reply.
    // The difference from the scheduled-time latency is generator delay.
    let svc = Arc::new(std::sync::Mutex::new(Vec::<u64>::with_capacity(total as usize)));
    let errs = Arc::new(AtomicU64::new(0));
    let inflight = Arc::new(AtomicU64::new(0));
    let overload = Arc::new(AtomicU64::new(0));
    let per_sec: Arc<Vec<AtomicU64>> = Arc::new((0..secs + 30).map(|_| AtomicU64::new(0)).collect());
    let max_inflight = args.max_inflight as u64;
    let start = Instant::now() + Duration::from_millis(50);
    let period = 1e9 / rate as f64;
    let handle = rt.handle().clone();
    let mut late_max = Duration::ZERO;
    for i in 0..total {
        let sched = start + Duration::from_nanos((i as f64 * period) as u64);
        // Sleep-paced, no spinning, so the pacing thread does not take a
        // core from the runtime.  Requests that came due while it slept are
        // issued together; latency still counts from each scheduled time.
        loop {
            let now = Instant::now();
            if now >= sched {
                late_max = late_max.max(now - sched);
                break;
            }
            std::thread::sleep((sched - now).max(Duration::from_micros(100)));
        }
        if inflight.load(Ordering::Relaxed) >= max_inflight {
            overload.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        inflight.fetch_add(1, Ordering::Relaxed);
        let c = client.clone();
        let objs = objs.clone();
        let kek = args.kek.clone();
        let fs = args.fs;
        let lats = lats.clone();
        let svc = svc.clone();
        let errs = errs.clone();
        let inflight = inflight.clone();
        let per_sec = per_sec.clone();
        handle.spawn(async move {
            let issued = Instant::now();
            let idx = (i as usize * 7919) % objs.len();
            let r = if batch == 1 {
                let (oid, ver, w) = &objs[idx];
                c.unwrap_async(fs, oid, &kek, w, *ver).await.map(|_| ())
            } else {
                let items: Vec<_> = (0..batch)
                    .map(|b| {
                        let (o, v, w) = &objs[(idx + b) % objs.len()];
                        (fs, *o, kek.clone(), *v, w.clone())
                    })
                    .collect();
                c.unwrap_batch_pub(&items).await.map(|_| ())
            };
            let lat = sched.elapsed();
            match r {
                Ok(()) => {
                    lats.lock().unwrap().push(lat.as_nanos() as u64);
                    svc.lock().unwrap().push(issued.elapsed().as_nanos() as u64);
                    let s = Instant::now().saturating_duration_since(start).as_secs() as usize;
                    if s < per_sec.len() {
                        per_sec[s].fetch_add(batch as u64, Ordering::Relaxed);
                    }
                }
                Err(_) => {
                    errs.fetch_add(1, Ordering::Relaxed);
                }
            }
            inflight.fetch_sub(1, Ordering::Relaxed);
        });
    }
    let drain = Instant::now();
    while inflight.load(Ordering::Relaxed) > 0 && drain.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed = Instant::now().saturating_duration_since(start).as_secs_f64();
    let mut l = lats.lock().unwrap().clone();
    l.sort_unstable();
    let done = l.len() as u64;
    let mut sv = svc.lock().unwrap().clone();
    sv.sort_unstable();
    let secs_full: Vec<u64> = per_sec.iter().take(secs as usize).map(|a| a.load(Ordering::Relaxed)).collect();
    let (mn, mx) = secs_full.iter().skip(1).fold((u64::MAX, 0u64), |(a, b), &x| (a.min(x), b.max(x)));
    println!(
        "mode=open-loop batch={} offered={}/s offered_keys={}/s achieved_keys={:.1}/s per_sec_keys_min={} per_sec_keys_max={} ok={} errors={} overload={} pacing_late_max_us={} p50_us={:.1} p99_us={:.1} p999_us={:.1} max_us={:.1} svc_p50_us={:.1} svc_p99_us={:.1}",
        batch,
        rate,
        rate * batch as u64,
        done as f64 * batch as f64 / elapsed,
        if mn == u64::MAX { 0 } else { mn },
        mx,
        done,
        errs.load(Ordering::Relaxed),
        overload.load(Ordering::Relaxed),
        late_max.as_micros(),
        pct(&l, 0.50) as f64 / 1000.0,
        pct(&l, 0.99) as f64 / 1000.0,
        pct(&l, 0.999) as f64 / 1000.0,
        l.last().copied().unwrap_or(0) as f64 / 1000.0,
        pct(&sv, 0.50) as f64 / 1000.0,
        pct(&sv, 0.99) as f64 / 1000.0,
    );
    drop(rt);
}

/// In-process DEK cache purge.  client1 caches object A.  Object B is
/// created by a second client, so client1 must ask the service for it.
/// After the caller is revoked (the script does that while this waits),
/// the denial on B must purge client1's cache, and A must then be denied
/// too instead of being served from the cache.
fn purge_check(args: &Args) {
    let c1 = Client::open(&args.config).expect("client");
    let c2 = Client::open(&args.config).expect("client");
    let a = c1.get_dek(args.fs, &oid_from_handle(args.fs, 9_001), &args.kek, &[], 0).expect("create a");
    let b = c2.get_dek(args.fs, &oid_from_handle(args.fs, 9_002), &args.kek, &[], 0).expect("create b");
    let before = c1.get_dek(args.fs, &oid_from_handle(args.fs, 9_001), &args.kek, &a.wrapped, a.version).is_ok();
    println!("purge-check ready cached_before={}", if before { "ok" } else { "err" });
    let wait = args.wait_file.clone().expect("--wait-file");
    let t0 = Instant::now();
    while !wait.exists() && t0.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Revocation is replicated; give it a moment to apply.
    std::thread::sleep(Duration::from_millis(500));
    let rb = c1.get_dek(args.fs, &oid_from_handle(args.fs, 9_002), &args.kek, &b.wrapped, b.version);
    let ra = c1.get_dek(args.fs, &oid_from_handle(args.fs, 9_001), &args.kek, &a.wrapped, a.version);
    println!(
        "purge-check new_object={} cached_after={}",
        match &rb { Ok(_) => "ok".to_string(), Err(e) => e.clone() },
        match &ra { Ok(_) => "ok".to_string(), Err(e) => e.clone() },
    );
}

/// Per-item rate charging.  Expects the server at rate_per_sec=50,
/// rate_burst=100.  Prints the status of each step.
fn rate_check(args: &Args) {
    let c = Client::open(&args.config).expect("client");
    let oid = oid_from_handle(args.fs, 9_100);
    let d = c.get_dek(args.fs, &oid, &args.kek, &[], 0).expect("create");
    let item = (args.fs, oid, args.kek.clone(), d.version, d.wrapped.clone());
    let st = |r: Result<Vec<[u8; 32]>, String>| match r {
        Ok(v) => format!("ok{}", v.len()),
        Err(e) => e.replace("service status ", "status"),
    };
    std::thread::sleep(Duration::from_millis(2500));
    let s1 = st(c.unwrap_batch(&vec![item.clone(); 64]));
    let s2 = st(c.unwrap_batch(&vec![item.clone(); 64]));
    std::thread::sleep(Duration::from_millis(2500));
    let s3 = st(c.unwrap_batch(&vec![item.clone(); 200]));
    let s4 = st(c.unwrap_batch(&vec![item.clone(); 1]));
    std::thread::sleep(Duration::from_millis(4500));
    let s5 = st(c.unwrap_batch(&vec![item.clone(); 1]));
    std::thread::sleep(Duration::from_millis(2500));
    let s6 = st(c.unwrap_batch(&vec![item.clone(); 300]));
    println!("rate-check batch64={s1} batch64_again={s2} batch200_full_bucket={s3} single_after={s4} single_after_refill={s5} batch300_over_limit={s6}");
}

/// Rotate latency at scale: issue --keys rotates on one KEK over one
/// connection and report latency percentiles.
fn rotate_scale(args: &Args) {
    let c = Client::open(&args.config).expect("client");
    let mut p = Vec::new();
    p.extend_from_slice(&args.fs.to_le_bytes());
    put_kek_id(&mut p, &args.kek);
    let n = args.keys.max(1) as usize;
    let mut lats = Vec::with_capacity(n);
    let mut last = 0u32;
    let start = Instant::now();
    for _ in 0..n {
        let t0 = Instant::now();
        let b = c.admin_rpc(Op::Rotate, &p).expect("rotate");
        lats.push(t0.elapsed().as_nanos() as u64);
        last = u32::from_le_bytes(b[0..4].try_into().unwrap());
    }
    let el = start.elapsed().as_secs_f64();
    let tail: Vec<u64> = lats[lats.len().saturating_sub(200)..].to_vec();
    let mut all = lats.clone();
    all.sort_unstable();
    let mut t = tail.clone();
    t.sort_unstable();
    println!(
        "mode=rotate-scale n={n} last_version={last} rate={:.1}/s p50_us={:.1} p99_us={:.1} last200_p50_us={:.1} last200_p99_us={:.1}",
        n as f64 / el,
        pct(&all, 0.5) as f64 / 1000.0,
        pct(&all, 0.99) as f64 / 1000.0,
        pct(&t, 0.5) as f64 / 1000.0,
        pct(&t, 0.99) as f64 / 1000.0,
    );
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

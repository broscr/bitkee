mod claim;
mod ec;
#[cfg(feature = "cuda")]
mod gpu;
mod normal;
mod puzzles;

use num_bigint::BigUint;
use num_traits::{Num, Zero};
use rand::Rng;
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// Batch boyutu = iG tablosunun boyutu. Büyüdükçe batch inversion daha verimli olur,
// ama tablo daha çok bellek tutar ve durdurma tepkisi yavaşlar.
const BATCH: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Sequential,
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Intensity {
    Eco,
    Normal,
    Turbo,
}

impl Intensity {
    fn throttle_ms(self) -> u64 {
        match self {
            Intensity::Eco => 50,
            Intensity::Normal => 10,
            Intensity::Turbo => 0,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Intensity::Eco => "eco (50ms bekleme, serin CPU)",
            Intensity::Normal => "normal (10ms bekleme, orta)",
            Intensity::Turbo => "turbo (beklemesiz, maksimum 🔥)",
        }
    }
}

struct Shared {
    found: AtomicBool,
    checked: AtomicU64,
    result: Mutex<Option<Found>>,
}

#[derive(Clone)]
struct Found {
    key_hex: String,
    wif: String,
    address: String,
}

// ── hash / adresler ──
fn hash160(data: &[u8]) -> [u8; 20] {
    let sha = Sha256::digest(data);
    let rmd = Ripemd160::digest(&sha);
    let mut out = [0u8; 20];
    out.copy_from_slice(&rmd);
    out
}

fn address_to_h160(addr: &str) -> Option<[u8; 20]> {
    let raw = bs58::decode(addr).into_vec().ok()?;
    if raw.len() != 25 || raw[0] != 0x00 {
        return None;
    }
    let mut h = [0u8; 20];
    h.copy_from_slice(&raw[1..21]);
    Some(h)
}

fn private_key_to_wif(key_be: &[u8; 32], compressed: bool) -> String {
    let mut payload = vec![0x80u8];
    payload.extend_from_slice(key_be);
    if compressed {
        payload.push(0x01);
    }
    let checksum = Sha256::digest(&Sha256::digest(&payload));
    payload.extend_from_slice(&checksum[..4]);
    bs58::encode(payload).into_string()
}

fn biguint_to_be32(n: &BigUint) -> [u8; 32] {
    let bytes = n.to_bytes_be();
    let mut out = [0u8; 32];
    let off = 32usize.saturating_sub(bytes.len());
    out[off..].copy_from_slice(&bytes);
    out
}

// ── işçi (worker) ──
fn worker(
    target_h160: [u8; 20],
    range_start: BigUint,
    range_end: BigUint,
    seg_start: BigUint, // bu iş parçacığının başlangıcı (sequential)
    seg_end: BigUint,   // bitişi (sequential); random'da yok sayılır
    mode: Mode,
    throttle_ms: u64,
    table: Arc<Vec<ec::AffinePoint>>,
    state: Arc<Shared>,
) {
    let batch_big = BigUint::from(BATCH as u64);
    let mut rng = rand::thread_rng();

    // mevcut başlangıç k (nokta p = k*G), batch noktaları = k+1..k+BATCH
    let mut k = seg_start.clone();

    // ilk başlangıç noktası (k256 ile tek EC çarpımı)
    let mut p = match ec::point_from_scalar_be(&biguint_to_be32(&k)) {
        Some(pt) => pt,
        None => return,
    };

    // random: rastgele bir başlangıçtan atlamadan önce art arda kaç batch gidileceği
    let random_segment_batches: u64 = 4096; // segment başına ~8.4M anahtar
    let mut batches_in_segment: u64 = 0;

    while !state.found.load(Ordering::Relaxed) {
        // P+1G..P+BATCH noktalarını (anahtarlar k+1..k+BATCH) batch inversion ile hesapla
        let pts = ec::add_point_batch(&p, &table);

        for (j, pt) in pts.iter().enumerate() {
            let cpk = ec::compressed_pubkey(pt);
            if hash160(&cpk) == target_h160 {
                // anahtar = k + j + 1
                let found_key = &k + BigUint::from((j as u64) + 1);
                let kb = biguint_to_be32(&found_key);
                let mut res = state.result.lock().unwrap();
                if res.is_none() {
                    *res = Some(Found {
                        key_hex: ec::bytes_to_hex(&kb),
                        wif: private_key_to_wif(&kb, true),
                        address: addr_from_h160(&target_h160),
                    });
                    state.found.store(true, Ordering::Relaxed);
                }
                return;
            }
        }
        state.checked.fetch_add(BATCH as u64, Ordering::Relaxed);

        // sonraki batch'e geç: P = son nokta (k+BATCH), k += BATCH
        p = pts[BATCH - 1].clone();
        k += &batch_big;
        batches_in_segment += 1;

        match mode {
            Mode::Sequential => {
                if k >= seg_end {
                    break; // bu iş parçacığı kendi parçasını bitirdi
                }
            }
            Mode::Random => {
                // aralık çok büyük — düzenli olarak yeni rastgele başlangıca atla
                if batches_in_segment >= random_segment_batches {
                    batches_in_segment = 0;
                    k = random_in_range(&mut rng, &range_start, &range_end);
                    p = match ec::point_from_scalar_be(&biguint_to_be32(&k)) {
                        Some(pt) => pt,
                        None => continue,
                    };
                }
            }
        }

        // CPU yük kısıcı (eco/normal/turbo): batch'ler arası bekleme.
        if throttle_ms > 0 {
            thread::sleep(Duration::from_millis(throttle_ms));
        }
    }
}

fn random_in_range(rng: &mut impl Rng, start: &BigUint, end: &BigUint) -> BigUint {
    let range = if end > start { end - start } else { BigUint::from(1u32) };
    let bytes: [u8; 32] = rng.gen();
    let r = BigUint::from_bytes_be(&bytes);
    start + (r % &range)
}

fn addr_from_h160(h: &[u8; 20]) -> String {
    let mut payload = vec![0x00u8];
    payload.extend_from_slice(h);
    let checksum = Sha256::digest(&Sha256::digest(&payload));
    payload.extend_from_slice(&checksum[..4]);
    bs58::encode(payload).into_string()
}

fn fmt_speed(s: f64) -> String {
    if s >= 1e6 {
        format!("{:.2} M keys/s", s / 1e6)
    } else if s >= 1e3 {
        format!("{:.1} K keys/s", s / 1e3)
    } else {
        format!("{:.0} keys/s", s)
    }
}
fn fmt_count(c: u64) -> String {
    if c >= 1_000_000_000 {
        format!("{:.2}B", c as f64 / 1e9)
    } else if c >= 1_000_000 {
        format!("{:.2}M", c as f64 / 1e6)
    } else if c >= 1_000 {
        format!("{:.1}K", c as f64 / 1e3)
    } else {
        c.to_string()
    }
}

fn run(puzzle: &puzzles::Puzzle, threads: usize, mode: Mode, intensity: Intensity) {
    let throttle_ms = intensity.throttle_ms();
    let target_h160 = match address_to_h160(puzzle.address) {
        Some(h) => h,
        None => {
            eprintln!("❌ Adres çözümlenemedi: {}", puzzle.address);
            return;
        }
    };

    let range_start = BigUint::from_str_radix(puzzle.range_start, 16).unwrap();
    let range_end = BigUint::from_str_radix(puzzle.range_end, 16).unwrap();

    println!("\n🎯 {}  |  adres: {}", puzzle.name, puzzle.address);
    println!("   Aralık: {} .. {}  ({} bit)", puzzle.range_start, puzzle.range_end, puzzle.bits);
    println!("   Mod: {}", if mode == Mode::Sequential { "sequential (parça parça batch inversion)" } else { "random (rastgele başlangıçlardan batch inversion)" });
    println!("🚀 {} iş parçacığı | yoğunluk: {} | batch inversion ({} anahtarda 1 ters alma)", threads, intensity.label(), BATCH);
    println!("   Durdurmak için Ctrl+C\n");

    // iG tablosu — tüm iş parçacıkları için ortak (salt okunur).
    print!("   {}·G tablosu hesaplanıyor...", BATCH);
    std::io::stdout().flush().ok();
    let table = Arc::new(ec::precompute_ig_table(BATCH));
    println!(" hazır.");

    let state = Arc::new(Shared {
        found: AtomicBool::new(false),
        checked: AtomicU64::new(0),
        result: Mutex::new(None),
    });
    let start_time = Instant::now();

    let span = if range_end > range_start { &range_end - &range_start } else { BigUint::from(1u32) };
    let chunk = &span / BigUint::from(threads as u64);

    let mut handles = Vec::new();
    for i in 0..threads {
        let st = Arc::clone(&state);
        let tbl = Arc::clone(&table);
        let rs = range_start.clone();
        let re = range_end.clone();
        let (seg_start, seg_end) = match mode {
            Mode::Sequential => {
                let s = &range_start + &chunk * BigUint::from(i as u64);
                let e = if i == threads - 1 { range_end.clone() } else { &s + &chunk };
                (s, e)
            }
            Mode::Random => {
                let mut rng = rand::thread_rng();
                (random_in_range(&mut rng, &range_start, &range_end), range_end.clone())
            }
        };
        handles.push(thread::spawn(move || {
            worker(target_h160, rs, re, seg_start, seg_end, mode, throttle_ms, tbl, st);
        }));
    }

    let sc = Arc::clone(&state);
    ctrlc::set_handler(move || sc.found.store(true, Ordering::Relaxed)).ok();

    let mut last = 0u64;
    while !state.found.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(1000));
        // tüm iş parçacıkları bitti mi (sequential sona ulaştı mı)?
        if handles.iter().all(|h| h.is_finished()) {
            break;
        }
        let cur = state.checked.load(Ordering::Relaxed);
        let since = cur.saturating_sub(last);
        last = cur;
        let el = start_time.elapsed().as_secs_f64();
        print!(
            "\r⏳ Taranan: {} | {:.1}s | Ortalama: {} | Anlık: {}        ",
            fmt_count(cur), el,
            fmt_speed(if el > 0.0 { cur as f64 / el } else { 0.0 }),
            fmt_speed(since as f64),
        );
        std::io::stdout().flush().ok();
    }

    for h in handles {
        h.join().ok();
    }

    let el = start_time.elapsed().as_secs_f64();
    let total = state.checked.load(Ordering::Relaxed);
    let res = state.result.lock().unwrap();
    // Ctrl+C da `found` bayrağını kaldırır; bayrak inikse iş parçacıkları kendi parçalarını bitirmiştir
    let completed = mode == Mode::Sequential && res.is_none() && !state.found.load(Ordering::Relaxed);
    report(puzzle, res.as_ref(), total, el, completed);
}

/// `completed`: sequential tarama aralığın tamamını bitirdi (Ctrl+C ile durdurulmadı).
fn report(puzzle: &puzzles::Puzzle, res: Option<&Found>, total: u64, el: f64, completed: bool) {
    if let Some(r) = res {
        println!("\n\n╔══════════════════════════════════════════════════════╗");
        println!("║         🔑 ÖZEL ANAHTAR BULUNDU!                     ║");
        println!("╠══════════════════════════════════════════════════════╣");
        println!("║ Puzzle: {}", puzzle.name);
        println!("║ Adres:  {}", r.address);
        println!("║ HEX:    {}", r.key_hex);
        println!("║ WIF:    {}", r.wif);
        println!("╚══════════════════════════════════════════════════════╝");
        println!("   Taranan: {} / {:.1}sn ({})", fmt_count(total), el, fmt_speed(total as f64 / el));
        let fname = format!("puzzle_{}_found.txt", puzzle.id);
        let content = format!(
            "Bitcoin Puzzle BULUNDU\n\nPuzzle: {}\nAdres: {}\nÖzel anahtar (HEX): {}\nÖzel anahtar (WIF): {}\n\nTaranan: {} / {:.1}sn\n",
            puzzle.name, r.address, r.key_hex, r.wif, fmt_count(total), el
        );
        std::fs::write(&fname, content).ok();
        println!("   📄 Kaydedildi: {}", fname);
        if puzzle.reward > 0.0 {
            println!("\n   ⚠️  Ödülü çekmek için işlemi public mempool'a GÖNDERME (açık anahtar ifşa olur, işlem ezilir).");
            println!("   Güvenli imzalı işlem için:");
            println!("   bitkee-fast --claim --key-file {} --to <SENİN_ADRESİN> --fee <sat/vB>", fname);
            println!("   (Bunu Claude'a değil, kendi terminalinde çalıştır; anahtarı sohbete yapıştırma.)");
        }
    } else {
        if completed {
            println!("\n\n✅ Aralığın tamamı tarandı — anahtar bu aralıkta yok. Taranan: {} / {:.1}sn ({})", fmt_count(total), el, fmt_speed(total as f64 / el));
        } else {
            println!("\n\n⏹  Durduruldu (aralık bitmedi). Taranan: {} / {:.1}sn ({})", fmt_count(total), el, fmt_speed(total as f64 / el));
        }
    }
}

// ── CLI ──
fn main() {
    let args: Vec<String> = std::env::args().collect();

    let mut puzzle_id: Option<u32> = None;
    let mut threads = num_cpus::get();
    let mut mode = Mode::Sequential;
    let mut intensity = Intensity::Normal;
    let mut use_gpu = false;
    let mut normal_mode = false;
    let mut page: Option<BigUint> = None;
    let mut scan_list: Option<String> = None;
    let mut claim_mode = false;
    let mut claim_key: Option<String> = None;
    let mut claim_key_file: Option<String> = None;
    let mut claim_to: Option<String> = None;
    let mut claim_fee: Option<f64> = None;
    let mut claim_utxos: Option<String> = None;
    let mut claim_min: Option<u64> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--puzzle" | "-p" => { i += 1; puzzle_id = args.get(i).and_then(|s| s.parse().ok()); }
            "--threads" | "-t" => { i += 1; threads = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(threads); }
            "--mode" | "-m" => { i += 1; mode = match args.get(i).map(|s| s.as_str()) {
                Some("random") => Mode::Random,
                Some("sequential") => Mode::Sequential,
                _ => Mode::Sequential,
            }; }
            "--intensity" | "-i" => { i += 1; intensity = match args.get(i).map(|s| s.as_str()) {
                Some("eco") => Intensity::Eco,
                Some("normal") => Intensity::Normal,
                Some("turbo") => Intensity::Turbo,
                _ => Intensity::Normal,
            }; }
            "--gpu" | "-g" => { use_gpu = true; }
            "--normal" | "-n" => { normal_mode = true; }
            "--page" => { i += 1; normal_mode = true; page = args.get(i).and_then(|s| BigUint::from_str_radix(s, 10).ok()); }
            "--scan" => { i += 1; scan_list = args.get(i).cloned(); }
            "--claim" => { claim_mode = true; }
            "--key" => { i += 1; claim_key = args.get(i).cloned(); }
            "--key-file" => { i += 1; claim_key_file = args.get(i).cloned(); }
            "--to" => { i += 1; claim_to = args.get(i).cloned(); }
            "--fee" => { i += 1; claim_fee = args.get(i).and_then(|s| s.parse().ok()); }
            "--utxos" => { i += 1; claim_utxos = args.get(i).cloned(); }
            "--min-utxo" => { i += 1; claim_min = args.get(i).and_then(|s| s.parse().ok()); }
            "--help" | "-h" => { print_usage(); return; }
            _ => {}
        }
        i += 1;
    }

    let _ = Zero::is_zero(&BigUint::zero()); // bazı derlemelerde kullanılmayan import uyarısını susturur

    if claim_mode {
        let key = match (claim_key, claim_key_file) {
            (Some(k), _) => claim::KeySource::Arg(k),
            (None, Some(f)) => claim::KeySource::File(f),
            (None, None) => claim::KeySource::Prompt,
        };
        match (claim_to, claim_fee) {
            (Some(to), Some(fee_rate)) => claim::run_claim(claim::ClaimArgs {
                key, to, fee_rate, utxo_file: claim_utxos, min_utxo: claim_min,
            }),
            _ => eprintln!("❌ --claim için --to <adres> --fee <sat/vB> gerekli. bitkee-fast --help"),
        }
        return;
    }

    if let Some(list) = scan_list {
        run_scan(&list, intensity);
        return;
    }

    if normal_mode {
        normal::run_normal(page, intensity);
        return;
    }

    let puzzle = match puzzle_id {
        Some(id) => puzzles::PUZZLES.iter().find(|p| p.id == id).cloned(),
        None => {
            if atty::is(atty::Stream::Stdin) {
                interactive()
            } else {
                print_usage();
                return;
            }
        }
    };

    match puzzle {
        Some(p) if use_gpu => run_gpu(&p, mode, intensity),
        Some(p) => run(&p, threads.max(1), mode, intensity),
        None => { eprintln!("❌ Puzzle bulunamadı. bitkee-fast --help"); }
    }
}

fn interactive() -> Option<puzzles::Puzzle> {
    let kinds = ["🌐 Normal (webdeki gibi: rastgele sayfalar + bakiye)", "🎯 Puzzle"];
    let kind = dialoguer::Select::new().with_prompt("Çalışma modu").items(&kinds).default(0).interact().ok()?;
    if kind == 0 {
        let intensities = [Intensity::Eco, Intensity::Normal, Intensity::Turbo];
        let labels = ["eco (5sn bekleme)", "normal (2sn bekleme)", "turbo (0.3sn bekleme, API limiti riski)"];
        let s = dialoguer::Select::new().with_prompt("🌡  İstek hızı").items(&labels).default(1).interact().ok()?;
        normal::run_normal(None, intensities[s]);
        return None;
    }
    let items: Vec<String> = puzzles::PUZZLES.iter().map(|p| {
        let tag = if p.reward > 0.0 { format!(" 💰 {:.2} BTC", p.reward) } else { String::new() };
        format!("{}{}  ({} bit)", p.name, tag, p.bits)
    }).collect();
    let sel = dialoguer::Select::new().with_prompt("🎯 Puzzle seç").items(&items).default(0).interact().ok()?;
    let puzzle = puzzles::PUZZLES[sel].clone();

    let modes = ["sequential (kesin bulur — parça parça)", "random (rastgele başlangıçlardan)"];
    let m = dialoguer::Select::new().with_prompt("🔍 Mod").items(&modes).default(0).interact().ok()?;
    let mode = if m == 0 { Mode::Sequential } else { Mode::Random };

    let max_t = num_cpus::get();
    let topts: Vec<String> = (1..=max_t).map(|n| if n == max_t { format!("{} (tüm çekirdekler)", n) } else { n.to_string() }).collect();
    let t = dialoguer::Select::new().with_prompt("⚡ İş parçacığı").items(&topts).default(max_t - 1).interact().ok()?;

    let intensities = [Intensity::Eco, Intensity::Normal, Intensity::Turbo];
    let int_items: Vec<String> = intensities.iter().map(|x| x.label().to_string()).collect();
    let int_sel = dialoguer::Select::new().with_prompt("🌡  Yoğunluk (CPU yükü)").items(&int_items).default(1).interact().ok()?;

    run(&puzzle, t + 1, mode, intensities[int_sel]);
    None
}

#[cfg(feature = "cuda")]
fn run_gpu(p: &puzzles::Puzzle, mode: Mode, intensity: Intensity) {
    gpu::run_gpu(p, mode, intensity);
}

#[cfg(not(feature = "cuda"))]
fn run_gpu(_: &puzzles::Puzzle, _: Mode, _: Intensity) {
    eprintln!("❌ CUDA olmadan derlendi. Yeniden derle: cargo build --release --features cuda");
}

#[cfg(feature = "cuda")]
fn run_scan(list: &str, intensity: Intensity) {
    gpu::run_scan(list, intensity);
}

#[cfg(not(feature = "cuda"))]
fn run_scan(_: &str, _: Intensity) {
    eprintln!("❌ --scan sadece GPU (CUDA) ile çalışır. Yeniden derle: cargo build --release --features cuda");
}

fn print_usage() {
    eprintln!("bitkee-fast — Bitcoin Puzzle Çözücü (batch inversion, 5-10x)\n");
    eprintln!("  bitkee-fast                        — etkileşimli mod (menü)");
    eprintln!("  bitkee-fast --normal [-i eco|normal|turbo] — webdeki gibi normal mod (rastgele sayfalar + bakiye)");
    eprintln!("  bitkee-fast --page <N>             — tek bir sayfayı kontrol et (128 anahtar)");
    eprintln!("  bitkee-fast --scan <dosya> [-i ...] — GPU ile bakiyeli adres listesine karşı tara (çevrimdışı)");
    eprintln!("  bitkee-fast -p <id> [-t N] [-m random|sequential] [-i eco|normal|turbo] [--gpu]\n");
    eprintln!("  bitkee-fast --claim [--key-file <dosya>] --to <adres> --fee <sat/vB> [--utxos <json>] [--min-utxo <sat>]");
    eprintln!("                                     — anahtar --key-file'dan okunur ya da gizli girişle sorulur (--key önerilmez: geçmişe düşer)");
    eprintln!("                                     — bulunan anahtarla ödülü çeken işlemi çevrimdışı imzala (YAYINLAMAZ)\n");
    eprintln!("--gpu: NVIDIA GPU ile tarama (--features cuda ile derle), -t yok sayılır\n");
    eprintln!("Yoğunluk (CPU yükü): eco (serin) | normal | turbo (maksimum)\n");
    eprintln!("Puzzle'lar:");
    for p in puzzles::PUZZLES.iter() {
        let tag = if p.reward > 0.0 { format!(" 💰 {:.2} BTC", p.reward) } else { String::new() };
        eprintln!("  id={:<3} {}{} ({} bit)", p.id, p.name, tag, p.bits);
    }
}

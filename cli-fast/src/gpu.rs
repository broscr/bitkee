// CUDA ile GPU taraması (gpu/search.cu). `cuda` özelliği ve --gpu bayrağıyla açılır.
//
// Her GPU iş parçacığı kendi K·G noktasını tutar ve bir adımda K+1..K+iters·GROUP'u tarar.
// Aramadan önce self-test GPU'yu CPU ile karşılaştırır (rastgele anahtarların hash160'ı + arama yolu).
// Bulunan anahtar ekrana basılmadan önce her zaman CPU'da (k256) yeniden doğrulanır.

use crate::{
    addr_from_h160, address_to_h160, biguint_to_be32, ec, fmt_count, fmt_speed, hash160,
    private_key_to_wif, puzzles, random_in_range, report, Found, Intensity, Mode,
};
use num_bigint::BigUint;
use num_traits::{Num, One};
use std::io::Write;
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

extern "C" {
    fn bk_gpu_last_error() -> *const c_char;
    fn bk_gpu_group_size() -> u32;
    fn bk_gpu_init(device: c_int, capacity: u32, name: *mut c_char, name_len: u32) -> c_int;
    fn bk_gpu_free();
    fn bk_gpu_set_target(target5: *const u32) -> c_int;
    fn bk_gpu_load_starts(keys: *const u64, n: u32) -> c_int;
    fn bk_gpu_step(n: u32, iters: u32, out_thread: *mut u32, out_offset: *mut u32) -> c_int;
    fn bk_gpu_hash_keys(keys: *const u64, n: u32, out: *mut u32) -> c_int;
    fn bk_gpu_cand_cap() -> u32;
    fn bk_gpu_set_bloom(words: *const u32, nwords: u64, nbits: u64, k: u32) -> c_int;
    fn bk_gpu_step_bloom(n: u32, iters: u32, out_pairs: *mut u32, max_pairs: u32) -> c_int;
}

/// Aynı anda en fazla GPU iş parçacığı (bellekteki nokta sayısı).
const MAX_THREADS: u32 = 1 << 18;
/// Bir çekirdek çalıştırmasının hedef süresi (Ctrl+C ve ilerleme tepkisi için).
const TARGET_STEP: Duration = Duration::from_millis(250);
/// random: bir iş parçacığının tek rastgele başlangıçtan kaç anahtar tarayacağı.
const RANDOM_KEYS_PER_THREAD: u64 = 1 << 20;

fn last_error() -> String {
    unsafe { std::ffi::CStr::from_ptr(bk_gpu_last_error()) }.to_string_lossy().into_owned()
}

fn check(code: c_int) -> Result<c_int, String> {
    if code < 0 { Err(last_error()) } else { Ok(code) }
}

struct Gpu {
    name: String,
    group: u32,
}

impl Gpu {
    fn new() -> Result<Self, String> {
        let mut name = [0 as c_char; 256];
        check(unsafe { bk_gpu_init(0, MAX_THREADS, name.as_mut_ptr(), name.len() as u32) })?;
        let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_string_lossy().into_owned();
        Ok(Gpu { name, group: unsafe { bk_gpu_group_size() } })
    }

    fn set_target(&self, h160: &[u8; 20]) -> Result<(), String> {
        let words: Vec<u32> = h160.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        check(unsafe { bk_gpu_set_target(words.as_ptr()) }).map(|_| ())
    }

    fn load_starts(&self, keys: &[BigUint]) -> Result<(), String> {
        let limbs = to_limbs(keys);
        check(unsafe { bk_gpu_load_starts(limbs.as_ptr(), keys.len() as u32) }).map(|_| ())
    }

    /// Hedef bulunduysa Some((thread, offset)): anahtar = K_thread + offset.
    fn step(&self, n: u32, iters: u32) -> Result<Option<(u32, u32)>, String> {
        let (mut t, mut off) = (0u32, 0u32);
        let r = check(unsafe { bk_gpu_step(n, iters, &mut t, &mut off) })?;
        Ok(if r == 1 { Some((t, off)) } else { None })
    }

    fn set_bloom(&self, bloom: &Bloom) -> Result<(), String> {
        check(unsafe {
            bk_gpu_set_bloom(bloom.words.as_ptr(), bloom.words.len() as u64, bloom.nbits, bloom.k)
        })
        .map(|_| ())
    }

    /// Bloom-pozitif adaylar: (thread, offset) çiftleri (yanlış pozitif olabilir).
    fn step_bloom(&self, n: u32, iters: u32, cap: u32) -> Result<Vec<(u32, u32)>, String> {
        let mut pairs = vec![0u32; 2 * cap as usize];
        let keep = check(unsafe { bk_gpu_step_bloom(n, iters, pairs.as_mut_ptr(), cap) })? as usize;
        Ok((0..keep).map(|i| (pairs[2 * i], pairs[2 * i + 1])).collect())
    }

    fn hash_keys(&self, keys: &[BigUint]) -> Result<Vec<[u8; 20]>, String> {
        let limbs = to_limbs(keys);
        let mut out = vec![0u32; keys.len() * 5];
        check(unsafe { bk_gpu_hash_keys(limbs.as_ptr(), keys.len() as u32, out.as_mut_ptr()) })?;
        Ok(out
            .chunks(5)
            .map(|w| {
                let mut h = [0u8; 20];
                for (i, word) in w.iter().enumerate() {
                    h[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
                }
                h
            })
            .collect())
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe { bk_gpu_free() }
    }
}

fn to_limbs(keys: &[BigUint]) -> Vec<u64> {
    let mut out = Vec::with_capacity(keys.len() * 4);
    for k in keys {
        let mut d = k.to_u64_digits();
        assert!(d.len() <= 4, "anahtar 256 bitten büyük");
        d.resize(4, 0);
        out.extend_from_slice(&d);
    }
    out
}

fn cpu_h160(key: &BigUint) -> Option<[u8; 20]> {
    let pt = ec::point_from_scalar_be(&biguint_to_be32(key))?;
    Some(hash160(&ec::compressed_pubkey(&pt)))
}

/// Sıkıştırılmamış açık anahtarın hash160'ı (0x04 ‖ x ‖ y).
fn cpu_h160_uncompressed(key: &BigUint) -> Option<[u8; 20]> {
    let pt = ec::point_from_scalar_be(&biguint_to_be32(key))?;
    let mut unc = [0u8; 65];
    unc[0] = 0x04;
    unc[1..33].copy_from_slice(&ec::fe_to_be(&pt.x));
    unc[33..].copy_from_slice(&ec::fe_to_be(&pt.y));
    Some(hash160(&unc))
}

/// Canlı veriyle GPU/CPU karşılaştırması: rastgele anahtarların hash160'ı ve arama yolu (k_step).
fn self_test(gpu: &Gpu) -> Result<(), String> {
    let mut rng = rand::thread_rng();
    let lo = BigUint::one();
    let hi = BigUint::one() << 80u32;

    let keys: Vec<BigUint> = (0..4096).map(|_| random_in_range(&mut rng, &lo, &hi)).collect();
    let gpu_hashes = gpu.hash_keys(&keys)?;
    for (k, g) in keys.iter().zip(&gpu_hashes) {
        if cpu_h160(k).as_ref() != Some(g) {
            return Err(format!("hash160 uyuşmazlığı, anahtar {:x}", k));
        }
    }

    // arama yolu: 8 iş parçacığı, hedef 5. iş parçacığında, grup sınırını aşan bir uzaklıkta
    let base = random_in_range(&mut rng, &(BigUint::one() << 70u32), &(BigUint::one() << 71u32));
    let starts: Vec<BigUint> = (0..8u64).map(|t| &base + BigUint::from(t * 1_000_000)).collect();
    let offset = 3 * gpu.group + 17;
    let target = cpu_h160(&(&starts[5] + BigUint::from(offset))).ok_or("cpu point")?;
    gpu.set_target(&target)?;
    gpu.load_starts(&starts)?;
    match gpu.step(8, 8)? {
        Some((5, off)) if off == offset => Ok(()),
        other => Err(format!("arama: beklenen (5, {}), gelen {:?}", offset, other)),
    }
}

pub fn run_gpu(puzzle: &puzzles::Puzzle, mode: Mode, intensity: Intensity) {
    let throttle = Duration::from_millis(intensity.throttle_ms());
    let target = match address_to_h160(puzzle.address) {
        Some(h) => h,
        None => {
            eprintln!("❌ Adres çözümlenemedi: {}", puzzle.address);
            return;
        }
    };
    let range_start = BigUint::from_str_radix(puzzle.range_start, 16).unwrap();
    let range_end = BigUint::from_str_radix(puzzle.range_end, 16).unwrap();
    assert!(range_start > BigUint::one(), "range_start 1'den büyük olmalı");

    let gpu = match Gpu::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("❌ CUDA: {}", e);
            return;
        }
    };
    println!("\n🎯 {}  |  adres: {}", puzzle.name, puzzle.address);
    println!("   Aralık: {} .. {}  ({} bit)", puzzle.range_start, puzzle.range_end, puzzle.bits);
    println!("🖥  GPU: {} | grup: 1 ters almada {} anahtar", gpu.name, gpu.group);

    print!("   GPU/CPU self-test...");
    std::io::stdout().flush().ok();
    if let Err(e) = self_test(&gpu) {
        eprintln!("\n❌ Self-test başarısız: {}", e);
        return;
    }
    println!(" tamam (4096 hash160 + arama yolu eşleşti)");
    println!("   Mod: {} | Durdurmak için Ctrl+C\n", if mode == Mode::Sequential { "sequential" } else { "random" });

    if let Err(e) = gpu.set_target(&target) {
        eprintln!("❌ CUDA: {}", e);
        return;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let sc = Arc::clone(&stop);
    ctrlc::set_handler(move || sc.store(true, Ordering::Relaxed)).ok();

    let group = gpu.group as u64;
    let span = &range_end - &range_start + BigUint::one();
    // her iş parçacığına en az bir grup düşecek kadar iş parçacığı
    let n: u32 = {
        let needed = (&span + BigUint::from(group - 1)) / BigUint::from(group);
        if needed >= BigUint::from(MAX_THREADS) { MAX_THREADS } else { needed.to_u64_digits().first().copied().unwrap_or(1) as u32 }
    };
    let stride = (&span + BigUint::from(n - 1)) / BigUint::from(n); // iş parçacığı başına anahtar (sequential)
    let mut rng = rand::thread_rng();

    // K_t = başlangıç − 1, iş parçacığı K_t+1, K_t+2, … tarar
    let make_starts = |rng: &mut rand::rngs::ThreadRng| -> Vec<BigUint> {
        (0..n)
            .map(|t| match mode {
                Mode::Sequential => &range_start + &stride * BigUint::from(t) - BigUint::one(),
                Mode::Random => random_in_range(rng, &range_start, &range_end) - BigUint::one(),
            })
            .collect()
    };
    // sequential: dilim başları (K_t = S_t − 1). Random modda doğrudan rastgele başlangıçlar.
    let slice_starts = make_starts(&mut rng);

    // Sequential ofset: herkesin taradığı dilim başlarından kaçınmak için her iş parçacığı kendi
    // diliminde aynı rastgele `offset` noktasından başlar ve dilim sonuna gidip başa sarar:
    //   1. aşama: S_t+offset .. S_t+stride−1   (uzunluk phase1 = stride − offset)
    //   2. aşama: S_t        .. S_t+offset−1
    // `advanced` = iş parçacığı başına toplam mantıksal ilerleme (0..stride); dosyaya bu yazılır.
    let progress_file = format!("puzzle_{}_gpu.progress", puzzle.id);
    let progress_tag = format!("n={} start={} end={}", n, puzzle.range_start, puzzle.range_end);
    let mut advanced: u64 = 0;
    let mut offset = BigUint::from(0u32);
    if mode == Mode::Sequential {
        match load_progress(&progress_file, &progress_tag) {
            Some((off, a)) => {
                offset = off;
                advanced = a;
                println!("   ↩️  Kayıtlı yerden devam: ofset 0x{:x}, iş parçacığı başına +{} anahtar ({})", offset, fmt_count(a), progress_file);
            }
            None => {
                offset = random_in_range(&mut rng, &BigUint::from(0u32), &stride);
                println!("   🎲 Yeni rastgele ofset: her dilimde başlangıç +0x{:x} (dilim: 0x{:x} anahtar)", offset, stride);
                save_progress(&progress_file, &progress_tag, &offset, 0);
            }
        }
    }
    // u64'e sığmayan dilimler (çok dev aralıklar) doyurulur — pratikte zaten hiç bitmezler
    let to_u64_sat = |x: &BigUint| -> u64 {
        if *x > BigUint::from(u64::MAX) { u64::MAX } else { x.to_u64_digits().first().copied().unwrap_or(0) }
    };
    let phase1 = to_u64_sat(&(&stride - &offset));
    let stride_u64 = to_u64_sat(&stride);
    // (aşama başlangıçları, aşama içi ilerleme)
    let phase_starts = |adv: u64| -> (Vec<BigUint>, u64) {
        if mode == Mode::Random {
            return (slice_starts.clone(), adv);
        }
        if adv < phase1 {
            (slice_starts.iter().map(|k| k + &offset).collect(), adv)
        } else {
            (slice_starts.clone(), adv - phase1)
        }
    };
    let (mut starts, mut local) = phase_starts(advanced);
    let resume: Vec<BigUint> = starts.iter().map(|k| k + BigUint::from(local)).collect();
    if let Err(e) = gpu.load_starts(&resume) {
        eprintln!("❌ CUDA: {}", e);
        return;
    }

    let start_time = Instant::now();
    let mut iters: u32 = 1;
    let mut checked: u64 = 0;
    let mut last_print = Instant::now();
    let mut last_checked = 0u64;
    let mut found: Option<Found> = None;

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        let hit = match gpu.step(n, iters) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("\n❌ CUDA: {}", e);
                return;
            }
        };
        let dt = t0.elapsed();

        if let Some((t, off)) = hit {
            let key = &starts[t as usize] + BigUint::from(local + off as u64);
            checked += n as u64 * off as u64; // tahmini
            if cpu_h160(&key) == Some(target) {
                let kb = biguint_to_be32(&key);
                found = Some(Found {
                    key_hex: ec::bytes_to_hex(&kb),
                    wif: private_key_to_wif(&kb, true),
                    address: puzzle.address.to_string(),
                });
            } else {
                eprintln!("\n❌ GPU {:x} anahtarını bildirdi ama CPU doğrulaması tutmadı", key);
            }
            break;
        }
        let step_keys = iters as u64 * group;
        let before = advanced;
        advanced = advanced.saturating_add(step_keys);
        local = local.saturating_add(step_keys);
        checked += n as u64 * step_keys;

        // 1. aşamadan 2. aşamaya geçiş: dilim sonu aşıldı (taşan kısım komşu dilimin başını
        // tekrar tarar, zararsız) → dilim başından devam
        if mode == Mode::Sequential && before < phase1 && advanced >= phase1 && phase1 < stride_u64 {
            advanced = phase1;
            let (s2, l2) = phase_starts(advanced);
            starts = s2;
            local = l2;
            if let Err(e) = gpu.load_starts(&starts) {
                eprintln!("\n❌ CUDA: {}", e);
                return;
            }
        }

        // iters'i TARGET_STEP'e göre otomatik ayarla
        if dt < TARGET_STEP / 2 && iters < 1 << 16 {
            iters *= 2;
        } else if dt > TARGET_STEP * 2 && iters > 1 {
            iters /= 2;
        }

        match mode {
            Mode::Sequential => {
                if BigUint::from(advanced) >= stride {
                    break; // tüm aralık tarandı
                }
            }
            Mode::Random => {
                if advanced >= RANDOM_KEYS_PER_THREAD {
                    starts = make_starts(&mut rng);
                    advanced = 0;
                    local = 0;
                    if let Err(e) = gpu.load_starts(&starts) {
                        eprintln!("\n❌ CUDA: {}", e);
                        return;
                    }
                }
            }
        }

        if last_print.elapsed() >= Duration::from_secs(1) {
            let el = start_time.elapsed().as_secs_f64();
            let inst = (checked - last_checked) as f64 / last_print.elapsed().as_secs_f64();
            last_checked = checked;
            last_print = Instant::now();
            print!(
                "\r⏳ Taranan: {} | {:.1}s | Ortalama: {} | Anlık: {}        ",
                fmt_count(checked), el, fmt_speed(checked as f64 / el), fmt_speed(inst),
            );
            std::io::stdout().flush().ok();
            if mode == Mode::Sequential {
                save_progress(&progress_file, &progress_tag, &offset, advanced);
            }
        }
        if !throttle.is_zero() {
            std::thread::sleep(throttle);
        }
    }

    if mode == Mode::Sequential {
        if found.is_some() || BigUint::from(advanced) >= stride {
            std::fs::remove_file(&progress_file).ok(); // bulundu veya aralık tarandı
        } else {
            save_progress(&progress_file, &progress_tag, &offset, advanced);
            println!("\n   💾 İlerleme kaydedildi: {} — sonraki çalıştırma buradan devam eder", progress_file);
        }
    }

    let completed = mode == Mode::Sequential && found.is_none() && BigUint::from(advanced) >= stride;
    report(puzzle, found.as_ref(), checked, start_time.elapsed().as_secs_f64(), completed);
}

/// İlerleme dosyası: yapılandırma etiketi + `offset=<hex>` + `advanced=<N>`.
/// Etiket farklıysa ya da ofsetsiz eski biçimse, eski dosya `.old` olarak saklanıp baştan başlanır.
fn load_progress(path: &str, tag: &str) -> Option<(BigUint, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let parsed = (|| {
        if lines.next()? != tag {
            return None;
        }
        let off = BigUint::from_str_radix(lines.next()?.strip_prefix("offset=")?.trim(), 16).ok()?;
        let adv = lines.next()?.strip_prefix("advanced=")?.trim().parse().ok()?;
        Some((off, adv))
    })();
    if parsed.is_none() {
        let old = format!("{path}.old");
        std::fs::rename(path, &old).ok();
        eprintln!("   ⚠️  {} eski biçimde ya da başka bir yapılandırmaya ait — {} olarak saklandı, yeni ofsetle başlanıyor", path, old);
    }
    parsed
}

/// Atomik yazma (tmp + rename), kesinti yarım dosya bırakmasın diye.
fn save_progress(path: &str, tag: &str, offset: &BigUint, advanced: u64) {
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, format!("{tag}\noffset={offset:x}\nadvanced={advanced}\n")).is_ok() {
        std::fs::rename(&tmp, path).ok();
    }
}

// ═════════════════════════ Bakiyeli adres taraması (bloom) ═════════════════════════
//
// Tek bir puzzle adresi yerine, indirilmiş bakiyeli adres listesine karşı tarama.
// Üretilen her sıkıştırılmış adresin hash160'ı GPU'daki bloom filtresinde aranır;
// bloom-pozitif adaylar CPU'da kesin kümeyle doğrulanır (yanlış pozitifler elenir).

use std::collections::HashSet;
use std::io::{BufRead, BufReader};

const SCAN_START_HEX: &str = "1"; // tüm anahtar uzayı: 1 .. n-1 (random başlangıçlar)
const SCAN_END_HEX: &str = "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364140";

/// hash160 → iki 64-bit değer. gpu/search.cu içindeki bloom_ab ile BİREBİR aynı olmalı.
fn bloom_ab(h: &[u8; 20]) -> (u64, u64) {
    let w = |i: usize| u32::from_le_bytes([h[4 * i], h[4 * i + 1], h[4 * i + 2], h[4 * i + 3]]) as u64;
    let a = w(0) | (w(1) << 32);
    let mut b = (w(2) | (w(3) << 32)) ^ w(4).wrapping_mul(0x9E3779B97F4A7C15);
    b |= 1;
    (a, b)
}

struct Bloom {
    words: Vec<u32>,
    nbits: u64, // 2'nin kuvveti
    mask: u64,
    k: u32,
}

impl Bloom {
    fn new(elem_count: usize) -> Self {
        let m = elem_count.max(1) as u64;
        // ~64 bit/eleman → düşük yanlış pozitif, sonra 2'nin kuvvetine yuvarla
        let mut nbits: u64 = 1 << 20;
        while nbits < m.saturating_mul(64) {
            nbits <<= 1;
        }
        // optimal k = (nbits/m)·ln2, [4,16] ile sınırla
        let k = (((nbits as f64 / m as f64) * std::f64::consts::LN_2).round() as u32).clamp(4, 16);
        Bloom { words: vec![0u32; (nbits >> 5) as usize], nbits, mask: nbits - 1, k }
    }

    fn insert(&mut self, h: &[u8; 20]) {
        let (a, b) = bloom_ab(h);
        for i in 0..self.k as u64 {
            let bit = a.wrapping_add(i.wrapping_mul(b)) & self.mask;
            self.words[(bit >> 5) as usize] |= 1u32 << (bit & 31);
        }
    }
}

/// Dosyadan bakiyeli adresleri oku. Her satır: adres veya "adres<TAB>bakiye".
/// Sadece P2PKH ("1…") adresleri alınır (taramamız yalnızca bu tipi üretir).
/// Döner: (hash160 kümesi, atlanan satır sayısı).
fn load_addresses(path: &str) -> Result<(HashSet<[u8; 20]>, u64), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {}", path, e))?;
    // .gz ise şeffaf aç, değilse düz oku
    let reader: Box<dyn BufRead> = if path.ends_with(".gz") {
        Box::new(BufReader::new(flate2::read::MultiGzDecoder::new(file)))
    } else {
        Box::new(BufReader::new(file))
    };
    let mut set = HashSet::new();
    let mut skipped = 0u64;
    for line in reader.lines() {
        let line = line.map_err(|e| e.to_string())?;
        let addr = line.split([',', '\t', ' ']).next().unwrap_or("").trim();
        if addr.is_empty() || addr == "address" {
            continue;
        }
        match address_to_h160(addr) {
            Some(h) => {
                set.insert(h);
            }
            None => skipped += 1, // 3… / bc1… / başlık vs.
        }
    }
    Ok((set, skipped))
}

/// Bloom hattını baştan sona sına: bilinen bir anahtarın (0x1abcd) sıkıştırılmış
/// adresini filtreye koy, o anahtardan hemen önce başla, adım at ve adayın geri
/// gelip CPU doğrulamasının tuttuğunu kontrol et. İndirmeye gerek yok.
fn scan_self_test(gpu: &Gpu) -> Result<(), String> {
    let key = BigUint::from(0x1abcdu32);
    let hc = cpu_h160(&key).ok_or("cpu nokta")?; // sıkıştırılmış
    let hu = cpu_h160_uncompressed(&key).ok_or("cpu nokta")?; // sıkıştırılmamış
    let mut set = HashSet::new();
    set.insert(hc);
    set.insert(hu);
    let mut bloom = Bloom::new(2);
    bloom.insert(&hc);
    bloom.insert(&hu);
    gpu.set_bloom(&bloom)?;

    let start = &key - BigUint::one(); // ilk taranan anahtar = key
    gpu.load_starts(std::slice::from_ref(&start))?;
    let cands = gpu.step_bloom(1, 1, unsafe { bk_gpu_cand_cap() })?;
    // Hem sıkıştırılmış (üst bit 0) hem sıkıştırılmamış (üst bit 1) aday gelmeli ve
    // ilgili CPU hash'i kümeyle tutmalı — iki hash yolunu da doğrular.
    let (mut ok_c, mut ok_u) = (false, false);
    for (t, off_raw) in &cands {
        if *t != 0 {
            continue;
        }
        let uncompressed = off_raw & 0x8000_0000 != 0;
        let k = &start + BigUint::from((off_raw & 0x7fff_ffff) as u64);
        if uncompressed {
            if cpu_h160_uncompressed(&k) == Some(hu) {
                ok_u = true;
            }
        } else if cpu_h160(&k) == Some(hc) {
            ok_c = true;
        }
    }
    match (ok_c, ok_u) {
        (true, true) => Ok(()),
        _ => Err(format!(
            "bloom yolu: sıkıştırılmış={} sıkıştırılmamış={} (adaylar: {:?})",
            ok_c, ok_u, cands
        )),
    }
}

pub fn run_scan(path: &str, intensity: Intensity) {
    let pause = Duration::from_millis(intensity.throttle_ms());

    let gpu = match Gpu::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("❌ CUDA: {}", e);
            return;
        }
    };
    println!("\n🖥  GPU: {} | grup: 1 ters almada {} anahtar", gpu.name, gpu.group);

    print!("   Bloom hattı self-test...");
    std::io::stdout().flush().ok();
    if let Err(e) = scan_self_test(&gpu) {
        eprintln!("\n❌ Self-test başarısız: {}", e);
        return;
    }
    println!(" tamam");

    print!("   Adres listesi okunuyor: {} ...", path);
    std::io::stdout().flush().ok();
    let (set, skipped) = match load_addresses(path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("\n❌ Liste okunamadı: {}", e);
            return;
        }
    };
    if set.is_empty() {
        eprintln!("\n❌ Listede P2PKH (1…) adresi bulunamadı");
        return;
    }
    println!(" {} P2PKH adres ({} satır atlandı: 3…/bc1…)", fmt_count(set.len() as u64), fmt_count(skipped));

    print!("   Bloom filtresi kuruluyor...");
    std::io::stdout().flush().ok();
    let mut bloom = Bloom::new(set.len());
    for h in &set {
        bloom.insert(h);
    }
    let mb = bloom.words.len() * 4 / (1 << 20);
    println!(" {} MB, k={}", mb, bloom.k);
    if let Err(e) = gpu.set_bloom(&bloom) {
        eprintln!("❌ CUDA: {}", e);
        return;
    }
    drop(bloom); // bit haritası artık GPU'da

    // self-test: listedeki bir adresin anahtarını bilmeden doğrulayamayız, ama
    // bilinen bir anahtarı (test puzzle 0x1abcd) listeye geçici ekleyip bloom+CPU
    // yolunu sınamak yerine, burada temel hash160 self-test'i yeterli.
    if let Err(e) = self_test(&gpu) {
        eprintln!("❌ Self-test başarısız: {}", e);
        return;
    }
    println!("   GPU/CPU self-test tamam | Durdurmak için Ctrl+C\n");

    let range_start = BigUint::from_str_radix(SCAN_START_HEX, 16).unwrap();
    let range_end = BigUint::from_str_radix(SCAN_END_HEX, 16).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let sc = Arc::clone(&stop);
    ctrlc::set_handler(move || sc.store(true, Ordering::Relaxed)).ok();

    let n = MAX_THREADS;
    let cap = unsafe { bk_gpu_cand_cap() };
    let mut rng = rand::thread_rng();

    // K_t = rastgele başlangıç − 1 (iş parçacığı K_t+1, K_t+2, … tarar)
    let make_starts = |rng: &mut rand::rngs::ThreadRng| -> Vec<BigUint> {
        (0..n).map(|_| random_in_range(rng, &range_start, &range_end) - BigUint::one()).collect()
    };
    let mut starts = make_starts(&mut rng);
    if let Err(e) = gpu.load_starts(&starts) {
        eprintln!("❌ CUDA: {}", e);
        return;
    }

    let start_time = Instant::now();
    let mut iters: u32 = 1;
    let mut advanced: u64 = 0;
    let mut checked: u64 = 0;
    let mut hits = 0u64;
    let mut last_print = Instant::now();
    let mut last_checked = 0u64;

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        let cands = match gpu.step_bloom(n, iters, cap) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("\n❌ CUDA: {}", e);
                return;
            }
        };
        let dt = t0.elapsed();

        for (t, off_raw) in &cands {
            // offset'in üst biti: 0 = sıkıştırılmış, 1 = sıkıştırılmamış adres
            let uncompressed = off_raw & 0x8000_0000 != 0;
            let off = (off_raw & 0x7fff_ffff) as u64;
            let key = &starts[*t as usize] + BigUint::from(advanced + off);
            // GPU hangi adresi bildirmişse CPU'da aynısını hesaplayıp kümede ara
            let h = if uncompressed { cpu_h160_uncompressed(&key) } else { cpu_h160(&key) };
            if let Some(h) = h {
                if set.contains(&h) {
                    hits += 1;
                    let kb = biguint_to_be32(&key);
                    let addr = addr_from_h160(&h);
                    let text = format!(
                        "Bitkee tarama EŞLEŞME ({})\n  Adres: {}\n  HEX:   {}\n  WIF:   {}\n",
                        if uncompressed { "sıkıştırılmamış" } else { "sıkıştırılmış" },
                        addr, ec::bytes_to_hex(&kb),
                        private_key_to_wif(&kb, !uncompressed),
                    );
                    append_found(&text);
                    println!("\n\n╔══════════════════════════════════════════════════════╗");
                    println!("║         💰 BAKİYELİ ADRES EŞLEŞTİ!                   ║");
                    println!("╚══════════════════════════════════════════════════════╝");
                    print!("{}", text);
                    println!("   📄 scan_found.txt dosyasına kaydedildi");
                }
            }
        }

        let step_keys = iters as u64 * gpu.group as u64;
        advanced += step_keys;
        checked += n as u64 * step_keys;

        if dt < TARGET_STEP / 2 && iters < 1 << 16 {
            iters *= 2;
        } else if dt > TARGET_STEP * 2 && iters > 1 {
            iters /= 2;
        }

        if advanced >= RANDOM_KEYS_PER_THREAD {
            starts = make_starts(&mut rng);
            advanced = 0;
            if let Err(e) = gpu.load_starts(&starts) {
                eprintln!("\n❌ CUDA: {}", e);
                return;
            }
        }

        if last_print.elapsed() >= Duration::from_secs(1) {
            let el = start_time.elapsed().as_secs_f64();
            let inst = (checked - last_checked) as f64 / last_print.elapsed().as_secs_f64();
            last_checked = checked;
            last_print = Instant::now();
            print!(
                "\r⏳ Taranan: {} | {:.1}s | Ortalama: {} | Anlık: {} | eşleşme: {}        ",
                fmt_count(checked), el, fmt_speed(checked as f64 / el), fmt_speed(inst), hits,
            );
            std::io::stdout().flush().ok();
        }
        if !pause.is_zero() {
            std::thread::sleep(pause);
        }
    }

    let el = start_time.elapsed().as_secs_f64();
    println!(
        "\n\n⏹  Durduruldu. Taranan: {} / {:.1}sn ({}) | eşleşme: {}",
        fmt_count(checked), el, fmt_speed(checked as f64 / el), hits,
    );
}

fn append_found(text: &str) {
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("scan_found.txt") {
        f.write_all(text.as_bytes()).ok();
    }
}

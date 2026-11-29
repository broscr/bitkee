// Normal mod — webdeki gibi (src/App.js: generateRandomPage + checkBalances):
// 128 anahtarlık rastgele sayfa → sıkıştırılmamış + sıkıştırılmış adresler → blockchain.info
// ile bakiye. final_balance > 0 → dur ve anahtarları kaydet; total_received > 0 → geçmiş.

use crate::{addr_from_h160, biguint_to_be32, ec, fmt_count, hash160, private_key_to_wif, Intensity};
use num_bigint::BigUint;
use num_traits::{Num, One, Zero};
use rand::Rng;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PER_PAGE: u64 = 128; // webdeki ADDRESSES_PER_BATCH
const MAX_KEY_HEX: &str = "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364140";
const HISTORY_FILE: &str = "normal_history.txt";
const FOUND_FILE: &str = "normal_found.txt";

struct Entry {
    key: BigUint,
    uncompressed: String,
    compressed: String,
}

#[derive(Default, Clone, Copy)]
struct Balance {
    final_balance: u64,
    total_received: u64,
}

fn max_key() -> BigUint {
    BigUint::from_str_radix(MAX_KEY_HEX, 16).unwrap()
}

fn max_page() -> BigUint {
    (max_key() - BigUint::one()) / BigUint::from(PER_PAGE) + BigUint::one()
}

fn rand_between(rng: &mut impl Rng, lo: &BigUint, hi: &BigUint) -> BigUint {
    // [lo, hi] içinde düzgün dağılımlı
    let span = hi - lo + BigUint::one();
    let bytes: [u8; 40] = {
        let mut b = [0u8; 40];
        rng.fill(&mut b[..]);
        b
    };
    lo + BigUint::from_bytes_be(&bytes) % span
}

/// Webdeki generateRandomPage ile aynı mantık: %70 tamamen rastgele, %20 stratejik
/// aralıklar (ilk %10 / orta / son %10), %10 karşı yarı.
/// Yeni sayfa mevcut sayfaya 100'den yakın olamaz.
fn random_page(rng: &mut impl Rng, current: Option<&BigUint>) -> BigUint {
    let maxp = max_page();
    let one = BigUint::one();
    loop {
        let r: f64 = rng.gen();
        let page = if r < 0.7 {
            rand_between(rng, &one, &maxp)
        } else if r < 0.9 {
            let ranges = [
                (one.clone(), &maxp / 10u32),
                (&maxp / 4u32, &maxp * 3u32 / 4u32),
                (&maxp * 9u32 / 10u32, maxp.clone()),
            ];
            let (lo, hi) = &ranges[rng.gen_range(0..ranges.len())];
            rand_between(rng, lo, hi)
        } else {
            let mid = &maxp / 2u32;
            match current {
                Some(c) if *c < mid => rand_between(rng, &(&mid + 1u32), &maxp),
                Some(_) => rand_between(rng, &one, &mid),
                None => rand_between(rng, &one, &maxp),
            }
        };
        let too_close = current.map_or(false, |c| {
            let d = if &page > c { &page - c } else { c - &page };
            d < BigUint::from(100u32)
        });
        if !too_close {
            return page;
        }
    }
}

fn page_entries(page: &BigUint) -> Vec<Entry> {
    let start = (page - BigUint::one()) * BigUint::from(PER_PAGE) + BigUint::one();
    let max = max_key();
    (0..PER_PAGE)
        .map(|i| &start + BigUint::from(i))
        .filter(|k| !k.is_zero() && *k <= max)
        .filter_map(|key| {
            let pt = ec::point_from_scalar_be(&biguint_to_be32(&key))?;
            let mut unc = [0u8; 65];
            unc[0] = 0x04;
            unc[1..33].copy_from_slice(&ec::fe_to_be(&pt.x));
            unc[33..].copy_from_slice(&ec::fe_to_be(&pt.y));
            Some(Entry {
                uncompressed: addr_from_h160(&hash160(&unc)),
                compressed: addr_from_h160(&hash160(&ec::compressed_pubkey(&pt))),
                key,
            })
        })
        .collect()
}

enum FetchError {
    RateLimited,
    Other(String),
}

fn fetch_balances(addrs: &[&str]) -> Result<std::collections::HashMap<String, Balance>, FetchError> {
    let url = format!("https://blockchain.info/balance?active={}", addrs.join(","));
    let resp = ureq::get(&url).timeout(Duration::from_secs(30)).call();
    let body: serde_json::Value = match resp {
        Ok(r) => r.into_json().map_err(|e| FetchError::Other(e.to_string()))?,
        Err(ureq::Error::Status(429, _)) => return Err(FetchError::RateLimited),
        Err(e) => return Err(FetchError::Other(e.to_string())),
    };
    let mut out = std::collections::HashMap::new();
    for a in addrs {
        let v = &body[*a];
        out.insert(
            a.to_string(),
            Balance {
                final_balance: v["final_balance"].as_u64().unwrap_or(0),
                total_received: v["total_received"].as_u64().unwrap_or(0),
            },
        );
    }
    Ok(out)
}

fn btc(sats: u64) -> String {
    format!("{:.8} BTC", sats as f64 / 1e8)
}

fn append(path: &str, text: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        f.write_all(text.as_bytes()).ok();
    }
}

/// page: Some(N) — tek sayfayı kontrol et; None — rastgele sayfalarla otomatik mod.
pub fn run_normal(page: Option<BigUint>, intensity: Intensity) {
    let pause = match intensity {
        Intensity::Eco => Duration::from_secs(5),
        Intensity::Normal => Duration::from_secs(2),
        Intensity::Turbo => Duration::from_millis(300),
    };
    let single = page.is_some();
    println!("\n🌐 Normal mod (webdeki gibi): sayfa = {} anahtar, sıkıştırılmamış + sıkıştırılmış adresler", PER_PAGE);
    println!("   Bakiye: blockchain.info | sayfalar arası bekleme: {:?}", pause);
    println!("   Toplam sayfa: {}", max_page());
    if !single {
        println!("   Durdurmak için Ctrl+C\n");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let sc = Arc::clone(&stop);
    ctrlc::set_handler(move || sc.store(true, Ordering::Relaxed)).ok();

    let mut rng = rand::thread_rng();
    let mut current: Option<BigUint> = None;
    let mut next = page;
    let (mut pages, mut addrs_checked, mut with_history) = (0u64, 0u64, 0u64);
    let started = Instant::now();
    let mut backoff = Duration::from_secs(10);

    while !stop.load(Ordering::Relaxed) {
        let page = next.take().unwrap_or_else(|| random_page(&mut rng, current.as_ref()));
        let entries = page_entries(&page);
        let unc: Vec<&str> = entries.iter().map(|e| e.uncompressed.as_str()).collect();
        let cmp: Vec<&str> = entries.iter().map(|e| e.compressed.as_str()).collect();

        let result = fetch_balances(&unc).and_then(|a| fetch_balances(&cmp).map(|b| (a, b)));
        let (bu, bc) = match result {
            Ok(r) => {
                backoff = Duration::from_secs(10);
                r
            }
            Err(e) => {
                match e {
                    FetchError::RateLimited => eprintln!("\n⚠️  blockchain.info: istek limiti (429), {:?} bekleniyor", backoff),
                    FetchError::Other(m) => eprintln!("\n⚠️  İstek hatası: {} — {:?} sonra tekrar denenecek", m, backoff),
                }
                next = Some(page); // aynı sayfayı tekrar dene, atlama
                sleep_unless_stopped(&stop, backoff);
                backoff = (backoff * 2).min(Duration::from_secs(120));
                continue;
            }
        };

        pages += 1;
        addrs_checked += 2 * entries.len() as u64;
        let mut page_final = 0u64;
        let mut page_received = 0u64;
        let mut hits = String::new();
        for e in &entries {
            let u = bu.get(&e.uncompressed).copied().unwrap_or_default();
            let c = bc.get(&e.compressed).copied().unwrap_or_default();
            page_final += u.final_balance + c.final_balance;
            page_received += u.total_received + c.total_received;
            if u.total_received + c.total_received > 0 {
                let kb = biguint_to_be32(&e.key);
                hits += &format!(
                    "  key {} | {} bal {} recv {} | {} bal {} recv {}\n    WIF(u) {} | WIF(c) {}\n",
                    ec::bytes_to_hex(&kb),
                    e.uncompressed, btc(u.final_balance), btc(u.total_received),
                    e.compressed, btc(c.final_balance), btc(c.total_received),
                    private_key_to_wif(&kb, false), private_key_to_wif(&kb, true),
                );
            }
        }

        if page_final > 0 {
            let text = format!("Bitkee normal BULUNDU — sayfa {}\n{}\n", page, hits);
            append(FOUND_FILE, &text);
            append(HISTORY_FILE, &text);
            println!("\n\n╔══════════════════════════════════════════════════════╗");
            println!("║         💰 BAKİYELİ ADRES BULUNDU!                   ║");
            println!("╚══════════════════════════════════════════════════════╝");
            println!("   Sayfa: {}\n{}", page, hits);
            println!("   📄 Kaydedildi: {}", FOUND_FILE);
            return;
        }
        if page_received > 0 {
            with_history += 1;
            append(HISTORY_FILE, &format!("Sayfa {} — geçmiş var ({} alınmış)\n{}\n", page, btc(page_received), hits));
            println!("\n🕘 Sayfa {} — adreslerin geçmişi var ({}), kaydedildi: {}", page, btc(page_received), HISTORY_FILE);
        }

        if single {
            println!("✅ Sayfa {}: {} adres, bakiye 0, geçmiş: {}", page, 2 * entries.len(), if page_received > 0 { "var" } else { "yok" });
            return;
        }
        print!(
            "\r⏳ Sayfa: {} | adres: {} | geçmişli: {} | {:.0}s | son: {}…        ",
            fmt_count(pages), fmt_count(addrs_checked), with_history, started.elapsed().as_secs_f64(),
            &page.to_string()[..page.to_string().len().min(12)],
        );
        std::io::stdout().flush().ok();
        current = Some(page);
        sleep_unless_stopped(&stop, pause);
    }
    println!("\n\n⏹  Durduruldu. Sayfa: {} | adres: {} | geçmişli: {}", fmt_count(pages), fmt_count(addrs_checked), with_history);
}

fn sleep_unless_stopped(stop: &AtomicBool, d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

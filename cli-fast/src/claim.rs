// Güvenli çekim (claim): bulunan puzzle anahtarıyla adresteki tüm UTXO'ları tek bir
// hedef adrese gönderen işlemi ÇEVRİMDIŞI imzalar ve ham hex olarak dosyaya yazar.
//
// ÖNEMLİ: Bu araç işlemi ASLA kendisi yayınlamaz. Harcama işlemi açık anahtarı ortaya
// çıkarır; 71-74 bitlik bir anahtar, açık anahtar bilindiğinde Kangaroo ile dakikalar
// içinde bulunur ve public mempool'daki işlem daha yüksek ücretli bir işlemle ezilebilir.
// Ham işlem public mempool'a değil, doğrudan bir madenci havuzuna (ör. MARA Slipstream)
// özel olarak iletilmelidir.

use k256::ecdsa::signature::hazmat::PrehashSigner;
use k256::ecdsa::{Signature, SigningKey};
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};
use std::time::Duration;

const DUST_LIMIT: u64 = 546;
// Sıkıştırılmış P2PKH girdisinin yaklaşık boyutu (imza 72 bayta kadar): 32+4+1+107+4 = 148
const P2PKH_INPUT_VSIZE: u64 = 148;

pub enum KeySource {
    /// Komut satırından (--key) — kabuk geçmişine düşer, önerilmez.
    Arg(String),
    /// Dosyadan (--key-file): puzzle_<id>_found.txt ya da yalnızca anahtarı içeren dosya.
    File(String),
    /// Gizli girişle sorulur (varsayılan): ekrana ve geçmişe yazılmaz.
    Prompt,
}

pub struct ClaimArgs {
    pub key: KeySource,
    pub to: String,
    pub fee_rate: f64,          // sat/vB
    pub utxo_file: Option<String>, // mempool.space /utxo biçiminde JSON (çevrimdışı kullanım)
    pub min_utxo: Option<u64>,  // bu değerin altındaki UTXO'lar atlanır (sat)
}

#[derive(Clone, Debug)]
pub struct Utxo {
    pub txid: [u8; 32], // görüntülenen (big-endian) sırada
    pub vout: u32,
    pub value: u64,
}

fn sha256d(data: &[u8]) -> [u8; 32] {
    let h = Sha256::digest(Sha256::digest(data));
    let mut out = [0u8; 32];
    out.copy_from_slice(&h);
    out
}

fn hash160(data: &[u8]) -> [u8; 20] {
    let rmd = Ripemd160::digest(Sha256::digest(data));
    let mut out = [0u8; 20];
    out.copy_from_slice(&rmd);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim().trim_start_matches("0x");
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

// ── anahtar ──

/// HEX (64 karaktere kadar) ya da sıkıştırılmış WIF (K/L…) kabul eder.
pub fn parse_key(s: &str) -> Result<SigningKey, String> {
    let s = s.trim();
    let bytes: [u8; 32] = if s.starts_with('K') || s.starts_with('L') || s.starts_with('5') {
        let raw = bs58::decode(s).into_vec().map_err(|e| format!("WIF çözülemedi: {e}"))?;
        if raw.len() < 37 || raw[0] != 0x80 {
            return Err("Geçersiz WIF (mainnet 0x80 bekleniyor)".into());
        }
        let (payload, check) = raw.split_at(raw.len() - 4);
        if &sha256d(payload)[..4] != check {
            return Err("WIF sağlama toplamı hatalı".into());
        }
        if payload.len() != 34 || payload[33] != 0x01 {
            return Err("Sıkıştırılmamış WIF desteklenmiyor (puzzle adresleri sıkıştırılmış anahtar kullanır)".into());
        }
        payload[1..33].try_into().unwrap()
    } else {
        let s = s.trim_start_matches("0x");
        if s.is_empty() || s.len() > 64 {
            return Err("HEX anahtar 1-64 karakter olmalı".into());
        }
        let padded = format!("{:0>64}", s);
        unhex(&padded).ok_or("Geçersiz HEX")?.try_into().unwrap()
    };
    SigningKey::from_bytes((&bytes).into()).map_err(|_| "Anahtar secp256k1 aralığında değil".to_string())
}

pub fn compressed_pubkey(sk: &SigningKey) -> [u8; 33] {
    let ep = sk.verifying_key().to_encoded_point(true);
    ep.as_bytes().try_into().unwrap()
}

pub fn p2pkh_address(h160: &[u8; 20]) -> String {
    let mut payload = vec![0x00u8];
    payload.extend_from_slice(h160);
    let c = sha256d(&payload);
    payload.extend_from_slice(&c[..4]);
    bs58::encode(payload).into_string()
}

// ── hedef adres → scriptPubKey ──

const BECH32_CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

fn bech32_polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    let mut chk: u32 = 1;
    for &v in values {
        let b = chk >> 25;
        chk = ((chk & 0x1ffffff) << 5) ^ v as u32;
        for (i, g) in GEN.iter().enumerate() {
            if (b >> i) & 1 == 1 {
                chk ^= g;
            }
        }
    }
    chk
}

fn convert_bits(data: &[u8], from: u32, to: u32) -> Option<Vec<u8>> {
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::new();
    let maxv = (1u32 << to) - 1;
    for &v in data {
        if (v as u32) >> from != 0 {
            return None;
        }
        acc = (acc << from) | v as u32;
        bits += from;
        while bits >= to {
            bits -= to;
            out.push(((acc >> bits) & maxv) as u8);
        }
    }
    if bits >= from || ((acc << (to - bits)) & maxv) != 0 {
        return None; // BIP-173: dolgu bitleri sıfır olmalı, fazla dolgu yok
    }
    Some(out)
}

/// bc1… (segwit v0 = bech32, v1+ = bech32m) → (sürüm, program)
fn decode_segwit(addr: &str) -> Result<(u8, Vec<u8>), String> {
    if addr.chars().any(|c| c.is_ascii_uppercase()) && addr.chars().any(|c| c.is_ascii_lowercase()) {
        return Err("bech32 adreste karışık büyük/küçük harf".into());
    }
    let a = addr.to_ascii_lowercase();
    let pos = a.rfind('1').ok_or("bech32 ayırıcı yok")?;
    let (hrp, rest) = (&a[..pos], &a[pos + 1..]);
    if hrp != "bc" {
        return Err("Sadece mainnet (bc1…) adresleri kabul edilir".into());
    }
    if rest.len() < 7 {
        return Err("bech32 adres çok kısa".into());
    }
    let data: Vec<u8> = rest
        .bytes()
        .map(|c| BECH32_CHARSET.iter().position(|&x| x == c).map(|p| p as u8))
        .collect::<Option<_>>()
        .ok_or("bech32 adreste geçersiz karakter")?;
    let mut values: Vec<u8> = hrp.bytes().map(|b| b >> 5).collect();
    values.push(0);
    values.extend(hrp.bytes().map(|b| b & 31));
    values.extend_from_slice(&data);
    let pm = bech32_polymod(&values);
    let version = data[0];
    let expected = if version == 0 { 1 } else { 0x2bc830a3 };
    if pm != expected {
        return Err("bech32 sağlama toplamı hatalı".into());
    }
    let prog = convert_bits(&data[1..data.len() - 6], 5, 8).ok_or("bech32 veri dönüşümü hatalı")?;
    if version > 16 || prog.len() < 2 || prog.len() > 40 {
        return Err("Geçersiz segwit programı".into());
    }
    if version == 0 && prog.len() != 20 && prog.len() != 32 {
        return Err("segwit v0 program 20 ya da 32 bayt olmalı".into());
    }
    Ok((version, prog))
}

pub fn script_pubkey_for(addr: &str) -> Result<Vec<u8>, String> {
    let addr = addr.trim();
    if addr.to_ascii_lowercase().starts_with("bc1") {
        let (ver, prog) = decode_segwit(addr)?;
        let mut s = vec![if ver == 0 { 0x00 } else { 0x50 + ver }, prog.len() as u8];
        s.extend_from_slice(&prog);
        return Ok(s);
    }
    let raw = bs58::decode(addr).into_vec().map_err(|_| "Adres base58 çözülemedi".to_string())?;
    if raw.len() != 25 {
        return Err("Adres uzunluğu hatalı".into());
    }
    if sha256d(&raw[..21])[..4] != raw[21..] {
        return Err("Adres sağlama toplamı hatalı".into());
    }
    let h = &raw[1..21];
    match raw[0] {
        0x00 => Ok([&[0x76, 0xa9, 0x14][..], h, &[0x88, 0xac]].concat()),
        0x05 => Ok([&[0xa9, 0x14][..], h, &[0x87]].concat()),
        _ => Err("Sadece mainnet adresleri (1…, 3…, bc1…) kabul edilir".into()),
    }
}

fn p2pkh_script(h160: &[u8; 20]) -> Vec<u8> {
    [&[0x76, 0xa9, 0x14][..], h160, &[0x88, 0xac]].concat()
}

// ── UTXO'lar ──

fn parse_utxo_json(v: &serde_json::Value) -> Result<Vec<Utxo>, String> {
    let arr = v.as_array().ok_or("UTXO JSON bir dizi olmalı")?;
    arr.iter()
        .map(|u| {
            let txid_hex = u["txid"].as_str().ok_or("txid eksik")?;
            let txid: [u8; 32] = unhex(txid_hex).and_then(|b| b.try_into().ok()).ok_or("txid hatalı")?;
            let vout = u["vout"].as_u64().ok_or("vout eksik")? as u32;
            let value = u["value"].as_u64().ok_or("value eksik")?;
            Ok(Utxo { txid, vout, value })
        })
        .collect()
}

fn fetch_utxos(addr: &str) -> Result<Vec<Utxo>, String> {
    let url = format!("https://mempool.space/api/address/{addr}/utxo");
    let resp = ureq::get(&url)
        .timeout(Duration::from_secs(30))
        .call()
        .map_err(|e| format!("UTXO sorgusu başarısız: {e}"))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("UTXO yanıtı okunamadı: {e}"))?;
    parse_utxo_json(&v)
}

// ── işlem serileştirme / imzalama (legacy P2PKH, SIGHASH_ALL) ──

fn push_varint(buf: &mut Vec<u8>, n: u64) {
    match n {
        0..=0xfc => buf.push(n as u8),
        0xfd..=0xffff => {
            buf.push(0xfd);
            buf.extend_from_slice(&(n as u16).to_le_bytes());
        }
        0x10000..=0xffff_ffff => {
            buf.push(0xfe);
            buf.extend_from_slice(&(n as u32).to_le_bytes());
        }
        _ => {
            buf.push(0xff);
            buf.extend_from_slice(&n.to_le_bytes());
        }
    }
}

fn serialize(inputs: &[Utxo], script_sigs: &[Vec<u8>], out_value: u64, out_script: &[u8]) -> Vec<u8> {
    let mut tx = Vec::new();
    tx.extend_from_slice(&1u32.to_le_bytes()); // sürüm 1
    push_varint(&mut tx, inputs.len() as u64);
    for (u, ss) in inputs.iter().zip(script_sigs) {
        let mut txid_le = u.txid;
        txid_le.reverse();
        tx.extend_from_slice(&txid_le);
        tx.extend_from_slice(&u.vout.to_le_bytes());
        push_varint(&mut tx, ss.len() as u64);
        tx.extend_from_slice(ss);
        // 0xfffffffd: RBF açık (gerekirse aynı kanaldan ücret artırılabilir)
        tx.extend_from_slice(&0xffff_fffdu32.to_le_bytes());
    }
    push_varint(&mut tx, 1);
    tx.extend_from_slice(&out_value.to_le_bytes());
    push_varint(&mut tx, out_script.len() as u64);
    tx.extend_from_slice(out_script);
    tx.extend_from_slice(&0u32.to_le_bytes()); // locktime
    tx
}

pub struct SignedTx {
    pub raw: Vec<u8>,
    pub txid: String,
    pub fee: u64,
    pub out_value: u64,
    pub vsize: usize,
}

pub fn build_and_sign(
    sk: &SigningKey,
    inputs: &[Utxo],
    out_script: &[u8],
    fee_rate: f64,
) -> Result<SignedTx, String> {
    if inputs.is_empty() {
        return Err("Harcanacak UTXO yok".into());
    }
    let pubkey = compressed_pubkey(sk);
    let prev_script = p2pkh_script(&hash160(&pubkey));
    let total: u64 = inputs.iter().map(|u| u.value).sum();

    // tahmini boyut: 10 (sürüm+sayaçlar+locktime) + girdiler + çıktı (8 + varint + script)
    let est = 10 + P2PKH_INPUT_VSIZE * inputs.len() as u64 + 9 + out_script.len() as u64;
    let fee = (est as f64 * fee_rate).ceil() as u64;
    if total <= fee + DUST_LIMIT {
        return Err(format!("Toplam ({total} sat) ücreti ({fee} sat) karşılamıyor"));
    }
    let out_value = total - fee;

    let mut sigs = Vec::with_capacity(inputs.len());
    for i in 0..inputs.len() {
        let mut ss: Vec<Vec<u8>> = vec![Vec::new(); inputs.len()];
        ss[i] = prev_script.clone();
        let mut pre = serialize(inputs, &ss, out_value, out_script);
        pre.extend_from_slice(&1u32.to_le_bytes()); // SIGHASH_ALL
        let digest = sha256d(&pre);
        let sig: Signature = sk.sign_prehash(&digest).map_err(|e| format!("İmza hatası: {e}"))?;
        let sig = sig.normalize_s().unwrap_or(sig); // low-S (standartlık kuralı)
        let mut der = sig.to_der().as_bytes().to_vec();
        der.push(0x01);
        let mut script_sig = Vec::new();
        script_sig.push(der.len() as u8);
        script_sig.extend_from_slice(&der);
        script_sig.push(33);
        script_sig.extend_from_slice(&pubkey);
        sigs.push(script_sig);
    }
    let raw = serialize(inputs, &sigs, out_value, out_script);
    let mut id = sha256d(&raw);
    id.reverse();
    Ok(SignedTx { vsize: raw.len(), raw, txid: hex(&id), fee, out_value })
}

/// puzzle_<id>_found.txt biçiminde "Özel anahtar (HEX): …" satırını, yoksa dosyanın tamamını anahtar sayar.
fn read_key_file(path: &str) -> Result<String, String> {
    let txt = std::fs::read_to_string(path).map_err(|e| format!("{path} okunamadı: {e}"))?;
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("Özel anahtar (HEX):") {
            return Ok(rest.trim().to_string());
        }
    }
    let t = txt.trim();
    if t.is_empty() || t.lines().count() != 1 {
        return Err(format!("{path}: anahtar satırı bulunamadı (\"Özel anahtar (HEX): …\" ya da tek satır anahtar bekleniyor)"));
    }
    Ok(t.to_string())
}

// ── komut ──

pub fn run_claim(args: ClaimArgs) {
    if let Err(e) = claim(args) {
        eprintln!("❌ {e}");
        std::process::exit(1);
    }
}

fn claim(args: ClaimArgs) -> Result<(), String> {
    let sk = match &args.key {
        KeySource::Arg(k) => {
            eprintln!("⚠️  --key ile verilen anahtar kabuk geçmişine (~/.bash_history) yazılır.");
            eprintln!("   Bundan sonra --key-file kullan ya da --key'i hiç verme (gizli giriş istenir).");
            parse_key(k)?
        }
        KeySource::File(path) => parse_key(&read_key_file(path)?)?,
        KeySource::Prompt => {
            let k = dialoguer::Password::new()
                .with_prompt("🔑 Özel anahtar (HEX ya da WIF, ekranda görünmez)")
                .interact()
                .map_err(|e| format!("Anahtar okunamadı: {e}"))?;
            parse_key(&k)?
        }
    };
    let pubkey = compressed_pubkey(&sk);
    let from = p2pkh_address(&hash160(&pubkey));
    let out_script = script_pubkey_for(&args.to)?;
    if out_script == p2pkh_script(&hash160(&pubkey)) {
        return Err("Hedef adres, anahtarın kendi adresiyle aynı".into());
    }
    if !(args.fee_rate > 0.0 && args.fee_rate < 10_000.0) {
        return Err("--fee sat/vB cinsinden 0 ile 10000 arasında olmalı".into());
    }

    println!("\n🔐 Güvenli çekim — işlem çevrimdışı imzalanır, YAYINLANMAZ");
    println!("   Kaynak adres: {from}");
    println!("   Hedef adres:  {}", args.to.trim());
    println!("   Ücret oranı:  {} sat/vB", args.fee_rate);

    let mut utxos = match &args.utxo_file {
        Some(path) => {
            let txt = std::fs::read_to_string(path).map_err(|e| format!("{path} okunamadı: {e}"))?;
            let v: serde_json::Value = serde_json::from_str(&txt).map_err(|e| format!("{path} JSON değil: {e}"))?;
            parse_utxo_json(&v)?
        }
        None => {
            println!("   UTXO'lar mempool.space'ten alınıyor (sadece adres sorgulanır, anahtar gönderilmez)...");
            fetch_utxos(&from)?
        }
    };
    let found = utxos.len();

    // ekonomik olmayan (değeri kendi girdi ücretinden düşük) ve kullanıcı eşiği altındaki UTXO'ları at
    let input_cost = (P2PKH_INPUT_VSIZE as f64 * args.fee_rate).ceil() as u64;
    let min = args.min_utxo.unwrap_or(0).max(input_cost + 1);
    utxos.retain(|u| u.value >= min);
    utxos.sort_by(|a, b| b.value.cmp(&a.value));
    let total: u64 = utxos.iter().map(|u| u.value).sum();
    println!(
        "   UTXO: {} bulundu, {} kullanılıyor (< {} sat olanlar atlandı) — toplam {:.8} BTC",
        found, utxos.len(), min, total as f64 / 1e8
    );

    let tx = build_and_sign(&sk, &utxos, &out_script, args.fee_rate)?;
    let raw_hex = hex(&tx.raw);
    let fname = format!("claim_{from}.tx.hex");
    std::fs::write(&fname, format!("{raw_hex}\n")).map_err(|e| format!("{fname} yazılamadı: {e}"))?;

    println!("\n✅ İşlem imzalandı");
    println!("   txid:      {}", tx.txid);
    println!("   boyut:     {} bayt", tx.vsize);
    println!("   ücret:     {} sat ({:.1} sat/vB gerçek)", tx.fee, tx.fee as f64 / tx.vsize as f64);
    println!("   gönderilen:{:.8} BTC", tx.out_value as f64 / 1e8);
    println!("   📄 Ham işlem: {fname}");
    println!();
    println!("⚠️  ŞİMDİ NE YAPMALI");
    println!("   1. Bu hex'i public mempool'a GÖNDERME: mempool.space/tx/push, blockstream.info,");
    println!("      blockchain.info/pushtx, kendi node'un ile sendrawtransaction vb. KULLANMA.");
    println!("      Açık anahtar görünür görünmez botlar Kangaroo ile anahtarı bulup işlemini ezer.");
    println!("   2. Hex'i doğrudan bir madenci havuzuna özel olarak ilet (ör. MARA Slipstream:");
    println!("      https://slipstream.mara.com — formun mempool'a yansıtmadığını gönderirken kontrol et).");
    println!("   3. İşlem bloğa girene kadar bekle; txid'yi blok gezgininde takip et.");
    println!("   4. Bu dosya özel anahtara eşdeğer DEĞİL ama imzalı işlemdir; paylaşma.");
    println!("   5. Ödül onaylandıktan sonra puzzle_<id>_found.txt dosyasını sil (anahtar düz metin);");
    println!("      --key kullandıysan geçmişi temizle: history -d <satır> ya da ~/.bash_history'yi düzenle.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_1_address() {
        let sk = parse_key("1").unwrap();
        assert_eq!(p2pkh_address(&hash160(&compressed_pubkey(&sk))), "1BgGZ9tcN4rm9KBzDn7KprQz87SZ26SAMH");
        let wif = parse_key("KwDiBf89QgGbjEhKnhXJuH7LrciVrZi3qYjgd9M7rFU73sVHnoWn").unwrap();
        assert_eq!(wif.to_bytes(), sk.to_bytes());
    }

    #[test]
    fn key_file_formats() {
        let dir = std::env::temp_dir();
        let a = dir.join("bitkee_kf_a.txt");
        std::fs::write(&a, "Bitcoin Puzzle BULUNDU\n\nÖzel anahtar (HEX): 000000000000000000000000000000000000000000000000000000000001abcd\nÖzel anahtar (WIF): x\n").unwrap();
        assert_eq!(parse_key(&read_key_file(a.to_str().unwrap()).unwrap()).unwrap().to_bytes(), parse_key("1abcd").unwrap().to_bytes());
        let b = dir.join("bitkee_kf_b.txt");
        std::fs::write(&b, "1abcd\n").unwrap();
        assert_eq!(read_key_file(b.to_str().unwrap()).unwrap(), "1abcd");
        std::fs::remove_file(a).ok();
        std::fs::remove_file(b).ok();
    }

    #[test]
    fn address_scripts() {
        // BIP-173 / BIP-350 test vektörleri
        assert_eq!(
            hex(&script_pubkey_for("BC1QW508D6QEJXTDG4Y5R3ZARVARY0C5XW7KV8F3T4").unwrap()),
            "0014751e76e8199196d454941c45d1b3a323f1433bd6"
        );
        assert_eq!(
            hex(&script_pubkey_for("bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0").unwrap()),
            "512079be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
        );
        // v1 adres bech32 (bech32m değil) checksum ile reddedilmeli
        assert!(script_pubkey_for("bc1pw508d6qejxtdg4y5r3zarvary0c5xw7kw508d6qejxtdg4y5r3zarvary0c5xw7k7grplx").is_err());
        assert_eq!(
            hex(&script_pubkey_for("1BgGZ9tcN4rm9KBzDn7KprQz87SZ26SAMH").unwrap()),
            "76a914751e76e8199196d454941c45d1b3a323f1433bd688ac"
        );
        assert!(script_pubkey_for("1BgGZ9tcN4rm9KBzDn7KprQz87SZ26SAMJ").is_err());
    }
}

# bitkee-fast — hızlı CLI puzzle çözücü

**batch inversion** ile yerel, çok iş parçacıklı anahtar taraması (her anahtar için `k·G`
çarpımı yerine artımlı nokta toplama).
Mac M4'te (10 çekirdek) **~6.5M anahtar/sn** — eski `cli/`'den yaklaşık 34 kat hızlı.
NVIDIA GPU ile **~930M anahtar/sn** (aşağıya bak).

---

## Nasıl çalıştırılır (kısa sürüm)

```bash
./cli-fast/target/release/bitkee-fast
```

Menü açılır: önce **çalışma modu** (Normal ya da Puzzle), sonra ok tuşlarıyla seçenekler, Enter ile başla.
Durdurmak için **Ctrl+C**.

> Projenin herhangi bir klasöründen çalıştırılabilir. Binary `target/release/` içinde.

---

## İlk kez / kodu değiştirdikten sonra

Binary yoksa ya da kodu değiştirdiysen önce derle (Rust gerekir):

```bash
cd cli-fast
cargo build --release
```

Hazır binary `cli-fast/target/release/bitkee-fast` yolunda olur.

Rust kurulu değilse:
```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
```

---

## Normal mod (webdeki gibi, puzzle'sız)

Web'deki normal/otomatik modun aynısı: tüm anahtar uzayından rastgele bir **sayfa** (128 anahtar)
seçilir, her anahtar için sıkıştırılmamış + sıkıştırılmış adres üretilir ve bakiyeler
**blockchain.info**'dan sorgulanır.

```bash
./cli-fast/target/release/bitkee-fast --normal            # rastgele sayfalar, sürekli
./cli-fast/target/release/bitkee-fast --normal -i eco     # daha yavaş istek
./cli-fast/target/release/bitkee-fast --page 1            # tek bir sayfayı kontrol et
```

- Sayfa seçimi webdeki `generateRandomPage` ile aynı: %70 tamamen rastgele, %20 stratejik aralıklar, %10 karşı yarı.
- Bakiyesi olan adres bulunursa durur, anahtarlar `normal_found.txt` dosyasına yazılır.
- Geçmişte para almış adres içeren sayfalar `normal_history.txt` dosyasına eklenir.
- `-i`: sayfalar arası bekleme — `eco` 5sn, `normal` 2sn, `turbo` 0.3sn (limit riski).
- İstek limiti (429) ya da ağ hatasında aynı sayfa bekleyip tekrar denenir, atlanmaz.
- Hız API'ye bağlıdır (sayfa başına 2 istek); GPU burada fayda etmez.

---

## Çevrimdışı GPU taraması (bakiyeli adres listesi)

Normal modun çevrimdışı ve GPU'lu hâli: her anahtarı internetten sormak yerine, önceden
indirilmiş **bakiyeli adres listesine** karşı eşleştirir. İnternete hiç istek gitmez.

**1. Listeyi indir** (herkese açık, günlük güncellenen Blockchair dökümü — Loyce.club):

```bash
cd cli-fast/data
wget -O balances.tsv.gz "http://addresses.loyce.club/blockchair_bitcoin_addresses_and_balance_LATEST.tsv.gz"
```

**2. Tara** (GPU, `--features cuda` ile derlenmiş olmalı):

```bash
./cli-fast/target/release/bitkee-fast --scan cli-fast/data/balances.tsv.gz -i turbo
```

Nasıl çalışır:
- `.gz` dosyası doğrudan okunur (açmaya gerek yok). Her satır `adres<TAB>bakiye` biçiminde.
- Sadece `1…` (P2PKH) adresleri alınır; tarama yalnızca bu tipi üretir. `3…`/`bc1…` atlanır.
- Adreslerin hash160'larından GPU belleğinde bir **Bloom filtresi** kurulur (hızlı eleme).
  Üretilen her sıkıştırılmış adres bu filtrede aranır.
- Bloom-pozitif adaylar CPU'da kesin kümeyle doğrulanır (yanlış pozitifler elenir).
- Her anahtar için hem **sıkıştırılmış** hem **sıkıştırılmamış** açık anahtar adresi üretilir
  (webdeki normal mod gibi), ikisi de filtrede aranır.
- Başlamadan önce self-test, bilinen bir anahtarın her iki adresini de filtreye koyup bütün
  hattın (bloom + GPU adım + CPU doğrulama) iki hash yolu için de doğru çalıştığını teyit eder.
- Eşleşme bulunursa `scan_found.txt` dosyasına yazılır (adres + HEX + WIF + tür).
- `-i` çekirdek çalıştırmaları arasındaki beklemeyi belirler (eco/normal/turbo).

> Gerçekçi beklenti: 256-bit anahtar uzayında rastgele bir anahtarın bakiyeli bir adrese
> denk gelme olasılığı neredeyse sıfırdır. Bu mod, web'deki normal modun daha hızlı ve
> çevrimdışı eşdeğeridir; hız gerçektir ama pratikte piyangodur.

## Puzzle modu — argümanlarla çalıştırma (menüsüz)

```bash
./cli-fast/target/release/bitkee-fast -p 71 -t 10 -m random -i turbo
```

| Bayrak | Anlamı | Seçenekler |
|------|----------|----------|
| `-p <id>` | hangi puzzle | aşağıdaki listeye bak |
| `-t <N>`  | iş parçacığı sayısı | 1…çekirdek sayısı (M4'te 10) |
| `-m <mod>` | nasıl aranacak | `sequential` \| `random` |
| `-i <yoğ.>`  | CPU yükü | `eco` \| `normal` \| `turbo` |
| `--gpu` | NVIDIA GPU ile tara | `--features cuda` ile derlenmiş olmalı |

`cargo run` ile (kod değiştiyse kendisi derler) — argümanlar `--`'dan sonra:
```bash
cd cli-fast
cargo run --release -- -p 71 -t 10 -m random -i turbo
```

---

## Arama modları (`-m`)

- **sequential** — aralığı iş parçacıklarına böler, her biri kendi parçasını sırayla tarar.
  Anahtar aralıktaysa kesin bulur. **Küçük/test puzzle'ları için en iyisi.**
- **random** — her iş parçacığı rastgele başlangıçlara atlar ve segment segment ilerler.
  Tam taramanın imkânsız olduğu dev puzzle'lar (#66+) için.

## Yoğunluk (`-i`) — işlemci yükü

| Mod | Bekleme | CPU | Hız (örnek, 4 çekirdek) |
|-------|-------|-----|----------|
| `eco`    | batch'ler arası 50 ms | serin | ~150K/s |
| `normal` | 10 ms | orta | ~orta |
| `turbo`  | beklemesiz | maksimum 🔥 | ~8.5M/s |

`eco` — laptop ısınıyorsa / arka planda çalışsın istiyorsan. `turbo` — maksimum hız.

---

## Mevcut puzzle'lar (`-p`)

| id | ne | bit | taramayla bulunur mu? |
|----|-----|-----|----------------------|
| 0  | 🧪 Test Puzzle | 17 | evet, anında (demo) |
| 10,13,15,16 | küçük çözülmüşler | 10–16 | evet, saniyeler içinde |
| 66–70,75 | büyük çözülmüşler | 66–75 | hayır (sadece süreci izlemek için) |
| 71,72,73,74 | **çözülmemiş, ~7 BTC** | 71–74 | teoride evet — pratikte piyango |

Adresleriyle tam liste: `./cli-fast/target/release/bitkee-fast --help`

---

## Sonuç nerede

Bulunduğunda anahtar ekrana basılır **ve** `puzzle_<id>_found.txt` dosyasına kaydedilir
(HEX + WIF + adres).

---

## Ödülü güvenli çekme (`--claim`)

```bash
./cli-fast/target/release/bitkee-fast --claim --key-file puzzle_71_found.txt --to <senin_adresin> --fee 30
# ya da --key-file vermeden: anahtar gizli girişle sorulur (ekranda/geçmişte görünmez)
```

- **Anahtarı komut satırına yazma.** `--key <ANAHTAR>` hâlâ çalışır ama `~/.bash_history`'ye düşer.
  `--key-file` (`puzzle_<id>_found.txt` doğrudan okunur) ya da gizli giriş kullan.
- Bu komutu **kendi terminalinde** çalıştır; Claude'a çalıştırma, anahtarı sohbete yapıştırma
  (oturum kaydına girer).
- Ödül onaylandıktan sonra `puzzle_<id>_found.txt` dosyasını sil — anahtar orada düz metin.

- Adresteki UTXO'lar mempool.space'ten alınır (sadece adres sorgulanır, anahtar hiçbir yere gitmez).
  Çevrimdışı kullanım için `--utxos utxos.json` (mempool.space `/api/address/<adr>/utxo` biçimi) verilebilir.
- Değeri kendi girdi ücretinden düşük "toz" UTXO'lar otomatik atlanır; `--min-utxo <sat>` ile eşik yükseltilebilir.
- Hedef: `1…`, `3…`, `bc1q…`, `bc1p…` (mainnet). İşlem legacy P2PKH, SIGHASH_ALL, low-S, RBF açık.
- İmzalı ham işlem `claim_<adres>.tx.hex` dosyasına yazılır. **Araç işlemi yayınlamaz.**

> ⚠️ Harcama işlemi açık anahtarı ortaya çıkarır. 71–74 bitlik bir anahtar, açık anahtar
> bilinince Kangaroo ile dakikalar içinde bulunur ve public mempool'daki işlem daha yüksek
> ücretli bir işlemle ezilir. Hex'i **mempool.space/blockstream/kendi node'un üzerinden
> yayınlama**; doğrudan bir madenci havuzuna özel olarak ilet (ör. MARA Slipstream).

---

## Büyük puzzle'lar hakkında gerçekçi bilgi

#71'de 6.5M/s bile 2⁷⁰ ≈ 10²¹ anahtarlık uzaya karşı yüz binlerce yıllık bir piyangodur.
Hız gerçek ama büyük puzzle'larda mucize olmaz. Küçükler ve test puzzle'ı anında bulunur
(her şeyin çalıştığını kontrol etmek için).

---

## Eski çözücü (gerekirse)

`cli/` — orijinal çözücü (~190K/s, daha yavaş ama "sıcak bölgeler" içeren `smart` modu var):
```bash
./cli/target/release/bitkee            # ya da: cd cli && cargo run --release
```

## GPU (NVIDIA CUDA)

Sıcak döngünün tamamı (artımlı nokta toplama + hash160 + karşılaştırma) GPU'da çalışır.
NVIDIA sürücüsü ve CUDA Toolkit (`nvcc`) gerekir. `cuda` özelliği olmadan derleme eskisi gibidir (Mac vb.).

```bash
cd cli-fast
cargo build --release --features cuda
./target/release/bitkee-fast -p 71 -m random -i turbo --gpu
```

- `CUDA_PATH` — toolkit yolu (varsayılan `/usr/local/cuda`), `BITKEE_CUDA_ARCH` — mimari (varsayılan `native`).
- Aramadan önce self-test GPU'yu CPU ile karşılaştırır: 4096 rastgele anahtarın hash160'ı + arama yolu.
- Bulunan anahtar ekrana basılmadan önce CPU'da (k256) yeniden doğrulanır.
- `-t` yok sayılır, `-i` çekirdek çalıştırmaları arasındaki beklemeyi belirler.
- Sequential modda aralık 262.144 dilime bölünür ve her iş parçacığı kendi dilimini tarar.
  **Rastgele ofset:** ilk çalıştırmada bir kerelik rastgele bir ofset seçilir. Her iş parçacığı kendi
  diliminde bu noktadan başlar, dilim sonuna gidince başa sarar. Böylece herkesin taradığı aralık
  başlarıyla/dilim başlarıyla çakışılmaz. Anahtar olasılığı her yerde eşittir; kazanç sadece başkalarının
  zaten taradığı bölgeleri tekrar taramamaktır.
- İlerleme (ofset dahil) her saniye `puzzle_<id>_gpu.progress` dosyasına yazılır. Aynı komut aynı klasörden
  tekrar çalıştırılınca aynı ofsetle kaldığı yerden devam eder. Ofsetsiz eski biçimdeki dosya
  `.progress.old` olarak saklanır ve yeni ofsetle baştan başlanır.
- RTX 5070 Ti Laptop: **~930–990M anahtar/sn** (2026-11-29 ölçümü: 989.9M/sn, #71 random, turbo) (M4'teki CPU sürümünün ≈140 katı). 0, 10, 13, 15, 16 numaralı puzzle'lar anında bulunur.

## Sentetik CUDA testi

Depo kök dizininden, NVIDIA sürücüsü ve CUDA Toolkit kuruluyken:

```bash
nvcc -O2 cli-fast/gpu/synthetic.cu -o /tmp/bitkee-gpu-test
/tmp/bitkee-gpu-test
```

Her çekirdek çalıştırması CUDA cihazı 0'da 1.048.576 deterministik 32-bit örnek üretir.
Test, 200 çalıştırma üzerinden çekirdek hızını ve 200 çalıştırma daha üzerinden uçtan uca
hızı raporlar. Uçtan uca ölçüm; başlatma yükünü, her batch'in CPU'ya kopyalanmasını ve her
örneğin CPU referansıyla karşılaştırılmasını içerir. İki ölçüm de bir ısınma çalıştırmasından
sonra ayrılmış tamponları yeniden kullanır.

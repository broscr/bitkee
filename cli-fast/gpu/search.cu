// bitkee-fast GPU arka ucu: secp256k1 artımlı nokta toplama + hash160 + hedef eşleştirme.
//
// Her GPU iş parçacığı cihaz belleğinde bir P = K·G noktası tutar (K = mevcut özel anahtarı).
// Bir "grup" P+1·G .. P+GROUP·G'yi tek bir cisim ters almasıyla hesaplar (sabit i·G tablosuna
// karşı Montgomery batch inversion), her sıkıştırılmış açık anahtarı hash'ler ve hash160'ı
// hedefle karşılaştırır. Grup sonunda P := P+GROUP·G, tıpkı CPU worker'ı gibi.
//
// Rust'tan kullanılan C ABI (src/gpu.rs). Tüm fonksiyonlar başarıda 0, CUDA hatasında -1 döner
// (mesaj bk_gpu_last_error ile), bk_gpu_step hedef bulunduğunda 1 döner.

#include <cuda_runtime.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <vector>

typedef unsigned long long u64;
typedef unsigned __int128 u128;
typedef std::uint32_t u32;

constexpr int GROUP = 128;
constexpr int THREADS_PER_BLOCK = 128;
constexpr u64 RED = 0x1000003D1ULL;  // 2^256 mod p

// ───────────────────────── mod p cisim aritmetiği (4×64-bit, little endian, kanonik) ─────

struct Fe {
    u64 v[4];
};

__device__ __forceinline__ bool fe_ge_p(const Fe& a) {
    return a.v[3] == ~0ULL && a.v[2] == ~0ULL && a.v[1] == ~0ULL && a.v[0] >= 0xFFFFFFFEFFFFFC2FULL;
}

// a += c, mod 2^256 sarmalı; elde (carry) döner
__device__ __forceinline__ u64 add_small(Fe& a, u64 c) {
    u128 s = (u128)a.v[0] + c;
    a.v[0] = (u64)s;
    for (int i = 1; i < 4; ++i) {
        s = (u128)a.v[i] + (u64)(s >> 64);
        a.v[i] = (u64)s;
    }
    return (u64)(s >> 64);
}

__device__ __forceinline__ void fe_normalize(Fe& a) {
    if (fe_ge_p(a)) add_small(a, RED);  // a - p == a + RED (mod 2^256)
}

__device__ __forceinline__ Fe fe_add(const Fe& a, const Fe& b) {
    Fe r;
    u128 c = 0;
    for (int i = 0; i < 4; ++i) {
        c += (u128)a.v[i] + b.v[i];
        r.v[i] = (u64)c;
        c >>= 64;
    }
    if (c) add_small(r, RED);
    fe_normalize(r);
    return r;
}

__device__ __forceinline__ Fe fe_sub(const Fe& a, const Fe& b) {
    Fe r;
    u64 borrow = 0;
    for (int i = 0; i < 4; ++i) {
        u128 d = (u128)a.v[i] - b.v[i] - borrow;
        r.v[i] = (u64)d;
        borrow = (u64)(d >> 64) & 1;
    }
    if (borrow) {  // r = a - b + 2^256 ; istenen a - b + p = r - RED
        u64 br = 0;
        u128 d = (u128)r.v[0] - RED;
        r.v[0] = (u64)d;
        br = (u64)(d >> 64) & 1;
        for (int i = 1; i < 4; ++i) {
            d = (u128)r.v[i] - br;
            r.v[i] = (u64)d;
            br = (u64)(d >> 64) & 1;
        }
    }
    return r;
}

__device__ __forceinline__ Fe fe_mul(const Fe& a, const Fe& b) {
    u64 t[8] = {0, 0, 0, 0, 0, 0, 0, 0};
#pragma unroll
    for (int i = 0; i < 4; ++i) {
        u64 carry = 0;
#pragma unroll
        for (int j = 0; j < 4; ++j) {
            u128 m = (u128)a.v[i] * b.v[j] + t[i + j] + carry;
            t[i + j] = (u64)m;
            carry = (u64)(m >> 64);
        }
        t[i + 4] = carry;
    }
    // üst yarıyı katla: hi·2^256 ≡ hi·RED
    Fe r;
    u128 c = 0;
#pragma unroll
    for (int i = 0; i < 4; ++i) {
        c += (u128)t[i + 4] * RED + t[i];
        r.v[i] = (u64)c;
        c >>= 64;
    }
    // c < 2^34 → tekrar katla
    u128 d = (u128)(u64)c * RED;
    u128 s = (u128)r.v[0] + (u64)d;
    r.v[0] = (u64)s;
    s = (u128)r.v[1] + (u64)(d >> 64) + (u64)(s >> 64);
    r.v[1] = (u64)s;
    s = (u128)r.v[2] + (u64)(s >> 64);
    r.v[2] = (u64)s;
    s = (u128)r.v[3] + (u64)(s >> 64);
    r.v[3] = (u64)s;
    if ((u64)(s >> 64)) add_small(r, RED);
    fe_normalize(r);
    return r;
}

__device__ __forceinline__ Fe fe_sqr(const Fe& a) { return fe_mul(a, a); }

__device__ Fe fe_inv(const Fe& a) {
    // a^(p-2), p-2 = FFFF…FFFE FFFFFC2D
    const u64 e[4] = {0xFFFFFFFEFFFFFC2DULL, ~0ULL, ~0ULL, ~0ULL};
    Fe r = {{1, 0, 0, 0}};
    for (int i = 255; i >= 0; --i) {
        r = fe_sqr(r);
        if ((e[i >> 6] >> (i & 63)) & 1) r = fe_mul(r, a);
    }
    return r;
}

// ───────────────────────── noktalar ─────────────────────────

__constant__ Fe c_gx = {{0x59F2815B16F81798ULL, 0x029BFCDB2DCE28D9ULL, 0x55A06295CE870B07ULL, 0x79BE667EF9DCBBACULL}};
__constant__ Fe c_gy = {{0x9C47D08FFB10D4B8ULL, 0xFD17B448A6855419ULL, 0x5DA4FBFC0E1108A8ULL, 0x483ADA7726A3C465ULL}};

__constant__ Fe c_tx[GROUP];  // x(i·G), i = 1..GROUP
__constant__ Fe c_ty[GROUP];
__constant__ u32 c_target[5];

// Bloom filtresi parametreleri (tek hedef yerine bakiyeli adres kümesi için).
// nbits daima 2'nin kuvveti → maske ile indeksleme. k = hash fonksiyonu sayısı.
__constant__ u64 c_bloom_mask;  // nbits - 1
__constant__ u32 c_bloom_k;
constexpr u32 CAND_CAP = 8192;  // bir adımda tutulabilen aday (bloom-pozitif) sayısı

struct Jac {
    Fe x, y, z;
    bool inf;
};

__device__ void jac_double(Jac& p) {
    Fe a = fe_sqr(p.x);
    Fe b = fe_sqr(p.y);
    Fe c = fe_sqr(b);
    Fe xb = fe_add(p.x, b);
    Fe d = fe_sub(fe_sub(fe_sqr(xb), a), c);
    d = fe_add(d, d);
    Fe e = fe_add(fe_add(a, a), a);
    Fe f = fe_sqr(e);
    Fe x3 = fe_sub(f, fe_add(d, d));
    Fe c8 = fe_add(c, c);
    c8 = fe_add(c8, c8);
    c8 = fe_add(c8, c8);
    Fe y3 = fe_sub(fe_mul(e, fe_sub(d, x3)), c8);
    Fe z3 = fe_mul(p.y, p.z);
    z3 = fe_add(z3, z3);
    p.x = x3;
    p.y = y3;
    p.z = z3;
}

// p += (x2, y2) afin; çağıran p != ±(x2, y2) olduğunu garanti eder
__device__ void jac_add_affine(Jac& p, const Fe& x2, const Fe& y2) {
    if (p.inf) {
        p.x = x2;
        p.y = y2;
        p.z = Fe{{1, 0, 0, 0}};
        p.inf = false;
        return;
    }
    Fe z1z1 = fe_sqr(p.z);
    Fe u2 = fe_mul(x2, z1z1);
    Fe s2 = fe_mul(y2, fe_mul(p.z, z1z1));
    Fe h = fe_sub(u2, p.x);
    Fe hh = fe_sqr(h);
    Fe i = fe_add(hh, hh);
    i = fe_add(i, i);
    Fe j = fe_mul(h, i);
    Fe r = fe_sub(s2, p.y);
    r = fe_add(r, r);
    Fe v = fe_mul(p.x, i);
    Fe x3 = fe_sub(fe_sub(fe_sqr(r), j), fe_add(v, v));
    Fe yj = fe_mul(p.y, j);
    Fe y3 = fe_sub(fe_mul(r, fe_sub(v, x3)), fe_add(yj, yj));
    Fe z3 = fe_sub(fe_sub(fe_sqr(fe_add(p.z, h)), z1z1), hh);
    p.x = x3;
    p.y = y3;
    p.z = z3;
}

// 1 <= k < n/2 için k·G (ikile-ve-topla, en anlamlı bitten)
__device__ void scalar_mul_g(const u64* k, Fe& ox, Fe& oy) {
    Jac q;
    q.inf = true;
    for (int i = 255; i >= 0; --i) {
        if (!q.inf) jac_double(q);
        if ((k[i >> 6] >> (i & 63)) & 1) jac_add_affine(q, c_gx, c_gy);
    }
    Fe zi = fe_inv(q.z);
    Fe zi2 = fe_sqr(zi);
    ox = fe_mul(q.x, zi2);
    oy = fe_mul(q.y, fe_mul(zi2, zi));
}

// ───────────────────────── sıkıştırılmış açık anahtarın hash160'ı ─────────────────────────

__device__ __forceinline__ u32 rotr(u32 x, int n) { return (x >> n) | (x << (32 - n)); }
__device__ __forceinline__ u32 rotl(u32 x, int n) { return (x << n) | (x >> (32 - n)); }

__constant__ u32 c_sha_k[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2};

__device__ void sha256_block(const u32* in16, u32* out8) {
    u32 w[64];
#pragma unroll
    for (int i = 0; i < 16; ++i) w[i] = in16[i];
#pragma unroll
    for (int i = 16; i < 64; ++i) {
        u32 s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >> 3);
        u32 s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    u32 a = 0x6a09e667, b = 0xbb67ae85, c = 0x3c6ef372, d = 0xa54ff53a;
    u32 e = 0x510e527f, f = 0x9b05688c, g = 0x1f83d9ab, h = 0x5be0cd19;
#pragma unroll
    for (int i = 0; i < 64; ++i) {
        u32 S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
        u32 ch = (e & f) ^ (~e & g);
        u32 t1 = h + S1 + ch + c_sha_k[i] + w[i];
        u32 S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
        u32 mj = (a & b) ^ (a & c) ^ (b & c);
        u32 t2 = S0 + mj;
        h = g; g = f; f = e; e = d + t1;
        d = c; c = b; b = a; a = t1 + t2;
    }
    out8[0] = 0x6a09e667 + a; out8[1] = 0xbb67ae85 + b; out8[2] = 0x3c6ef372 + c; out8[3] = 0xa54ff53a + d;
    out8[4] = 0x510e527f + e; out8[5] = 0x9b05688c + f; out8[6] = 0x1f83d9ab + g; out8[7] = 0x5be0cd19 + h;
}

__constant__ unsigned char c_rl[80] = {
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    7, 4, 13, 1, 10, 6, 15, 3, 12, 0, 9, 5, 2, 14, 11, 8,
    3, 10, 14, 4, 9, 15, 8, 1, 2, 7, 0, 6, 13, 11, 5, 12,
    1, 9, 11, 10, 0, 8, 12, 4, 13, 3, 7, 15, 14, 5, 6, 2,
    4, 0, 5, 9, 7, 12, 2, 10, 14, 1, 3, 8, 11, 6, 15, 13};
__constant__ unsigned char c_rr[80] = {
    5, 14, 7, 0, 9, 2, 11, 4, 13, 6, 15, 8, 1, 10, 3, 12,
    6, 11, 3, 7, 0, 13, 5, 10, 14, 15, 8, 12, 4, 9, 1, 2,
    15, 5, 1, 3, 7, 14, 6, 9, 11, 8, 12, 2, 10, 0, 4, 13,
    8, 6, 4, 1, 3, 11, 15, 0, 5, 12, 2, 13, 9, 7, 10, 14,
    12, 15, 10, 4, 1, 5, 8, 7, 6, 2, 13, 14, 0, 3, 9, 11};
__constant__ unsigned char c_sl[80] = {
    11, 14, 15, 12, 5, 8, 7, 9, 11, 13, 14, 15, 6, 7, 9, 8,
    7, 6, 8, 13, 11, 9, 7, 15, 7, 12, 15, 9, 11, 7, 13, 12,
    11, 13, 6, 7, 14, 9, 13, 15, 14, 8, 13, 6, 5, 12, 7, 5,
    11, 12, 14, 15, 14, 15, 9, 8, 9, 14, 5, 6, 8, 6, 5, 12,
    9, 15, 5, 11, 6, 8, 13, 12, 5, 12, 13, 14, 11, 8, 5, 6};
__constant__ unsigned char c_sr[80] = {
    8, 9, 9, 11, 13, 15, 15, 5, 7, 7, 8, 11, 14, 14, 12, 6,
    9, 13, 15, 7, 12, 8, 9, 11, 7, 7, 12, 7, 6, 15, 13, 11,
    9, 7, 15, 11, 8, 6, 6, 14, 12, 13, 5, 14, 13, 13, 7, 5,
    15, 5, 8, 11, 14, 14, 6, 14, 6, 9, 12, 9, 12, 5, 15, 8,
    8, 5, 12, 9, 12, 5, 14, 6, 8, 13, 6, 5, 15, 13, 11, 11};

__device__ __forceinline__ u32 rmd_f(int j, u32 x, u32 y, u32 z) {
    switch (j >> 4) {
        case 0: return x ^ y ^ z;
        case 1: return (x & y) | (~x & z);
        case 2: return (x | ~y) ^ z;
        case 3: return (x & z) | (y & ~z);
        default: return x ^ (y | ~z);
    }
}

__device__ void ripemd160_block(const u32* x, u32* h) {
    const u32 kl[5] = {0x00000000, 0x5A827999, 0x6ED9EBA1, 0x8F1BBCDC, 0xA953FD4E};
    const u32 kr[5] = {0x50A28BE6, 0x5C4DD124, 0x6D703EF3, 0x7A6D76E9, 0x00000000};
    u32 h0 = 0x67452301, h1 = 0xEFCDAB89, h2 = 0x98BADCFE, h3 = 0x10325476, h4 = 0xC3D2E1F0;
    u32 al = h0, bl = h1, cl = h2, dl = h3, el = h4;
    u32 ar = h0, br = h1, cr = h2, dr = h3, er = h4;
#pragma unroll
    for (int j = 0; j < 80; ++j) {
        u32 t = rotl(al + rmd_f(j, bl, cl, dl) + x[c_rl[j]] + kl[j >> 4], c_sl[j]) + el;
        al = el; el = dl; dl = rotl(cl, 10); cl = bl; bl = t;
        t = rotl(ar + rmd_f(79 - j, br, cr, dr) + x[c_rr[j]] + kr[j >> 4], c_sr[j]) + er;
        ar = er; er = dr; dr = rotl(cr, 10); cr = br; br = t;
    }
    u32 t = h1 + cl + dr;
    h[1] = h2 + dl + er;
    h[2] = h3 + el + ar;
    h[3] = h4 + al + br;
    h[4] = h0 + bl + cr;
    h[0] = t;
}

// Zincirlenebilir SHA256 sıkıştırması: state (8 kelime) in16 bloğuyla güncellenir.
__device__ void sha256_compress(u32* state, const u32* in16) {
    u32 w[64];
#pragma unroll
    for (int i = 0; i < 16; ++i) w[i] = in16[i];
#pragma unroll
    for (int i = 16; i < 64; ++i) {
        u32 s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >> 3);
        u32 s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    u32 a = state[0], b = state[1], c = state[2], d = state[3];
    u32 e = state[4], f = state[5], g = state[6], h = state[7];
#pragma unroll
    for (int i = 0; i < 64; ++i) {
        u32 S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
        u32 ch = (e & f) ^ (~e & g);
        u32 t1 = h + S1 + ch + c_sha_k[i] + w[i];
        u32 S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
        u32 mj = (a & b) ^ (a & c) ^ (b & c);
        u32 t2 = S0 + mj;
        h = g; g = f; f = e; e = d + t1;
        d = c; c = b; b = a; a = t1 + t2;
    }
    state[0] += a; state[1] += b; state[2] += c; state[3] += d;
    state[4] += e; state[5] += f; state[6] += g; state[7] += h;
}

__device__ __forceinline__ u32 bswap32(u32 v) { return __byte_perm(v, 0, 0x0123); }

// hash160(0x02|0x03 ‖ x_be). Çıktı kelimeleri: 20 baytlık özetin baytları, kelime başına little-endian.
__device__ void hash160_compressed(const Fe& x, const Fe& y, u32* out5) {
    u32 xw[8];
#pragma unroll
    for (int i = 0; i < 4; ++i) {
        xw[2 * i] = (u32)(x.v[3 - i] >> 32);
        xw[2 * i + 1] = (u32)x.v[3 - i];
    }
    const u32 prefix = 0x02u | (u32)(y.v[0] & 1);
    u32 w[16];
    w[0] = (prefix << 24) | (xw[0] >> 8);
#pragma unroll
    for (int i = 1; i < 8; ++i) w[i] = (xw[i - 1] << 24) | (xw[i] >> 8);
    w[8] = (xw[7] << 24) | 0x00800000u;
#pragma unroll
    for (int i = 9; i < 15; ++i) w[i] = 0;
    w[15] = 33 * 8;
    u32 sha[8];
    sha256_block(w, sha);

    u32 m[16];
#pragma unroll
    for (int i = 0; i < 8; ++i) m[i] = bswap32(sha[i]);
    m[8] = 0x80;
#pragma unroll
    for (int i = 9; i < 16; ++i) m[i] = 0;
    m[14] = 32 * 8;
    ripemd160_block(m, out5);
}

// hash160(0x04 ‖ x_be ‖ y_be) — sıkıştırılmamış açık anahtar (65 bayt → 2 SHA bloğu).
__device__ void hash160_uncompressed(const Fe& x, const Fe& y, u32* out5) {
    u32 xw[8], yw[8];
#pragma unroll
    for (int i = 0; i < 4; ++i) {
        xw[2 * i] = (u32)(x.v[3 - i] >> 32);
        xw[2 * i + 1] = (u32)x.v[3 - i];
        yw[2 * i] = (u32)(y.v[3 - i] >> 32);
        yw[2 * i + 1] = (u32)y.v[3 - i];
    }
    // kaynak kelimeler s[0..15] = xw ‖ yw, mesaj = 0x04 ‖ s (65 bayt)
    u32 s[16];
#pragma unroll
    for (int i = 0; i < 8; ++i) { s[i] = xw[i]; s[8 + i] = yw[i]; }

    // Blok 1: 0x04 öneki + s baytları 0..62 (1 baytlık öneki yüzünden kaydırma)
    u32 w[16];
    w[0] = (0x04u << 24) | (s[0] >> 8);
#pragma unroll
    for (int i = 1; i < 16; ++i) w[i] = (s[i - 1] << 24) | (s[i] >> 8);
    u32 state[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    sha256_compress(state, w);

    // Blok 2: kalan s baytı 63 (= yw[7] düşük baytı), sonra 0x80 dolgu, uzunluk 520
    u32 w2[16];
    w2[0] = ((s[15] & 0xffu) << 24) | 0x00800000u;
#pragma unroll
    for (int i = 1; i < 15; ++i) w2[i] = 0;
    w2[15] = 65 * 8;
    sha256_compress(state, w2);

    u32 m[16];
#pragma unroll
    for (int i = 0; i < 8; ++i) m[i] = bswap32(state[i]);
    m[8] = 0x80;
#pragma unroll
    for (int i = 9; i < 16; ++i) m[i] = 0;
    m[14] = 32 * 8;
    ripemd160_block(m, out5);
}

// ───────────────────────── çekirdekler ─────────────────────────

// pts[t] = keys[t]·G ; iş parçacığı başına düzen: x[4], y[4]
__global__ void k_scalar_mul(const u64* keys, u64* pts, u32 n) {
    u32 t = blockIdx.x * blockDim.x + threadIdx.x;
    if (t >= n) return;
    Fe x, y;
    scalar_mul_g(keys + 4 * t, x, y);
    for (int i = 0; i < 4; ++i) {
        pts[8 * t + i] = x.v[i];
        pts[8 * t + 4 + i] = y.v[i];
    }
}

__global__ void k_hash_keys(const u64* keys, u32* out, u32 n) {
    u32 t = blockIdx.x * blockDim.x + threadIdx.x;
    if (t >= n) return;
    Fe x, y;
    scalar_mul_g(keys + 4 * t, x, y);
    hash160_compressed(x, y, out + 5 * t);
}

// found[0] = bayrak, found[1] = iş parçacığı, found[2] = uzaklık (anahtar = K + uzaklık)
__global__ void k_step(u64* pts, u32 n, u32 iters, u32* found) {
    u32 t = blockIdx.x * blockDim.x + threadIdx.x;
    if (t >= n) return;
    Fe px, py;
    for (int i = 0; i < 4; ++i) {
        px.v[i] = pts[8 * t + i];
        py.v[i] = pts[8 * t + 4 + i];
    }
    Fe prefix[GROUP];
    for (u32 g = 0; g < iters; ++g) {
        if (*(volatile u32*)found) break;
        Fe acc = {{1, 0, 0, 0}};
        for (int i = 0; i < GROUP; ++i) {
            acc = fe_mul(acc, fe_sub(c_tx[i], px));
            prefix[i] = acc;
        }
        Fe inv = fe_inv(acc);
        Fe nx, ny;
        for (int i = GROUP - 1; i >= 0; --i) {
            Fe dx = fe_sub(c_tx[i], px);
            Fe dxinv = i > 0 ? fe_mul(inv, prefix[i - 1]) : inv;
            inv = fe_mul(inv, dx);
            Fe lambda = fe_mul(fe_sub(c_ty[i], py), dxinv);
            Fe x3 = fe_sub(fe_sub(fe_sqr(lambda), px), c_tx[i]);
            Fe y3 = fe_sub(fe_mul(lambda, fe_sub(px, x3)), py);
            if (i == GROUP - 1) {
                nx = x3;
                ny = y3;
            }
            u32 h[5];
            hash160_compressed(x3, y3, h);
            if (h[0] == c_target[0] && h[1] == c_target[1] && h[2] == c_target[2] &&
                h[3] == c_target[3] && h[4] == c_target[4]) {
                if (atomicCAS(found, 0u, 1u) == 0u) {
                    found[1] = t;
                    found[2] = g * GROUP + (u32)i + 1;
                }
            }
        }
        px = nx;
        py = ny;
    }
    for (int i = 0; i < 4; ++i) {
        pts[8 * t + i] = px.v[i];
        pts[8 * t + 4 + i] = py.v[i];
    }
}

// hash160 kelimelerinden iki 64-bit değer türet (çift hash'leme için).
// Host (Rust) tarafı bu türetmeyi birebir aynı yapmalı.
__device__ __forceinline__ void bloom_ab(const u32* h, u64& a, u64& b) {
    a = (u64)h[0] | ((u64)h[1] << 32);
    b = ((u64)h[2] | ((u64)h[3] << 32)) ^ ((u64)h[4] * 0x9E3779B97F4A7C15ULL);
    b |= 1ULL;  // b tek sayı olsun ki indeksler iyi dağılsın
}

// h kümede olabilir mi? false → kesinlikle yok. true → muhtemel (host doğrular).
__device__ __forceinline__ bool bloom_test(const u32* bloom, const u32* h) {
    u64 a, b;
    bloom_ab(h, a, b);
    for (u32 i = 0; i < c_bloom_k; ++i) {
        u64 bit = (a + (u64)i * b) & c_bloom_mask;
        if (!((bloom[bit >> 5] >> (bit & 31)) & 1u)) return false;
    }
    return true;
}

// k_step gibi, ama tek hedef yerine bloom filtresi. Bloom-pozitif adaylar
// cand'e yazılır: cand[0] = sayaç, sonra (thread, offset) çiftleri. Yanlış
// pozitifler olabileceğinden arama durmaz; host her adayı kesin doğrular.
__global__ void k_step_bloom(u64* pts, u32 n, u32 iters, const u32* bloom, u32* cand) {
    u32 t = blockIdx.x * blockDim.x + threadIdx.x;
    if (t >= n) return;
    Fe px, py;
    for (int i = 0; i < 4; ++i) {
        px.v[i] = pts[8 * t + i];
        py.v[i] = pts[8 * t + 4 + i];
    }
    Fe prefix[GROUP];
    for (u32 g = 0; g < iters; ++g) {
        Fe acc = {{1, 0, 0, 0}};
        for (int i = 0; i < GROUP; ++i) {
            acc = fe_mul(acc, fe_sub(c_tx[i], px));
            prefix[i] = acc;
        }
        Fe inv = fe_inv(acc);
        Fe nx, ny;
        for (int i = GROUP - 1; i >= 0; --i) {
            Fe dx = fe_sub(c_tx[i], px);
            Fe dxinv = i > 0 ? fe_mul(inv, prefix[i - 1]) : inv;
            inv = fe_mul(inv, dx);
            Fe lambda = fe_mul(fe_sub(c_ty[i], py), dxinv);
            Fe x3 = fe_sub(fe_sub(fe_sqr(lambda), px), c_tx[i]);
            Fe y3 = fe_sub(fe_mul(lambda, fe_sub(px, x3)), py);
            if (i == GROUP - 1) {
                nx = x3;
                ny = y3;
            }
            u32 off = g * GROUP + (u32)i + 1;
            u32 h[5];
            // sıkıştırılmış adres
            hash160_compressed(x3, y3, h);
            if (bloom_test(bloom, h)) {
                u32 idx = atomicAdd(cand, 1u);
                if (idx < CAND_CAP) {
                    cand[1 + 2 * idx] = t;
                    cand[2 + 2 * idx] = off;  // üst bit 0 = sıkıştırılmış
                }
            }
            // sıkıştırılmamış adres (üst bit 1)
            hash160_uncompressed(x3, y3, h);
            if (bloom_test(bloom, h)) {
                u32 idx = atomicAdd(cand, 1u);
                if (idx < CAND_CAP) {
                    cand[1 + 2 * idx] = t;
                    cand[2 + 2 * idx] = off | 0x80000000u;
                }
            }
        }
        px = nx;
        py = ny;
    }
    for (int i = 0; i < 4; ++i) {
        pts[8 * t + i] = px.v[i];
        pts[8 * t + 4 + i] = py.v[i];
    }
}

// ───────────────────────── host C ABI ─────────────────────────

static u64* d_keys = nullptr;
static u64* d_pts = nullptr;
static u32* d_found = nullptr;
static u32* d_hash = nullptr;
static u32* d_bloom = nullptr;  // bloom bit haritası (global bellek)
static u32* d_cand = nullptr;   // aday tamponu: [sayaç, (thread,offset)…]
static u32 g_capacity = 0;
static char g_error[256] = "";

static bool ok(cudaError_t s, const char* what) {
    if (s == cudaSuccess) return true;
    std::snprintf(g_error, sizeof(g_error), "%s: %s", what, cudaGetErrorString(s));
    return false;
}

static u32 blocks_for(u32 n) { return (n + THREADS_PER_BLOCK - 1) / THREADS_PER_BLOCK; }

extern "C" {

const char* bk_gpu_last_error() { return g_error; }
u32 bk_gpu_group_size() { return GROUP; }

void bk_gpu_free() {
    cudaFree(d_keys);
    cudaFree(d_pts);
    cudaFree(d_found);
    cudaFree(d_hash);
    cudaFree(d_bloom);
    cudaFree(d_cand);
    d_keys = nullptr;
    d_pts = nullptr;
    d_found = nullptr;
    d_hash = nullptr;
    d_bloom = nullptr;
    d_cand = nullptr;
    g_capacity = 0;
}

int bk_gpu_init(int device, u32 capacity, char* name, u32 name_len) {
    cudaDeviceProp prop{};
    if (!ok(cudaSetDevice(device), "cudaSetDevice") ||
        !ok(cudaGetDeviceProperties(&prop, device), "cudaGetDeviceProperties"))
        return -1;
    if (name && name_len) {
        std::strncpy(name, prop.name, name_len - 1);
        name[name_len - 1] = 0;
    }
    if (capacity < GROUP) capacity = GROUP;
    if (!ok(cudaMalloc(&d_keys, sizeof(u64) * 4 * capacity), "alloc keys") ||
        !ok(cudaMalloc(&d_pts, sizeof(u64) * 8 * capacity), "alloc points") ||
        !ok(cudaMalloc(&d_found, sizeof(u32) * 3), "alloc found") ||
        !ok(cudaMalloc(&d_hash, sizeof(u32) * 5 * capacity), "alloc hashes")) {
        bk_gpu_free();
        return -1;
    }
    g_capacity = capacity;

    // i·G tablosu, i = 1..GROUP, GPU'nun kendisinde hesaplanır
    std::vector<u64> keys(4 * GROUP, 0);
    for (int i = 0; i < GROUP; ++i) keys[4 * i] = (u64)(i + 1);
    std::vector<u64> pts(8 * GROUP);
    if (!ok(cudaMemcpy(d_keys, keys.data(), keys.size() * sizeof(u64), cudaMemcpyHostToDevice), "upload table keys"))
        return -1;
    k_scalar_mul<<<blocks_for(GROUP), THREADS_PER_BLOCK>>>(d_keys, d_pts, GROUP);
    if (!ok(cudaGetLastError(), "launch table") ||
        !ok(cudaMemcpy(pts.data(), d_pts, pts.size() * sizeof(u64), cudaMemcpyDeviceToHost), "read table"))
        return -1;
    std::vector<u64> tx(4 * GROUP), ty(4 * GROUP);
    for (int i = 0; i < GROUP; ++i)
        for (int j = 0; j < 4; ++j) {
            tx[4 * i + j] = pts[8 * i + j];
            ty[4 * i + j] = pts[8 * i + 4 + j];
        }
    if (!ok(cudaMemcpyToSymbol(c_tx, tx.data(), tx.size() * sizeof(u64)), "upload table x") ||
        !ok(cudaMemcpyToSymbol(c_ty, ty.data(), ty.size() * sizeof(u64)), "upload table y"))
        return -1;
    return 0;
}

int bk_gpu_set_target(const u32* target5) {
    return ok(cudaMemcpyToSymbol(c_target, target5, 5 * sizeof(u32)), "upload target") ? 0 : -1;
}

// Bloom filtresini GPU'ya yükle. words: nwords adet u32 bit haritası. nbits 2'nin
// kuvveti olmalı. k: hash fonksiyonu sayısı. Aday tamponu da burada ayrılır.
u32 bk_gpu_cand_cap() { return CAND_CAP; }

int bk_gpu_set_bloom(const u32* words, u64 nwords, u64 nbits, u32 k) {
    cudaFree(d_bloom);
    cudaFree(d_cand);
    d_bloom = nullptr;
    d_cand = nullptr;
    if (!ok(cudaMalloc(&d_bloom, nwords * sizeof(u32)), "alloc bloom") ||
        !ok(cudaMalloc(&d_cand, (1 + 2 * CAND_CAP) * sizeof(u32)), "alloc candidates") ||
        !ok(cudaMemcpy(d_bloom, words, nwords * sizeof(u32), cudaMemcpyHostToDevice), "upload bloom"))
        return -1;
    u64 mask = nbits - 1;
    if (!ok(cudaMemcpyToSymbol(c_bloom_mask, &mask, sizeof(u64)), "upload bloom mask") ||
        !ok(cudaMemcpyToSymbol(c_bloom_k, &k, sizeof(u32)), "upload bloom k"))
        return -1;
    return 0;
}

// Bloom modunda bir adım. Bloom-pozitif adaylar out_pairs'e (thread, offset) olarak
// yazılır; dönüş değeri aday sayısı (CAND_CAP ile sınırlı), hata -1.
int bk_gpu_step_bloom(u32 n, u32 iters, u32* out_pairs, u32 max_pairs) {
    if (d_bloom == nullptr) {
        std::snprintf(g_error, sizeof(g_error), "step_bloom: bloom yüklenmedi");
        return -1;
    }
    if (!ok(cudaMemset(d_cand, 0, sizeof(u32)), "reset candidates")) return -1;
    k_step_bloom<<<blocks_for(n), THREADS_PER_BLOCK>>>(d_pts, n, iters, d_bloom, d_cand);
    u32 count = 0;
    if (!ok(cudaGetLastError(), "launch step_bloom") ||
        !ok(cudaMemcpy(&count, d_cand, sizeof(u32), cudaMemcpyDeviceToHost), "read cand count"))
        return -1;
    u32 keep = count < CAND_CAP ? count : CAND_CAP;
    if (keep > max_pairs) keep = max_pairs;
    if (keep > 0 &&
        !ok(cudaMemcpy(out_pairs, d_cand + 1, 2 * keep * sizeof(u32), cudaMemcpyDeviceToHost), "read candidates"))
        return -1;
    return (int)keep;
}

// keys: n × 4 u64 little-endian parça (K, 1 <= K < n/2). Her iş parçacığının noktası = K·G.
int bk_gpu_load_starts(const u64* keys, u32 n) {
    if (n > g_capacity) {
        std::snprintf(g_error, sizeof(g_error), "load_starts: n=%u > capacity=%u", n, g_capacity);
        return -1;
    }
    if (!ok(cudaMemcpy(d_keys, keys, sizeof(u64) * 4 * n, cudaMemcpyHostToDevice), "upload starts"))
        return -1;
    k_scalar_mul<<<blocks_for(n), THREADS_PER_BLOCK>>>(d_keys, d_pts, n);
    return ok(cudaGetLastError(), "launch scalar mul") && ok(cudaDeviceSynchronize(), "scalar mul") ? 0 : -1;
}

// Her iş parçacığı için K+1 .. K+iters·GROUP anahtarlarını tarar ve K'yi iters·GROUP ilerletir.
int bk_gpu_step(u32 n, u32 iters, u32* out_thread, u32* out_offset) {
    u32 found[3] = {0, 0, 0};
    if (!ok(cudaMemset(d_found, 0, sizeof(found)), "reset found")) return -1;
    k_step<<<blocks_for(n), THREADS_PER_BLOCK>>>(d_pts, n, iters, d_found);
    if (!ok(cudaGetLastError(), "launch step") ||
        !ok(cudaMemcpy(found, d_found, sizeof(found), cudaMemcpyDeviceToHost), "step"))
        return -1;
    if (!found[0]) return 0;
    *out_thread = found[1];
    *out_offset = found[2];
    return 1;
}

// out: sıkıştırılmış (keys[t]·G) için n × 5 u32 hash160 kelimesi
int bk_gpu_hash_keys(const u64* keys, u32 n, u32* out) {
    if (n > g_capacity) {
        std::snprintf(g_error, sizeof(g_error), "hash_keys: n=%u > capacity=%u", n, g_capacity);
        return -1;
    }
    if (!ok(cudaMemcpy(d_keys, keys, sizeof(u64) * 4 * n, cudaMemcpyHostToDevice), "upload keys")) return -1;
    k_hash_keys<<<blocks_for(n), THREADS_PER_BLOCK>>>(d_keys, d_hash, n);
    if (!ok(cudaGetLastError(), "launch hash") ||
        !ok(cudaMemcpy(out, d_hash, sizeof(u32) * 5 * n, cudaMemcpyDeviceToHost), "read hashes"))
        return -1;
    return 0;
}

}  // extern "C"

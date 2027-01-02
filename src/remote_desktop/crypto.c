#include "crypto.h"

#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <time.h>

/* ---- SHA-1 (FIPS 180-4) ---- */
static uint32_t rol32(uint32_t v, int n) {
    return (v << n) | (v >> (32 - n));
}

void rd_sha1(const uint8_t *data, size_t len, uint8_t out[20]) {
    uint32_t h0 = 0x67452301u;
    uint32_t h1 = 0xEFCDAB89u;
    uint32_t h2 = 0x98BADCFEu;
    uint32_t h3 = 0x10325476u;
    uint32_t h4 = 0xC3D2E1F0u;

    size_t padded = len + 1;
    while ((padded % 64) != 56) padded++;
    padded += 8;

    uint8_t *buf = (uint8_t *)calloc(1, padded);
    if (!buf) {
        memset(out, 0, 20);
        return;
    }
    if (len > 0) memcpy(buf, data, len);
    buf[len] = 0x80;
    uint64_t bit_len = (uint64_t)len * 8u;
    for (int i = 0; i < 8; i++) {
        buf[padded - 1 - i] = (uint8_t)((bit_len >> (i * 8)) & 0xFFu);
    }

    for (size_t off = 0; off < padded; off += 64) {
        uint32_t w[80];
        for (int i = 0; i < 16; i++) {
            w[i] = ((uint32_t)buf[off + i * 4] << 24)
                 | ((uint32_t)buf[off + i * 4 + 1] << 16)
                 | ((uint32_t)buf[off + i * 4 + 2] << 8)
                 | ((uint32_t)buf[off + i * 4 + 3]);
        }
        for (int i = 16; i < 80; i++) {
            w[i] = rol32(w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16], 1);
        }
        uint32_t a = h0, b = h1, c = h2, d = h3, e = h4;
        for (int i = 0; i < 80; i++) {
            uint32_t f, k;
            if (i < 20) {
                f = (b & c) | ((~b) & d);
                k = 0x5A827999u;
            } else if (i < 40) {
                f = b ^ c ^ d;
                k = 0x6ED9EBA1u;
            } else if (i < 60) {
                f = (b & c) | (b & d) | (c & d);
                k = 0x8F1BBCDCu;
            } else {
                f = b ^ c ^ d;
                k = 0xCA62C1D6u;
            }
            uint32_t tmp = rol32(a, 5) + f + e + k + w[i];
            e = d;
            d = c;
            c = rol32(b, 30);
            b = a;
            a = tmp;
        }
        h0 += a;
        h1 += b;
        h2 += c;
        h3 += d;
        h4 += e;
    }
    free(buf);

    uint32_t hs[5] = { h0, h1, h2, h3, h4 };
    for (int i = 0; i < 5; i++) {
        out[i * 4]     = (uint8_t)((hs[i] >> 24) & 0xFFu);
        out[i * 4 + 1] = (uint8_t)((hs[i] >> 16) & 0xFFu);
        out[i * 4 + 2] = (uint8_t)((hs[i] >> 8) & 0xFFu);
        out[i * 4 + 3] = (uint8_t)(hs[i] & 0xFFu);
    }
}

/* ---- Base64 ---- */
size_t rd_base64_encode(const uint8_t *in, size_t in_len, char *out, size_t out_sz) {
    static const char tbl[] =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    size_t need = ((in_len + 2) / 3) * 4 + 1;
    if (out_sz < need) return 0;
    size_t j = 0;
    for (size_t i = 0; i < in_len; i += 3) {
        uint32_t v = ((uint32_t)in[i]) << 16;
        if (i + 1 < in_len) v |= ((uint32_t)in[i + 1]) << 8;
        if (i + 2 < in_len) v |= (uint32_t)in[i + 2];
        out[j++] = tbl[(v >> 18) & 0x3Fu];
        out[j++] = tbl[(v >> 12) & 0x3Fu];
        out[j++] = (i + 1 < in_len) ? tbl[(v >> 6) & 0x3Fu] : '=';
        out[j++] = (i + 2 < in_len) ? tbl[v & 0x3Fu] : '=';
    }
    out[j] = '\0';
    return j;
}

void rd_ws_accept_key(const char *client_key, char out[64]) {
    static const char guid[] = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    char buf[256];
    int n = snprintf(buf, sizeof(buf), "%s%s", client_key, guid);
    if (n < 0 || (size_t)n >= sizeof(buf)) {
        out[0] = '\0';
        return;
    }
    uint8_t digest[20];
    rd_sha1((const uint8_t *)buf, (size_t)n, digest);
    rd_base64_encode(digest, 20, out, 64);
}

/* ---- Standard FIPS 46-3 DES + RFB bit-reversed key ---- */
static const uint8_t DES_IP[64] = {
    58,50,42,34,26,18,10,2, 60,52,44,36,28,20,12,4,
    62,54,46,38,30,22,14,6, 64,56,48,40,32,24,16,8,
    57,49,41,33,25,17,9,1,  59,51,43,35,27,19,11,3,
    61,53,45,37,29,21,13,5, 63,55,47,39,31,23,15,7
};

static const uint8_t DES_FP[64] = {
    40,8,48,16,56,24,64,32, 39,7,47,15,55,23,63,31,
    38,6,46,14,54,22,62,30, 37,5,45,13,53,21,61,29,
    36,4,44,12,52,20,60,28, 35,3,43,11,51,19,59,27,
    34,2,42,10,50,18,58,26, 33,1,41,9,49,17,57,25
};

static const uint8_t DES_E[48] = {
    32,1,2,3,4,5,    4,5,6,7,8,9,
    8,9,10,11,12,13, 12,13,14,15,16,17,
    16,17,18,19,20,21, 20,21,22,23,24,25,
    24,25,26,27,28,29, 28,29,30,31,32,1
};

static const uint8_t DES_P[32] = {
    16,7,20,21,29,12,28,17, 1,15,23,26,5,18,31,10,
    2,8,24,14,32,27,3,9,    19,13,30,6,22,11,4,25
};

static const uint8_t DES_PC1[56] = {
    57,49,41,33,25,17,9,  1,58,50,42,34,26,18,
    10,2,59,51,43,35,27,  19,11,3,60,52,44,36,
    63,55,47,39,31,23,15, 7,62,54,46,38,30,22,
    14,6,61,53,45,37,29,  21,13,5,28,20,12,4
};

static const uint8_t DES_PC2[48] = {
    14,17,11,24,1,5,  3,28,15,6,21,10,
    23,19,12,4,26,8,  16,7,27,20,13,2,
    41,52,31,37,47,55, 30,40,51,45,33,48,
    44,49,39,56,34,53, 46,42,50,36,29,32
};

static const uint8_t DES_SHIFTS[16] = {
    1,1,2,2,2,2,2,2,1,2,2,2,2,2,2,1
};

static const uint8_t DES_SBOX[8][64] = {
    {14,4,13,1,2,15,11,8,3,10,6,12,5,9,0,7,
     0,15,7,4,14,2,13,1,10,6,12,11,9,5,3,8,
     4,1,14,8,13,6,2,11,15,12,9,7,3,10,5,0,
     15,12,8,2,4,9,1,7,5,11,3,14,10,0,6,13},
    {15,1,8,14,6,11,3,4,9,7,2,13,12,0,5,10,
     3,13,4,7,15,2,8,14,12,0,1,10,6,9,11,5,
     0,14,7,11,10,4,13,1,5,8,12,6,9,3,2,15,
     13,8,10,1,3,15,4,2,11,6,7,12,0,5,14,9},
    {10,0,9,14,6,3,15,5,1,13,12,7,11,4,2,8,
     13,7,0,9,3,4,6,10,2,8,5,14,12,11,15,1,
     13,6,4,9,8,15,3,0,11,1,2,12,5,10,14,7,
     1,10,13,0,6,9,8,7,4,15,14,3,11,5,2,12},
    {7,13,14,3,0,6,9,10,1,2,8,5,11,12,4,15,
     13,8,11,5,6,15,0,3,4,7,2,12,1,10,14,9,
     10,6,9,0,12,11,7,13,15,1,3,14,5,2,8,4,
     3,15,0,6,10,1,13,8,9,4,5,11,12,7,2,14},
    {2,12,4,1,7,10,11,6,8,5,3,15,13,0,14,9,
     14,11,2,12,4,7,13,1,5,0,15,10,3,9,8,6,
     4,2,1,11,10,13,7,8,15,9,12,5,6,3,0,14,
     11,8,12,7,1,14,2,13,6,15,0,9,10,4,5,3},
    {12,1,10,15,9,2,6,8,0,13,3,4,14,7,5,11,
     10,15,4,2,7,12,9,5,6,1,13,14,0,11,3,8,
     9,14,15,5,2,8,12,3,7,0,4,10,1,13,11,6,
     4,3,2,12,9,5,15,10,11,14,1,7,6,0,8,13},
    {4,11,2,14,15,0,8,13,3,12,9,7,5,10,6,1,
     13,0,11,7,4,9,1,10,14,3,5,12,2,15,8,6,
     1,4,11,13,12,3,7,14,10,15,6,8,0,5,9,2,
     6,11,13,8,1,4,10,7,9,5,0,15,14,2,3,12},
    {13,2,8,4,6,15,11,1,10,9,3,14,5,0,12,7,
     1,15,13,8,10,3,7,4,12,5,6,11,0,14,9,2,
     7,11,4,1,9,12,14,2,0,6,10,13,15,3,5,8,
     2,1,14,7,4,10,8,13,15,12,9,0,3,5,6,11}
};

static uint64_t permute(uint64_t in, int in_bits, const uint8_t *tbl, int out_bits) {
    uint64_t out = 0;
    for (int i = 0; i < out_bits; i++) {
        int bit_pos = in_bits - tbl[i];
        out = (out << 1) | ((in >> bit_pos) & 1u);
    }
    return out;
}

static uint32_t rotl28(uint32_t v, int n) {
    return ((v << n) | (v >> (28 - n))) & 0x0FFFFFFFu;
}

void rd_des_encrypt_block(const uint8_t key[8], const uint8_t in[8], uint8_t out[8]) {
    uint64_t k64 = 0, block = 0;
    for (int i = 0; i < 8; i++) {
        k64 = (k64 << 8) | key[i];
        block = (block << 8) | in[i];
    }

    uint64_t pc1 = permute(k64, 64, DES_PC1, 56);
    uint32_t c = (uint32_t)(pc1 >> 28) & 0x0FFFFFFFu;
    uint32_t d = (uint32_t)pc1 & 0x0FFFFFFFu;
    uint64_t subkeys[16];
    for (int r = 0; r < 16; r++) {
        c = rotl28(c, DES_SHIFTS[r]);
        d = rotl28(d, DES_SHIFTS[r]);
        uint64_t cd = ((uint64_t)c << 28) | d;
        subkeys[r] = permute(cd, 56, DES_PC2, 48);
    }

    uint64_t ip = permute(block, 64, DES_IP, 64);
    uint32_t l = (uint32_t)(ip >> 32);
    uint32_t r_half = (uint32_t)(ip & 0xFFFFFFFFu);

    for (int r = 0; r < 16; r++) {
        uint64_t expanded = permute((uint64_t)r_half, 32, DES_E, 48) ^ subkeys[r];
        uint32_t s_out = 0;
        for (int s = 0; s < 8; s++) {
            uint8_t b6 = (uint8_t)((expanded >> (42 - s * 6)) & 0x3Fu);
            uint8_t row = (uint8_t)(((b6 & 0x20u) >> 4) | (b6 & 0x01u));
            uint8_t col = (uint8_t)((b6 >> 1) & 0x0Fu);
            s_out = (s_out << 4) | DES_SBOX[s][row * 16 + col];
        }
        uint32_t p_out = (uint32_t)permute((uint64_t)s_out, 32, DES_P, 32);
        uint32_t next_r = l ^ p_out;
        l = r_half;
        r_half = next_r;
    }

    uint64_t preout = ((uint64_t)r_half << 32) | l;
    uint64_t fp = permute(preout, 64, DES_FP, 64);
    for (int i = 0; i < 8; i++) {
        out[i] = (uint8_t)((fp >> (56 - i * 8)) & 0xFFu);
    }
}

static uint8_t rev_bits8(uint8_t b) {
    uint8_t r = 0;
    for (int i = 0; i < 8; i++) {
        r = (uint8_t)((r << 1) | (b & 1u));
        b >>= 1;
    }
    return r;
}

void rd_vnc_auth_encrypt(const char *password, const uint8_t challenge[16], uint8_t response[16]) {
    uint8_t key[8];
    memset(key, 0, sizeof(key));
    if (password) {
        size_t n = strlen(password);
        if (n > 8) n = 8;
        /* RFB VNC Auth requires bit-reversing each key byte */
        for (size_t i = 0; i < n; i++) {
            key[i] = rev_bits8((uint8_t)password[i]);
        }
    }
    rd_des_encrypt_block(key, challenge, response);
    rd_des_encrypt_block(key, challenge + 8, response + 8);
}

/* ---- CSPRNG & constant-time comparison ---- */
int rd_rand_bytes(uint8_t *out, size_t len) {
    int fd = open("/dev/urandom", O_RDONLY);
    if (fd >= 0) {
        size_t got = 0;
        while (got < len) {
            ssize_t r = read(fd, out + got, len - got);
            if (r <= 0) break;
            got += (size_t)r;
        }
        close(fd);
        if (got == len) return 0;
    }
    /* Fallback only if /dev/urandom unavailable */
    uint64_t seed = (uint64_t)time(NULL) ^ ((uint64_t)getpid() << 21);
    for (size_t i = 0; i < len; i++) {
        seed = seed * 6364136223846793005ULL + 1442695040888963407ULL;
        out[i] = (uint8_t)(seed >> 56);
    }
    return -1;
}

void rd_gen_pin(char out[7]) {
    uint8_t b[4];
    rd_rand_bytes(b, sizeof(b));
    uint32_t v = ((uint32_t)b[0] << 24) | ((uint32_t)b[1] << 16)
               | ((uint32_t)b[2] << 8)  | ((uint32_t)b[3]);
    v %= 1000000u;
    snprintf(out, 7, "%06u", v);
}

void rd_gen_token_hex(char out[33]) {
    static const char hex[] = "0123456789abcdef";
    uint8_t b[16];
    rd_rand_bytes(b, sizeof(b));
    for (int i = 0; i < 16; i++) {
        out[i * 2]     = hex[(b[i] >> 4) & 0x0Fu];
        out[i * 2 + 1] = hex[b[i] & 0x0Fu];
    }
    out[32] = '\0';
}

bool rd_ct_equal(const char *a, const char *b) {
    if (!a || !b) return false;
    size_t la = strlen(a), lb = strlen(b);
    size_t maxl = la > lb ? la : lb;
    volatile uint8_t diff = (la != lb) ? 1u : 0u;
    for (size_t i = 0; i < maxl; i++) {
        uint8_t ca = (i < la) ? (uint8_t)a[i] : 0u;
        uint8_t cb = (i < lb) ? (uint8_t)b[i] : 0u;
        diff |= (uint8_t)(ca ^ cb);
    }
    return diff == 0u;
}

bool rd_ct_equal_bytes(const uint8_t *a, const uint8_t *b, size_t len) {
    volatile uint8_t diff = 0u;
    for (size_t i = 0; i < len; i++) {
        diff |= (uint8_t)(a[i] ^ b[i]);
    }
    return diff == 0u;
}

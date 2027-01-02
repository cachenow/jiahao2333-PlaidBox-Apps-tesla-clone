#ifndef REMOTEDESK_CRYPTO_H
#define REMOTEDESK_CRYPTO_H

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>

void rd_sha1(const uint8_t *data, size_t len, uint8_t out[20]);
size_t rd_base64_encode(const uint8_t *in, size_t in_len, char *out, size_t out_sz);
void rd_ws_accept_key(const char *client_key, char out[64]);

/* Single-block DES encryption with standard 64-bit key (no bit reversal). */
void rd_des_encrypt_block(const uint8_t key[8], const uint8_t in[8], uint8_t out[8]);

/* RFB VNC Auth (Security Type 2): bit-reverses each key byte, encrypts 16-byte challenge (ECB). */
void rd_vnc_auth_encrypt(const char *password, const uint8_t challenge[16], uint8_t response[16]);

int rd_rand_bytes(uint8_t *out, size_t len);
void rd_gen_pin(char out[7]);
void rd_gen_token_hex(char out[33]);
bool rd_ct_equal(const char *a, const char *b);
bool rd_ct_equal_bytes(const uint8_t *a, const uint8_t *b, size_t len);

#endif

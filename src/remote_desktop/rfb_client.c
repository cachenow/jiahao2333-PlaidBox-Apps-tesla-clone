#include "rfb_client.h"

#include <arpa/inet.h>
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <jpeglib.h>

static uint16_t rd_be16(const uint8_t *p) {
    return (uint16_t)(((uint16_t)p[0] << 8) | p[1]);
}

static uint32_t rd_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16)
         | ((uint32_t)p[2] << 8)  | (uint32_t)p[3];
}

static void wr_be16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)((v >> 8) & 0xFFu);
    p[1] = (uint8_t)(v & 0xFFu);
}

static void wr_be32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)((v >> 24) & 0xFFu);
    p[1] = (uint8_t)((v >> 16) & 0xFFu);
    p[2] = (uint8_t)((v >> 8) & 0xFFu);
    p[3] = (uint8_t)(v & 0xFFu);
}

struct rd_jpeg_err {
    struct jpeg_error_mgr pub;
    jmp_buf jmp;
};

typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
    uint16_t rect_count;
    uint8_t flags;
} rd_frame_builder_t;

typedef struct {
    struct jpeg_destination_mgr pub;
    unsigned char *buffer;
    size_t len;
    size_t cap;
    bool failed;
} rd_jpeg_dest_t;

typedef struct {
    struct jpeg_compress_struct cinfo;
    struct rd_jpeg_err jerr;
    rd_jpeg_dest_t dest;
    bool initialized;
} rd_jpeg_encoder_t;

static void rd_jpeg_error_exit(j_common_ptr cinfo);

static void jpeg_init_destination(j_compress_ptr cinfo) {
    rd_jpeg_dest_t *dest = (rd_jpeg_dest_t *)cinfo->dest;
    if (!dest->buffer) {
        dest->cap = 64u * 1024u;
        dest->buffer = (unsigned char *)malloc(dest->cap);
        if (!dest->buffer) {
            dest->failed = true;
            dest->cap = 0;
            dest->len = 0;
            dest->pub.next_output_byte = NULL;
            dest->pub.free_in_buffer = 0;
            rd_jpeg_error_exit((j_common_ptr)cinfo);
            return;
        }
    }
    dest->failed = false;
    dest->len = 0;
    dest->pub.next_output_byte = dest->buffer;
    dest->pub.free_in_buffer = dest->cap;
}

static boolean jpeg_empty_output_buffer(j_compress_ptr cinfo) {
    rd_jpeg_dest_t *dest = (rd_jpeg_dest_t *)cinfo->dest;
    /* Per libjpeg empty_output_buffer contract (see jdatadst.c empty_mem_output_buffer),
     * jchuff.c calls empty_output_buffer without flushing its register-cached free_in_buffer
     * back to dest->pub.free_in_buffer: the entire dest->cap buffer has been filled. */
    if (dest->failed || !dest->buffer || dest->cap == 0 || dest->cap > SIZE_MAX / 2u) {
        dest->failed = true;
        rd_jpeg_error_exit((j_common_ptr)cinfo);
        return FALSE;
    }
    size_t used = dest->cap;
    size_t next_cap = used * 2u;
    unsigned char *nb = (unsigned char *)realloc(dest->buffer, next_cap);
    if (!nb) {
        dest->failed = true;
        rd_jpeg_error_exit((j_common_ptr)cinfo);
        return FALSE;
    }
    dest->buffer = nb;
    dest->cap = next_cap;
    dest->pub.next_output_byte = nb + used;
    dest->pub.free_in_buffer = next_cap - used;
    return TRUE;
}

static void jpeg_term_destination(j_compress_ptr cinfo) {
    rd_jpeg_dest_t *dest = (rd_jpeg_dest_t *)cinfo->dest;
    dest->len = dest->cap - dest->pub.free_in_buffer;
}

static int jpeg_encoder_prepare(rd_jpeg_encoder_t *encoder) {
    if (encoder->initialized) return 0;
    memset(&encoder->cinfo, 0, sizeof(encoder->cinfo));
    memset(&encoder->jerr, 0, sizeof(encoder->jerr));
    memset(&encoder->dest.pub, 0, sizeof(encoder->dest.pub));
    encoder->dest.len = 0;
    encoder->dest.failed = false;
    encoder->cinfo.err = jpeg_std_error(&encoder->jerr.pub);
    encoder->jerr.pub.error_exit = rd_jpeg_error_exit;
    jpeg_create_compress(&encoder->cinfo);
    encoder->dest.pub.init_destination = jpeg_init_destination;
    encoder->dest.pub.empty_output_buffer = jpeg_empty_output_buffer;
    encoder->dest.pub.term_destination = jpeg_term_destination;
    encoder->cinfo.dest = &encoder->dest.pub;
    encoder->initialized = true;
    return 0;
}

static void jpeg_encoder_destroy(rd_jpeg_encoder_t *encoder) {
    if (encoder->initialized) {
        jpeg_destroy_compress(&encoder->cinfo);
        encoder->initialized = false;
    }
    free(encoder->dest.buffer);
    encoder->dest.buffer = NULL;
    encoder->dest.cap = 0;
    encoder->dest.len = 0;
}

static int frame_builder_reserve(rd_frame_builder_t *b, size_t extra) {
    if (extra > SIZE_MAX - b->len) return -1;
    size_t need = b->len + extra;
    if (need <= b->cap) return 0;
    size_t cap = b->cap > 0 ? b->cap : 4096;
    while (cap < need) {
        if (cap > SIZE_MAX / 2) {
            cap = need;
            break;
        }
        cap *= 2;
    }
    uint8_t *nb = (uint8_t *)realloc(b->data, cap);
    if (!nb) return -1;
    b->data = nb;
    b->cap = cap;
    return 0;
}

static int frame_builder_begin(rd_frame_builder_t *b, uint8_t flags) {
    b->len = 16;
    b->rect_count = 0;
    b->flags = flags;
    if (frame_builder_reserve(b, 0) != 0) return -1;
    if (b->cap < 16 && frame_builder_reserve(b, 16 - b->cap) != 0) return -1;
    memset(b->data, 0, 16);
    b->data[0] = RD_FRAME_PACKET;
    b->data[1] = flags;
    return 0;
}

static int frame_builder_append(
    rd_frame_builder_t *b, uint8_t codec, uint16_t rx, uint16_t ry,
    uint16_t rw, uint16_t rh, const uint8_t *payload, size_t payload_len
) {
    if (b->rect_count == UINT16_MAX || payload_len > UINT32_MAX) return -1;
    const size_t hdr_len = 13;
    if (frame_builder_reserve(b, hdr_len + payload_len) != 0) return -1;
    uint8_t *p = b->data + b->len;
    p[0] = codec;
    wr_be16(p + 1, rx);
    wr_be16(p + 3, ry);
    wr_be16(p + 5, rw);
    wr_be16(p + 7, rh);
    wr_be32(p + 9, (uint32_t)payload_len);
    if (payload_len > 0) memcpy(p + hdr_len, payload, payload_len);
    b->len += hdr_len + payload_len;
    b->rect_count++;
    return 0;
}

static int frame_builder_finish(rd_rfb_client_t *c, rd_frame_builder_t *b) {
    if (!b->data || b->rect_count == 0) return 0;
    uint32_t frame_id = ++c->frame_id;
    wr_be32(b->data + 2, frame_id);
    wr_be32(b->data + 6, frame_id > 0 ? frame_id - 1 : 0);
    wr_be16(b->data + 10, b->rect_count);
    wr_be16(b->data + 12, (uint16_t)c->fb_w);
    wr_be16(b->data + 14, (uint16_t)c->fb_h);
    if (c->on_frame) c->on_frame(c->cb_ctx, b->data, b->len);
    return 0;
}

static void rd_jpeg_error_exit(j_common_ptr cinfo) {
    struct rd_jpeg_err *err = (struct rd_jpeg_err *)cinfo->err;
    longjmp(err->jmp, 1);
}

static void free_fb_buffers_locked(rd_rfb_client_t *c) {
    free(c->fb_cur);
    free(c->tile_hashes);
    free(c->tile_valid);
    free(c->tile_cand);
    free(c->tile_dirty);
    c->fb_cur = NULL;
    c->tile_hashes = NULL;
    c->tile_valid = NULL;
    c->tile_cand = NULL;
    c->tile_dirty = NULL;
    c->tiles_x = 0;
    c->tiles_y = 0;
    c->num_tiles = 0;
}

void rd_rfb_client_init(
    rd_rfb_client_t *c,
    void *cb_ctx,
    rd_rfb_init_cb on_init,
    rd_rfb_frame_cb on_frame,
    rd_rfb_close_cb on_close
) {
    memset(c, 0, sizeof(*c));
    pthread_mutex_init(&c->lifecycle_lock, NULL);
    pthread_mutex_init(&c->lock, NULL);
    pthread_mutex_init(&c->write_lock, NULL);
    c->fd = -1;
    c->quality = (int)RD_QUALITY_BALANCED;
    c->frame_id = 0;
    c->cb_ctx = cb_ctx;
    c->on_init = on_init;
    c->on_frame = on_frame;
    c->on_close = on_close;
}

static int send_update_req(rd_rfb_client_t *c, bool incremental) {
    uint8_t msg[10];
    msg[0] = 3;
    msg[1] = incremental ? 1 : 0;
    wr_be16(msg + 2, 0);
    wr_be16(msg + 4, 0);
    wr_be16(msg + 6, (uint16_t)c->fb_w);
    wr_be16(msg + 8, (uint16_t)c->fb_h);
    pthread_mutex_lock(&c->write_lock);
    int rc = (c->fd >= 0) ? rd_send_all(c->fd, msg, sizeof(msg)) : -1;
    pthread_mutex_unlock(&c->write_lock);
    return rc;
}

int rd_rfb_client_send_key(rd_rfb_client_t *c, uint32_t keysym, bool down) {
    uint8_t msg[8];
    msg[0] = 4;
    msg[1] = down ? 1 : 0;
    msg[2] = 0;
    msg[3] = 0;
    wr_be32(msg + 4, keysym);
    pthread_mutex_lock(&c->write_lock);
    int rc = (c->fd >= 0) ? rd_send_all(c->fd, msg, sizeof(msg)) : -1;
    pthread_mutex_unlock(&c->write_lock);
    return rc;
}

void rd_rfb_client_request_full(rd_rfb_client_t *c) {
    pthread_mutex_lock(&c->lock);
    c->need_full = 1;
    c->force_reemit = 1;
    pthread_mutex_unlock(&c->lock);
}

void rd_rfb_client_set_quality(rd_rfb_client_t *c, rd_quality_t q) {
    int qi = (int)q;
    if (qi < (int)RD_QUALITY_ULTRAFAST) qi = (int)RD_QUALITY_ULTRAFAST;
    if (qi > (int)RD_QUALITY_LOSSLESS) qi = (int)RD_QUALITY_LOSSLESS;
    pthread_mutex_lock(&c->lock);
    c->quality = qi;
    if (c->running != 0 && c->fb_w > 0 && c->fb_h > 0) {
        c->need_full = 1;
        c->force_reemit = 1;
    }
    pthread_mutex_unlock(&c->lock);
}

static void mark_rect_cand(rd_rfb_client_t *c, int rx, int ry, int rw, int rh) {
    if (rw <= 0 || rh <= 0 || c->fb_w <= 0 || c->fb_h <= 0 || !c->tile_cand) return;
    int x0 = rx < 0 ? 0 : rx;
    int y0 = ry < 0 ? 0 : ry;
    int x1 = rx + rw > c->fb_w ? c->fb_w : rx + rw;
    int y1 = ry + rh > c->fb_h ? c->fb_h : ry + rh;
    if (x0 >= x1 || y0 >= y1) return;
    int tx0 = x0 / RD_TILE_SIZE;
    int ty0 = y0 / RD_TILE_SIZE;
    int tx1 = (x1 - 1) / RD_TILE_SIZE;
    int ty1 = (y1 - 1) / RD_TILE_SIZE;
    for (int ty = ty0; ty <= ty1; ty++) {
        int base = ty * c->tiles_x;
        for (int tx = tx0; tx <= tx1; tx++) {
            c->tile_cand[base + tx] = 1;
        }
    }
}

static void copy_rect_into_fb(rd_rfb_client_t *c, int rx, int ry, int rw, int rh, const uint8_t *src) {
    if (!c->fb_cur || rw <= 0 || rh <= 0) return;
    int x0 = rx < 0 ? 0 : rx;
    int y0 = ry < 0 ? 0 : ry;
    int x1 = rx + rw > c->fb_w ? c->fb_w : rx + rw;
    int y1 = ry + rh > c->fb_h ? c->fb_h : ry + rh;
    if (x0 >= x1 || y0 >= y1) return;
    int cw = x1 - x0;
    size_t src_stride = (size_t)rw * 4u;
    size_t dst_stride = (size_t)c->fb_w * 4u;
    size_t row_bytes = (size_t)cw * 4u;
    int src_xoff = x0 - rx;
    for (int y = y0; y < y1; y++) {
        const uint8_t *sp = src + (size_t)(y - ry) * src_stride + (size_t)src_xoff * 4u;
        uint8_t *dp = c->fb_cur + (size_t)y * dst_stride + (size_t)x0 * 4u;
        memcpy(dp, sp, row_bytes);
    }
    mark_rect_cand(c, x0, y0, cw, y1 - y0);
}

static void apply_copyrect_in_fb(rd_rfb_client_t *c, int dx, int dy, int rw, int rh, int sx, int sy) {
    if (!c->fb_cur || rw <= 0 || rh <= 0) return;
    int w = rw;
    int h = rh;
    if (dx < 0) { sx -= dx; w += dx; dx = 0; }
    if (dy < 0) { sy -= dy; h += dy; dy = 0; }
    if (sx < 0) { dx -= sx; w += sx; sx = 0; }
    if (sy < 0) { dy -= sy; h += sy; sy = 0; }
    if (dx + w > c->fb_w) w = c->fb_w - dx;
    if (sx + w > c->fb_w) w = c->fb_w - sx;
    if (dy + h > c->fb_h) h = c->fb_h - dy;
    if (sy + h > c->fb_h) h = c->fb_h - sy;
    if (w <= 0 || h <= 0) return;

    size_t stride = (size_t)c->fb_w * 4u;
    size_t row_bytes = (size_t)w * 4u;
    if (dy > sy) {
        for (int i = h - 1; i >= 0; i--) {
            memmove(c->fb_cur + (size_t)(dy + i) * stride + (size_t)dx * 4u,
                    c->fb_cur + (size_t)(sy + i) * stride + (size_t)sx * 4u,
                    row_bytes);
        }
    } else {
        for (int i = 0; i < h; i++) {
            memmove(c->fb_cur + (size_t)(dy + i) * stride + (size_t)dx * 4u,
                    c->fb_cur + (size_t)(sy + i) * stride + (size_t)sx * 4u,
                    row_bytes);
        }
    }
    mark_rect_cand(c, dx, dy, w, h);
}

static uint64_t hash_tile_rgb(const rd_rfb_client_t *c, int tx, int ty) {
    int x0 = tx * RD_TILE_SIZE;
    int y0 = ty * RD_TILE_SIZE;
    int x1 = x0 + RD_TILE_SIZE;
    int y1 = y0 + RD_TILE_SIZE;
    if (x1 > c->fb_w) x1 = c->fb_w;
    if (y1 > c->fb_h) y1 = c->fb_h;
    int tw = x1 - x0;
    size_t stride = (size_t)c->fb_w * 4u;
    uint64_t h = 14695981039346656037ULL;
    for (int y = y0; y < y1; y++) {
        const uint32_t *row = (const uint32_t *)(c->fb_cur + (size_t)y * stride + (size_t)x0 * 4u);
        for (int x = 0; x < tw; x++) {
            h ^= (uint64_t)(row[x] & 0x00FFFFFFu);
            h *= 1099511628211ULL;
        }
    }
    return h;
}

static int emit_raw_or_zlib(rd_frame_builder_t *builder, uint16_t rx, uint16_t ry,
                            uint16_t rw, uint16_t rh, const uint8_t *raw, size_t raw_len) {
    if (raw_len > 2048) {
        uLongf bound = compressBound((uLong)raw_len);
        if (bound > UINT32_MAX || frame_builder_reserve(builder, 13 + (size_t)bound) != 0) return -1;
        uint8_t *compressed = builder->data + builder->len + 13;
        uLongf comp_len = bound;
        if (compress2(compressed, &comp_len, raw, (uLong)raw_len, 1) == Z_OK && comp_len < raw_len) {
            return frame_builder_append(builder, 0x02, rx, ry, rw, rh, compressed, (size_t)comp_len);
        }
    }
    return frame_builder_append(builder, 0x01, rx, ry, rw, rh, raw, raw_len);
}

static int encode_jpeg_scanlines(
    rd_jpeg_encoder_t *encoder, uint8_t **rows, int w, int h, int jpeg_q, bool sub444,
    const unsigned char **out_buf, size_t *out_len
) {
    if (jpeg_encoder_prepare(encoder) != 0) return -1;
    if (setjmp(encoder->jerr.jmp)) {
        jpeg_destroy_compress(&encoder->cinfo);
        encoder->initialized = false;
        return -1;
    }

    jpeg_abort_compress(&encoder->cinfo);
    encoder->cinfo.image_width = (JDIMENSION)w;
    encoder->cinfo.image_height = (JDIMENSION)h;
    encoder->cinfo.input_components = 4;
    encoder->cinfo.in_color_space = JCS_EXT_RGBX;
    jpeg_set_defaults(&encoder->cinfo);
    jpeg_set_quality(&encoder->cinfo, jpeg_q, TRUE);
    if (sub444) {
        encoder->cinfo.comp_info[0].h_samp_factor = 1;
        encoder->cinfo.comp_info[0].v_samp_factor = 1;
    }
    jpeg_start_compress(&encoder->cinfo, TRUE);
    int y = 0;
    while (y < h) {
        JSAMPROW ptr = (JSAMPROW)rows[y];
        (void)jpeg_write_scanlines(&encoder->cinfo, &ptr, 1);
        y++;
    }
    jpeg_finish_compress(&encoder->cinfo);
    if (encoder->dest.failed || !encoder->dest.buffer || encoder->dest.len == 0) return -1;
    *out_buf = encoder->dest.buffer;
    *out_len = encoder->dest.len;
    return 0;
}

static void downsample_box2x(
    const uint8_t *fb, int fb_w, int rx, int ry, int rw, int rh,
    uint8_t *dst, int sw, int sh
) {
    size_t fb_stride = (size_t)fb_w * 4u;
    for (int dy = 0; dy < sh; dy++) {
        int sy = ry + dy * 2;
        if (sy + 1 >= ry + rh) sy = ry + rh - 2;
        if (sy < ry) sy = ry;
        const uint8_t *r0 = fb + (size_t)sy * fb_stride + (size_t)rx * 4u;
        const uint8_t *r1 = fb + (size_t)(sy + 1 < ry + rh ? sy + 1 : sy) * fb_stride + (size_t)rx * 4u;
        uint8_t *out = dst + (size_t)dy * (size_t)sw * 4u;
        for (int dx = 0; dx < sw; dx++) {
            int sx0 = dx * 2;
            int sx1 = sx0 + 1 < rw ? sx0 + 1 : sx0;
            const uint8_t *p00 = r0 + (size_t)sx0 * 4u;
            const uint8_t *p01 = r0 + (size_t)sx1 * 4u;
            const uint8_t *p10 = r1 + (size_t)sx0 * 4u;
            const uint8_t *p11 = r1 + (size_t)sx1 * 4u;
            out[dx * 4 + 0] = (uint8_t)((p00[0] + p01[0] + p10[0] + p11[0] + 2) >> 2);
            out[dx * 4 + 1] = (uint8_t)((p00[1] + p01[1] + p10[1] + p11[1] + 2) >> 2);
            out[dx * 4 + 2] = (uint8_t)((p00[2] + p01[2] + p10[2] + p11[2] + 2) >> 2);
            out[dx * 4 + 3] = 255;
        }
    }
}

static void downsample_bilinear(
    const uint8_t *fb, int fb_w, int rx, int ry, int rw, int rh,
    uint8_t *dst, int sw, int sh
) {
    size_t fb_stride = (size_t)fb_w * 4u;
    int max_x = rw - 1;
    int max_y = rh - 1;
    uint32_t x_step = (sw > 1) ? (((uint32_t)max_x << 16) / (uint32_t)(sw - 1)) : 0;
    uint32_t y_step = (sh > 1) ? (((uint32_t)max_y << 16) / (uint32_t)(sh - 1)) : 0;

    for (int dy = 0; dy < sh; dy++) {
        uint32_t fy_fp = (uint32_t)dy * y_step;
        int y0 = (int)(fy_fp >> 16);
        int wy = (int)((fy_fp >> 8) & 0xFFu);
        int y1 = y0 < max_y ? y0 + 1 : max_y;
        int iwy = 256 - wy;
        const uint8_t *r0 = fb + (size_t)(ry + y0) * fb_stride + (size_t)rx * 4u;
        const uint8_t *r1 = fb + (size_t)(ry + y1) * fb_stride + (size_t)rx * 4u;
        uint8_t *out = dst + (size_t)dy * (size_t)sw * 4u;
        for (int dx = 0; dx < sw; dx++) {
            uint32_t fx_fp = (uint32_t)dx * x_step;
            int x0 = (int)(fx_fp >> 16);
            int wx = (int)((fx_fp >> 8) & 0xFFu);
            int x1 = x0 < max_x ? x0 + 1 : max_x;
            int iwx = 256 - wx;
            const uint8_t *p00 = r0 + (size_t)x0 * 4u;
            const uint8_t *p01 = r0 + (size_t)x1 * 4u;
            const uint8_t *p10 = r1 + (size_t)x0 * 4u;
            const uint8_t *p11 = r1 + (size_t)x1 * 4u;
            for (int ch = 0; ch < 3; ch++) {
                uint32_t top = (uint32_t)p00[ch] * (uint32_t)iwx + (uint32_t)p01[ch] * (uint32_t)wx;
                uint32_t bot = (uint32_t)p10[ch] * (uint32_t)iwx + (uint32_t)p11[ch] * (uint32_t)wx;
                out[dx * 4 + ch] = (uint8_t)((top * (uint32_t)iwy + bot * (uint32_t)wy + 32768u) >> 16);
            }
            out[dx * 4 + 3] = 255;
        }
    }
}

static int emit_dirty_rect(
    rd_rfb_client_t *c, int rx, int ry, int rw, int rh, rd_quality_t q,
    uint8_t **scale_buf, size_t *scale_cap,
    uint8_t ***row_ptrs, int *row_cap, rd_jpeg_encoder_t *jpeg,
    rd_frame_builder_t *builder
) {
    if (rw <= 0 || rh <= 0) return 0;

    if (q == RD_QUALITY_LOSSLESS) {
        size_t need = (size_t)rw * (size_t)rh * 4u;
        if (need > *scale_cap) {
            uint8_t *nb = (uint8_t *)realloc(*scale_buf, need);
            if (!nb) return -1;
            *scale_buf = nb;
            *scale_cap = need;
        }
        size_t fb_stride = (size_t)c->fb_w * 4u;
        size_t row_bytes = (size_t)rw * 4u;
        for (int y = 0; y < rh; y++) {
            memcpy(*scale_buf + (size_t)y * row_bytes,
                   c->fb_cur + (size_t)(ry + y) * fb_stride + (size_t)rx * 4u,
                   row_bytes);
        }
        return emit_raw_or_zlib(builder, (uint16_t)rx, (uint16_t)ry, (uint16_t)rw, (uint16_t)rh, *scale_buf, need);
    }

    int num = 3, den = 4, jpeg_q = 62;
    bool sub444 = false;
    if (q == RD_QUALITY_ULTRAFAST) {
        num = 1; den = 3; jpeg_q = 35;
    } else if (q == RD_QUALITY_FAST) {
        num = 1; den = 2; jpeg_q = 48; sub444 = false;
    } else if (q == RD_QUALITY_HD) {
        num = 1; den = 1; jpeg_q = 78; sub444 = true;
    }

    int sw = (rw * num) / den;
    int sh = (rh * num) / den;
    if (sw < 1) sw = 1;
    if (sh < 1) sh = 1;

    if (sh > *row_cap) {
        uint8_t **nr = (uint8_t **)realloc(*row_ptrs, (size_t)sh * sizeof(uint8_t *));
        if (!nr) return -1;
        *row_ptrs = nr;
        *row_cap = sh;
    }

    if (sw == rw && sh == rh) {
        size_t fb_stride = (size_t)c->fb_w * 4u;
        for (int y = 0; y < sh; y++) {
            (*row_ptrs)[y] = c->fb_cur + (size_t)(ry + y) * fb_stride + (size_t)rx * 4u;
        }
    } else {
        size_t need = (size_t)sw * (size_t)sh * 4u;
        if (need > *scale_cap) {
            uint8_t *nb = (uint8_t *)realloc(*scale_buf, need);
            if (!nb) return -1;
            *scale_buf = nb;
            *scale_cap = need;
        }
        if (num == 1 && den == 2 && rw >= sw * 2 && rh >= sh * 2) {
            downsample_box2x(c->fb_cur, c->fb_w, rx, ry, rw, rh, *scale_buf, sw, sh);
        } else {
            downsample_bilinear(c->fb_cur, c->fb_w, rx, ry, rw, rh, *scale_buf, sw, sh);
        }
        size_t sstride = (size_t)sw * 4u;
        for (int y = 0; y < sh; y++) {
            (*row_ptrs)[y] = *scale_buf + (size_t)y * sstride;
        }
    }

    const unsigned char *jbuf = NULL;
    size_t jlen = 0;
    if (encode_jpeg_scanlines(jpeg, *row_ptrs, sw, sh, jpeg_q, sub444, &jbuf, &jlen) != 0) {
        rd_log("[rfb] JPEG 编码失败 (%dx%d q=%d)", sw, sh, jpeg_q);
        return -1;
    }

    int rc = frame_builder_append(builder, 0x04, (uint16_t)rx, (uint16_t)ry,
                                  (uint16_t)rw, (uint16_t)rh, jbuf, jlen);
    return rc;
}

static void flush_dirty_tiles(
    rd_rfb_client_t *c,
    uint8_t **scale_buf, size_t *scale_cap,
    uint8_t ***row_ptrs, int *row_cap, rd_jpeg_encoder_t *jpeg,
    rd_frame_builder_t *builder
) {
    if (!c->tile_cand || !c->tile_dirty || !c->tile_valid || !c->tile_hashes) return;

    pthread_mutex_lock(&c->lock);
    bool reemit = (c->force_reemit != 0);
    c->force_reemit = 0;
    rd_quality_t q = (rd_quality_t)c->quality;
    pthread_mutex_unlock(&c->lock);

    if (frame_builder_begin(builder, reemit ? RD_FRAME_FLAG_KEYFRAME | RD_FRAME_FLAG_FULL_REFRESH : 0) != 0) return;

    if (reemit) {
        memset(c->tile_valid, 0, (size_t)c->num_tiles);
        memset(c->tile_cand, 1, (size_t)c->num_tiles);
    }

    memset(c->tile_dirty, 0, (size_t)c->num_tiles);
    int dirty_count = 0;
    for (int ty = 0; ty < c->tiles_y; ty++) {
        int base = ty * c->tiles_x;
        for (int tx = 0; tx < c->tiles_x; tx++) {
            int idx = base + tx;
            if (!c->tile_cand[idx]) continue;
            uint64_t h = hash_tile_rgb(c, tx, ty);
            if (!c->tile_valid[idx] || h != c->tile_hashes[idx]) {
                c->tile_hashes[idx] = h;
                c->tile_valid[idx] = 1;
                c->tile_dirty[idx] = 1;
                dirty_count++;
            }
        }
    }
    if (dirty_count == 0) return;

    /* Greedy maximal-rectangle merging across dirty tiles */
    for (int ty = 0; ty < c->tiles_y; ty++) {
        for (int tx = 0; tx < c->tiles_x; tx++) {
            int idx = ty * c->tiles_x + tx;
            if (!c->tile_dirty[idx]) continue;
            int w = 1;
            while (tx + w < c->tiles_x && c->tile_dirty[ty * c->tiles_x + tx + w]) {
                w++;
            }
            int h = 1;
            while (ty + h < c->tiles_y) {
                bool row_ok = true;
                int row_base = (ty + h) * c->tiles_x + tx;
                for (int dx = 0; dx < w; dx++) {
                    if (!c->tile_dirty[row_base + dx]) {
                        row_ok = false;
                        break;
                    }
                }
                if (!row_ok) break;
                h++;
            }
            for (int dy = 0; dy < h; dy++) {
                memset(c->tile_dirty + (ty + dy) * c->tiles_x + tx, 0, (size_t)w);
            }
            int rx = tx * RD_TILE_SIZE;
            int ry = ty * RD_TILE_SIZE;
            int rw = w * RD_TILE_SIZE;
            int rh = h * RD_TILE_SIZE;
            if (rx + rw > c->fb_w) rw = c->fb_w - rx;
            if (ry + rh > c->fb_h) rh = c->fb_h - ry;
            (void)emit_dirty_rect(c, rx, ry, rw, rh, q, scale_buf, scale_cap, row_ptrs, row_cap, jpeg, builder);
        }
    }
    (void)frame_builder_finish(c, builder);
}

static void *rfb_loop_thread(void *arg) {
    rd_rfb_client_t *c = (rd_rfb_client_t *)arg;
    pthread_mutex_lock(&c->lock);
    int fd = c->fd;
    pthread_mutex_unlock(&c->lock);
    uint8_t *raw_buf = NULL;
    size_t raw_cap = 0;
    uint8_t *z_buf = NULL;
    size_t z_cap = 0;
    uint8_t *scale_buf = NULL;
    size_t scale_cap = 0;
    uint8_t **row_ptrs = NULL;
    int row_cap = 0;
    rd_jpeg_encoder_t jpeg;
    memset(&jpeg, 0, sizeof(jpeg));
    rd_frame_builder_t frame_builder;
    memset(&frame_builder, 0, sizeof(frame_builder));

    while (c->running && fd >= 0) {
        pthread_mutex_lock(&c->lock);
        bool inc = (c->need_full == 0);
        c->need_full = 0;
        pthread_mutex_unlock(&c->lock);
        if (send_update_req(c, inc) != 0) break;

        uint8_t mtype = 0;
        if (rd_recv_all(fd, &mtype, 1) != 0) break;

        if (mtype == 0) {
            uint8_t hdr[3];
            if (rd_recv_all(fd, hdr, 3) != 0) break;
            uint16_t nrects = rd_be16(hdr + 1);
            if (c->tile_cand) memset(c->tile_cand, 0, (size_t)c->num_tiles);
            bool fatal = false;
            for (uint16_t i = 0; i < nrects && c->running; i++) {
                uint8_t rhdr[12];
                if (rd_recv_all(fd, rhdr, 12) != 0) { fatal = true; break; }
                uint16_t rx = rd_be16(rhdr);
                uint16_t ry = rd_be16(rhdr + 2);
                uint16_t rw = rd_be16(rhdr + 4);
                uint16_t rh = rd_be16(rhdr + 6);
                int32_t enc = (int32_t)rd_be32(rhdr + 8);

                if (enc == 0) {
                    size_t pixels = (size_t)rw * (size_t)rh;
                    if (pixels > RD_MAX_RECT_BYTES / 4u) { fatal = true; break; }
                    size_t need = pixels * 4u;
                    if (need > raw_cap) {
                        uint8_t *nb = (uint8_t *)realloc(raw_buf, need ? need : 1);
                        if (!nb) { fatal = true; break; }
                        raw_buf = nb;
                        raw_cap = need;
                    }
                    if (need > 0 && rd_recv_all(fd, raw_buf, need) != 0) { fatal = true; break; }
                    if (need > 0) copy_rect_into_fb(c, rx, ry, rw, rh, raw_buf);
                } else if (enc == 1) {
                    uint8_t src[4];
                    if (rd_recv_all(fd, src, 4) != 0) { fatal = true; break; }
                    if (rw && rh) {
                        apply_copyrect_in_fb(c, rx, ry, rw, rh, rd_be16(src), rd_be16(src + 2));
                    }
                } else if (enc == 6) {
                    uint8_t lb[4];
                    if (rd_recv_all(fd, lb, 4) != 0) { fatal = true; break; }
                    uint32_t zlen = rd_be32(lb);
                    if (zlen > RD_MAX_RECT_BYTES) { fatal = true; break; }
                    size_t pixels = (size_t)rw * (size_t)rh;
                    if (pixels > RD_MAX_RECT_BYTES / 4u) { fatal = true; break; }
                    size_t out_len = pixels * 4u;
                    if (zlen > z_cap) {
                        uint8_t *nb = (uint8_t *)realloc(z_buf, zlen ? zlen : 1);
                        if (!nb) { fatal = true; break; }
                        z_buf = nb;
                        z_cap = zlen;
                    }
                    if (out_len > raw_cap) {
                        uint8_t *nb = (uint8_t *)realloc(raw_buf, out_len ? out_len : 1);
                        if (!nb) { fatal = true; break; }
                        raw_buf = nb;
                        raw_cap = out_len;
                    }
                    if (zlen > 0 && rd_recv_all(fd, z_buf, zlen) != 0) { fatal = true; break; }
                    if (out_len > 0) {
                        c->zs.next_in = z_buf;
                        c->zs.avail_in = (uInt)zlen;
                        c->zs.next_out = raw_buf;
                        c->zs.avail_out = (uInt)out_len;
                        int zrc = inflate(&c->zs, Z_SYNC_FLUSH);
                        if (zrc != Z_OK && zrc != Z_STREAM_END) {
                            rd_log("[rfb] zlib 解压失败 rc=%d", zrc);
                            fatal = true;
                            break;
                        }
                        if (c->zs.avail_out != 0) {
                            rd_log("[rfb] zlib 解压长度不足 remaining=%u", c->zs.avail_out);
                            fatal = true;
                            break;
                        }
                        copy_rect_into_fb(c, rx, ry, rw, rh, raw_buf);
                    }
                } else {
                    rd_log("[rfb] 收到未请求的编码 %d", enc);
                    fatal = true;
                    break;
                }
            }
            if (fatal) break;
            if (c->running) {
                flush_dirty_tiles(c, &scale_buf, &scale_cap, &row_ptrs, &row_cap, &jpeg, &frame_builder);
            }
        } else if (mtype == 1) {
            uint8_t hdr[5];
            if (rd_recv_all(fd, hdr, 5) != 0) break;
            uint16_t n = rd_be16(hdr + 3);
            uint8_t dummy[6];
            bool ok = true;
            for (uint16_t i = 0; i < n; i++) {
                if (rd_recv_all(fd, dummy, 6) != 0) { ok = false; break; }
            }
            if (!ok) break;
        } else if (mtype == 2) {
            /* Bell */
        } else if (mtype == 3) {
            uint8_t hdr[7];
            if (rd_recv_all(fd, hdr, 7) != 0) break;
            uint32_t tlen = rd_be32(hdr + 3);
            uint8_t sink[256];
            uint32_t rem = tlen;
            while (rem > 0) {
                size_t chunk = rem > sizeof(sink) ? sizeof(sink) : rem;
                if (rd_recv_all(fd, sink, chunk) != 0) { rem = 1; break; }
                rem -= (uint32_t)chunk;
            }
            if (rem != 0) break;
        } else {
            rd_log("[rfb] 未知服务端消息 %u", mtype);
            break;
        }
    }

    free(raw_buf);
    free(z_buf);
    free(scale_buf);
    free(row_ptrs);
    jpeg_encoder_destroy(&jpeg);
    free(frame_builder.data);

    pthread_mutex_lock(&c->lock);
    c->running = 0;
    pthread_mutex_lock(&c->write_lock);
    rd_safe_close(&c->fd);
    pthread_mutex_unlock(&c->write_lock);
    if (c->zs_ready) {
        inflateEnd(&c->zs);
        c->zs_ready = false;
    }
    free_fb_buffers_locked(c);
    pthread_mutex_unlock(&c->lock);

    if (c->on_close) c->on_close(c->cb_ctx);
    return NULL;
}

int rd_rfb_client_start(rd_rfb_client_t *c, int upstream_port) {
    pthread_mutex_lock(&c->lifecycle_lock);
    pthread_mutex_lock(&c->lock);
    if (c->running) {
        pthread_mutex_unlock(&c->lock);
        pthread_mutex_unlock(&c->lifecycle_lock);
        return 0;
    }
    if (c->thread_started) {
        pthread_t old_thread = c->thread;
        c->thread_started = false;
        pthread_mutex_unlock(&c->lock);
        pthread_join(old_thread, NULL);
        pthread_mutex_lock(&c->lock);
    }

    int fd = rd_tcp_connect("127.0.0.1", upstream_port, 3000);
    if (fd < 0) {
        pthread_mutex_unlock(&c->lock);
        pthread_mutex_unlock(&c->lifecycle_lock);
        return -1;
    }
    rd_set_nodelay(fd);

    char banner[12];
    if (rd_recv_all(fd, banner, 12) != 0 || memcmp(banner, "RFB ", 4) != 0) goto fail;
    if (rd_send_all(fd, "RFB 003.008\n", 12) != 0) goto fail;

    uint8_t nsec = 0;
    if (rd_recv_all(fd, &nsec, 1) != 0) goto fail;
    if (nsec == 0) goto fail;
    uint8_t stypes[256];
    if (rd_recv_all(fd, stypes, nsec) != 0) goto fail;
    bool has_none = false;
    for (int i = 0; i < nsec; i++) {
        if (stypes[i] == 1) has_none = true;
    }
    if (!has_none) goto fail;
    uint8_t choice = 1;
    if (rd_send_all(fd, &choice, 1) != 0) goto fail;

    uint8_t sres[4];
    if (rd_recv_all(fd, sres, 4) != 0 || rd_be32(sres) != 0) goto fail;

    uint8_t cinit = 1; /* shared */
    if (rd_send_all(fd, &cinit, 1) != 0) goto fail;

    uint8_t sinit[24];
    if (rd_recv_all(fd, sinit, 24) != 0) goto fail;
    int fw = (int)rd_be16(sinit);
    int fh = (int)rd_be16(sinit + 2);
    uint32_t nlen = rd_be32(sinit + 20);
    if (fw <= 0 || fh <= 0 || (size_t)fw > (RD_MAX_RECT_BYTES / 4u) / (size_t)fh) goto fail;
    if (nlen > 4096) goto fail;
    if (nlen > 0) {
        uint8_t name_sink[256];
        uint32_t rem = nlen;
        while (rem > 0) {
            size_t ch = rem > sizeof(name_sink) ? sizeof(name_sink) : rem;
            if (rd_recv_all(fd, name_sink, ch) != 0) goto fail;
            rem -= (uint32_t)ch;
        }
    }

    /* SetPixelFormat: 32-bit RGBX (little-endian, R=0 G=8 B=16) */
    uint8_t spf[20];
    memset(spf, 0, sizeof(spf));
    spf[0] = 0;
    spf[4] = 32;  /* bpp */
    spf[5] = 24;  /* depth */
    spf[6] = 0;   /* big-endian */
    spf[7] = 1;   /* true-color */
    wr_be16(spf + 8, 255);
    wr_be16(spf + 10, 255);
    wr_be16(spf + 12, 255);
    spf[14] = 0;
    spf[15] = 8;
    spf[16] = 16;

    /* SetEncodings: [Raw(0), CopyRect(1), Zlib(6)] - fast loopback capture */
    uint8_t senc[16];
    senc[0] = 2;
    senc[1] = 0;
    wr_be16(senc + 2, 3);
    wr_be32(senc + 4, 0);
    wr_be32(senc + 8, 1);
    wr_be32(senc + 12, 6);

    if (rd_send_all(fd, spf, sizeof(spf)) != 0 || rd_send_all(fd, senc, sizeof(senc)) != 0) goto fail;

    free_fb_buffers_locked(c);
    c->tiles_x = (fw + RD_TILE_SIZE - 1) / RD_TILE_SIZE;
    c->tiles_y = (fh + RD_TILE_SIZE - 1) / RD_TILE_SIZE;
    c->num_tiles = c->tiles_x * c->tiles_y;
    c->fb_cur = (uint8_t *)calloc((size_t)fw * (size_t)fh, 4u);
    c->tile_hashes = (uint64_t *)calloc((size_t)c->num_tiles, sizeof(uint64_t));
    c->tile_valid = (uint8_t *)calloc((size_t)c->num_tiles, 1u);
    c->tile_cand = (uint8_t *)calloc((size_t)c->num_tiles, 1u);
    c->tile_dirty = (uint8_t *)calloc((size_t)c->num_tiles, 1u);
    if (!c->fb_cur || !c->tile_hashes || !c->tile_valid || !c->tile_cand || !c->tile_dirty) goto fail;

    memset(&c->zs, 0, sizeof(c->zs));
    if (inflateInit(&c->zs) != Z_OK) goto fail;
    c->zs_ready = true;
    c->fd = fd;
    c->fb_w = fw;
    c->fb_h = fh;
    c->port = upstream_port;
    c->frame_id = 0;
    c->need_full = 1;
    c->force_reemit = 1;
    c->running = 1;

    if (c->on_init) c->on_init(c->cb_ctx, fw, fh);

    if (pthread_create(&c->thread, NULL, rfb_loop_thread, c) != 0) {
        c->running = 0;
        inflateEnd(&c->zs);
        c->zs_ready = false;
        c->fd = -1;
        goto fail;
    }
    c->thread_started = true;
    pthread_mutex_unlock(&c->lock);
    pthread_mutex_unlock(&c->lifecycle_lock);
    return 0;

fail:
    if (c->zs_ready) {
        inflateEnd(&c->zs);
        c->zs_ready = false;
    }
    free_fb_buffers_locked(c);
    close(fd);
    pthread_mutex_unlock(&c->lock);
    pthread_mutex_unlock(&c->lifecycle_lock);
    return -1;
}

void rd_rfb_client_stop(rd_rfb_client_t *c) {
    pthread_mutex_lock(&c->lifecycle_lock);
    pthread_mutex_lock(&c->lock);
    c->running = 0;
    int old_fd = -1;
    pthread_mutex_lock(&c->write_lock);
    if (c->fd >= 0) {
        old_fd = c->fd;
        c->fd = -1;
        shutdown(old_fd, SHUT_RDWR);
    }
    pthread_mutex_unlock(&c->write_lock);
    bool join = c->thread_started;
    pthread_t th = c->thread;
    c->thread_started = false;
    pthread_mutex_unlock(&c->lock);
    if (join) {
        pthread_join(th, NULL);
    }
    if (old_fd >= 0) {
        close(old_fd);
    }
    pthread_mutex_unlock(&c->lifecycle_lock);
}

bool rd_rfb_client_is_running(rd_rfb_client_t *c) {
    pthread_mutex_lock(&c->lock);
    bool r = c->running != 0;
    pthread_mutex_unlock(&c->lock);
    return r;
}

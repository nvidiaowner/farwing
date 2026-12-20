#include "rk_media_shim.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <rockchip/rk_mpi.h>
#include <rockchip/mpp_buffer.h>
#include <rockchip/mpp_frame.h>
#include <rockchip/mpp_packet.h>
#include <rockchip/rk_venc_cfg.h>
#include <rockchip/rk_venc_cmd.h>
#include <rockchip/rk_venc_rc.h>

#include <rga/im2d.h>
#include <rga/rga.h>

extern int rk_rga_submit(rga_buffer_t src, rga_buffer_t dst, int y_invert);

#define ALIGN16(x) (((x) + 15U) & ~15U)

struct RkEncoder {
    MppCtx ctx;
    MppApi *mpi;
    MppEncCfg cfg;
    MppBufferGroup buf_grp;
    MppBuffer nv12_buf;
    MppBuffer next_nv12;
    int pending_nv12;
    int nv12_fd;
    size_t nv12_size;

    uint32_t width;
    uint32_t height;
    uint32_t hor_stride;
    uint32_t ver_stride;
    uint32_t fps;
    uint32_t bitrate_bps;
    int codec;
    int has_frame;
    int dirty;
};

static int to_rga_format(int pix_fmt) {
    /* On little-endian ARM64:
     * DRM_FORMAT_XRGB8888 / ARGB8888 has bytes [B, G, R, A/X] in memory -> RK_FORMAT_BGRA_8888 / BGRX_8888
     * DRM_FORMAT_XBGR8888 / ABGR8888 has bytes [R, G, B, A/X] in memory -> RK_FORMAT_RGBA_8888 / RGBX_8888
     */
    switch (pix_fmt) {
        case RK_PIX_XRGB8888: return RK_FORMAT_BGRX_8888;
        case RK_PIX_ARGB8888: return RK_FORMAT_BGRA_8888;
        case RK_PIX_XBGR8888: return RK_FORMAT_RGBX_8888;
        case RK_PIX_ABGR8888: return RK_FORMAT_RGBA_8888;
        default: return RK_FORMAT_BGRX_8888;
    }
}

static int apply_rc_cfg(RkEncoder *enc, uint32_t bitrate_bps, uint32_t fps) {
    if (fps < 1) fps = 30;
    if (fps > 120) fps = 120;
    if (bitrate_bps < 250000) bitrate_bps = 250000;
    if (bitrate_bps > 100000000) bitrate_bps = 100000000;

    uint32_t bps_max = (uint32_t)((uint64_t)bitrate_bps * 12 / 10);
    uint32_t bps_min = (uint32_t)((uint64_t)bitrate_bps * 5 / 10);

    mpp_enc_cfg_set_s32(enc->cfg, "rc:mode", MPP_ENC_RC_MODE_CBR);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:bps_target", (int32_t)bitrate_bps);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:bps_max", (int32_t)bps_max);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:bps_min", (int32_t)bps_min);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:fps_in_flex", 0);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:fps_in_num", (int32_t)fps);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:fps_in_denorm", 1);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:fps_out_flex", 0);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:fps_out_num", (int32_t)fps);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:fps_out_denorm", 1);
    /* Long GOP (4 seconds); PLI triggers instant IDR on demand. */
    mpp_enc_cfg_set_s32(enc->cfg, "rc:gop", (int32_t)(fps * 4));
    mpp_enc_cfg_set_s32(enc->cfg, "rc:drop_mode", MPP_ENC_RC_DROP_FRM_DISABLED);

    /* Reasonable QP bounds for sharp desktop text + smooth motion */
    mpp_enc_cfg_set_s32(enc->cfg, "rc:qp_init", 26);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:qp_max", 46);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:qp_min", 14);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:qp_max_i", 42);
    mpp_enc_cfg_set_s32(enc->cfg, "rc:qp_min_i", 14);

    MPP_RET ret = enc->mpi->control(enc->ctx, MPP_ENC_SET_CFG, enc->cfg);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] MPP_ENC_SET_CFG (rc) failed: %d\n", ret);
        return -1;
    }
    enc->bitrate_bps = bitrate_bps;
    enc->fps = fps;
    return 0;
}

RkEncoder *rk_enc_create(uint32_t width, uint32_t height, uint32_t fps,
                         uint32_t bitrate_bps, int codec) {
    if (width < 64 || height < 64 || (width & 1) || (height & 1)) {
        fprintf(stderr, "[rk_media_shim] invalid dimensions %ux%u\n", width, height);
        return NULL;
    }

    RkEncoder *enc = (RkEncoder *)calloc(1, sizeof(RkEncoder));
    if (!enc) return NULL;

    enc->width = width;
    enc->height = height;
    enc->hor_stride = ALIGN16(width);
    enc->ver_stride = ALIGN16(height);
    enc->fps = fps ? fps : 60;
    enc->bitrate_bps = bitrate_bps ? bitrate_bps : 8000000;
    enc->codec = codec;
    enc->nv12_fd = -1;

    MppCodingType coding = (codec == RK_CODEC_HEVC) ? MPP_VIDEO_CodingHEVC : MPP_VIDEO_CodingAVC;

    MPP_RET ret = mpp_create(&enc->ctx, &enc->mpi);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] mpp_create failed: %d\n", ret);
        goto fail;
    }

    /* Timed output poll (100ms) so encoder never hangs indefinitely */
    MppPollType timeout = (MppPollType)100;
    ret = enc->mpi->control(enc->ctx, MPP_SET_OUTPUT_TIMEOUT, &timeout);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] MPP_SET_OUTPUT_TIMEOUT failed: %d\n", ret);
        goto fail;
    }

    ret = mpp_init(enc->ctx, MPP_CTX_ENC, coding);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] mpp_init(coding=%d) failed: %d\n", coding, ret);
        goto fail;
    }

    ret = mpp_enc_cfg_init(&enc->cfg);
    if (ret != MPP_OK) goto fail;

    ret = enc->mpi->control(enc->ctx, MPP_ENC_GET_CFG, enc->cfg);
    if (ret != MPP_OK) goto fail;

    /* Prep config: linear NV12 with 16-aligned strides */
    mpp_enc_cfg_set_s32(enc->cfg, "prep:width", (int32_t)enc->width);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:height", (int32_t)enc->height);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:hor_stride", (int32_t)enc->hor_stride);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:ver_stride", (int32_t)enc->ver_stride);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:format", MPP_FMT_YUV420SP);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:colorspace", MPP_FRAME_SPC_BT709);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:colorprim", MPP_FRAME_PRI_BT709);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:colortrc", MPP_FRAME_TRC_BT709);
    mpp_enc_cfg_set_s32(enc->cfg, "prep:range", MPP_FRAME_RANGE_MPEG);

    /* Codec-specific config */
    mpp_enc_cfg_set_s32(enc->cfg, "codec:type", coding);
    if (coding == MPP_VIDEO_CodingAVC) {
        /* Constrained Baseline (profile=66, no CABAC) with level 4.1 (permitted by
         * RFC 6184 level-asymmetry-allowed=1 in Farwing SDP 42e01f).
         */
        mpp_enc_cfg_set_s32(enc->cfg, "h264:profile", 66);
        mpp_enc_cfg_set_s32(enc->cfg, "h264:level", 41);
        mpp_enc_cfg_set_s32(enc->cfg, "h264:cabac_en", 0);
        mpp_enc_cfg_set_s32(enc->cfg, "h264:trans8x8", 0);
    } else {
        /* HEVC Main Profile, Level 4.1 (1080p60) */
        mpp_enc_cfg_set_s32(enc->cfg, "h265:profile", 1);
        mpp_enc_cfg_set_s32(enc->cfg, "h265:level", 123); /* 4.1 * 30 */
    }

    if (apply_rc_cfg(enc, enc->bitrate_bps, enc->fps) != 0) {
        goto fail;
    }

    /* Emit VPS/SPS/PPS before every IDR frame (critical for WebRTC join/PLI/recovery). */
    MppEncHeaderMode header_mode = MPP_ENC_HEADER_MODE_EACH_IDR;
    ret = enc->mpi->control(enc->ctx, MPP_ENC_SET_HEADER_MODE, &header_mode);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] MPP_ENC_SET_HEADER_MODE failed: %d\n", ret);
        goto fail;
    }

    /* Allocate DMA-backed NV12 staging buffer shared between RGA3 and RKMPP */
    ret = mpp_buffer_group_get_internal(&enc->buf_grp, MPP_BUFFER_TYPE_DRM);
    if (ret != MPP_OK) {
        ret = mpp_buffer_group_get_internal(&enc->buf_grp, MPP_BUFFER_TYPE_ION);
        if (ret != MPP_OK) {
            fprintf(stderr, "[rk_media_shim] mpp_buffer_group_get_internal failed: %d\n", ret);
            goto fail;
        }
    }

    enc->nv12_size = (size_t)enc->hor_stride * (size_t)enc->ver_stride * 3 / 2;
    ret = mpp_buffer_get(enc->buf_grp, &enc->nv12_buf, enc->nv12_size);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] mpp_buffer_get(%zu) failed: %d\n", enc->nv12_size, ret);
        goto fail;
    }
    enc->nv12_fd = mpp_buffer_get_fd(enc->nv12_buf);
    if (width >= 3840 && height >= 2160)
        (void)mpp_buffer_get(enc->buf_grp, &enc->next_nv12, enc->nv12_size);

    return enc;

fail:
    rk_enc_destroy(enc);
    return NULL;
}

void rk_enc_destroy(RkEncoder *enc) {
    if (!enc) return;
    if (enc->nv12_buf) {
        mpp_buffer_put(enc->nv12_buf);
        enc->nv12_buf = NULL;
    }
    if (enc->next_nv12) mpp_buffer_put(enc->next_nv12);
    if (enc->buf_grp) {
        mpp_buffer_group_put(enc->buf_grp);
        enc->buf_grp = NULL;
    }
    if (enc->cfg) {
        mpp_enc_cfg_deinit(enc->cfg);
        enc->cfg = NULL;
    }
    if (enc->ctx) {
        mpp_destroy(enc->ctx);
        enc->ctx = NULL;
    }
    free(enc);
}

int rk_enc_set_bitrate(RkEncoder *enc, uint32_t bitrate_bps, uint32_t fps) {
    if (!enc) return -1;
    return apply_rc_cfg(enc, bitrate_bps, fps);
}

int rk_enc_request_idr(RkEncoder *enc) {
    if (!enc) return -1;
    MPP_RET ret = enc->mpi->control(enc->ctx, MPP_ENC_SET_IDR_FRAME, NULL);
    return (ret == MPP_OK) ? 0 : -1;
}

static int ensure_clean_encoder(RkEncoder *enc) {
    if (!enc->dirty) return 0;
    /* Previous put_frame succeeded without consuming its packet; reset MPP queue before reusing nv12_buf. */
    MPP_RET ret = enc->mpi->reset(enc->ctx);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] mpi->reset failed: %d\n", ret);
        return -1;
    }
    enc->dirty = 0;
    enc->has_frame = 0;
    return 0;
}

static int encode_current_nv12(RkEncoder *enc, int force_idr, RkEncodedPacket *out_pkt) {
    if (!enc || !out_pkt) return -1;
    memset(out_pkt, 0, sizeof(*out_pkt));

    if (force_idr) {
        enc->mpi->control(enc->ctx, MPP_ENC_SET_IDR_FRAME, NULL);
    }

    MppFrame frame = NULL;
    MPP_RET ret = mpp_frame_init(&frame);
    if (ret != MPP_OK || !frame) return -1;

    mpp_frame_set_width(frame, enc->width);
    mpp_frame_set_height(frame, enc->height);
    mpp_frame_set_hor_stride(frame, enc->hor_stride);
    mpp_frame_set_ver_stride(frame, enc->ver_stride);
    mpp_frame_set_fmt(frame, MPP_FMT_YUV420SP);
    mpp_frame_set_eos(frame, 0);
    mpp_frame_set_buffer(frame, enc->nv12_buf);

    ret = enc->mpi->encode_put_frame(enc->ctx, frame);
    mpp_frame_deinit(&frame);
    if (ret != MPP_OK) {
        fprintf(stderr, "[rk_media_shim] encode_put_frame failed: %d\n", ret);
        return -1;
    }

    MppPacket packet = NULL;
    ret = enc->mpi->encode_get_packet(enc->ctx, &packet);
    if (ret != MPP_OK || !packet) {
        if (packet) mpp_packet_deinit(&packet);
        enc->dirty = 1;
        fprintf(stderr, "[rk_media_shim] encode_get_packet failed/timeout: %d\n", ret);
        return -1;
    }

    void *ptr = mpp_packet_get_pos(packet);
    size_t len = mpp_packet_get_length(packet);
    int is_idr = 0;

    MppMeta meta = mpp_packet_get_meta(packet);
    if (meta) {
        RK_S32 intra = 0;
        if (mpp_meta_get_s32(meta, KEY_OUTPUT_INTRA, &intra) == MPP_OK && intra != 0) {
            is_idr = 1;
        }
    }

    if (len > 0 && ptr) {
        uint8_t *copy = (uint8_t *)malloc(len);
        if (!copy) {
            mpp_packet_deinit(&packet);
            return -1;
        }
        memcpy(copy, ptr, len);
        out_pkt->data = copy;
        out_pkt->len = len;
        out_pkt->is_idr = is_idr;
    }

    mpp_packet_deinit(&packet);
    return (out_pkt->len > 0) ? 0 : -1;
}

static int run_rga_to_nv12(RkEncoder *enc, rga_buffer_t src, int y_invert) {
    rga_buffer_t dst = wrapbuffer_fd_t(
        enc->nv12_fd,
        (int)enc->width,
        (int)enc->height,
        (int)enc->hor_stride,
        (int)enc->ver_stride,
        RK_FORMAT_YCbCr_420_SP
    );
    rga_buffer_t pat;
    memset(&pat, 0, sizeof(pat));

    im_rect srect = {0, 0, src.width, src.height};
    im_rect drect = {0, 0, (int)enc->width, (int)enc->height};
    im_rect prect = {0, 0, 0, 0};

    int usage = IM_SYNC;
    if (y_invert) {
        usage |= IM_HAL_TRANSFORM_FLIP_V;
    }

    IM_STATUS st = improcess(src, dst, pat, srect, drect, prect, usage);
    if (st != IM_STATUS_SUCCESS) {
        fprintf(stderr, "[rk_media_shim] RGA improcess failed: %s (%d) src=%dx%d(ws=%d,hs=%d,fmt=%d) -> dst=%ux%u(ws=%u,hs=%u)\n",
                imStrError(st), st, src.width, src.height, src.wstride, src.hstride, src.format,
                enc->width, enc->height, enc->hor_stride, enc->ver_stride);
        return -1;
    }
    return 0;
}

/* Fallback CPU RGBX/BGRX -> NV12 (BT.709 limited) if RGA rejects a non-contiguous virtualaddr */
static int cpu_rgbx_to_nv12(RkEncoder *enc, const uint8_t *src,
                            uint32_t src_w, uint32_t src_h, uint32_t src_stride,
                            int src_pix_fmt, int y_invert) {
    uint8_t *dst_y = (uint8_t *)mpp_buffer_get_ptr(enc->nv12_buf);
    if (!dst_y) {
        fprintf(stderr, "[rk_media_shim] mpp_buffer_get_ptr returned NULL\n");
        return -1;
    }
    mpp_buffer_sync_begin(enc->nv12_buf);
    uint8_t *dst_uv = dst_y + (size_t)enc->hor_stride * (size_t)enc->ver_stride;
    int is_bgr = (src_pix_fmt == RK_PIX_XRGB8888 || src_pix_fmt == RK_PIX_ARGB8888);

    for (uint32_t dy = 0; dy < enc->height; dy++) {
        uint32_t sy = (dy * src_h) / enc->height;
        if (y_invert) sy = (src_h - 1) - sy;
        const uint8_t *srow = src + (size_t)sy * src_stride;
        uint8_t *yrow = dst_y + (size_t)dy * enc->hor_stride;
        uint8_t *uvrow = dst_uv + (size_t)(dy / 2) * enc->hor_stride;

        for (uint32_t dx = 0; dx < enc->width; dx++) {
            uint32_t sx = (dx * src_w) / enc->width;
            const uint8_t *px = srow + (size_t)sx * 4;
            int r = is_bgr ? px[2] : px[0];
            int g = px[1];
            int b = is_bgr ? px[0] : px[2];

            int yv = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            if (yv < 16) yv = 16;
            if (yv > 235) yv = 235;
            yrow[dx] = (uint8_t)yv;

            if ((dy & 1) == 0 && (dx & 1) == 0) {
                int u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                int v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                if (u < 16) u = 16;
                if (u > 240) u = 240;
                if (v < 16) v = 16;
                if (v > 240) v = 240;
                uvrow[dx] = (uint8_t)u;
                uvrow[dx + 1] = (uint8_t)v;
            }
        }
    }
    mpp_buffer_sync_end(enc->nv12_buf);
    return 0;
}

int rk_enc_encode_dmabuf(RkEncoder *enc, int src_fd,
                         uint32_t src_w, uint32_t src_h, uint32_t src_stride_bytes,
                         int src_pix_fmt, int y_invert, int force_idr,
                         RkEncodedPacket *out_pkt) {
    if (!enc || src_fd < 0 || !out_pkt || src_w == 0 || src_h == 0) return -1;
    if ((src_stride_bytes % 4) != 0 || src_stride_bytes < src_w * 4) return -1;
    if (ensure_clean_encoder(enc) != 0) return -1;

    uint32_t wstride = src_stride_bytes / 4;
    rga_buffer_t src = wrapbuffer_fd_t(
        src_fd,
        (int)src_w,
        (int)src_h,
        (int)wstride,
        (int)src_h,
        to_rga_format(src_pix_fmt)
    );

    if (run_rga_to_nv12(enc, src, y_invert) != 0) {
        return -1;
    }
    enc->has_frame = 1;
    return encode_current_nv12(enc, force_idr, out_pkt);
}

int rk_enc_pipeline_dmabuf(RkEncoder *enc, int src_fd,
                           uint32_t src_w, uint32_t src_h, uint32_t src_stride_bytes,
                           int src_pix_fmt, int y_invert, int force_idr,
                           RkEncodedPacket *out_pkt) {
    if (!enc->next_nv12)
        return rk_enc_encode_dmabuf(enc, src_fd, src_w, src_h, src_stride_bytes,
                                   src_pix_fmt, y_invert, force_idr, out_pkt);
    if (ensure_clean_encoder(enc) != 0) return -1;
    rga_buffer_t src = wrapbuffer_fd_t(src_fd, src_w, src_h, src_stride_bytes / 4,
                                        src_h, to_rga_format(src_pix_fmt));
    if (!enc->pending_nv12) {
        if (run_rga_to_nv12(enc, src, y_invert) != 0) return -1;
        enc->has_frame = 1;
        enc->pending_nv12 = 1;
        return 1; /* One prepared frame; there is no packet yet. */
    }

    rga_buffer_t dst = wrapbuffer_fd_t(mpp_buffer_get_fd(enc->next_nv12), enc->width,
                                        enc->height, enc->hor_stride, enc->ver_stride,
                                        RK_FORMAT_YCbCr_420_SP);
    int fence = rk_rga_submit(src, dst, y_invert);
    if (fence < 0) {
        /* Fall back to the existing synchronous path if async RGA is unsupported. */
        enc->pending_nv12 = 0;
        mpp_buffer_put(enc->next_nv12);
        enc->next_nv12 = NULL;
        return rk_enc_encode_dmabuf(enc, src_fd, src_w, src_h, src_stride_bytes,
                                   src_pix_fmt, y_invert, force_idr, out_pkt);
    }

    int rc = encode_current_nv12(enc, force_idr, out_pkt);
    /* Wayland can reuse the source DMA-BUF as soon as the caller returns. */
    if (imsync(fence) != IM_STATUS_SUCCESS) {
        close(fence);
        enc->pending_nv12 = 0;
        return rc;
    }

    MppBuffer swap = enc->nv12_buf;
    enc->nv12_buf = enc->next_nv12;
    enc->next_nv12 = swap;
    enc->nv12_fd = mpp_buffer_get_fd(enc->nv12_buf);
    enc->has_frame = 1;
    return rc;
}

int rk_enc_encode_shm(RkEncoder *enc, const uint8_t *src_ptr,
                      uint32_t src_w, uint32_t src_h, uint32_t src_stride_bytes,
                      int src_pix_fmt, int y_invert, int force_idr,
                      RkEncodedPacket *out_pkt) {
    if (!enc || !src_ptr || !out_pkt || src_w == 0 || src_h == 0) return -1;
    if ((src_stride_bytes % 4) != 0 || src_stride_bytes < src_w * 4) return -1;
    if (ensure_clean_encoder(enc) != 0) return -1;

    uint32_t wstride = src_stride_bytes / 4;
    enc->pending_nv12 = 0;
    /* Try RGA hardware conversion from virtual address first; fall back to CPU CSC if needed. */
    rga_buffer_t src = wrapbuffer_virtualaddr_t(
        (void *)src_ptr,
        (int)src_w,
        (int)src_h,
        (int)wstride,
        (int)src_h,
        to_rga_format(src_pix_fmt)
    );
    if (run_rga_to_nv12(enc, src, y_invert) != 0) {
        if (cpu_rgbx_to_nv12(enc, src_ptr, src_w, src_h, src_stride_bytes, src_pix_fmt, y_invert) != 0) {
            return -1;
        }
    }
    enc->has_frame = 1;
    return encode_current_nv12(enc, force_idr, out_pkt);
}

int rk_enc_reencode_last(RkEncoder *enc, int force_idr, RkEncodedPacket *out_pkt) {
    if (!enc || !out_pkt) return -1;
    if (ensure_clean_encoder(enc) != 0) return -1;
    if (!enc->has_frame) return -2;
    enc->pending_nv12 = 0;
    return encode_current_nv12(enc, force_idr, out_pkt);
}

int rk_enc_flush_pending(RkEncoder *enc, RkEncodedPacket *out_pkt) {
    if (!enc->pending_nv12) return -2;
    return rk_enc_reencode_last(enc, 0, out_pkt);
}

void rk_enc_free_packet(RkEncodedPacket *pkt) {
    if (!pkt) return;
    if (pkt->data) {
        free(pkt->data);
        pkt->data = NULL;
    }
    pkt->len = 0;
    pkt->is_idr = 0;
}

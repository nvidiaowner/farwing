#ifndef RK_MEDIA_SHIM_H
#define RK_MEDIA_SHIM_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct RkEncoder RkEncoder;

/* Codec constants */
#define RK_CODEC_H264 1
#define RK_CODEC_HEVC 2

/* Source pixel format constants (DRM fourcc-aligned) */
#define RK_PIX_XRGB8888 1 /* DRM_FORMAT_XRGB8888 / WL_SHM_FORMAT_XRGB8888 (BGRA byte order on LE) */
#define RK_PIX_ARGB8888 2 /* DRM_FORMAT_ARGB8888 / WL_SHM_FORMAT_ARGB8888 (BGRA byte order on LE) */
#define RK_PIX_XBGR8888 3 /* DRM_FORMAT_XBGR8888 / WL_SHM_FORMAT_XBGR8888 (RGBA byte order on LE) */
#define RK_PIX_ABGR8888 4 /* DRM_FORMAT_ABGR8888 / WL_SHM_FORMAT_ABGR8888 (RGBA byte order on LE) */

typedef struct RkEncodedPacket {
    uint8_t *data;
    size_t len;
    int is_idr;
} RkEncodedPacket;

/* Create RKMPP hardware encoder + RGA NV12 staging buffer.
 * width and height must be even (>= 64).
 */
RkEncoder *rk_enc_create(uint32_t width, uint32_t height, uint32_t fps,
                         uint32_t bitrate_bps, int codec);

void rk_enc_destroy(RkEncoder *enc);

/* Dynamically update target bitrate (bps) and fps without recreating encoder. */
int rk_enc_set_bitrate(RkEncoder *enc, uint32_t bitrate_bps, uint32_t fps);

/* Request next encoded frame to be an IDR with inline VPS/SPS/PPS. */
int rk_enc_request_idr(RkEncoder *enc);

/* Zero-copy path: convert/scale DMA-BUF fd via RGA3 -> internal NV12 MppBuffer -> RKMPP encode.
 * src_stride_bytes: row stride in bytes (e.g. width * 4 or GBM bo stride).
 * y_invert: non-zero if source buffer is vertically flipped.
 * Returns 0 on success; caller must free out_pkt->data with rk_enc_free_packet().
 */
int rk_enc_encode_dmabuf(RkEncoder *enc, int src_fd,
                         uint32_t src_w, uint32_t src_h, uint32_t src_stride_bytes,
                         int src_pix_fmt, int y_invert, int force_idr,
                         int mark_ltr, int use_ltr,
                         RkEncodedPacket *out_pkt);

/* 4K DMA-BUF pipeline. Returns 1 when priming, with no encoded packet. */
int rk_enc_pipeline_dmabuf(RkEncoder *enc, int src_fd,
                           uint32_t src_w, uint32_t src_h, uint32_t src_stride_bytes,
                           int src_pix_fmt, int y_invert, int force_idr,
                           int mark_ltr, int use_ltr,
                           RkEncodedPacket *out_pkt);

/* Camera/HDMI-RX path: BGR24 (V4L2 BGR3) packed DMA-BUF converted by RGA
 * directly into the internal NV12 MppBuffer -> RKMPP encode. Synchronous:
 * the caller may return/requeue the source V4L2 buffer afterwards.
 */
int rk_enc_encode_bgr3_dmabuf(RkEncoder *enc, int src_fd,
                              uint32_t src_w, uint32_t src_h, uint32_t src_stride_bytes,
                              int force_idr, int mark_ltr, int use_ltr,
                              RkEncodedPacket *out_pkt);

/* SHM path: convert/scale host memory pointer via RGA3 -> internal NV12 MppBuffer -> RKMPP encode.
 * Falls back to CPU BGRA/RGBA->NV12 if RGA rejects unaligned virtual address.
 */
int rk_enc_encode_shm(RkEncoder *enc, const uint8_t *src_ptr,
                      uint32_t src_w, uint32_t src_h, uint32_t src_stride_bytes,
                      int src_pix_fmt, int y_invert, int force_idr,
                      int mark_ltr, int use_ltr,
                      RkEncodedPacket *out_pkt);

/* Re-encode the last converted NV12 frame (e.g. for PLI on a static desktop).
 * mark_ltr/use_ltr are -1 for none, otherwise the long-term reference slot.
 * Returns -2 if no frame has been encoded yet.
 */
int rk_enc_reencode_last(RkEncoder *enc, int force_idr,
                         int mark_ltr, int use_ltr, RkEncodedPacket *out_pkt);

void rk_enc_free_packet(RkEncodedPacket *pkt);

#ifdef __cplusplus
}
#endif

#endif /* RK_MEDIA_SHIM_H */

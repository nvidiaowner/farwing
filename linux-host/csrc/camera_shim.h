#ifndef FARWING_CAMERA_SHIM_H
#define FARWING_CAMERA_SHIM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Protocol camera formats (docs/protocol/camera-design.md). */
#define FW_CAM_FMT_NV12 0
#define FW_CAM_FMT_YUY2 1
#define FW_CAM_FMT_MJPEG 2
#define FW_CAM_FMT_H264 3

/* Picture adjustment kinds, matching client-core CameraControlKind. */
#define FW_CAM_CTRL_BRIGHTNESS 0
#define FW_CAM_CTRL_CONTRAST 1
#define FW_CAM_CTRL_HUE 2
#define FW_CAM_CTRL_SATURATION 3
#define FW_CAM_CTRL_SHARPNESS 4
#define FW_CAM_CTRL_GAMMA 5
#define FW_CAM_CTRL_WHITE_BALANCE 6
#define FW_CAM_CTRL_BACKLIGHT 7
#define FW_CAM_CTRL_GAIN 8
#define FW_CAM_CTRL_POWER_LINE 9
#define FW_CAM_CTRL_EXPOSURE 10
#define FW_CAM_CTRL_FOCUS 11
#define FW_CAM_CTRL_ZOOM 12

struct fw_cam_mode {
    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t fps_den;
    int32_t format;
};

struct fw_cam_control {
    int32_t kind;
    int32_t minimum;
    int32_t maximum;
    int32_t step;
    int32_t default_value;
    int32_t value;
    int32_t can_auto;
    int32_t auto_value;
};

struct fw_cam_device {
    char id[64];
    char name[128];
    char driver[32];
    char unavailable[192];
    uint32_t width;
    uint32_t height;
    uint32_t fourcc;
    int32_t is_mplane;
    int32_t needs_bgr3;
    int32_t mode_count;
    int32_t control_count;
};

struct fw_cam_ctx;

struct fw_cam_frame {
    const uint8_t *data;
    size_t len;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t fourcc;
    /* Exported DMA-BUF fd for this queued buffer, or -1 when unavailable.
     * Valid until fw_cam_release(); the caller must finish DMA reads first. */
    int32_t dmabuf_fd;
};

/*
 * Probe a V4L2 capture node. Returns 1 when the entry should be shown to
 * clients (available or unavailable with a reason), 0 when the node is not a
 * capture device or does not exist, and -1 on internal failure.
 */
int fw_cam_probe(const char *path, struct fw_cam_device *dev,
                 struct fw_cam_mode *modes, int max_modes,
                 struct fw_cam_control *controls, int max_controls);

/*
 * Open a capture stream for `format` (FW_CAM_FMT_*) at the requested size.
 * Returns 0 on success and stores the context; -1 on failure and writes a
 * NUL-terminated reason into `err`.
 */
int fw_cam_open(const char *path, uint32_t width, uint32_t height, int32_t format,
                struct fw_cam_ctx **out, char *err, size_t err_len);

/* Grab one frame. Returns 1 for a frame, 0 on timeout, -1 on error. */
int fw_cam_grab(struct fw_cam_ctx *ctx, int timeout_ms, struct fw_cam_frame *frame,
                char *err, size_t err_len);

/* Return the frame most recently obtained from fw_cam_grab to the driver. */
void fw_cam_release(struct fw_cam_ctx *ctx);

/* Stop streaming, unmap buffers and close the device. */
void fw_cam_close(struct fw_cam_ctx *ctx);

/* Set one picture adjustment. Returns 0 on success, -1 with `err` on failure. */
int fw_cam_set_control(const char *path, int32_t kind, int32_t value, int32_t automatic,
                       char *err, size_t err_len);

#ifdef __cplusplus
}
#endif

#endif

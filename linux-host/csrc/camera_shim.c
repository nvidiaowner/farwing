#include "camera_shim.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/videodev2.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define FW_MAX_BUFS 4

#ifndef V4L2_PIX_FMT_BGR24
#define V4L2_PIX_FMT_BGR24 v4l2_fourcc('B', 'G', 'R', '3')
#endif

static void failf(char *err, size_t err_len, const char *prefix, int code) {
    if (err == NULL || err_len == 0) {
        return;
    }
    if (code != 0) {
        snprintf(err, err_len, "%s: %s", prefix, strerror(code));
    } else {
        snprintf(err, err_len, "%s", prefix);
    }
}

static int protocol_format_for(uint32_t fourcc) {
    switch (fourcc) {
    case V4L2_PIX_FMT_NV12:
    case V4L2_PIX_FMT_BGR24:
        return FW_CAM_FMT_NV12;
    case V4L2_PIX_FMT_YUYV:
        return FW_CAM_FMT_YUY2;
    case V4L2_PIX_FMT_MJPEG:
        return FW_CAM_FMT_MJPEG;
    case V4L2_PIX_FMT_H264:
        return FW_CAM_FMT_H264;
    default:
        return -1;
    }
}

static int is_hdmirx(const struct v4l2_capability *cap) {
    return strstr((const char *)cap->driver, "hdmirx") != NULL ||
           strstr((const char *)cap->card, "hdmirx") != NULL;
}

static int open_device(const char *path, int *out_fd, char *err, size_t err_len) {
    int fd = open(path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        if (errno == EBUSY) {
            failf(err, err_len, "Camera is in use by another program", 0);
        } else if (errno == EACCES || errno == EPERM) {
            failf(err, err_len, "Permission denied opening the camera", 0);
        } else {
            failf(err, err_len, "Cannot open camera", errno);
        }
        return -1;
    }
    *out_fd = fd;
    return 0;
}

static int query_capability(int fd, struct v4l2_capability *cap, char *err, size_t err_len) {
    memset(cap, 0, sizeof(*cap));
    if (ioctl(fd, VIDIOC_QUERYCAP, cap) < 0) {
        failf(err, err_len, "VIDIOC_QUERYCAP failed", errno);
        return -1;
    }
    return 0;
}

static int supports_capture(const struct v4l2_capability *cap) {
    unsigned caps = cap->device_caps != 0 ? cap->device_caps : cap->capabilities;
    return (caps & (V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_VIDEO_CAPTURE_MPLANE)) != 0 &&
           (caps & V4L2_CAP_STREAMING) != 0;
}

static unsigned capture_type(const struct v4l2_capability *cap, int *mplane) {
    unsigned caps = cap->device_caps != 0 ? cap->device_caps : cap->capabilities;
    if ((caps & V4L2_CAP_VIDEO_CAPTURE) != 0) {
        *mplane = 0;
        return V4L2_BUF_TYPE_VIDEO_CAPTURE;
    }
    *mplane = 1;
    return V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
}

static int get_format(int fd, unsigned type, uint32_t *fourcc, uint32_t *width, uint32_t *height,
                      uint32_t *stride, uint32_t *num_planes) {
    struct v4l2_format fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.type = type;
    if (ioctl(fd, VIDIOC_G_FMT, &fmt) < 0) {
        return -1;
    }
    if (type == V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE) {
        *fourcc = fmt.fmt.pix_mp.pixelformat;
        *width = fmt.fmt.pix_mp.width;
        *height = fmt.fmt.pix_mp.height;
        *stride = fmt.fmt.pix_mp.plane_fmt[0].bytesperline;
        *num_planes = fmt.fmt.pix_mp.num_planes;
    } else {
        *fourcc = fmt.fmt.pix.pixelformat;
        *width = fmt.fmt.pix.width;
        *height = fmt.fmt.pix.height;
        *stride = fmt.fmt.pix.bytesperline;
        *num_planes = 1;
    }
    return 0;
}

/* ============================================================ PROBE */

struct ctrl_map {
    int32_t kind;
    uint32_t cid;
};

static const struct ctrl_map CTRL_MAP[] = {
    {FW_CAM_CTRL_BRIGHTNESS, V4L2_CID_BRIGHTNESS},
    {FW_CAM_CTRL_CONTRAST, V4L2_CID_CONTRAST},
    {FW_CAM_CTRL_HUE, V4L2_CID_HUE},
    {FW_CAM_CTRL_SATURATION, V4L2_CID_SATURATION},
    {FW_CAM_CTRL_SHARPNESS, V4L2_CID_SHARPNESS},
    {FW_CAM_CTRL_GAMMA, V4L2_CID_GAMMA},
    {FW_CAM_CTRL_WHITE_BALANCE, V4L2_CID_WHITE_BALANCE_TEMPERATURE},
    {FW_CAM_CTRL_BACKLIGHT, V4L2_CID_BACKLIGHT_COMPENSATION},
    {FW_CAM_CTRL_GAIN, V4L2_CID_GAIN},
    {FW_CAM_CTRL_POWER_LINE, V4L2_CID_POWER_LINE_FREQUENCY},
    {FW_CAM_CTRL_EXPOSURE, V4L2_CID_EXPOSURE_ABSOLUTE},
    {FW_CAM_CTRL_FOCUS, V4L2_CID_FOCUS_ABSOLUTE},
    {FW_CAM_CTRL_ZOOM, V4L2_CID_ZOOM_ABSOLUTE},
};

static int read_controls(int fd, struct fw_cam_control *controls, int max_controls) {
    int count = 0;
    if (controls == NULL || max_controls <= 0) {
        return 0;
    }
    for (size_t i = 0; i < sizeof(CTRL_MAP) / sizeof(CTRL_MAP[0]) && count < max_controls; i++) {
        struct v4l2_queryctrl qc;
        memset(&qc, 0, sizeof(qc));
        qc.id = CTRL_MAP[i].cid;
        if (ioctl(fd, VIDIOC_QUERYCTRL, &qc) < 0) {
            continue;
        }
        if ((qc.flags & V4L2_CTRL_FLAG_DISABLED) != 0) {
            continue;
        }
        struct v4l2_control ctl;
        memset(&ctl, 0, sizeof(ctl));
        ctl.id = qc.id;
        if (ioctl(fd, VIDIOC_G_CTRL, &ctl) < 0) {
            continue;
        }
        struct fw_cam_control *out = &controls[count++];
        memset(out, 0, sizeof(*out));
        out->kind = CTRL_MAP[i].kind;
        out->minimum = qc.minimum;
        out->maximum = qc.maximum;
        out->step = qc.step > 0 ? qc.step : 1;
        out->default_value = qc.default_value;
        out->value = ctl.value;
        out->can_auto = 0;
        out->auto_value = 0;
    }
    return count;
}

static void fill_mode(struct fw_cam_mode *mode, uint32_t width, uint32_t height,
                      uint32_t fps_num, uint32_t fps_den, int32_t format) {
    mode->width = width;
    mode->height = height;
    mode->fps_num = fps_num > 0 ? fps_num : 30;
    mode->fps_den = fps_den > 0 ? fps_den : 1;
    mode->format = format;
}

static int mode_exists(const struct fw_cam_mode *modes, int count, const struct fw_cam_mode *m) {
    for (int i = 0; i < count; i++) {
        if (modes[i].width == m->width && modes[i].height == m->height &&
            modes[i].fps_num == m->fps_num && modes[i].fps_den == m->fps_den &&
            modes[i].format == m->format) {
            return 1;
        }
    }
    return 0;
}

static int probe_hdmirx(int fd, const struct v4l2_capability *cap, struct fw_cam_device *dev,
                        struct fw_cam_mode *modes, int max_modes) {
    int mplane = 0;
    unsigned type = capture_type(cap, &mplane);
    uint32_t fourcc = 0, width = 0, height = 0, stride = 0, num_planes = 0;
    snprintf(dev->name, sizeof(dev->name), "HDMI Input (rk_hdmirx)");
    snprintf(dev->driver, sizeof(dev->driver), "%s", (const char *)cap->driver);
    dev->is_mplane = mplane;
    if (get_format(fd, type, &fourcc, &width, &height, &stride, &num_planes) < 0) {
        snprintf(dev->unavailable, sizeof(dev->unavailable), "Cannot read HDMI capture format");
        return 1;
    }
    dev->fourcc = fourcc;
    dev->width = width;
    dev->height = height;
    dev->needs_bgr3 = fourcc == V4L2_PIX_FMT_BGR24;
    struct v4l2_dv_timings dv;
    memset(&dv, 0, sizeof(dv));
    if (ioctl(fd, VIDIOC_QUERY_DV_TIMINGS, &dv) < 0 || dv.bt.width == 0 || dv.bt.height == 0) {
        snprintf(dev->unavailable, sizeof(dev->unavailable), "No HDMI input signal");
        return 1;
    }
    /* This Rockchip kernel's v4l2_bt_timings has porches rather than
     * htotal/vtotal; derive the exact frame rate from the pixel clock. */
    uint32_t fps_num = 30, fps_den = 1;
    uint64_t htotal = (uint64_t)dv.bt.width + dv.bt.hfrontporch + dv.bt.hsync +
                      dv.bt.hbackporch;
    uint64_t vtotal = (uint64_t)dv.bt.height + dv.bt.vfrontporch + dv.bt.vsync +
                      dv.bt.vbackporch;
    if (dv.bt.pixelclock > 0 && htotal > 0 && vtotal > 0) {
        uint64_t num = dv.bt.pixelclock;
        uint64_t den = htotal * vtotal;
        if (dv.bt.interlaced) {
            den /= 2;
        }
        uint64_t a = num, b = den;
        while (b != 0) {
            uint64_t t = a % b;
            a = b;
            b = t;
        }
        if (a > 1) {
            num /= a;
            den /= a;
        }
        if (num > 0 && den > 0 && num <= UINT32_MAX && den <= UINT32_MAX) {
            fps_num = (uint32_t)num;
            fps_den = (uint32_t)den;
        }
    }
    uint32_t mode_width = dv.bt.width > 0 ? dv.bt.width : width;
    uint32_t mode_height = dv.bt.height > 0 ? dv.bt.height : height;
    if (modes != NULL && max_modes > 0) {
        /* The protocol has no BGR3 format; the RK HDMI RX stream is converted
         * to BGRA for the encoder and reported as NV12-capable. */
        fill_mode(&modes[0], mode_width, mode_height, fps_num, fps_den, FW_CAM_FMT_NV12);
        dev->width = mode_width;
        dev->height = mode_height;
        dev->mode_count = 1;
    }
    return 1;
}

int fw_cam_probe(const char *path, struct fw_cam_device *dev,
                 struct fw_cam_mode *modes, int max_modes,
                 struct fw_cam_control *controls, int max_controls) {
    if (path == NULL || dev == NULL) {
        return -1;
    }
    if (modes == NULL) {
        max_modes = 0;
    }
    char err[128] = {0};
    int fd = -1;
    if (open_device(path, &fd, err, sizeof(err)) < 0) {
        int open_errno = errno;
        if (open_errno == EACCES || open_errno == EPERM || open_errno == EBUSY) {
            memset(dev, 0, sizeof(*dev));
            snprintf(dev->id, sizeof(dev->id), "%s", path);
            snprintf(dev->name, sizeof(dev->name), "Camera %s", path);
            snprintf(dev->unavailable, sizeof(dev->unavailable), "%s", err);
            return 1;
        }
        return 0;
    }
    struct v4l2_capability cap;
    if (query_capability(fd, &cap, err, sizeof(err)) < 0) {
        close(fd);
        return 0;
    }
    if (!supports_capture(&cap)) {
        close(fd);
        return 0;
    }
    memset(dev, 0, sizeof(*dev));
    snprintf(dev->id, sizeof(dev->id), "%s", path);
    snprintf(dev->name, sizeof(dev->name), "%s", cap.card[0] ? (const char *)cap.card : path);
    int rc = 1;
    if (is_hdmirx(&cap)) {
        rc = probe_hdmirx(fd, &cap, dev, modes, max_modes);
        close(fd);
        return rc;
    }

    int mplane = 0;
    unsigned type = capture_type(&cap, &mplane);
    dev->is_mplane = mplane;
    struct v4l2_format fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.type = type;
    if (ioctl(fd, VIDIOC_G_FMT, &fmt) == 0) {
        if (mplane) {
            dev->fourcc = fmt.fmt.pix_mp.pixelformat;
            dev->width = fmt.fmt.pix_mp.width;
            dev->height = fmt.fmt.pix_mp.height;
        } else {
            dev->fourcc = fmt.fmt.pix.pixelformat;
            dev->width = fmt.fmt.pix.width;
            dev->height = fmt.fmt.pix.height;
        }
    }

    int count = 0;
    struct v4l2_fmtdesc fdsc;
    memset(&fdsc, 0, sizeof(fdsc));
    fdsc.type = type;
    for (uint32_t f_idx = 0; f_idx < 64 && count < max_modes; f_idx++) {
        fdsc.index = f_idx;
        if (ioctl(fd, VIDIOC_ENUM_FMT, &fdsc) < 0) {
            break;
        }
        int32_t pfmt = protocol_format_for(fdsc.pixelformat);
        if (pfmt < 0) {
            continue;
        }
        struct v4l2_frmsizeenum fs;
        memset(&fs, 0, sizeof(fs));
        fs.pixel_format = fdsc.pixelformat;
        uint32_t widths[8];
        uint32_t heights[8];
        int sizes = 0;
        for (fs.index = 0; fs.index < 32 && sizes < 8; fs.index++) {
            if (ioctl(fd, VIDIOC_ENUM_FRAMESIZES, &fs) < 0) {
                break;
            }
            if (fs.type == V4L2_FRMSIZE_TYPE_DISCRETE) {
                widths[sizes] = fs.discrete.width;
                heights[sizes] = fs.discrete.height;
                sizes++;
            } else {
                uint32_t candidates[][2] = {
                    {fs.stepwise.max_width, fs.stepwise.max_height},
                    {1920, 1080},
                    {1280, 720},
                    {640, 480},
                };
                for (size_t c = 0; c < sizeof(candidates) / sizeof(candidates[0]); c++) {
                    uint32_t w = candidates[c][0], h = candidates[c][1];
                    if (w >= fs.stepwise.min_width && w <= fs.stepwise.max_width &&
                        h >= fs.stepwise.min_height && h <= fs.stepwise.max_height &&
                        sizes < 8) {
                        int dup = 0;
                        for (int k = 0; k < sizes; k++) {
                            if (widths[k] == w && heights[k] == h) {
                                dup = 1;
                            }
                        }
                        if (!dup) {
                            widths[sizes] = w;
                            heights[sizes] = h;
                            sizes++;
                        }
                    }
                }
                /* stepwise descriptor enumerated once */
                break;
            }
        }
        if (sizes == 0 && dev->width > 0 && dev->height > 0) {
            widths[0] = dev->width;
            heights[0] = dev->height;
            sizes = 1;
        }
        for (int s = 0; s < sizes && count < max_modes; s++) {
            int got_interval = 0;
            for (uint32_t i_idx = 0; i_idx < 8; i_idx++) {
                struct v4l2_frmivalenum fi;
                memset(&fi, 0, sizeof(fi));
                fi.index = i_idx;
                fi.pixel_format = fdsc.pixelformat;
                fi.width = widths[s];
                fi.height = heights[s];
                if (ioctl(fd, VIDIOC_ENUM_FRAMEINTERVALS, &fi) < 0) {
                    break;
                }
                uint32_t num = 30, den = 1;
                if (fi.type == V4L2_FRMIVAL_TYPE_DISCRETE) {
                    num = fi.discrete.denominator;
                    den = fi.discrete.numerator;
                } else {
                    num = fi.stepwise.max.denominator;
                    den = fi.stepwise.max.numerator;
                    /* stepwise intervals enumerated once */
                }
                if (num == 0 || den == 0) {
                    num = 30;
                    den = 1;
                }
                struct fw_cam_mode m;
                fill_mode(&m, widths[s], heights[s], num, den, pfmt);
                if (!mode_exists(modes, count, &m)) {
                    modes[count++] = m;
                    got_interval = 1;
                }
                if (fi.type != V4L2_FRMIVAL_TYPE_DISCRETE) {
                    break;
                }
            }
            if (!got_interval) {
                struct fw_cam_mode m;
                fill_mode(&m, widths[s], heights[s], 30, 1, pfmt);
                if (!mode_exists(modes, count, &m)) {
                    modes[count++] = m;
                }
            }
        }
    }
    if (count == 0) {
        snprintf(dev->unavailable, sizeof(dev->unavailable), "No supported capture modes");
    }
    dev->mode_count = count;
    dev->control_count = read_controls(fd, controls, max_controls);
    close(fd);
    return rc;
}

/* ============================================================ CAPTURE */

struct fw_cam_ctx {
    int fd;
    unsigned type;
    int mplane;
    uint32_t num_planes;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t fourcc;
    uint32_t buf_count;
    void *bufs[FW_MAX_BUFS];
    size_t lens[FW_MAX_BUFS];
    int dmabuf_fds[FW_MAX_BUFS];
    int last_index;
};

static int set_capture_format(int fd, int mplane, uint32_t pixfmt, uint32_t w, uint32_t h,
                              uint32_t *out_w, uint32_t *out_h, uint32_t *out_stride,
                              uint32_t *out_num_planes) {
    struct v4l2_format fmt;
    memset(&fmt, 0, sizeof(fmt));
    if (mplane) {
        fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        fmt.fmt.pix_mp.width = w;
        fmt.fmt.pix_mp.height = h;
        fmt.fmt.pix_mp.pixelformat = pixfmt;
        fmt.fmt.pix_mp.field = V4L2_FIELD_NONE;
        fmt.fmt.pix_mp.num_planes = 1;
    } else {
        fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        fmt.fmt.pix.width = w;
        fmt.fmt.pix.height = h;
        fmt.fmt.pix.pixelformat = pixfmt;
        fmt.fmt.pix.field = V4L2_FIELD_NONE;
    }
    if (ioctl(fd, VIDIOC_S_FMT, &fmt) < 0) {
        return -1;
    }
    if (mplane) {
        *out_w = fmt.fmt.pix_mp.width;
        *out_h = fmt.fmt.pix_mp.height;
        *out_stride = fmt.fmt.pix_mp.plane_fmt[0].bytesperline;
        *out_num_planes = fmt.fmt.pix_mp.num_planes;
    } else {
        *out_w = fmt.fmt.pix.width;
        *out_h = fmt.fmt.pix.height;
        *out_stride = fmt.fmt.pix.bytesperline;
        *out_num_planes = 1;
    }
    return 0;
}

int fw_cam_open(const char *path, uint32_t width, uint32_t height, int32_t format,
                struct fw_cam_ctx **out, char *err, size_t err_len) {
    if (path == NULL || out == NULL) {
        failf(err, err_len, "invalid camera request", 0);
        return -1;
    }
    int fd = -1;
    if (open_device(path, &fd, err, err_len) < 0) {
        return -1;
    }
    struct v4l2_capability cap;
    if (query_capability(fd, &cap, err, err_len) < 0) {
        close(fd);
        return -1;
    }
    if (!supports_capture(&cap)) {
        close(fd);
        failf(err, err_len, "device is not a V4L2 capture node", 0);
        return -1;
    }
    int mplane = 0;
    unsigned type = capture_type(&cap, &mplane);
    uint32_t candidates[4];
    int n = 0;
    if (format == FW_CAM_FMT_NV12) {
        candidates[n++] = V4L2_PIX_FMT_NV12;
        candidates[n++] = V4L2_PIX_FMT_BGR24;
    } else if (format == FW_CAM_FMT_YUY2) {
        candidates[n++] = V4L2_PIX_FMT_YUYV;
        candidates[n++] = V4L2_PIX_FMT_NV12;
        candidates[n++] = V4L2_PIX_FMT_BGR24;
    } else if (format == FW_CAM_FMT_MJPEG) {
        /* No JPEG decoder is linked; fall back to an uncompressed format. */
        candidates[n++] = V4L2_PIX_FMT_NV12;
        candidates[n++] = V4L2_PIX_FMT_YUYV;
        candidates[n++] = V4L2_PIX_FMT_BGR24;
    } else {
        failf(err, err_len, "unsupported camera capture format", 0);
        close(fd);
        return -1;
    }
    uint32_t actual_w = 0, actual_h = 0, stride = 0, num_planes = 0, chosen = 0;
    int ok = 0;
    for (int i = 0; i < n; i++) {
        if (set_capture_format(fd, mplane, candidates[i], width, height, &actual_w, &actual_h,
                               &stride, &num_planes) == 0) {
            chosen = candidates[i];
            ok = 1;
            break;
        }
    }
    if (!ok) {
        failf(err, err_len, "camera rejected all capture formats", errno);
        close(fd);
        return -1;
    }
    struct fw_cam_ctx *ctx = calloc(1, sizeof(*ctx));
    if (ctx == NULL) {
        failf(err, err_len, "out of memory", 0);
        close(fd);
        return -1;
    }
    ctx->fd = fd;
    ctx->type = type;
    ctx->mplane = mplane;
    ctx->num_planes = 1;
    ctx->width = actual_w;
    ctx->height = actual_h;
    ctx->stride = stride ? stride : (chosen == V4L2_PIX_FMT_BGR24 ? actual_w * 3
                      : chosen == V4L2_PIX_FMT_YUYV ? actual_w * 2
                      : actual_w);
    ctx->fourcc = chosen;
    ctx->last_index = -1;
    for (size_t i = 0; i < FW_MAX_BUFS; i++) {
        ctx->dmabuf_fds[i] = -1;
    }

    struct v4l2_requestbuffers req;
    memset(&req, 0, sizeof(req));
    req.count = FW_MAX_BUFS;
    req.type = type;
    req.memory = V4L2_MEMORY_MMAP;
    if (ioctl(fd, VIDIOC_REQBUFS, &req) < 0 || req.count == 0) {
        failf(err, err_len, "VIDIOC_REQBUFS failed", errno);
        fw_cam_close(ctx);
        return -1;
    }
    ctx->buf_count = req.count > FW_MAX_BUFS ? FW_MAX_BUFS : req.count;
    for (uint32_t i = 0; i < ctx->buf_count; i++) {
        struct v4l2_buffer b;
        struct v4l2_plane planes[1];
        memset(&b, 0, sizeof(b));
        memset(planes, 0, sizeof(planes));
        b.type = type;
        b.memory = V4L2_MEMORY_MMAP;
        b.index = i;
        if (mplane) {
            b.length = 1;
            b.m.planes = planes;
        }
        if (ioctl(fd, VIDIOC_QUERYBUF, &b) < 0) {
            failf(err, err_len, "VIDIOC_QUERYBUF failed", errno);
            fw_cam_close(ctx);
            return -1;
        }
        size_t len = mplane ? planes[0].length : b.length;
        off_t off = mplane ? (off_t)planes[0].m.mem_offset : (off_t)b.m.offset;
        void *mem = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, off);
        if (mem == MAP_FAILED) {
            failf(err, err_len, "mmap failed", errno);
            fw_cam_close(ctx);
            return -1;
        }
        ctx->bufs[i] = mem;
        ctx->lens[i] = len;
        if (i < FW_MAX_BUFS) {
            struct v4l2_exportbuffer eb;
            memset(&eb, 0, sizeof(eb));
            eb.type = type;
            eb.index = i;
            eb.plane = 0;
            eb.flags = O_RDWR | O_CLOEXEC;
            if (ioctl(fd, VIDIOC_EXPBUF, &eb) == 0) {
                ctx->dmabuf_fds[i] = eb.fd;
            }
        }
        if (ioctl(fd, VIDIOC_QBUF, &b) < 0) {
            failf(err, err_len, "VIDIOC_QBUF failed", errno);
            fw_cam_close(ctx);
            return -1;
        }
    }
    enum v4l2_buf_type btype = (enum v4l2_buf_type)type;
    if (ioctl(fd, VIDIOC_STREAMON, &btype) < 0) {
        failf(err, err_len, "VIDIOC_STREAMON failed", errno);
        fw_cam_close(ctx);
        return -1;
    }
    *out = ctx;
    return 0;
}

int fw_cam_grab(struct fw_cam_ctx *ctx, int timeout_ms, struct fw_cam_frame *frame,
                char *err, size_t err_len) {
    if (ctx == NULL || frame == NULL) {
        failf(err, err_len, "invalid camera context", 0);
        return -1;
    }
    struct pollfd pfd;
    pfd.fd = ctx->fd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    int pr = poll(&pfd, 1, timeout_ms);
    if (pr == 0) {
        return 0;
    }
    if (pr < 0) {
        if (errno == EINTR) {
            return 0;
        }
        failf(err, err_len, "poll on camera failed", errno);
        return -1;
    }
    struct v4l2_buffer b;
    struct v4l2_plane planes[1];
    memset(&b, 0, sizeof(b));
    memset(planes, 0, sizeof(planes));
    b.type = ctx->type;
    b.memory = V4L2_MEMORY_MMAP;
    if (ctx->mplane) {
        b.length = 1;
        b.m.planes = planes;
    }
    if (ioctl(ctx->fd, VIDIOC_DQBUF, &b) < 0) {
        if (errno == EAGAIN) {
            return 0;
        }
        failf(err, err_len, "VIDIOC_DQBUF failed", errno);
        return -1;
    }
    if (b.index >= ctx->buf_count) {
        failf(err, err_len, "camera returned invalid buffer index", 0);
        return -1;
    }
    ctx->last_index = (int)b.index;
    size_t len = 0;
    size_t offset = 0;
    if (ctx->mplane) {
        len = planes[0].bytesused > 0 ? planes[0].bytesused : planes[0].length;
        offset = planes[0].data_offset;
    } else {
        len = b.bytesused > 0 ? b.bytesused : (size_t)b.length;
    }
    if (offset > ctx->lens[b.index]) {
        offset = 0;
    }
    if (len > ctx->lens[b.index] - offset) {
        len = ctx->lens[b.index] - offset;
    }
    frame->data = (const uint8_t *)ctx->bufs[b.index] + offset;
    frame->len = len;
    frame->width = ctx->width;
    frame->height = ctx->height;
    frame->stride = ctx->stride;
    frame->fourcc = ctx->fourcc;
    frame->dmabuf_fd = ctx->dmabuf_fds[b.index];
    return 1;
}

void fw_cam_release(struct fw_cam_ctx *ctx) {
    if (ctx == NULL || ctx->last_index < 0) {
        return;
    }
    struct v4l2_buffer b;
    struct v4l2_plane planes[1];
    memset(&b, 0, sizeof(b));
    memset(planes, 0, sizeof(planes));
    b.type = ctx->type;
    b.memory = V4L2_MEMORY_MMAP;
    b.index = (uint32_t)ctx->last_index;
    if (ctx->mplane) {
        b.length = 1;
        b.m.planes = planes;
    }
    ioctl(ctx->fd, VIDIOC_QBUF, &b);
    ctx->last_index = -1;
}

void fw_cam_close(struct fw_cam_ctx *ctx) {
    if (ctx == NULL) {
        return;
    }
    if (ctx->fd >= 0) {
        enum v4l2_buf_type btype = (enum v4l2_buf_type)ctx->type;
        ioctl(ctx->fd, VIDIOC_STREAMOFF, &btype);
    }
    for (uint32_t i = 0; i < ctx->buf_count; i++) {
        if (ctx->bufs[i] != NULL && ctx->bufs[i] != MAP_FAILED) {
            munmap(ctx->bufs[i], ctx->lens[i]);
        }
    }
    for (size_t i = 0; i < FW_MAX_BUFS; i++) {
        if (ctx->dmabuf_fds[i] >= 0) {
            close(ctx->dmabuf_fds[i]);
            ctx->dmabuf_fds[i] = -1;
        }
    }
    if (ctx->fd >= 0) {
        close(ctx->fd);
    }
    free(ctx);
}

int fw_cam_set_control(const char *path, int32_t kind, int32_t value, int32_t automatic,
                       char *err, size_t err_len) {
    (void)automatic;
    if (path == NULL) {
        failf(err, err_len, "invalid camera", 0);
        return -1;
    }
    uint32_t cid = 0;
    for (size_t i = 0; i < sizeof(CTRL_MAP) / sizeof(CTRL_MAP[0]); i++) {
        if (CTRL_MAP[i].kind == kind) {
            cid = CTRL_MAP[i].cid;
            break;
        }
    }
    if (cid == 0) {
        failf(err, err_len, "unknown camera control", 0);
        return -1;
    }
    int fd = -1;
    if (open_device(path, &fd, err, err_len) < 0) {
        return -1;
    }
    struct v4l2_queryctrl qc;
    memset(&qc, 0, sizeof(qc));
    qc.id = cid;
    if (ioctl(fd, VIDIOC_QUERYCTRL, &qc) < 0 || (qc.flags & V4L2_CTRL_FLAG_DISABLED) != 0) {
        failf(err, err_len, "camera does not support this control", 0);
        close(fd);
        return -1;
    }
    if (value < qc.minimum) {
        value = qc.minimum;
    }
    if (value > qc.maximum) {
        value = qc.maximum;
    }
    struct v4l2_control ctl;
    memset(&ctl, 0, sizeof(ctl));
    ctl.id = cid;
    ctl.value = value;
    if (ioctl(fd, VIDIOC_S_CTRL, &ctl) < 0) {
        failf(err, err_len, "VIDIOC_S_CTRL failed", errno);
        close(fd);
        return -1;
    }
    close(fd);
    return 0;
}

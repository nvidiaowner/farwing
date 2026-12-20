#include <unistd.h>
#include <rga/im2d.h>

extern "C" int rk_rga_submit(rga_buffer_t src, rga_buffer_t dst, int y_invert) {
    im_rect sr{0, 0, src.width, src.height};
    im_rect dr{0, 0, dst.width, dst.height};
    int fence = -1;
    int flags = IM_ASYNC | (y_invert ? IM_HAL_TRANSFORM_FLIP_V : 0);
    if (improcess(src, dst, {}, sr, dr, {}, -1, &fence, nullptr, flags) == IM_STATUS_SUCCESS)
        return fence;
    if (fence >= 0) close(fence);
    return -1;
}

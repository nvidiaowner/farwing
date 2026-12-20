#include <dlfcn.h>
#include <stddef.h>

typedef int (*fw_opus_ctl_fn)(void *encoder, int request, ...);

/* opus_encoder_ctl is variadic. Calling it through a fixed-signature Rust
 * function pointer breaks on aarch64, so this tiny C shim performs the real
 * variadic call against the libopus handle opened by Rust. */
int fw_opus_ctl(void *lib, void *encoder, int request, int value) {
    if (!lib || !encoder) return -1;
    fw_opus_ctl_fn fn = (fw_opus_ctl_fn)dlsym(lib, "opus_encoder_ctl");
    if (!fn) return -2;
    return fn(encoder, request, value);
}

#pragma once
#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#define PMM_HOST_API_VERSION 1

/**
 * Stable C ABI passed by PremiereModManager (`pmm_runtime.dll`) to every external mod DLL.
 *
 * Export this function from your DLL:
 *   __declspec(dllexport) int32_t pmm_mod_init(const PmmHostApi* api);
 *
 * Return 0 on success, non-zero on error.
 */
typedef struct PmmHostApi {
    uint32_t api_version;
    uint32_t struct_size;
    const uint8_t* main_module;
    const uint8_t* text_base;
    size_t text_len;
    const char* mod_dir_utf8;
    size_t mod_dir_len;

    void (*log)(const char* tag_utf8, size_t tag_len, const char* msg_utf8, size_t msg_len);
    uint8_t* (*scan_aob)(const char* pattern_utf8, size_t pattern_len);
    int32_t (*get_setting_bool)(
        const char* mod_id_utf8, size_t mod_id_len,
        const char* key_utf8, size_t key_len,
        int32_t default_val
    );
    int32_t (*install_detour)(
        void* target,
        size_t prologue_len,
        const void* detour,
        void** out_trampoline
    );
} PmmHostApi;

typedef int32_t (*PmmModInitFn)(const PmmHostApi* api);

#ifdef __cplusplus
}
#endif

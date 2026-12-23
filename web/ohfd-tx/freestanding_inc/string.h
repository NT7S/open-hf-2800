/* Minimal freestanding <string.h> for --target=wasm32 builds (implemented in wasm_shim.c). */
#ifndef OHFD_WASM_STRING_H
#define OHFD_WASM_STRING_H
#include <stddef.h>
size_t strlen(const char *s);
void *memset(void *dst, int c, size_t n);
void *memcpy(void *dst, const void *src, size_t n);
#endif

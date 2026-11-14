#ifndef FLAZSH_CLIENT_CORE_H
#define FLAZSH_CLIENT_CORE_H
#include <stddef.h>
#include <stdint.h>

/* Fixed integer ABI. Valid live caller allocations are required; pointer
 * integers cannot prove allocation size/lifetime. All mutable outputs must be
 * disjoint from input/descriptors/other outputs. Bad overlaps return an error.
 * No function allocates, retains pointers, or unwinds. Errors leave outputs and
 * in/out offsets unchanged. Borrowed views expire before RX mutation/release. */
enum FlazshStatus {
    FLAZSH_CORE_OK=0, FLAZSH_CORE_NEED_MORE=1, FLAZSH_CORE_INVALID=2,
    FLAZSH_CORE_LIMIT=3, FLAZSH_CORE_OVERFLOW=4, FLAZSH_CORE_NO_SPACE=5,
    FLAZSH_CORE_BAD_ARGUMENT=6
};
enum {
    FLAZSH_CORE_PAYLOAD_LIMIT=8192, FLAZSH_CORE_HEADER_LIMIT=128,
    FLAZSH_CORE_OP_LIMIT=32, FLAZSH_CORE_FIELD_LIMIT=64,
    FLAZSH_CORE_RX_LIMIT=16384, FLAZSH_CORE_TX_LIMIT=32768,
    FLAZSH_CORE_ENV_LIMIT=256*1024
};
typedef struct { const char *data; size_t len; } FlazshSlice;
typedef struct {
    uint64_t request;
    size_t consumed, field_count;
    char operation[FLAZSH_CORE_OP_LIMIT+1];
    FlazshSlice fields[FLAZSH_CORE_FIELD_LIMIT];
} FlazshFrame;

#ifdef __cplusplus
extern "C" {
#endif
uint32_t flazsh_core_decimal(const uint8_t *,size_t,uint64_t *);
uint32_t flazsh_core_frame_decode(const uint8_t *,size_t,FlazshFrame *);
uint32_t flazsh_core_frame_encode(uint64_t,FlazshSlice,const FlazshSlice *,size_t,uint8_t *,size_t,size_t *);
uint32_t flazsh_core_netstring_size(size_t,size_t *);
uint32_t flazsh_core_netstring_encode(FlazshSlice,uint8_t *,size_t,size_t *);
uint32_t flazsh_core_netstring_take(FlazshSlice,size_t *,FlazshSlice *);
uint32_t flazsh_core_span_copy(FlazshSlice,uint8_t *,size_t,size_t *);
/* The buffer helper alone allows internal overlapping memmove semantics.
 * Length metadata remains disjoint; consumed>length or length>capacity fails. */
uint32_t flazsh_core_buffer_consume(uint8_t *,size_t,size_t *,size_t);
#ifdef __cplusplus
}
#endif
#endif

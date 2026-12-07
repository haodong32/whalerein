#ifndef WHALEREIN_CONTROL_H
#define WHALEREIN_CONTROL_H

#include "acl_store.h"

#define MAX_LINE 4096
#define MAX_REQUEST_LINES 4096
#define MAX_BLOCKED 4096

struct request {
	char *lines[MAX_REQUEST_LINES];
	size_t line_count;
};

/* One blocked-principal entry. `until_ms` is an absolute Unix millisecond
 * deadline; an entry at or past it is treated as absent. */
struct block_entry {
	enum principal_kind kind;
	char *id;
	int64_t until_ms;
	uint64_t revision;
};

bool filter_has_control_chars(const char *value);
void request_free(struct request *request);
bool request_init(struct request *request, const void *payload, size_t payloadlen);
bool line_value(const struct request *request, const char *key, char *out, size_t out_len);
bool line_uint(const struct request *request, const char *key, uint64_t *out, bool required);
bool parse_acl_lines(const struct request *request, struct acl_entry *entries, size_t *count, uint64_t revision);
bool parse_block_lines(const struct request *request, struct block_entry *entries, size_t *count);
void clear_parsed_blocks(struct block_entry *entries, size_t count);

#endif

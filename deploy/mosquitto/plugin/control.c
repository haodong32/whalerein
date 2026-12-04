#include "control.h"
#include "http_client.h"

#include <errno.h>
#include <string.h>

bool filter_has_control_chars(const char *value)
{
	const unsigned char *p = (const unsigned char *)value;

	if (!value || value[0] == '\0') {
		return true;
	}
	for (; *p; p++) {
		if (*p < 0x20 || *p == 0x7f) {
			return true;
		}
	}
	return false;
}

/* ------------------------------------------------------------------ */
/* client and fence state                                             */
/* ------------------------------------------------------------------ */

void request_free(struct request *request)
{
	size_t i;

	for (i = 0; i < request->line_count; i++) {
		free(request->lines[i]);
	}
	request->line_count = 0;
}

/*
 * Parses one control payload into owned, newline-free lines. The payload must
 * start with the protocol banner. No line may exceed MAX_LINE.
 */
bool request_init(struct request *request, const void *payload, size_t payloadlen)
{
	const char *data = payload;
	size_t offset = 0;
	bool banner = true;

	memset(request, 0, sizeof(*request));
	if (!payload || payloadlen == 0 || payloadlen > AUTH_RESPONSE_MAX) {
		return false;
	}
	while (offset < payloadlen) {
		const char *start = data + offset;
		const char *newline = memchr(start, '\n', payloadlen - offset);
		size_t len = newline ? (size_t)(newline - start) : payloadlen - offset;
		char *line;

		if (len > 0 && start[len - 1] == '\r') {
			len--;
		}
		if (len > MAX_LINE) {
			request_free(request);
			return false;
		}
		if (banner) {
			banner = false;
			if (len != strlen("whalerein/1") || memcmp(start, "whalerein/1", len) != 0) {
				request_free(request);
				return false;
			}
		} else if (len > 0) {
			if (request->line_count >= MAX_REQUEST_LINES) {
				request_free(request);
				return false;
			}
			line = malloc(len + 1);
			if (!line) {
				request_free(request);
				return false;
			}
			memcpy(line, start, len);
			line[len] = '\0';
			request->lines[request->line_count++] = line;
		}
		offset += newline ? (size_t)(newline - start) + 1 : payloadlen - offset;
	}
	return true;
}

/* Copies the value of a "<key> <value>" line into out. */
bool line_value(const struct request *request, const char *key, char *out, size_t out_len)
{
	size_t i;
	size_t key_len = strlen(key);

	for (i = 0; i < request->line_count; i++) {
		const char *line = request->lines[i];

		if (strncmp(line, key, key_len) == 0 && line[key_len] == ' ') {
			const char *value = line + key_len + 1;
			size_t len = strcspn(value, "\n");

			if (len >= out_len) {
				return false;
			}
			memcpy(out, value, len);
			out[len] = '\0';
			return true;
		}
	}
	return false;
}

bool line_uint(const struct request *request, const char *key, uint64_t *out, bool required)
{
	char value[64];
	char *end = NULL;
	unsigned long long parsed;

	if (!line_value(request, key, value, sizeof(value))) {
		return !required;
	}
	errno = 0;
	parsed = strtoull(value, &end, 10);
	if (errno || !end || *end != '\0') {
		return false;
	}
	*out = (uint64_t)parsed;
	return true;
}

bool parse_acl_lines(const struct request *request, struct acl_entry *entries, size_t *count, uint64_t revision)
{
	size_t i;

	*count = 0;
	for (i = 0; i < request->line_count; i++) {
		const char *line = request->lines[i];
		const char *rest;
		const char *space;
		int access = 0;
		size_t len;

		if (strncmp(line, "acl ", 4) != 0) {
			continue;
		}
		rest = line + 4;
		space = strchr(rest, ' ');
		if (!space) {
			return false;
		}
		len = (size_t)(space - rest);
		if (len == 5 && strncmp(rest, "write", 5) == 0) {
			access = ACL_WRITE;
		} else if (len == 4 && strncmp(rest, "read", 4) == 0) {
			access = ACL_READ;
		} else if (len == 9 && strncmp(rest, "subscribe", 9) == 0) {
			access = ACL_SUBSCRIBE;
		} else {
			return false;
		}
		if (*count >= MAX_ACL) {
			return false;
		}
		{
			const char *generation_text = space + 1;
			const char *scope = strchr(generation_text, ' ');
			const char *filter;
			char *end = NULL;
			unsigned long long generation;

			if (!scope) {
				return false;
			}
			errno = 0;
			generation = strtoull(generation_text, &end, 10);
			if (errno || end != scope) {
				return false;
			}
			scope++;
			filter = strchr(scope, ' ');
			if (!filter) {
				return false;
			}
			if (filter_has_control_chars(filter + 1)) {
				return false;
			}
			entries[*count].access = access;
			entries[*count].generation = generation ? (uint64_t)generation : revision;
			entries[*count].host_id = NULL;
			if (strncmp(scope, "- ", 2) != 0) {
				entries[*count].host_id = strndup(scope, (size_t)(filter - scope));
				if (!entries[*count].host_id) {
					return false;
				}
			}
			entries[*count].filter = strdup(filter + 1);
			if (!entries[*count].filter) {
				safe_free(&entries[*count].host_id);
				return false;
			}
			(*count)++;
		}
	}
	return true;
}
